//! Repository automation for EquivalenceMatrix.

use eqm_domain::{SchemaKind, SchemaUri, SchemaVersion};
use flate2::{Compression, GzBuilder, read::GzDecoder};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Output};
use tar::{Archive, Builder, Header};
use tempfile::{NamedTempFile, TempDir};

const NIGHTLY: &str = "nightly-2026-07-16";
const SCHEMA_URI_PREFIX: &str = "https://raw.githubusercontent.com/triesap/eqm/master/schemas/";
const APPROVED_SPEC_SUBTREE: &str = "docs/eqm_product_v1";
const FUZZ_TARGETS: [&str; 7] = [
    "toml",
    "protocol",
    "adapter",
    "inventory",
    "evidence",
    "canonicalization",
    "graph",
];

fn main() -> ExitCode {
    match run(env::args_os().skip(1)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("xtask: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: impl IntoIterator<Item = OsString>) -> Result<()> {
    let mut args = args.into_iter();
    let Some(command) = args.next() else {
        print_help();
        return Ok(());
    };
    let trailing = args.collect::<Vec<_>>();

    match command.to_str() {
        Some("check") if trailing.is_empty() => check(),
        Some("verify") if trailing.is_empty() => verify(),
        Some("schemas") => schemas(&trailing),
        Some("test") => test_lane(&trailing),
        Some("benchmark") if trailing.is_empty() => benchmark(),
        Some("dist") if trailing.len() == 1 => package(Path::new(&trailing[0])).map(|_| ()),
        Some("help" | "--help" | "-h") if trailing.is_empty() => {
            print_help();
            Ok(())
        }
        Some(value) => Err(Error::usage(format!("unsupported arguments for `{value}`"))),
        None => Err(Error::usage("command must be valid UTF-8")),
    }
}

fn check() -> Result<()> {
    check_public_repository()?;
    check_generated_state()?;
    check_no_legacy_names(false, &[repository_root()])?;
    check_schemas()?;
    check_schema_parity()?;
    cargo(["fmt", "--all", "--check"])?;
    cargo(["check", "--workspace", "--all-targets", "--locked"])?;
    cargo(["test", "--workspace", "--all-targets", "--locked"])?;
    cargo([
        "clippy",
        "--workspace",
        "--all-targets",
        "--locked",
        "--",
        "-D",
        "warnings",
    ])?;
    cargo(["doc", "--workspace", "--no-deps", "--locked"])?;
    check_end_to_end()?;
    git(["diff", "--check"])
}

fn check_public_repository() -> Result<()> {
    let root = repository_root();
    for forbidden in [".github", "scripts"] {
        if root.join(forbidden).exists() {
            return Err(Error::message(format!(
                "public repository must not contain `{forbidden}`"
            )));
        }
    }

    let actual_docs = files_below(&root.join("docs"))?
        .into_iter()
        .map(|path| {
            path.strip_prefix(root.join("docs"))
                .map(|relative| relative.to_string_lossy().replace('\\', "/"))
                .map_err(|error| Error::message(error.to_string()))
        })
        .collect::<Result<BTreeSet<_>>>()?;
    check_docs_inventory(&actual_docs)?;

    let tracked = String::from_utf8(capture("git", ["ls-files"])?.stdout)
        .map_err(|error| Error::message(error.to_string()))?;
    let allowed_directories = BTreeSet::from([
        ".cargo", "crates", "docs", "examples", "schemas", "tests", "tools",
    ]);
    for path in tracked.lines() {
        if let Some((directory, _)) = path.split_once('/')
            && !allowed_directories.contains(directory)
        {
            return Err(Error::message(format!(
                "unexpected tracked top-level directory: {directory}"
            )));
        }
    }

    for path in files_below(&root)? {
        let Ok(contents) = fs::read_to_string(&path) else {
            continue;
        };
        if let Some(marker) = private_content_marker(&contents) {
            return Err(Error::message(format!(
                "private development marker `{marker}` detected in {}",
                path.display()
            )));
        }
        let relative = path.strip_prefix(&root).unwrap_or(&path);
        if let Some(relative) = approved_spec_relative(relative)
            && let Some(marker) = approved_spec_violation(&contents)
        {
            return Err(Error::message(format!(
                "approved specification content contains `{marker}` in {relative}"
            )));
        }
    }
    Ok(())
}

/// Documentation files permitted outside the approved product specification
/// subtree. The versioned subtree may add and revise documents freely.
fn approved_docs_inventory() -> BTreeSet<String> {
    BTreeSet::from([
        "README.md",
        "agent-context.md",
        "cli.md",
        "concepts.md",
        "evidence-and-trust.md",
        "getting-started.md",
        "integrations/android-ios.md",
        "manifests.md",
        "mcp.md",
    ])
    .into_iter()
    .map(str::to_owned)
    .collect()
}

fn check_docs_inventory(actual: &BTreeSet<String>) -> Result<()> {
    let expected = approved_docs_inventory();
    for path in &expected {
        if !actual.contains(path) {
            return Err(Error::message(format!(
                "public documentation inventory is missing {path}"
            )));
        }
    }
    for path in actual {
        if expected.contains(path) || is_approved_spec_path(path) {
            continue;
        }
        return Err(Error::message(format!(
            "public documentation inventory differs: unexpected {path}"
        )));
    }
    Ok(())
}

fn is_approved_spec_path(relative: &str) -> bool {
    relative.starts_with("eqm_product_v1/")
}

/// Workspace-private development markers that must never appear in public
/// repository content. The generic word "handoff" is intentionally excluded:
/// approved specification prose legitimately uses it, so it is replaced by the
/// scoped [`approved_spec_violation`] check below.
fn private_content_marker(contents: &str) -> Option<String> {
    let lower = contents.to_lowercase();
    let markers = [
        ["ext", "build"].concat(),
        ["triesap", "/dev"].concat(),
        ["rcl", "d"].concat(),
        ["be", "ads"].concat(),
        ["host ", "system"].concat(),
    ];
    markers
        .into_iter()
        .find(|marker| lower.contains(marker.as_str()))
}

/// Absolute host paths are meaningful private data inside admitted
/// specifications; portable public content must not embed a developer home or
/// build directory.
fn approved_spec_violation(contents: &str) -> Option<&'static str> {
    ["/Users/", "/home/", "/Volumes/", "C:\\Users\\"]
        .into_iter()
        .find(|marker| contents.contains(marker))
}

fn approved_spec_relative(relative: &Path) -> Option<String> {
    let text = relative.to_string_lossy().replace('\\', "/");
    if text == APPROVED_SPEC_SUBTREE || text.starts_with(&format!("{APPROVED_SPEC_SUBTREE}/")) {
        Some(text)
    } else {
        None
    }
}

fn verify() -> Result<()> {
    check()?;
    check_security_matrix()?;
    supply_chain()?;
    coverage()?;
    mutation()?;
    fuzz()?;
    benchmark()?;
    check_package()?;
    check_generated_state()
}

fn supply_chain() -> Result<()> {
    let advisory_database = TempDir::new().map_err(Error::io)?;
    execute(
        "cargo",
        [
            OsStr::new("audit"),
            OsStr::new("--db"),
            advisory_database.path().as_os_str(),
            OsStr::new("--deny"),
            OsStr::new("warnings"),
        ],
    )?;
    cargo(["deny", "check"])
}

fn schemas(args: &[OsString]) -> Result<()> {
    match args {
        [command] if command == "generate" => generate_schemas(&repository_root().join("schemas")),
        [command] if command == "check" => check_schemas(),
        _ => Err(Error::usage(
            "schemas requires exactly one of `generate` or `check`",
        )),
    }
}

fn test_lane(args: &[OsString]) -> Result<()> {
    let [lane] = args else {
        return Err(Error::usage(
            "test requires one of `security`, `coverage`, `mutation`, `fuzz`, or `package`",
        ));
    };
    match lane.to_str() {
        Some("security") => check_security_matrix(),
        Some("coverage") => coverage(),
        Some("mutation") => mutation(),
        Some("fuzz") => fuzz(),
        Some("package") => check_package(),
        _ => Err(Error::usage(format!(
            "unsupported test lane `{}`",
            lane.to_string_lossy()
        ))),
    }
}

fn check_generated_state() -> Result<()> {
    let root = repository_root();
    if root.join(".eqm").exists() {
        return Err(Error::message(
            "generated .eqm state must not exist during repository verification",
        ));
    }
    let output = capture("git", ["ls-files", ".eqm/**", "target/**"])?;
    if !output.stdout.is_empty() {
        return Err(Error::message("generated state is tracked by Git"));
    }
    let ignored = Command::new("git")
        .args(["check-ignore", "-q", ".eqm/"])
        .current_dir(&root)
        .status()
        .map_err(|source| Error::spawn("git check-ignore -q .eqm/", source))?;
    if !ignored.success() {
        return Err(Error::message("root .eqm state is not ignored by Git"));
    }
    Ok(())
}

fn check_no_legacy_names(include_negative: bool, roots: &[PathBuf]) -> Result<()> {
    let forbidden = [
        ["Feature", "Matrix"].concat(),
        ["fm", "tx"].concat(),
        ["FM", "TX"].concat(),
        [".fm", "tx"].concat(),
        ["fm", "tx.toml"].concat(),
    ];
    for root in roots {
        for path in files_below(root)? {
            let relative = path.strip_prefix(repository_root()).unwrap_or(&path);
            let relative_text = relative.to_string_lossy();
            if relative_text.starts_with(".git/")
                || relative_text.starts_with("target/")
                || (!include_negative
                    && relative_text.starts_with("tests/fixtures/no_legacy/negative/"))
            {
                continue;
            }
            let Ok(contents) = fs::read_to_string(&path) else {
                continue;
            };
            if let Some(name) = forbidden
                .iter()
                .find(|name| contents.contains(name.as_str()))
            {
                return Err(Error::message(format!(
                    "forbidden compatibility identifier `{name}` detected in {}",
                    path.display()
                )));
            }
        }
    }
    Ok(())
}

fn generate_schemas(root: &Path) -> Result<()> {
    for version in SchemaVersion::ALL {
        let version_root = root.join(version.as_str());
        if matches!(version, SchemaVersion::V1 | SchemaVersion::V2) {
            execute(
                "cargo",
                [
                    OsStr::new("run"),
                    OsStr::new("--quiet"),
                    OsStr::new("--locked"),
                    OsStr::new("-p"),
                    OsStr::new("eqm_manifest"),
                    OsStr::new("--bin"),
                    OsStr::new("generate_manifest_schemas"),
                    OsStr::new("--"),
                    version_root.join("manifest").as_os_str(),
                    OsStr::new(version.as_str()),
                ],
            )?;
        }
        execute(
            "cargo",
            [
                OsStr::new("run"),
                OsStr::new("--quiet"),
                OsStr::new("--locked"),
                OsStr::new("-p"),
                OsStr::new("eqm_protocol"),
                OsStr::new("--bin"),
                OsStr::new("generate_protocol_schemas"),
                OsStr::new("--"),
                version_root.join("protocol").as_os_str(),
                OsStr::new(version.as_str()),
            ],
        )?;
    }
    Ok(())
}

fn check_schemas() -> Result<()> {
    let temporary = TempDir::new().map_err(Error::io)?;
    let generated = temporary.path().join("schemas");
    generate_schemas(&generated)?;
    let committed = repository_root().join("schemas");
    for version in SchemaVersion::ALL {
        compare_version_inventory(
            &committed.join(version.as_str()),
            &generated.join(version.as_str()),
            version,
        )?;
    }
    Ok(())
}

/// Compares one version inventory, treating an absent/empty inventory on both
/// sides as intentionally empty rather than a missing commit.
fn compare_version_inventory(
    committed: &Path,
    generated: &Path,
    version: SchemaVersion,
) -> Result<()> {
    let existing = |root: &Path| -> Result<Vec<PathBuf>> {
        if root.exists() {
            files_below(root)
        } else {
            Ok(Vec::new())
        }
    };
    let committed_files = existing(committed)?;
    let generated_files = existing(generated)?;
    if committed_files.is_empty() && generated_files.is_empty() {
        return Ok(());
    }
    if committed_files.is_empty() {
        return Err(Error::message(format!(
            "generated {version} schema inventory is not committed"
        )));
    }
    if generated_files.is_empty() {
        return Err(Error::message(format!(
            "committed {version} schemas have no generator inventory"
        )));
    }
    compare_trees(committed, generated)
}

fn check_schema_parity() -> Result<()> {
    let root = repository_root();
    let schema_root = root.join("schemas");
    let mut known = BTreeSet::new();
    let mut counts: BTreeMap<SchemaVersion, usize> = BTreeMap::new();
    for path in files_below(&schema_root)? {
        if path.extension() != Some(OsStr::new("json")) {
            continue;
        }
        let relative = path
            .strip_prefix(&schema_root)
            .map_err(|error| Error::message(error.to_string()))?;
        let expected = schema_uri_for_path(relative)?;
        let document: Value =
            serde_json::from_reader(File::open(&path).map_err(Error::io)?).map_err(Error::json)?;
        let id = document.get("$id").and_then(Value::as_str).ok_or_else(|| {
            Error::message(format!("schema has no string $id: {}", path.display()))
        })?;
        if id != expected.to_string() {
            return Err(Error::message(format!(
                "schema $id `{id}` does not match its versioned path {}",
                path.display()
            )));
        }
        if !known.insert(id.to_owned()) {
            return Err(Error::message(format!("duplicate schema $id: {id}")));
        }
        *counts.entry(expected.version()).or_insert(0) += 1;
    }
    if known.is_empty() {
        return Err(Error::message("no committed schemas were found"));
    }
    for scan_root in [
        root.join("examples/android-ios"),
        root.join("tests/fixtures/signup"),
        root.join("tests/fixtures/asymmetric"),
    ] {
        for path in files_below(&scan_root)? {
            let Ok(contents) = fs::read_to_string(&path) else {
                continue;
            };
            for token in contents.split(|character: char| {
                character.is_whitespace() || matches!(character, '"' | '\'' | ',' | ']' | '}')
            }) {
                let token = token.trim_end_matches('\\');
                if token.starts_with(SCHEMA_URI_PREFIX) && !known.contains(token) {
                    return Err(Error::message(format!(
                        "unknown schema URI in {}: {token}",
                        path.display()
                    )));
                }
            }
        }
    }
    for version in SchemaVersion::ALL {
        let count = counts.get(&version).copied().unwrap_or(0);
        println!("schema-parity version={version} schemas={count} status=ok");
    }
    Ok(())
}

/// Derives the exact versioned schema identity from a committed schema path.
fn schema_uri_for_path(relative: &Path) -> Result<SchemaUri> {
    let mut components = relative.components();
    let version = components
        .next()
        .and_then(|component| component.as_os_str().to_str())
        .ok_or_else(|| {
            Error::message(format!(
                "schema path is not versioned: {}",
                relative.display()
            ))
        })?;
    let version: SchemaVersion = version.parse().map_err(|_| {
        Error::message(format!(
            "unsupported schema version in {}",
            relative.display()
        ))
    })?;
    let group = components
        .next()
        .and_then(|component| component.as_os_str().to_str())
        .ok_or_else(|| {
            Error::message(format!("schema path has no group: {}", relative.display()))
        })?;
    let file = components
        .next()
        .and_then(|component| component.as_os_str().to_str())
        .ok_or_else(|| {
            Error::message(format!("schema path has no file: {}", relative.display()))
        })?;
    if components.next().is_some() {
        return Err(Error::message(format!(
            "schema path is deeper than expected: {}",
            relative.display()
        )));
    }
    let name = file
        .strip_suffix(".schema.json")
        .ok_or_else(|| Error::message(format!("schema file is not a .schema.json: {file}")))?;
    let kind: SchemaKind = name
        .parse()
        .map_err(|_| Error::message(format!("unsupported schema kind: {name}")))?;
    let uri = SchemaUri::try_versioned(kind, version).map_err(|error| {
        Error::message(format!(
            "invalid schema path {}: {error}",
            relative.display()
        ))
    })?;
    if uri.kind().group().as_str() != group {
        return Err(Error::message(format!(
            "schema group `{group}` does not match kind `{name}`"
        )));
    }
    Ok(uri)
}

fn check_end_to_end() -> Result<()> {
    cargo([
        "test",
        "-p",
        "eqm",
        "--locked",
        "renderer::tests::reviewed_signup_goldens_cover_the_public_surface_and_are_byte_stable",
    ])?;
    cargo([
        "test",
        "-p",
        "eqm",
        "--locked",
        "commands::mcp::tests::stdio_handshake_lists_and_calls_are_json_only",
    ])?;
    cargo([
        "test",
        "-p",
        "eqm",
        "--locked",
        "commands::release_check::tests::parsed_release_cli_exercises_pass_fail_and_unknown_with_exact_inputs",
    ])?;
    cargo([
        "test",
        "-p",
        "eqm_runner",
        "--test",
        "signup_fixture",
        "--locked",
    ])?;
    println!("end-to-end: CLI, MCP, release outcomes, and three-target fixture passed");
    Ok(())
}

fn check_security_matrix() -> Result<()> {
    let root = repository_root();
    let matrix =
        fs::read_to_string(root.join("tests/security/adversarial-cases.tsv")).map_err(Error::io)?;
    let mut lines = matrix.lines();
    if lines.next() != Some("case\tsource\tpackage\ttarget\ttest") {
        return Err(Error::message("invalid security matrix header"));
    }
    let mut count = 0;
    for line in lines {
        let fields = line.split('\t').collect::<Vec<_>>();
        let [case_name, source, package, target, test_name] = fields.as_slice() else {
            return Err(Error::message(format!(
                "invalid security matrix row: {line}"
            )));
        };
        let source_text = fs::read_to_string(root.join(source)).map_err(Error::io)?;
        let short_name = test_name.rsplit("::").next().unwrap_or(test_name);
        if !source_text.contains(&format!("fn {short_name}(")) {
            return Err(Error::message(format!(
                "security test not found: {test_name}"
            )));
        }
        let mut args = vec!["test", "-p", package];
        match target.split_once(':') {
            None if *target == "lib" => args.push("--lib"),
            Some(("test", name)) => args.extend(["--test", name]),
            Some(("bin", name)) => args.extend(["--bin", name]),
            _ => {
                return Err(Error::message(format!(
                    "unsupported security target: {target}"
                )));
            }
        }
        args.extend(["--locked", test_name, "--", "--exact", "--nocapture"]);
        let output = capture("cargo", args)?;
        let log = String::from_utf8_lossy(&output.stdout).to_string()
            + &String::from_utf8_lossy(&output.stderr);
        if !log.contains(&format!("test {test_name} ... ok"))
            || log.contains("sensitive-value")
            || log.contains("secret://vault/token")
        {
            return Err(Error::message(format!("security case failed: {case_name}")));
        }
        println!("security-case name={case_name} status=ok");
        count += 1;
    }
    if count != 24 {
        return Err(Error::message(format!(
            "expected 24 security cases, found {count}"
        )));
    }
    println!("security-matrix cases={count} status=ok");
    Ok(())
}

fn coverage() -> Result<()> {
    let report = NamedTempFile::new().map_err(Error::io)?;
    let nightly = format!("+{NIGHTLY}");
    execute(
        "cargo",
        [
            OsStr::new(&nightly),
            OsStr::new("llvm-cov"),
            OsStr::new("-p"),
            OsStr::new("eqm_engine"),
            OsStr::new("--all-targets"),
            OsStr::new("--locked"),
            OsStr::new("--branch"),
            OsStr::new("--json"),
            OsStr::new("--output-path"),
            report.path().as_os_str(),
        ],
    )?;
    let value: Value =
        serde_json::from_reader(report.reopen().map_err(Error::io)?).map_err(Error::json)?;
    let files = value
        .pointer("/data/0/files")
        .and_then(Value::as_array)
        .ok_or_else(|| Error::message("coverage report has no files"))?;
    let core = [
        "applicability.rs",
        "conformance.rs",
        "coverage.rs",
        "equivalence.rs",
        "exposure.rs",
        "freshness.rs",
        "matrix.rs",
        "monotonicity.rs",
        "release.rs",
    ];
    let mut line_count = 0;
    let mut line_covered = 0;
    let mut branch_count = 0;
    let mut branch_covered = 0;
    for file in files {
        let filename = file
            .get("filename")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !filename.contains("eqm_engine/src/")
            || !core.iter().any(|name| filename.ends_with(name))
        {
            continue;
        }
        line_count += json_u64(file, "/summary/lines/count")?;
        line_covered += json_u64(file, "/summary/lines/covered")?;
        branch_count += json_u64(file, "/summary/branches/count")?;
        branch_covered += json_u64(file, "/summary/branches/covered")?;
    }
    enforce_ratio("line", line_covered, line_count, 90)?;
    enforce_ratio("branch", branch_covered, branch_count, 85)?;
    println!(
        "core coverage: lines {line_covered}/{line_count}, branches {branch_covered}/{branch_count}"
    );
    Ok(())
}

fn mutation() -> Result<()> {
    let root = repository_root();
    let output_root = root.join("mutants.out");
    if output_root.exists() {
        return Err(Error::message(format!(
            "mutation output already exists: {}",
            output_root.display()
        )));
    }
    let target = env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("target"))
        .join("mutants-critical");
    let status = Command::new("cargo")
        .args([
            "mutants",
            "-p",
            "eqm_engine",
            "--file",
            "crates/eqm_engine/src/{conformance,monotonicity,release}.rs",
            "--jobs",
            "4",
            "--timeout",
            "180",
            "--minimum-test-timeout",
            "60",
            "--cargo-test-arg=--lib",
            "--cargo-test-arg=--test",
            "--cargo-test-arg=monotonicity",
            "--colors",
            "never",
        ])
        .env("CARGO_TARGET_DIR", target)
        .current_dir(&root)
        .status()
        .map_err(|source| Error::spawn("cargo mutants", source))?;
    let result = inspect_mutation(&output_root, status.success());
    if output_root.exists() {
        fs::remove_dir_all(&output_root).map_err(Error::io)?;
    }
    result
}

