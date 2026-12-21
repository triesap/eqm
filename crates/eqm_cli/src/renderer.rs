//! Deterministic output selection and atomic delivery.

use crate::cli::{ColorWhen, OutputFormat};
use eqm_protocol::{BoundedJsonError, MAX_OBLIGATION_QUERY_BYTES, to_bounded_json};
use serde_json::Value;
use std::error::Error;
use std::fmt::{self, Display, Formatter};
#[cfg(any(unix, test))]
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

#[cfg(unix)]
mod explicit_output;

pub(crate) fn result_bytes<R, S, B>(
    envelope: &eqm_protocol::ReportEnvelope<R, S, B>,
    legacy_mcp_report: bool,
    maximum: usize,
) -> Result<Vec<u8>, Box<dyn Error>>
where
    R: eqm_protocol::CommandResultDto + serde::Serialize,
    S: serde::Serialize,
    B: serde::Serialize,
{
    if legacy_mcp_report {
        Ok(to_bounded_json(envelope, maximum)?)
    } else {
        envelope.to_public_json(maximum)
    }
}

/// All supported representations of one semantic command result.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OutputPayload {
    /// Deterministic human representation.
    pub human: String,
    /// Common JSON envelope representation.
    pub json: Value,
    /// Optional SARIF representation for findings-capable commands.
    pub sarif: Option<Value>,
    /// Optional bounded Markdown representation for context.
    pub markdown: Option<String>,
}

/// Rendered bytes and their machine-output classification.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RenderedDocument {
    bytes: Vec<u8>,
    machine: bool,
}

impl RenderedDocument {
    /// Returns exact rendered bytes, including one terminal newline.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Returns whether TTY-dependent decoration is forbidden.
    #[must_use]
    pub const fn is_machine(&self) -> bool {
        self.machine
    }
}

/// Output rendering or delivery failure.
#[derive(Debug)]
pub enum RenderError {
    /// The command did not support the selected representation.
    UnsupportedFormat,
    /// JSON serialization failed.
    Json(serde_json::Error),
    /// The complete command output, including framing, exceeds its limit.
    LimitExceeded,
    /// Output filesystem or stream operation failed.
    Io(io::Error),
    /// Explicit output was a symbolic link.
    SymlinkOutput,
    /// Explicit output would write inside the reserved EQM state namespace.
    ReservedOutput,
    /// This host cannot publish through a retained directory handle.
    #[cfg(not(unix))]
    ExplicitOutputUnavailable,
}

impl Display for RenderError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedFormat => formatter.write_str("unsupported output format"),
            Self::Json(error) => write!(formatter, "JSON rendering failed: {error}"),
            Self::LimitExceeded => {
                formatter.write_str("command output exceeds the complete response byte budget")
            }
            Self::Io(error) => write!(formatter, "output failed: {error}"),
            Self::SymlinkOutput => {
                formatter.write_str("explicit output may not be a symbolic link")
            }
            Self::ReservedOutput => {
                formatter.write_str("explicit output may not write inside EQM state")
            }
            #[cfg(not(unix))]
            Self::ExplicitOutputUnavailable => {
                formatter.write_str("explicit output is unavailable on this host")
            }
        }
    }
}

impl Error for RenderError {}
impl From<io::Error> for RenderError {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}
impl From<serde_json::Error> for RenderError {
    fn from(value: serde_json::Error) -> Self {
        Self::Json(value)
    }
}

pub(crate) fn bounded_human_json(
    value: &impl serde::Serialize,
    heading: &str,
    format: OutputFormat,
    maximum: usize,
) -> Result<String, Box<dyn Error>> {
    if format != OutputFormat::Human {
        return Ok(String::new());
    }
    let budget = maximum
        .checked_sub(heading.len() + 1)
        .ok_or(BoundedJsonError::LimitExceeded)?;
    let bytes = eqm_protocol::to_bounded_pretty_json(value, budget)?;
    Ok(format!("{heading}{}", String::from_utf8(bytes)?))
}

/// Selects exactly one deterministic representation.
pub fn render(
    payload: &OutputPayload,
    format: OutputFormat,
) -> Result<RenderedDocument, RenderError> {
    render_bounded(payload, format, MAX_OBLIGATION_QUERY_BYTES)
}

