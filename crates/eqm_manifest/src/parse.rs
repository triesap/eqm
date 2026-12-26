//! Bounded TOML 1.1 parsing with stable source spans.

use eqm_domain::{Sha256Digest, SourceLocation, SourceName, SourcePosition};
use std::collections::VecDeque;
use std::error::Error;
use std::fmt::{self, Display, Formatter};
use std::ops::Range;
use std::sync::{Arc, Mutex};

pub(crate) const MAX_DOCUMENT_BYTES: usize = 4 * 1024 * 1024;
const MAX_RETAINED_PARSE_BYTES: usize = MAX_DOCUMENT_BYTES;
const MAX_RETAINED_DOCUMENTS: usize = 32;
static PARSED_DOCUMENTS: Mutex<ParseCache> = Mutex::new(ParseCache {
    entries: VecDeque::new(),
    bytes: 0,
});

#[derive(Default)]
struct ParseCache {
    entries: VecDeque<(usize, Arc<ParsedBody>)>,
    bytes: usize,
}

impl ParseCache {
    fn find(&self, digest: Sha256Digest, bytes: &[u8]) -> Option<Arc<ParsedBody>> {
        self.entries
            .iter()
            .find(|(_, body)| body.digest == digest && body.text.as_bytes() == bytes)
            .map(|(_, body)| Arc::clone(body))
    }

    fn insert(&mut self, body: Arc<ParsedBody>, weight: usize) {
        while self.entries.len() >= MAX_RETAINED_DOCUMENTS
            || self.bytes > MAX_RETAINED_PARSE_BYTES - weight
        {
            let Some((old_weight, _)) = self.entries.pop_front() else {
                return;
            };
            self.bytes -= old_weight;
        }
        self.bytes += weight;
        self.entries.push_back((weight, body));
    }
}

/// One syntactically valid TOML source document.
#[derive(Clone, Debug, PartialEq)]
pub struct ParsedToml {
    source: SourceName,
    body: ParsedBody,
}

#[derive(Clone, Debug, PartialEq)]
struct ParsedBody {
    digest: Sha256Digest,
    text: Box<str>,
    root: toml::Table,
}

impl ParsedBody {
    fn retained_weight(&self) -> Option<usize> {
        // Cache admission is stricter than syntax parsing and never changes its result.
        crate::validation::validate_table(&self.root, 1).ok()?;
        let mut remaining = ParseBudget(MAX_RETAINED_PARSE_BYTES);
        remaining.charge(self.text.len())?;
        remaining.charge(std::mem::size_of::<Self>())?;
        remaining.table(&self.root)?;
        Some(MAX_RETAINED_PARSE_BYTES - remaining.0)
    }
}

struct ParseBudget(usize);

impl ParseBudget {
    fn charge(&mut self, bytes: usize) -> Option<()> {
        self.0 = self.0.checked_sub(bytes)?;
        Some(())
    }

    fn table(&mut self, table: &toml::Table) -> Option<()> {
        for (key, value) in table {
            self.charge(key.len())?;
            self.value(value)?;
        }
        Some(())
    }

    fn value(&mut self, value: &toml::Value) -> Option<()> {
        // Count inline value storage and a per-entry allowance for collection metadata.
        self.charge(std::mem::size_of::<toml::Value>() + 64)?;
        match value {
            toml::Value::String(text) => self.charge(text.len()),
            toml::Value::Array(values) => {
                for item in values {
                    self.value(item)?;
                }
                Some(())
            }
            toml::Value::Table(table) => self.table(table),
            _ => Some(()),
        }
    }
}

impl ParsedToml {
    /// Returns the source identity.
    #[must_use]
    pub const fn source(&self) -> &SourceName {
        &self.source
    }
    /// Returns exact decoded source text.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.body.text
    }
    /// Returns the parsed root table.
    #[must_use]
    pub const fn root(&self) -> &toml::Table {
        &self.body.root
    }
    pub(crate) fn content_digest(&self) -> Sha256Digest {
        self.body.digest
    }
    /// Converts an in-bounds byte range to a one-based source span.
    pub fn location(&self, range: Range<usize>) -> Result<SourceLocation, ParseError> {
        source_location(&self.source, self.text(), range)
    }
}

/// TOML parse failure with an optional precise byte-derived location.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TomlSyntaxError {
    message: Box<str>,
    location: Option<SourceLocation>,
}