fn inspect_mutation(root: &Path, command_succeeded: bool) -> Result<()> {
    let outcomes: Value =
        serde_json::from_reader(File::open(root.join("outcomes.json")).map_err(Error::io)?)
            .map_err(Error::json)?;
    if outcomes
        .pointer("/outcomes/0/summary")
        .and_then(Value::as_str)
        != Some("Success")
    {
        return Err(Error::message("mutation run did not report Success"));
    }
    let generated = serde_json::from_reader::<_, Value>(
        File::open(root.join("mutants.json")).map_err(Error::io)?,
    )
    .map_err(Error::json)?
    .as_array()
    .map(Vec::len)
    .ok_or_else(|| Error::message("mutants.json is not an array"))?;
    let caught = line_count(&root.join("caught.txt"))?;
    let missed = line_count(&root.join("missed.txt"))?;
    let timed_out = line_count(&root.join("timeout.txt"))?;
    let unviable = line_count(&root.join("unviable.txt"))?;
    if generated != caught + missed + timed_out + unviable {
        return Err(Error::message(
            "mutation classifications do not cover generated mutants",
        ));
    }
    let viable = caught + missed + timed_out;
    let killed =
        u64::try_from(caught + timed_out).map_err(|error| Error::message(error.to_string()))?;
    let viable_ratio = u64::try_from(viable).map_err(|error| Error::message(error.to_string()))?;
    enforce_ratio("mutation", killed, viable_ratio, 80)?;
    if !command_succeeded && missed == 0 && timed_out == 0 {
        return Err(Error::message(
            "mutation runner failed without a classified survivor",
        ));
    }
    println!(
        "critical mutation: killed {}/{viable}, missed {missed}, unviable {unviable}",
        caught + timed_out
    );
    Ok(())
}