fn render_bounded(
    payload: &OutputPayload,
    format: OutputFormat,
    limit: usize,
) -> Result<RenderedDocument, RenderError> {
    let remaining = limit.checked_sub(1).ok_or(RenderError::LimitExceeded)?;
    let text = |value: &str| {
        let value = value.trim_end_matches('\n').as_bytes();
        if value.len() > remaining {
            return Err(RenderError::LimitExceeded);
        }
        Ok(value.to_vec())
    };
    let json = |value: &Value| {
        to_bounded_json(value, remaining).map_err(|error| match error {
            BoundedJsonError::LimitExceeded => RenderError::LimitExceeded,
            BoundedJsonError::Serialize(error) => RenderError::Json(error),
        })
    };
    let (mut bytes, machine) = match format {
        OutputFormat::Human => (text(&payload.human)?, false),
        OutputFormat::Json => (json(&payload.json)?, true),
        OutputFormat::Sarif => (
            json(
                payload
                    .sarif
                    .as_ref()
                    .ok_or(RenderError::UnsupportedFormat)?,
            )?,
            true,
        ),
        OutputFormat::Markdown => (
            text(
                payload
                    .markdown
                    .as_deref()
                    .ok_or(RenderError::UnsupportedFormat)?,
            )?,
            true,
        ),
    };
    bytes.push(b'\n');
    Ok(RenderedDocument { bytes, machine })
}

/// Resolves color without permitting color in machine output.
#[must_use]
pub const fn color_enabled(
    format: OutputFormat,
    policy: ColorWhen,
    stdout_is_terminal: bool,
) -> bool {
    if !matches!(format, OutputFormat::Human) {
        return false;
    }
    match policy {
        ColorWhen::Auto => stdout_is_terminal,
        ColorWhen::Always => true,
        ColorWhen::Never => false,
    }
}

/// Writes the selected document to stdout or atomically replaces an explicit output file.
pub fn deliver(
    document: &RenderedDocument,
    output: Option<&PreparedOutput>,
    stdout: &mut dyn Write,
) -> Result<(), RenderError> {
    let Some(output) = output else {
        stdout.write_all(document.bytes())?;
        stdout.flush()?;
        return Ok(());
    };
    #[cfg(unix)]
    {
        explicit_output::deliver(output, document.bytes())
    }
    #[cfg(not(unix))]
    {
        let _ = output;
        Err(RenderError::ExplicitOutputUnavailable)
    }
}

/// Native directory identity retained from output preflight through execution.
pub struct PreparedOutput {
    #[cfg(unix)]
    path: PathBuf,
    #[cfg(unix)]
    ancestor: PathBuf,
    #[cfg(unix)]
    directory: fs::File,
}

/// Checks the selected path and retains its existing directory before effects.
#[cfg(unix)]
pub(crate) fn prepare_explicit_output(path: &Path) -> Result<PreparedOutput, RenderError> {
    fn reserved(path: &Path) -> bool {
        path.components().any(|part| {
            part.as_os_str()
                .eq_ignore_ascii_case(std::ffi::OsStr::new(".eqm"))
        })
    }

    if reserved(path) {
        return Err(RenderError::ReservedOutput);
    }
    let absolute = std::path::absolute(path)?;
    let mut ancestor = absolute.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "explicit output requires a file path",
        )
    })?;
    let resolved = loop {
        match fs::canonicalize(ancestor) {
            Ok(resolved) => break resolved,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                ancestor = ancestor.parent().ok_or(error)?;
            }
            Err(error) => return Err(RenderError::Io(error)),
        }
    };
    let remainder = absolute.strip_prefix(ancestor).map_err(io::Error::other)?;
    if remainder
        .components()
        .any(|part| !matches!(part, std::path::Component::Normal(_)))
    {
        return Err(RenderError::ReservedOutput);
    }
    let output = resolved.join(remainder);
    if reserved(&output) {
        return Err(RenderError::ReservedOutput);
    }
    if fs::symlink_metadata(&output).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        return Err(RenderError::SymlinkOutput);
    }
    let directory = explicit_output::hold(&resolved)?;
    Ok(PreparedOutput {
        path: output,
        ancestor: resolved,
        directory,
    })
}