impl TomlSyntaxError {
    /// Returns the parser message.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }
    /// Returns the precise source span when the parser supplied one.
    #[must_use]
    pub const fn location(&self) -> Option<&SourceLocation> {
        self.location.as_ref()
    }
}

/// Parses one bounded UTF-8 TOML 1.1 document without filesystem access.
pub fn parse_toml(source: SourceName, bytes: &[u8]) -> Result<ParsedToml, ParseError> {
    parse_with_cache(source, bytes, &PARSED_DOCUMENTS)
}

fn parse_with_cache(
    source: SourceName,
    bytes: &[u8],
    cache: &Mutex<ParseCache>,
) -> Result<ParsedToml, ParseError> {
    if bytes.len() > MAX_DOCUMENT_BYTES {
        return Err(ParseError::DocumentTooLarge);
    }
    let digest = Sha256Digest::hash_content(bytes);
    if let Some(body) = cache
        .lock()
        .ok()
        .and_then(|cache| cache.find(digest, bytes))
    {
        return Ok(ParsedToml {
            source,
            body: (*body).clone(),
        });
    }
    let text = std::str::from_utf8(bytes).map_err(|_| ParseError::InvalidUtf8)?;
    let root = toml::from_str::<toml::Table>(text).map_err(|error| {
        let location = error
            .span()
            .and_then(|range| source_location(&source, text, range).ok());
        ParseError::Syntax(TomlSyntaxError {
            message: error.message().into(),
            location,
        })
    })?;
    let body = ParsedBody {
        digest,
        text: text.into(),
        root,
    };
    if let Some(weight) = body.retained_weight() {
        let retained = Arc::new(body.clone());
        if let Ok(mut cache) = cache.lock()
            && cache.find(digest, bytes).is_none()
        {
            cache.insert(retained, weight);
        }
    }
    Ok(ParsedToml { source, body })
}

fn source_location(
    source: &SourceName,
    text: &str,
    range: Range<usize>,
) -> Result<SourceLocation, ParseError> {
    if range.start > range.end
        || range.end > text.len()
        || !text.is_char_boundary(range.start)
        || !text.is_char_boundary(range.end)
    {
        return Err(ParseError::InvalidSpan);
    }
    SourceLocation::new(
        source.clone(),
        position(text, range.start)?,
        position(text, range.end)?,
    )
    .map_err(|_| ParseError::InvalidSpan)
}

fn position(text: &str, offset: usize) -> Result<SourcePosition, ParseError> {
    let prefix = text.get(..offset).ok_or(ParseError::InvalidSpan)?;
    let line = u32::try_from(prefix.bytes().filter(|byte| *byte == b'\n').count() + 1)
        .map_err(|_| ParseError::InvalidSpan)?;
    let line_start = prefix.rfind('\n').map_or(0, |index| index + 1);
    let column = u32::try_from(prefix[line_start..].chars().count() + 1)
        .map_err(|_| ParseError::InvalidSpan)?;
    SourcePosition::new(line, column).map_err(|_| ParseError::InvalidSpan)
}

/// Bounded parser failure.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ParseError {
    /// Input exceeded the one-document byte limit.
    DocumentTooLarge,
    /// Input was not valid UTF-8.
    InvalidUtf8,
    /// TOML syntax or duplicate-key parsing failed.
    Syntax(TomlSyntaxError),
    /// A requested or parser-provided byte span was invalid.
    InvalidSpan,
}

impl Display for ParseError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Syntax(error) => formatter.write_str(error.message()),
            other => write!(formatter, "{other:?}"),
        }
    }
}
impl Error for ParseError {}

#[cfg(test)]
mod tests {
    use super::*;

    fn source() -> Result<SourceName, eqm_domain::DiagnosticBuildError> {
        SourceName::new("eqm/example.toml")
    }