fn fuzz() -> Result<()> {
    let campaigns = TempDir::new().map_err(Error::io)?;
    let nightly = format!("+{NIGHTLY}");
    let fuzz_directory = repository_root().join("tools/fuzz");
    let default_artifacts = fuzz_directory.join("artifacts");
    if default_artifacts.exists() {
        return Err(Error::message(format!(
            "remove pre-existing fuzz artifacts before the smoke lane: {}",
            default_artifacts.display()
        )));
    }
    for target in FUZZ_TARGETS {
        let root = campaigns.path().join(target);
        let corpus = root.join("corpus");
        let artifacts = root.join("artifacts");
        fs::create_dir_all(&corpus).map_err(Error::io)?;
        fs::create_dir_all(&artifacts).map_err(Error::io)?;
        let prefix = format!("-artifact_prefix={}/", artifacts.display());
        let mut command = Command::new("cargo");
        command
            .args([nightly.as_str(), "fuzz", "run", "--fuzz-dir"])
            .arg(&fuzz_directory)
            .arg(target)
            .arg(&corpus)
            .args(["--", "-runs=1000", "-timeout=10", &prefix])
            .current_dir(repository_root());
        execute_command(command)?;
    }
    if default_artifacts.exists() {
        if !files_below(&default_artifacts)?.is_empty() {
            return Err(Error::message(format!(
                "cargo-fuzz wrote unexpected persistent artifacts below {}",
                default_artifacts.display()
            )));
        }
        fs::remove_dir_all(&default_artifacts).map_err(Error::io)?;
    }
    println!("fuzz smoke: 7 production targets x 1000 runs passed");
    Ok(())
}