#[cfg(not(unix))]
pub(crate) fn prepare_explicit_output(_: &Path) -> Result<PreparedOutput, RenderError> {
    Err(RenderError::ExplicitOutputUnavailable)
}

/// Stderr-only bounded progress and log sink.
pub struct StderrReporter<'a> {
    stream: &'a mut dyn Write,
    progress: bool,
}

impl<'a> StderrReporter<'a> {
    /// Creates a reporter; `no_progress` suppresses only progress records.
    pub fn new(stream: &'a mut dyn Write, no_progress: bool) -> Self {
        Self {
            stream,
            progress: !no_progress,
        }
    }

    /// Emits one progress line when enabled.
    pub fn progress(&mut self, message: &str) -> io::Result<()> {
        if self.progress {
            writeln!(self.stream, "progress: {}", escape_control(message))?;
        }
        Ok(())
    }

    /// Emits one diagnostic/log line regardless of progress policy.
    pub fn log(&mut self, message: &str) -> io::Result<()> {
        writeln!(self.stream, "log: {}", escape_control(message))
    }

    pub(crate) fn machine_failure(&mut self, document: &RenderedDocument) -> io::Result<()> {
        self.stream.write_all(document.bytes())?;
        self.stream.flush()
    }
}

fn escape_control(value: &str) -> String {
    value
        .chars()
        .flat_map(|character| match character {
            '\n' => "\\n".chars().collect::<Vec<_>>(),
            '\r' => "\\r".chars().collect(),
            '\t' => "\\t".chars().collect(),
            value if value.is_control() => "�".chars().collect(),
            value => vec![value],
        })
        .collect()
}

