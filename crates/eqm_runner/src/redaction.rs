//! Retention policy for output from workers that may receive declared secrets.

use eqm_domain::EnvironmentName;
use serde_json::Value;
use std::collections::BTreeMap;
use std::error::Error;
use std::fmt::{self, Display, Formatter};

/// Redaction rules for one invocation's exact declared secret values.
pub struct OutputRedaction<'a> {
    secrets: &'a BTreeMap<EnvironmentName, Box<str>>,
}

impl<'a> OutputRedaction<'a> {
    /// Binds the exact resolved values without copying them into an output record.
    #[must_use]
    pub const fn new(secrets: &'a BTreeMap<EnvironmentName, Box<str>>) -> Self {
        Self { secrets }
    }

    /// Rejects literal matches anywhere in bounded worker-derived JSON data.
    /// Decode the JSON before this check so escaping cannot hide a literal match.
    pub fn check_evidence(
        &self,
        payload: &Value,
        attachments: &Value,
    ) -> Result<(), OutputRedactionError> {
        if self.secrets.is_empty() {
            return Ok(());
        }
        let mut remaining = eqm_domain::MAX_RAW_EVIDENCE_BYTES;
        self.check_value(payload, &mut remaining, 0)?;
        self.check_value(attachments, &mut remaining, 0)
    }

    /// Removes worker-controlled details from a secret-bearing result error.
    #[must_use]
    pub fn result_error(&self, error: Box<dyn Error>) -> Box<dyn Error> {
        if self.secrets.is_empty() {
            return error;
        }
        OutputRedactionError::InvalidResult.into()
    }

    pub(crate) fn retained_stream(&self, bytes: &[u8], limit: usize) -> (Vec<u8>, bool) {
        if self.secrets.is_empty() {
            bounded_utf8(bytes, limit)
        } else {
            // A secret-bearing stream may end in the middle of a value or
            // contain an encoding of it. Keep no bytes from either stream.
            (Vec::new(), false)
        }
    }

    fn check_value(
        &self,
        value: &Value,
        remaining: &mut usize,
        depth: usize,
    ) -> Result<(), OutputRedactionError> {
        if depth > 128 {
            return Err(OutputRedactionError::Bound);
        }
        charge(remaining, 1)?;
        match value {
            Value::String(text) => self.check_text(text, remaining),
            Value::Number(number) => self.check_text(&number.to_string(), remaining),
            Value::Bool(true) => self.check_text("true", remaining),
            Value::Bool(false) => self.check_text("false", remaining),
            Value::Null => self.check_text("null", remaining),
            Value::Array(values) => {
                for value in values {
                    self.check_value(value, remaining, depth + 1)?;
                }
                Ok(())
            }
            Value::Object(fields) => {
                for (name, value) in fields {
                    self.check_text(name, remaining)?;
                    self.check_value(value, remaining, depth + 1)?;
                }
                Ok(())
            }
        }
    }

    fn check_text(&self, text: &str, remaining: &mut usize) -> Result<(), OutputRedactionError> {
        // Charge inspection work for every declared pattern, even when a
        // hostile result contains many long fields without any match.
        let attempts = text
            .len()
            .max(1)
            .checked_mul(self.secrets.len())
            .ok_or(OutputRedactionError::Bound)?;
        charge(remaining, attempts)?;
        if self
            .secrets
            .values()
            .any(|secret| text.contains(secret.as_ref()))
        {
            return Err(OutputRedactionError::DeclaredValue);
        }
        Ok(())
    }
}

fn charge(remaining: &mut usize, cost: usize) -> Result<(), OutputRedactionError> {
    *remaining = remaining
        .checked_sub(cost)
        .ok_or(OutputRedactionError::Bound)?;
    Ok(())
}