fn benchmark() -> Result<()> {
    let mut development = Command::new("cargo");
    development.args([
        "run",
        "--release",
        "--package",
        "eqm-benchmarks",
        "--locked",
    ]);
    let development = benchmark_output(development)?;
    let mut metrics: Value = serde_json::from_slice(&development.stdout).map_err(Error::json)?;

    let mut deployed = Command::new("cargo");
    deployed.env("EQM_MEASURE_DEPLOYED_FIXTURE", "1").args([
        "test",
        "--release",
        "--locked",
        "--package",
        "eqm",
        "--bin",
        "eqm",
        "application_release_phases_bind_readiness_and_verified_deployment",
        "--",
        "--nocapture",
    ]);
    let deployed = benchmark_output(deployed)?;
    let stdout = String::from_utf8_lossy(&deployed.stdout);
    let mut samples = stdout.lines().filter_map(|line| {
        line.split_once("eqm_deployed_benchmark ")
            .map(|(_, metrics)| metrics)
    });
    let report = samples
        .next()
        .ok_or_else(|| Error::message("missing deployed benchmark measurements"))?;
    if samples.next().is_some() {
        return Err(Error::message("duplicate deployed benchmark measurements"));
    }
    metrics["deployed"] = serde_json::from_str(report).map_err(Error::json)?;
    record_benchmark_distributions(&mut metrics)?;
    record_benchmark_budgets(&mut metrics)?;
    println!("{}", serde_json::to_string(&metrics).map_err(Error::json)?);
    Ok(())
}