/// Resolves an output path for tests and callers without exposing host paths in documents.
#[must_use]
pub fn explicit_output_path(path: Option<PathBuf>) -> Option<PathBuf> {
    path
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{ParseOutcome, parse};
    use crate::commands;
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::Path;
    use std::process::Command;

    fn payload() -> OutputPayload {
        OutputPayload {
            human: "ok".to_owned(),
            json: serde_json::json!({"status":"ok"}),
            sarif: Some(serde_json::json!({"version":"2.1.0","runs":[]})),
            markdown: Some("# Context".to_owned()),
        }
    }

    #[test]
    fn compact_output_does_not_require_the_pretty_output_to_fit() -> Result<(), Box<dyn Error>> {
        let json = serde_json::json!({"fields": ["one", "two"]});
        let budget = serde_json::to_vec(&json)?.len() + 1;
        let human = bounded_human_json(&json, "", OutputFormat::Json, budget)?;
        assert!(human.is_empty());
        let payload = OutputPayload {
            human,
            json: json.clone(),
            sarif: None,
            markdown: None,
        };
        assert_eq!(
            render_bounded(&payload, OutputFormat::Json, budget)?
                .bytes()
                .len(),
            budget
        );
        match bounded_human_json(&json, "", OutputFormat::Human, budget) {
            Err(error) => assert!(matches!(
                error.downcast_ref::<BoundedJsonError>(),
                Some(BoundedJsonError::LimitExceeded)
            )),
            Ok(_) => return Err("over-budget pretty output was accepted".into()),
        }
        Ok(())
    }

    #[test]
    fn complete_representation_budget_includes_framing_and_json_escaping()
    -> Result<(), Box<dyn Error>> {
        let mut payload = payload();
        payload.json = serde_json::json!({"result": "\t\n\""});
        payload.human = "é\n\n".into();
        for format in [
            OutputFormat::Json,
            OutputFormat::Sarif,
            OutputFormat::Human,
            OutputFormat::Markdown,
        ] {
            let complete = render(&payload, format)?;
            let limit = complete.bytes().len();
            assert_eq!(render_bounded(&payload, format, limit)?, complete);
            assert!(matches!(
                render_bounded(&payload, format, limit - 1),
                Err(RenderError::LimitExceeded)
            ));
        }
        Ok(())
    }

    #[test]
    fn every_representation_is_one_deterministic_document() -> Result<(), Box<dyn Error>> {
        for format in [
            OutputFormat::Human,
            OutputFormat::Json,
            OutputFormat::Sarif,
            OutputFormat::Markdown,
        ] {
            let first = render(&payload(), format)?;
            let second = render(&payload(), format)?;
            assert_eq!(first, second);
            assert_eq!(
                first.bytes().iter().filter(|byte| **byte == b'\n').count(),
                1
            );
            assert_eq!(first.is_machine(), format != OutputFormat::Human);
        }
        Ok(())
    }

    #[test]
    fn explicit_output_is_atomic_and_leaves_stdout_empty() -> Result<(), Box<dyn Error>> {
        let directory = tempfile::tempdir()?;
        let output = directory.path().join("result.json");
        let document = render(&payload(), OutputFormat::Json)?;
        let mut stdout = Vec::new();
        let prepared = prepare_explicit_output(&output)?;
        deliver(&document, Some(&prepared), &mut stdout)?;
        assert!(stdout.is_empty());
        assert_eq!(fs::read(output)?, document.bytes());
        assert_eq!(fs::read_dir(directory.path())?.count(), 1);
        Ok(())
    }

    #[test]
    fn progress_logs_and_color_obey_output_channels() -> Result<(), Box<dyn Error>> {
        let mut stderr = Vec::new();
        let mut reporter = StderrReporter::new(&mut stderr, true);
        reporter.progress("hidden")?;
        reporter.log("unsafe\u{1b}data")?;
        assert_eq!(String::from_utf8(stderr)?, "log: unsafe�data\n");
        assert!(color_enabled(OutputFormat::Human, ColorWhen::Auto, true));
        assert!(!color_enabled(OutputFormat::Json, ColorWhen::Always, true));
        Ok(())
    }

    #[test]
    fn reviewed_signup_goldens_cover_the_public_surface_and_are_byte_stable()
    -> Result<(), Box<dyn Error>> {
        let golden_root =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/signup/goldens");
        let index: Value = serde_json::from_slice(&fs::read(golden_root.join("index.json"))?)?;
        assert_eq!(index["commands"].as_array().map(Vec::len), Some(21));
        assert_eq!(index["mcp_reads"].as_array().map(Vec::len), Some(4));

        let command_golden = render_public_commands()?;
        if std::env::var_os("EQM_UPDATE_GOLDENS").is_some() {
            fs::write(golden_root.join("commands.json"), &command_golden)?;
        }
        assert_eq!(command_golden, fs::read(golden_root.join("commands.json"))?);

        let repository = materialized_signup_fixture()?;
        let ParseOutcome::Run(parsed) = parse([
            "context",
            "account.create.signup.identifier",
            "--max-bytes",
            "8192",
            "--no-progress",
        ])?
        else {
            return Err("unexpected help".into());
        };
        let context = commands::context::execute_at(
            parsed,
            repository.path(),
            Some("2026-08-08T12:00:00Z".parse()?),
        )?
        .payload;
        for (format, name) in [
            (OutputFormat::Human, "context.human"),
            (OutputFormat::Json, "context.json"),
            (OutputFormat::Markdown, "context.md"),
        ] {
            let actual = render(&context, format)?;
            if std::env::var_os("EQM_UPDATE_GOLDENS").is_some() {
                fs::write(golden_root.join(name), actual.bytes())?;
            }
            assert_eq!(actual.bytes(), fs::read(golden_root.join(name))?);
        }

        let ParseOutcome::Run(parsed) = parse(["validate", "--no-progress"])? else {
            return Err("unexpected help".into());
        };
        let validation = commands::validate::execute(parsed, repository.path())?.payload;
        let actual = render(&validation, OutputFormat::Sarif)?;
        if std::env::var_os("EQM_UPDATE_GOLDENS").is_some() {
            fs::write(golden_root.join("validate.sarif"), actual.bytes())?;
        }
        assert_eq!(
            actual.bytes(),
            fs::read(golden_root.join("validate.sarif"))?
        );

        for name in ["context.json", "validate.sarif", "mcp-workspace.json"] {
            let bytes = fs::read(golden_root.join(name))?;
            let _: Value = serde_json::from_slice(&bytes)?;
        }
        Ok(())
    }

    fn render_public_commands() -> Result<Vec<u8>, Box<dyn Error>> {
        let repository = git_signup_fixture()?;
        let commit = git_output(repository.path(), &["rev-parse", "HEAD"])?;
        let release_repository =
            commands::release_check::tests::release_fixture("pass", false, "signed_ci")?;
        let empty = tempfile::tempdir()?;
        let cases = [
            ("init", vec!["init", "--dry-run"], empty.path()),
            (
                "new",
                vec![
                    "new",
                    "surface",
                    "account.create.signup.example",
                    "--dry-run",
                ],
                repository.path(),
            ),
            ("fmt", vec!["fmt", "--dry-run"], repository.path()),
            ("validate", vec!["validate"], repository.path()),
            ("check", vec!["check"], repository.path()),
            (
                "show",
                vec!["show", "surface", "account.create.signup.identifier"],
                repository.path(),
            ),
            (
                "locate",
                vec!["locate", "account.create.signup.identifier"],
                repository.path(),
            ),
            (
                "context",
                vec![
                    "context",
                    "account.create.signup.identifier",
                    "--max-bytes",
                    "8192",
                ],
                repository.path(),
            ),
            ("matrix", vec!["matrix", "conformance"], repository.path()),
            ("obligations", vec!["obligations"], repository.path()),
            (
                "diff",
                vec!["--baseline", commit.as_str(), "diff"],
                repository.path(),
            ),
            (
                "affected",
                vec![
                    "--baseline",
                    commit.as_str(),
                    "affected",
                    "--path",
                    "targets/web/src/routes/signup/+page.svelte",
                ],
                repository.path(),
            ),
            (
                "discover",
                vec![
                    "discover",
                    "--adapter",
                    "adapter.missing",
                    "--target",
                    "web",
                ],
                repository.path(),
            ),
            (
                "reconcile",
                vec!["reconcile", "--target", "web"],
                repository.path(),
            ),
            ("verify", vec!["verify", "--dry-run"], repository.path()),
            ("attest", vec!["attest"], release_repository.path()),
            (
                "release_check",
                vec![
                    "--profile",
                    "audience.default@1=region:us",
                    "--policy",
                    "consumer.critical_flow@1",
                    "release",
                    "check",
                    "--release-record",
                    ".eqm/releases/pass.generated.json",
                ],
                release_repository.path(),
            ),
            ("explain", vec!["explain", "EQM-E0300"], repository.path()),
            ("doctor", vec!["doctor"], repository.path()),
            (
                "lock_update",
                vec!["lock", "update", "--dry-run"],
                repository.path(),
            ),
        ];
        let mut documents = BTreeMap::new();
        let legacy = crate::test_support::schema_validator(eqm_protocol::RESULT_SCHEMA)?;
        let obligations = crate::test_support::schema_validator(eqm_protocol::RESULT_SCHEMA_V2)?;
        let command_results =
            crate::test_support::schema_validator(eqm_protocol::COMMAND_RESULT_SCHEMA_V2)?;
        for (name, arguments, root) in cases {
            let ParseOutcome::Run(parsed) = parse(arguments)? else {
                return Err(format!("{name}: unexpected help").into());
            };
            let command = parsed.command.name;
            let execution = if name == "context" {
                commands::context::execute_at(parsed, root, Some("2026-08-08T12:00:00Z".parse()?))?
            } else {
                commands::execute(parsed, root)?
            };
            for format in [
                OutputFormat::Human,
                OutputFormat::Json,
                OutputFormat::Sarif,
                OutputFormat::Markdown,
            ] {
                if crate::cli::validate_format(command, format).is_ok() {
                    render(&execution.payload, format)
                        .map_err(|error| format!("{name} {format:?}: {error}"))?;
                }
            }
            let validator = match name {
                "obligations" => &obligations,
                "validate" => &legacy,
                _ => &command_results,
            };
            if !validator.is_valid(&execution.payload.json) {
                return Err(format!(
                    "{name} result schema errors {:?}",
                    validator
                        .iter_errors(&execution.payload.json)
                        .map(|error| error.to_string())
                        .collect::<Vec<_>>()
                )
                .into());
            }
            let mut payload = execution.payload;
            normalize_volatile(&mut payload.json);
            let document = render(&payload, OutputFormat::Json)?;
            documents.insert(
                name,
                serde_json::json!({
                    "exit_code": execution.exit_code,
                    "document": String::from_utf8(document.bytes().to_vec())?,
                }),
            );
        }
        let mut bytes = serde_json::to_vec(&documents)?;
        bytes.push(b'\n');
        Ok(bytes)
    }

    fn normalize_volatile(value: &mut Value) {
        match value {
            Value::Array(values) => values.iter_mut().for_each(normalize_volatile),
            Value::Object(values) => {
                for (key, value) in values {
                    if key == "evaluated_at" {
                        *value = Value::String("<evaluated_at>".to_owned());
                    } else {
                        normalize_volatile(value);
                    }
                }
            }
            _ => {}
        }
    }

    fn git_signup_fixture() -> Result<tempfile::TempDir, Box<dyn Error>> {
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/signup");
        let repository = tempfile::tempdir()?;
        copy_git_fixture(&source, repository.path())?;
        git(repository.path(), &["init", "-q"])?;
        git(
            repository.path(),
            &[
                "remote",
                "add",
                "origin",
                "git@github.com:example/signup-fixture.git",
            ],
        )?;
        git(repository.path(), &["add", "."])?;
        git(
            repository.path(),
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "-qm",
                "fixture",
            ],
        )?;
        Ok(repository)
    }

    fn copy_git_fixture(source: &Path, destination: &Path) -> Result<(), Box<dyn Error>> {
        fs::create_dir_all(destination)?;
        for entry in fs::read_dir(source)? {
            let entry = entry?;
            if entry.file_name() == "GIT_HEAD.fixture" || entry.file_name() == "goldens" {
                continue;
            }
            let name = if entry.file_name() == "eqm.toml.fixture" {
                "eqm.toml".into()
            } else {
                entry.file_name()
            };
            let target = destination.join(name);
            if entry.file_type()?.is_dir() {
                copy_git_fixture(&entry.path(), &target)?;
            } else {
                fs::copy(entry.path(), target)?;
            }
        }
        Ok(())
    }

    fn git(root: &Path, arguments: &[&str]) -> Result<(), Box<dyn Error>> {
        if Command::new("git")
            .args(arguments)
            .current_dir(root)
            .env("GIT_AUTHOR_DATE", "2026-08-08T00:00:00Z")
            .env("GIT_COMMITTER_DATE", "2026-08-08T00:00:00Z")
            .status()?
            .success()
        {
            Ok(())
        } else {
            Err("Git fixture command failed".into())
        }
    }

    fn git_output(root: &Path, arguments: &[&str]) -> Result<String, Box<dyn Error>> {
        let output = Command::new("git")
            .args(arguments)
            .current_dir(root)
            .output()?;
        if !output.status.success() {
            return Err("Git fixture query failed".into());
        }
        Ok(String::from_utf8(output.stdout)?.trim().to_owned())
    }

    fn materialized_signup_fixture() -> Result<tempfile::TempDir, Box<dyn Error>> {
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/signup");
        let repository = tempfile::tempdir()?;
        copy_fixture(&source, repository.path())?;
        Ok(repository)
    }

    fn copy_fixture(source: &Path, destination: &Path) -> Result<(), Box<dyn Error>> {
        fs::create_dir_all(destination)?;
        for entry in fs::read_dir(source)? {
            let entry = entry?;
            if entry.file_name() == "GIT_HEAD.fixture" {
                let git = destination.join(".git");
                fs::create_dir_all(&git)?;
                fs::copy(entry.path(), git.join("HEAD"))?;
                continue;
            }
            let name = if entry.file_name() == "eqm.toml.fixture" {
                "eqm.toml".into()
            } else {
                entry.file_name()
            };
            let target = destination.join(name);
            if entry.file_type()?.is_dir() {
                copy_fixture(&entry.path(), &target)?;
            } else {
                fs::copy(entry.path(), target)?;
            }
        }
        Ok(())
    }
}
