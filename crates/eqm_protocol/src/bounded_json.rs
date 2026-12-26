//! Complete JSON encoding under a caller-owned byte ceiling.

use serde::Serialize;
use std::error::Error;
use std::fmt::{self, Display, Formatter};
use std::io::{self, Write};

/// Failure to encode a complete bounded JSON document.
#[derive(Debug)]
pub enum BoundedJsonError {
    /// The complete representation would exceed the byte limit.
    LimitExceeded,
    /// Serialization failed independently of the byte limit.
    Serialize(serde_json::Error),
}

impl Display for BoundedJsonError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::LimitExceeded => formatter.write_str("JSON document exceeds its byte limit"),
            Self::Serialize(error) => Display::fmt(error, formatter),
        }
    }
}

impl Error for BoundedJsonError {}

/// Checks whether a public JSON projection exhausted its typed byte limit.
#[must_use]
pub fn is_output_limit(error: &(dyn Error + 'static)) -> bool {
    let mut cause = Some(error);
    for _ in 0..16 {
        let Some(error) = cause else { break };
        if matches!(
            error.downcast_ref::<BoundedJsonError>(),
            Some(BoundedJsonError::LimitExceeded)
        ) || matches!(
            error.downcast_ref::<crate::ReportBuildError>(),
            Some(crate::ReportBuildError::LimitExceeded)
        ) {
            return true;
        }
        cause = error.source();
    }
    false
}

/// Encodes one complete JSON value without returning a truncated prefix.
pub fn to_bounded_json(
    value: &(impl Serialize + ?Sized),
    limit: usize,
) -> Result<Vec<u8>, BoundedJsonError> {
    Ok(encode(value, limit, false, Vec::new())?.output)
}

/// Encodes a complete pretty-printed JSON value under its own byte budget.
pub fn to_bounded_pretty_json(
    value: &(impl Serialize + ?Sized),
    limit: usize,
) -> Result<Vec<u8>, BoundedJsonError> {
    Ok(encode(value, limit, true, Vec::new())?.output)
}

/// Measures compact JSON under the same inclusive limit without retaining it.
pub fn bounded_json_size(
    value: &(impl Serialize + ?Sized),
    limit: usize,
) -> Result<usize, BoundedJsonError> {
    Ok(encode(value, limit, false, io::sink())?.written)
}

fn encode<W: Write>(
    value: &(impl Serialize + ?Sized),
    limit: usize,
    pretty: bool,
    output: W,
) -> Result<BoundedWriter<W>, BoundedJsonError> {
    let mut writer = BoundedWriter {
        output,
        written: 0,
        limit,
        exceeded: false,
    };
    let encoded = if pretty {
        serde_json::to_writer_pretty(&mut writer, value)
    } else {
        serde_json::to_writer(&mut writer, value)
    };
    encoded.map_err(|error| {
        if writer.exceeded {
            BoundedJsonError::LimitExceeded
        } else {
            BoundedJsonError::Serialize(error)
        }
    })?;
    if writer.exceeded {
        return Err(BoundedJsonError::LimitExceeded);
    }
    Ok(writer)
}

struct BoundedWriter<W> {
    output: W,
    written: usize,
    limit: usize,
    exceeded: bool,
}

impl<W: Write> Write for BoundedWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.exceeded || bytes.len() > self.limit - self.written {
            self.exceeded = true;
            return Err(io::Error::other("JSON byte limit"));
        }
        self.output.write_all(bytes)?;
        self.written += bytes.len();
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.output.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_measurement_matches_encoding_at_the_inclusive_limit() -> Result<(), BoundedJsonError>
    {
        let value = serde_json::json!({"value": ["line\nwith \"quotes\"", "λ"], "count": 10});
        let bytes = to_bounded_json(&value, 1024)?;
        assert_eq!(bounded_json_size(&value, bytes.len())?, bytes.len());
        assert!(matches!(
            bounded_json_size(&value, bytes.len() - 1),
            Err(BoundedJsonError::LimitExceeded)
        ));
        Ok(())
    }
}