fn record_benchmark_distributions(metrics: &mut Value) -> Result<()> {
    let populated = &metrics["populated"];
    let stages = populated["samples_us"]
        .as_object()
        .filter(|stages| !stages.is_empty())
        .ok_or_else(|| Error::message("missing populated benchmark stages"))?;
    let contention = populated["contention"]
        .as_array()
        .ok_or_else(|| Error::message("missing benchmark contention samples"))?;
    let mut distributions = serde_json::Map::new();
    for (stage, samples) in stages {
        distributions.insert(stage.clone(), latency_distribution(samples)?);
    }
    for stage in ["read_busy_us", "journal_us", "recovered_capture_us"] {
        let samples = Value::Array(
            contention
                .iter()
                .map(|sample| sample[stage].clone())
                .collect(),
        );
        distributions.insert(
            stage.trim_end_matches("_us").into(),
            latency_distribution(&samples)?,
        );
    }
    distributions.insert(
        "deployed_verified_runtime".into(),
        latency_distribution(&metrics["deployed"]["verified_runtime_samples_us"])?,
    );
    metrics["latency_distributions_us"] = Value::Object(distributions);
    Ok(())
}

fn latency_distribution(samples: &Value) -> Result<Value> {
    let mut samples = samples
        .as_array()
        .filter(|samples| !samples.is_empty())
        .and_then(|samples| {
            samples
                .iter()
                .map(Value::as_u64)
                .collect::<Option<Vec<_>>>()
        })
        .ok_or_else(|| Error::message("missing or invalid benchmark latency samples"))?;
    samples.sort_unstable();
    let count = samples.len();
    Ok(serde_json::json!({
        "count": count,
        "min": samples[0],
        "median": samples[(count - 1) / 2],
        "p95": samples[(count * 95).div_ceil(100) - 1],
        "max": samples[count - 1],
    }))
}

fn record_benchmark_budgets(metrics: &mut Value) -> Result<()> {
    const QUALIFIED_MODEL: &str = "Mac16,8";
    const MIB: u64 = 1024 * 1024;
    const GIB: u64 = 1024 * MIB;
    // These are Q07 regression budgets for the measured fixture and host.
    // Production SLOs and operating limits remain operator inputs.
    const BUDGETS: [(&str, u64); 10] = [
        ("/cold_validate_ms", 7500),
        ("/affected_ms", 5),
        ("/actual_peak_bytes", 800 * MIB),
        ("/latency_distributions_us/populated_context/max", 750),
        ("/latency_distributions_us/complete_capture/max", 300_000),
        ("/latency_distributions_us/read_busy/max", 3000),
        ("/latency_distributions_us/journal/max", 250_000),
        ("/latency_distributions_us/recovered_capture/max", 400_000),
        (
            "/latency_distributions_us/deployed_verified_runtime/max",
            40_000,
        ),
        ("/populated/contended_store_bytes", 6 * MIB),
    ];
    let qualified = if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        let host = benchmark_output({
            let mut sysctl = Command::new("sysctl");
            sysctl.args(["-n", "hw.model", "hw.logicalcpu", "hw.memsize"]);
            sysctl
        })?;
        let hardware = String::from_utf8_lossy(&host.stdout);
        let mut fields = hardware.lines();
        fields.next() == Some(QUALIFIED_MODEL)
            && fields.next() == Some("12")
            && fields.next().and_then(|bytes| bytes.parse::<u64>().ok()) == Some(24 * GIB)
    } else {
        false
    };
    if !qualified {
        metrics["regression_budgets"] = serde_json::json!({"status": "host_not_qualified"});
        return Ok(());
    }
    let mut checks = serde_json::Map::new();
    for (metric, maximum) in BUDGETS {
        let observed = metrics
            .pointer(metric)
            .and_then(Value::as_u64)
            .ok_or_else(|| Error::message(format!("missing benchmark budget metric {metric}")))?;
        if observed > maximum {
            return Err(Error::message(format!(
                "benchmark budget for {metric}: {observed} exceeds {maximum}"
            )));
        }
        checks.insert(
            metric.into(),
            serde_json::json!({"observed": observed, "maximum": maximum}),
        );
    }
    metrics["regression_budgets"] = serde_json::json!({
        "status": "passed",
        "model": QUALIFIED_MODEL,
        "logical_cpus": 12,
        "memory_bytes": 24 * GIB,
        "checks": checks,
    });
    Ok(())
}

fn benchmark_output(mut command: Command) -> Result<Output> {
    command.current_dir(repository_root());
    let display = format!("{command:?}");
    let output = command
        .output()
        .map_err(|source| Error::spawn(display.clone(), source))?;
    if !output.status.success() {
        eprint!("{}", String::from_utf8_lossy(&output.stdout));
        eprint!("{}", String::from_utf8_lossy(&output.stderr));
        return Err(Error::status(display, output.status.code()));
    }
    Ok(output)
}

