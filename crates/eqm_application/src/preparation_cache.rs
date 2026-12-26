//! Bounded in-process retention of successfully prepared values.

use std::collections::VecDeque;
use std::fmt::{self, Debug, Write};
use std::sync::Arc;

const MAX_ENTRIES: usize = 8;
const MAX_RETAINED_WEIGHT: usize = 8 * 1024 * 1024;
const STRUCTURAL_WRITE_ALLOWANCE: usize = 256;

pub(crate) struct PreparationCache<T> {
    entries: VecDeque<(usize, Arc<T>)>,
    retained: usize,
}

impl<T> PreparationCache<T> {
    pub(crate) const fn new() -> Self {
        Self {
            entries: VecDeque::new(),
            retained: 0,
        }
    }

    pub(crate) fn get(&self, mut matches: impl FnMut(&T) -> bool) -> Option<Arc<T>> {
        self.entries
            .iter()
            .find(|(_, entry)| matches(entry))
            .map(|(_, entry)| Arc::clone(entry))
    }

    pub(crate) fn insert(&mut self, weight: usize, value: Arc<T>) {
        if weight > MAX_RETAINED_WEIGHT {
            return;
        }
        while self.entries.len() >= MAX_ENTRIES || self.retained > MAX_RETAINED_WEIGHT - weight {
            let Some((old_weight, _)) = self.entries.pop_front() else {
                return;
            };
            self.retained -= old_weight;
        }
        self.entries.push_back((weight, value));
        self.retained += weight;
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }
}

/// Charges the retained typed structure without allocating a second projection.
///
/// The cached types use structural Debug implementations that visit their
/// owned collections and values. Charge each write for collection slots,
/// allocation slack and headers, including values with tiny text forms.
/// Charge text payload separately and stop traversing once the budget is
/// exceeded. Neither formatter text nor the charge participates in identity.
pub(crate) fn retention_weight(value: &impl Debug) -> Option<usize> {
    struct RemainingWeight(usize);

    impl Write for RemainingWeight {
        fn write_str(&mut self, text: &str) -> fmt::Result {
            let charge = text
                .len()
                .checked_add(STRUCTURAL_WRITE_ALLOWANCE)
                .ok_or(fmt::Error)?;
            self.0 = self.0.checked_sub(charge).ok_or(fmt::Error)?;
            Ok(())
        }
    }

    let mut remaining =
        RemainingWeight(MAX_RETAINED_WEIGHT.checked_sub(std::mem::size_of_val(value))?);
    write!(&mut remaining, "{value:?}").ok()?;
    Some(MAX_RETAINED_WEIGHT - remaining.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use eqm_domain::{ExtensionNamespace, ExtensionValue, Extensions};

    #[test]
    fn preparation_cache_evicts_by_weight_and_count() {
        let mut cache = PreparationCache::new();
        assert!(retention_weight(&"x".repeat(MAX_RETAINED_WEIGHT)).is_none());
        cache.insert(MAX_RETAINED_WEIGHT + 1, Arc::new(0));
        assert_eq!(cache.len(), 0);

        for value in 1..=2 {
            cache.insert(MAX_RETAINED_WEIGHT / 2 + 1, Arc::new(value));
        }
        assert!(cache.get(|value| *value == 1).is_none());
        assert_eq!(cache.get(|value| *value == 2).as_deref(), Some(&2));

        for value in 3..=MAX_ENTRIES + 3 {
            cache.insert(1, Arc::new(value));
        }
        assert_eq!(cache.len(), MAX_ENTRIES);
        assert!(cache.get(|value| *value == 3).is_none());
    }

    #[test]
    fn preparation_cache_rejects_dense_checked_extension_data()
    -> Result<(), Box<dyn std::error::Error>> {
        let values = vec![ExtensionValue::Integer(0); 1_000];
        let inline_bytes = values.len() * std::mem::size_of::<ExtensionValue>();
        let namespace = ExtensionNamespace::new("org.example.dense")?;
        let extension = Extensions::new([(namespace, ExtensionValue::Array(values))].into())?;
        let retained = retention_weight(&extension).ok_or("single extension fits")?;
        assert!(retained >= inline_bytes);

        let dense = vec![extension; 32];
        assert!(format!("{dense:?}").len() < MAX_RETAINED_WEIGHT);
        assert!(retention_weight(&dense).is_none());
        Ok(())
    }
}