    #[test]
    fn parse_cache_preserves_exact_bytes_and_caller_source() -> Result<(), Box<dyn Error>> {
        let cache = Mutex::new(ParseCache::default());
        let bytes = b"schema = \"schema-v1\"\nvalue = 1";
        let first = parse_with_cache(source()?, bytes, &cache)?;
        let alias = SourceName::new("eqm/alias.toml")?;
        let warm = parse_with_cache(alias.clone(), bytes, &cache)?;
        assert_eq!(first.root(), warm.root());
        assert_eq!(first.content_digest(), warm.content_digest());
        assert_eq!(warm.location(0..6)?.source(), &alias);
        assert_eq!(cache.lock().map_err(|_| "cache lock")?.entries.len(), 1);
        for bytes in [
            b"schema = \"schema-v1\"\nvalue = 2".as_slice(),
            b"schema = \"schema-v2\"\nvalue = 1".as_slice(),
        ] {
            let updated = parse_with_cache(source()?, bytes, &cache)?;
            assert_ne!(updated.root(), first.root());
            assert_ne!(updated.content_digest(), first.content_digest());
        }
        for index in 0..MAX_RETAINED_DOCUMENTS {
            let text = format!("document = {index}");
            parse_with_cache(source()?, text.as_bytes(), &cache)?;
        }
        let entries = cache.lock().map_err(|_| "cache lock")?;
        assert_eq!(entries.entries.len(), MAX_RETAINED_DOCUMENTS);
        assert!(entries.find(first.content_digest(), bytes).is_none());
        Ok(())
    }

    #[test]
    fn parse_cache_evicts_on_combined_source_byte_budget() -> Result<(), Box<dyn Error>> {
        let cache = Mutex::new(ParseCache::default());
        let payload_len = MAX_RETAINED_PARSE_BYTES / 2 + 1;
        let first = format!("#{}\nvalue = 1", "a".repeat(payload_len));
        let second = format!("#{}\nvalue = 2", "b".repeat(payload_len));
        let parsed = parse_with_cache(source()?, first.as_bytes(), &cache)?;
        parse_with_cache(source()?, second.as_bytes(), &cache)?;
        let entries = cache.lock().map_err(|_| "cache lock")?;
        assert_eq!(entries.entries.len(), 1);
        assert!(entries.bytes > second.len());
        assert!(entries.bytes <= MAX_RETAINED_PARSE_BYTES);
        assert!(
            entries
                .find(parsed.content_digest(), first.as_bytes())
                .is_none()
        );
        Ok(())
    }

    #[test]
    fn parse_cache_skips_dense_decoded_trees_without_changing_the_parse()
    -> Result<(), Box<dyn Error>> {
        let cache = Mutex::new(ParseCache::default());
        let count = 70_000;
        let text = format!("values = [0{}]", ",0".repeat(count - 1));
        let parsed = parse_with_cache(source()?, text.as_bytes(), &cache)?;
        let values = parsed
            .root()
            .get("values")
            .and_then(toml::Value::as_array)
            .ok_or("parsed array")?;
        assert_eq!(values.len(), count);
        assert!(text.len() < MAX_RETAINED_PARSE_BYTES);
        assert!(parsed.body.retained_weight().is_none());
        assert!(cache.lock().map_err(|_| "cache lock")?.entries.is_empty());
        Ok(())
    }

    #[test]
    fn valid_unicode_and_spans_are_stable() -> Result<(), Box<dyn Error>> {
        let parsed = parse_toml(source()?, "title = \"Café\"\ncount = 1\n".as_bytes())?;
        assert_eq!(
            parsed.root().get("count").and_then(toml::Value::as_integer),
            Some(1)
        );
        let start = parsed.text().find("count").ok_or("count")?;
        let location = parsed.location(start..start + 5)?;
        assert_eq!(location.start().line(), 2);
        assert_eq!(location.start().column(), 1);
        assert_eq!(location.end().column(), 6);
        Ok(())
    }

    #[test]
    fn syntax_and_duplicate_keys_retain_locations() -> Result<(), Box<dyn Error>> {
        for invalid in ["key = [", "key = 1\nkey = 2\n"] {
            let error = match parse_toml(source()?, invalid.as_bytes()) {
                Err(ParseError::Syntax(error)) => error,
                _ => return Err("invalid TOML did not produce a syntax error".into()),
            };
            assert!(!error.message().is_empty());
            assert!(error.location().is_some());
        }
        Ok(())
    }

    #[test]
    fn utf8_size_and_invalid_ranges_fail_without_panics() -> Result<(), Box<dyn Error>> {
        assert_eq!(parse_toml(source()?, &[0xff]), Err(ParseError::InvalidUtf8));
        assert_eq!(
            parse_toml(source()?, &vec![b'a'; MAX_DOCUMENT_BYTES + 1]),
            Err(ParseError::DocumentTooLarge)
        );
        let parsed = parse_toml(source()?, b"key = 1")?;
        assert_eq!(parsed.location(10..11), Err(ParseError::InvalidSpan));
        Ok(())
    }
}