fn check_package() -> Result<()> {
    let temporary = TempDir::new().map_err(Error::io)?;
    let first = package(&temporary.path().join("first"))?;
    let second = package(&temporary.path().join("second"))?;
    if fs::read(&first).map_err(Error::io)? != fs::read(&second).map_err(Error::io)? {
        return Err(Error::message(
            "distribution archives are not byte-identical",
        ));
    }
    if fs::read(first.with_extension("gz.sha256")).map_err(Error::io)?
        != fs::read(second.with_extension("gz.sha256")).map_err(Error::io)?
    {
        return Err(Error::message(
            "distribution checksums are not byte-identical",
        ));
    }
    inspect_archive(&first)?;
    println!("package: two byte-identical archives with SBOM and provenance inputs");
    Ok(())
}

fn inspect_archive(path: &Path) -> Result<()> {
    let mut archive = Archive::new(GzDecoder::new(File::open(path).map_err(Error::io)?));
    let mut paths = BTreeSet::new();
    let mut sbom = None;
    let mut provenance = None;
    for entry in archive.entries().map_err(Error::io)? {
        let mut entry = entry.map_err(Error::io)?;
        let path = entry
            .path()
            .map_err(Error::io)?
            .to_string_lossy()
            .into_owned();
        if !paths.insert(path.clone()) {
            return Err(Error::message(format!("duplicate archive entry: {path}")));
        }
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes).map_err(Error::io)?;
        if path.ends_with("/SBOM.spdx.json") {
            sbom = Some(serde_json::from_slice::<Value>(&bytes).map_err(Error::json)?);
        } else if path.ends_with("/provenance-inputs.json") {
            provenance = Some(serde_json::from_slice::<Value>(&bytes).map_err(Error::json)?);
        }
    }
    if paths.len() != 28 || paths.iter().any(|path| !path.starts_with("eqm-")) {
        return Err(Error::message(format!(
            "unexpected distribution inventory: {} entries",
            paths.len()
        )));
    }
    let sbom = sbom.ok_or_else(|| Error::message("distribution omitted SBOM.spdx.json"))?;
    if sbom.get("spdxVersion").and_then(Value::as_str) != Some("SPDX-2.3")
        || sbom.get("name").and_then(Value::as_str) != Some("eqm")
        || sbom
            .get("packages")
            .and_then(Value::as_array)
            .is_none_or(Vec::is_empty)
    {
        return Err(Error::message("distribution SBOM is incomplete"));
    }
    let provenance =
        provenance.ok_or_else(|| Error::message("distribution omitted provenance inputs"))?;
    if provenance.get("builder").and_then(Value::as_str) != Some("local-dry-run")
        || provenance
            .get("production_signature")
            .and_then(Value::as_bool)
            != Some(false)
        || provenance
            .get("source_commit")
            .and_then(Value::as_str)
            .is_none_or(|value| value.len() != 40)
        || provenance
            .get("cargo_lock_sha256")
            .and_then(Value::as_str)
            .is_none_or(|value| value.len() != 64)
    {
        return Err(Error::message(
            "distribution provenance inputs are incomplete",
        ));
    }
    Ok(())
}

fn package(output: &Path) -> Result<PathBuf> {
    fs::create_dir_all(output).map_err(Error::io)?;
    cargo(["build", "--release", "--locked", "-p", "eqm"])?;
    let root = repository_root();
    let metadata: Value = serde_json::from_slice(
        &capture("cargo", ["metadata", "--format-version", "1", "--locked"])?.stdout,
    )
    .map_err(Error::json)?;
    let target_directory = metadata
        .get("target_directory")
        .and_then(Value::as_str)
        .ok_or_else(|| Error::message("Cargo metadata omitted target_directory"))?;
    let version = metadata
        .get("packages")
        .and_then(Value::as_array)
        .and_then(|packages| {
            packages
                .iter()
                .find(|package| package.get("name").and_then(Value::as_str) == Some("eqm"))
        })
        .and_then(|package| package.get("version"))
        .and_then(Value::as_str)
        .ok_or_else(|| Error::message("Cargo metadata omitted the eqm version"))?;
    let rustc = String::from_utf8(capture("rustc", ["-vV"])?.stdout)
        .map_err(|error| Error::message(error.to_string()))?;
    let host = rustc
        .lines()
        .find_map(|line| line.strip_prefix("host: "))
        .ok_or_else(|| Error::message("rustc -vV omitted the host triple"))?;
    let package_name = format!("eqm-{version}-{host}");
    let staging = TempDir::new().map_err(Error::io)?;
    let package_root = staging.path().join(&package_name);
    fs::create_dir_all(package_root.join("bin")).map_err(Error::io)?;
    copy_file(
        Path::new(target_directory).join("release/eqm"),
        package_root.join("bin/eqm"),
    )?;
    copy_tree(&root.join("schemas"), &package_root.join("schemas"))?;
    for name in ["README.md", "LICENSE-APACHE", "LICENSE-MIT"] {
        copy_file(root.join(name), package_root.join(name))?;
    }
    let packages = metadata
        .get("packages")
        .and_then(Value::as_array)
        .ok_or_else(|| Error::message("Cargo metadata omitted packages"))?;
    let sbom_packages = packages
        .iter()
        .map(|package| {
            json!({
                "licenseDeclared": package.get("license").cloned().unwrap_or(Value::Null),
                "name": package.get("name").cloned().unwrap_or(Value::Null),
                "versionInfo": package.get("version").cloned().unwrap_or(Value::Null),
            })
        })
        .collect::<Vec<_>>();
    write_json(
        &package_root.join("SBOM.spdx.json"),
        &json!({
            "name": "eqm", "packages": sbom_packages, "spdxVersion": "SPDX-2.3"
        }),
    )?;
    let commit = String::from_utf8(capture("git", ["rev-parse", "HEAD"])?.stdout)
        .map_err(|error| Error::message(error.to_string()))?;
    let lock_digest = sha256_file(&root.join("Cargo.lock"))?;
    write_json(
        &package_root.join("provenance-inputs.json"),
        &json!({
            "builder": "local-dry-run", "cargo_lock_sha256": lock_digest,
            "production_signature": false, "source_commit": commit.trim()
        }),
    )?;
    check_no_legacy_names(true, std::slice::from_ref(&package_root))?;
    let archive = output.join(format!("{package_name}.tar.gz"));
    write_archive(&archive, staging.path(), &package_name)?;
    let digest = sha256_file(&archive)?;
    fs::write(
        archive.with_extension("gz.sha256"),
        format!(
            "{digest}  {}\n",
            archive.file_name().unwrap_or_default().to_string_lossy()
        ),
    )
    .map_err(Error::io)?;
    println!("{}", archive.display());
    Ok(archive)
}