fn bounded_utf8(bytes: &[u8], limit: usize) -> (Vec<u8>, bool) {
    let mut output = Vec::with_capacity(bytes.len().min(limit));
    let replacement = "\u{fffd}".as_bytes();
    for chunk in bytes.utf8_chunks() {
        let valid = chunk.valid();
        let kept = valid.floor_char_boundary((limit - output.len()).min(valid.len()));
        output.extend_from_slice(&valid.as_bytes()[..kept]);
        if kept < valid.len() {
            return (output, true);
        }
        if !chunk.invalid().is_empty() {
            if replacement.len() > limit - output.len() {
                return (output, true);
            }
            output.extend_from_slice(replacement);
        }
    }
    (output, false)
}

/// A safe output rejection that never carries raw worker text or secret values.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OutputRedactionError {
    /// A declared secret value was present in the worker's result.
    DeclaredValue,
    /// Output inspection would exceed its validation budget.
    Bound,
    /// A secret-bearing invocation returned a result that could not be validated.
    InvalidResult,
}

impl Display for OutputRedactionError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::DeclaredValue => "runner result contains a configured secret",
            Self::Bound => "runner result exceeds the secret inspection bound",
            Self::InvalidResult => "result from a secret-bearing invocation could not be validated",
        })
    }
}

impl Error for OutputRedactionError {}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn overlapping_literals_are_rejected_in_decoded_output_values() -> Result<(), Box<dyn Error>> {
        let secrets = BTreeMap::from([
            (EnvironmentName::new("FIRST")?, "café-alpha".into()),
            (EnvironmentName::new("SECOND")?, "alpha-βeta".into()),
        ]);
        let policy = OutputRedaction::new(&secrets);
        let escaped: Value = serde_json::from_str(r#"{"message":"caf\u00e9-alpha-\u03b2eta"}"#)?;
        for sensitive in [
            escaped,
            json!(["prefix alpha-βeta suffix"]),
            json!({"café-alpha": 0}),
        ] {
            assert_eq!(
                policy.check_evidence(&sensitive, &Value::Null),
                Err(OutputRedactionError::DeclaredValue)
            );
        }
        assert_eq!(
            policy.check_evidence(&Value::Null, &json!(["alpha"])),
            Ok(())
        );
        assert_eq!(policy.retained_stream(b"caf\xc3", 4), (Vec::new(), false));
        let error = policy.result_error("malformed value café-alpha".into());
        assert_eq!(
            error.downcast_ref::<OutputRedactionError>(),
            Some(&OutputRedactionError::InvalidResult)
        );
        assert!(!format!("{error:?} {error}").contains("café-alpha"));
        assert!(error.source().is_none());
        Ok(())
    }

    #[test]
    fn utf8_rendering_keeps_whole_characters_under_the_original_byte_cap() {
        assert_eq!(
            bounded_utf8(b"\xff\xc3\xa9", 3),
            ("\u{fffd}".as_bytes().to_vec(), true)
        );
        assert_eq!(bounded_utf8(b"a\xc3\xa9", 2), (b"a".to_vec(), true));
        assert_eq!(
            bounded_utf8(b"a\xc3", 4),
            ("a\u{fffd}".as_bytes().to_vec(), false)
        );
        assert_eq!(bounded_utf8(b"a\xc3", 3), (b"a".to_vec(), true));
    }

    #[test]
    fn inspection_stops_when_the_shared_budget_is_exhausted() -> Result<(), Box<dyn Error>> {
        let secrets = BTreeMap::from([
            (EnvironmentName::new("FIRST")?, "first-secret".into()),
            (EnvironmentName::new("SECOND")?, "second-secret".into()),
        ]);
        let policy = OutputRedaction::new(&secrets);
        let mut budget = 9;
        assert_eq!(policy.check_value(&json!("safe"), &mut budget, 0), Ok(()));
        assert_eq!(
            policy.check_value(&json!("more"), &mut budget, 0),
            Err(OutputRedactionError::Bound)
        );
        Ok(())
    }
}