fn write_archive(destination: &Path, staging: &Path, package_name: &str) -> Result<()> {
    let gzip = GzBuilder::new().mtime(0).write(
        File::create(destination).map_err(Error::io)?,
        Compression::best(),
    );
    let mut archive = Builder::new(gzip);
    archive.mode(tar::HeaderMode::Deterministic);
    let root = staging.join(package_name);
    let mut files = files_below(&root)?;
    files.sort();
    for source in files {
        let relative = source
            .strip_prefix(staging)
            .map_err(|error| Error::message(error.to_string()))?;
        let mut header = Header::new_gnu();
        let metadata = fs::metadata(&source).map_err(Error::io)?;
        header.set_size(metadata.len());
        header.set_mode(if relative.ends_with("bin/eqm") {
            0o755
        } else {
            0o644
        });
        header.set_mtime(0);
        header.set_uid(0);
        header.set_gid(0);
        header.set_cksum();
        archive
            .append_data(
                &mut header,
                relative,
                File::open(&source).map_err(Error::io)?,
            )
            .map_err(Error::io)?;
    }
    archive
        .into_inner()
        .map_err(Error::io)?
        .finish()
        .map_err(Error::io)?;
    Ok(())
}

fn files_below(root: &Path) -> Result<Vec<PathBuf>> {
    if root.is_file() {
        return Ok(vec![root.to_path_buf()]);
    }
    let mut pending = vec![root.to_path_buf()];
    let mut files = Vec::new();
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(&directory).map_err(Error::io)? {
            let path = entry.map_err(Error::io)?.path();
            if path.file_name() == Some(OsStr::new(".git")) {
                continue;
            }
            if path.is_dir() {
                if path.file_name() == Some(OsStr::new("target")) {
                    continue;
                }
                pending.push(path);
            } else if path.is_file() {
                files.push(path);
            }
        }
    }
    files.sort();
    Ok(files)
}

fn compare_trees(expected: &Path, actual: &Path) -> Result<()> {
    let relative = |root: &Path| -> Result<Vec<PathBuf>> {
        files_below(root)?
            .into_iter()
            .map(|path| {
                path.strip_prefix(root)
                    .map(Path::to_path_buf)
                    .map_err(|error| Error::message(error.to_string()))
            })
            .collect()
    };
    let expected_files = relative(expected)?;
    let actual_files = relative(actual)?;
    if expected_files != actual_files {
        return Err(Error::message(
            "generated schema inventory differs from committed schemas",
        ));
    }
    for path in expected_files {
        if fs::read(expected.join(&path)).map_err(Error::io)?
            != fs::read(actual.join(&path)).map_err(Error::io)?
        {
            return Err(Error::message(format!(
                "generated schema differs: {}",
                path.display()
            )));
        }
    }
    Ok(())
}

fn copy_tree(source: &Path, destination: &Path) -> Result<()> {
    for path in files_below(source)? {
        let relative = path
            .strip_prefix(source)
            .map_err(|error| Error::message(error.to_string()))?;
        copy_file(&path, destination.join(relative))?;
    }
    Ok(())
}

fn copy_file(source: impl AsRef<Path>, destination: impl AsRef<Path>) -> Result<()> {
    let destination = destination.as_ref();
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent).map_err(Error::io)?;
    }
    fs::copy(source, destination).map_err(Error::io)?;
    Ok(())
}

fn write_json(path: &Path, value: &Value) -> Result<()> {
    let mut bytes = serde_json::to_vec_pretty(value).map_err(Error::json)?;
    bytes.push(b'\n');
    fs::write(path, bytes).map_err(Error::io)
}

fn sha256_file(path: &Path) -> Result<String> {
    let mut file = File::open(path).map_err(Error::io)?;
    let mut hasher = Sha256::new();
    io::copy(&mut file, &mut hasher).map_err(Error::io)?;
    Ok(format!("{:x}", hasher.finalize()))
}

fn line_count(path: &Path) -> Result<usize> {
    Ok(fs::read_to_string(path).map_err(Error::io)?.lines().count())
}

fn json_u64(value: &Value, pointer: &str) -> Result<u64> {
    value
        .pointer(pointer)
        .and_then(Value::as_u64)
        .ok_or_else(|| Error::message(format!("JSON report omitted {pointer}")))
}

fn enforce_ratio(name: &str, covered: u64, count: u64, percent: u64) -> Result<()> {
    if count == 0 || covered * 100 < count * percent {
        return Err(Error::message(format!(
            "{name} threshold failed: {covered}/{count} < {percent}%"
        )));
    }
    Ok(())
}

fn cargo<const N: usize>(args: [&str; N]) -> Result<()> {
    execute("cargo", args)
}

fn git<const N: usize>(args: [&str; N]) -> Result<()> {
    execute("git", args)
}

fn execute<I, S>(program: &str, args: I) -> Result<()>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut command = Command::new(program);
    command.args(args).current_dir(repository_root());
    execute_command(command)
}

fn execute_command(mut command: Command) -> Result<()> {
    let display = format!("{command:?}");
    let status = command
        .status()
        .map_err(|source| Error::spawn(display.clone(), source))?;
    if status.success() {
        Ok(())
    } else {
        Err(Error::status(display, status.code()))
    }
}

fn capture<I, S>(program: &str, args: I) -> Result<Output>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut command = Command::new(program);
    command.args(args).current_dir(repository_root());
    let display = format!("{command:?}");
    let output = command
        .output()
        .map_err(|source| Error::spawn(display.clone(), source))?;
    if output.status.success() {
        Ok(output)
    } else {
        Err(Error::status(display, output.status.code()))
    }
}

fn repository_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn print_help() {
    println!(
        "EquivalenceMatrix repository tasks\n\n\
         Usage: cargo xtask <COMMAND>\n\n\
         Commands:\n\
           check                   Run the contributor verification gate\n\
           verify                  Run the complete release-candidate gate\n\
           schemas generate       Regenerate committed schemas\n\
           schemas check          Verify committed schemas are current\n\
           test security          Run the adversarial security matrix\n\
           test coverage          Enforce core coverage thresholds\n\
           test mutation          Enforce critical mutation thresholds\n\
           test fuzz              Run bounded production fuzz targets\n\
           test package           Verify reproducible distribution output\n\
           benchmark              Run the production-scale benchmark\n\
           dist <OUTPUT>           Build an unsigned reproducible archive"
    );
}

type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
enum Error {
    Message(String),
    Spawn { display: String, source: io::Error },
    Status { display: String, code: Option<i32> },
}

impl Error {
    fn usage(message: impl Into<String>) -> Self {
        Self::Message(format!("{}; run `cargo xtask help`", message.into()))
    }

    fn message(message: impl Into<String>) -> Self {
        Self::Message(message.into())
    }

    fn io(source: io::Error) -> Self {
        Self::Message(source.to_string())
    }

    fn json(source: serde_json::Error) -> Self {
        Self::Message(source.to_string())
    }

    fn spawn(display: impl Into<String>, source: io::Error) -> Self {
        Self::Spawn {
            display: display.into(),
            source,
        }
    }

    fn status(display: impl Into<String>, code: Option<i32>) -> Self {
        Self::Status {
            display: display.into(),
            code,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Message(message) => formatter.write_str(message),
            Self::Spawn { display, source } => {
                write!(formatter, "failed to start {display}: {source}")
            }
            Self::Status {
                display,
                code: Some(code),
            } => write!(formatter, "{display} exited with status {code}"),
            Self::Status {
                display,
                code: None,
            } => write!(formatter, "{display} terminated by a signal"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repository_root_contains_the_workspace_manifest() {
        assert!(repository_root().join("Cargo.toml").is_file());
    }

    #[test]
    fn unsupported_command_is_a_usage_error() {
        assert!(run([OsString::from("unknown")]).is_err());
    }

    #[test]
    fn incomplete_test_lane_is_a_usage_error() {
        assert!(run([OsString::from("test")]).is_err());
    }

    #[test]
    fn docs_inventory_admits_the_approved_spec_subtree() {
        let mut actual = approved_docs_inventory();
        actual.insert("eqm_product_v1/README.md".to_owned());
        actual.insert("eqm_product_v1/implementation/COMMIT_SEQUENCE.md".to_owned());
        actual.insert("eqm_product_v1/specs/PRODUCT_SPEC.md".to_owned());
        assert!(check_docs_inventory(&actual).is_ok());
    }

    #[test]
    fn docs_inventory_rejects_unapproved_and_missing_documents() {
        let mut extra = approved_docs_inventory();
        extra.insert("notes.md".to_owned());
        assert!(check_docs_inventory(&extra).is_err());

        let mut nested = approved_docs_inventory();
        nested.insert("private/notes.md".to_owned());
        assert!(check_docs_inventory(&nested).is_err());

        let mut missing = approved_docs_inventory();
        missing.remove("README.md");
        assert!(check_docs_inventory(&missing).is_err());
    }

    #[test]
    fn approved_spec_subtree_admits_portable_handoff_prose() {
        let word = ["hand", "off"].concat();
        let contents = format!("the {word} package records approved intent");
        assert!(private_content_marker(&contents).is_none());
        assert!(approved_spec_violation(&contents).is_none());
    }

    #[test]
    fn private_markers_reject_workspace_coordination_data() {
        let build = ["ext", "build"].concat();
        assert!(private_content_marker(&format!("routed through {build}")).is_some());
        let parent = ["triesap", "/dev"].concat();
        assert!(private_content_marker(&parent).is_some());
        let coordination = ["be", "ads"].concat();
        assert!(private_content_marker(&coordination).is_some());
        assert!(private_content_marker("a portable statement about releases").is_none());
    }

    #[test]
    fn approved_spec_subtree_rejects_absolute_host_paths() {
        let absolute = ["/Users", "/", "someone/notes"].concat();
        assert!(approved_spec_violation(&absolute).is_some());
        let home = ["/home", "/", "ci/build"].concat();
        assert!(approved_spec_violation(&home).is_some());
        assert!(approved_spec_violation("portable public content").is_none());
        // Slashed prose is not an absolute host path.
        assert!(
            approved_spec_violation("arbitrary top-level/private/generated material").is_none()
        );
    }

    #[test]
    fn approved_spec_paths_are_scoped_to_the_versioned_subtree() {
        assert!(approved_spec_relative(Path::new("docs/eqm_product_v1/README.md")).is_some());
        assert!(approved_spec_relative(Path::new("docs/eqm_product_v1")).is_some());
        assert!(approved_spec_relative(Path::new("docs/concepts.md")).is_none());
        assert!(approved_spec_relative(Path::new("docs/eqm_product_v2/README.md")).is_none());
    }

    #[test]
    fn committed_schema_paths_map_to_explicit_versioned_identities() {
        let v1 = schema_uri_for_path(Path::new("v1/manifest/workspace.schema.json"));
        assert_eq!(
            v1.ok().map(|uri| uri.to_string()).as_deref(),
            Some(
                "https://raw.githubusercontent.com/triesap/eqm/master/schemas/v1/manifest/workspace.schema.json"
            )
        );
        let v2 = schema_uri_for_path(Path::new("v2/protocol/evidence-result.schema.json")).ok();
        assert_eq!(v2.map(|uri| uri.version()), Some(SchemaVersion::V2));
        assert_eq!(v2.map(|uri| uri.kind()), Some(SchemaKind::EvidenceResult));
        let release = schema_uri_for_path(Path::new(
            "v2/protocol/release-evaluation-context.schema.json",
        ));
        assert_eq!(
            release.ok(),
            Some(SchemaUri::new(SchemaKind::ReleaseEvaluationContext))
        );
    }

    #[test]
    fn committed_schema_paths_reject_version_group_and_kind_mismatches() {
        for relative in [
            "v3/manifest/workspace.schema.json",
            "v1/protocol/workspace.schema.json",
            "v1/protocol/release-evaluation-context.schema.json",
            "v1/manifest/unknown.schema.json",
            "v1/manifest/workspace.json",
            "v1/manifest/workspace.schema.json/extra",
            "workspace.schema.json",
        ] {
            assert!(
                schema_uri_for_path(Path::new(relative)).is_err(),
                "accepted {relative}"
            );
        }
    }
}
