//! Adversarial integration coverage for the local process boundary.

#![cfg(unix)]

use eqm_domain::{
    ArgumentTemplate, DurationMillis, EnvironmentName, Extensions, PositiveCount, RepoPath,
    Revision, RunnerBackend, RunnerDefinition, RunnerId, RunnerLimits, RunnerProgram,
    SecretBinding, SecretProviderRef, SelectorText,
};
use eqm_runner::{
    CancellationToken, ExecutionOutcome, InvocationBindings, LocalExecutionContext,
    LocalExecutionError, ResolvedRunner, RunnerResolutionAuthority, execute_local_process,
    resolve_runner,
};
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

fn runner(
    program: &str,
    args: Vec<ArgumentTemplate>,
    timeout: u64,
    cap: u64,
    secrets: Vec<SecretBinding>,
) -> Result<ResolvedRunner, Box<dyn Error>> {
    let path = RepoPath::new(program.strip_prefix('/').ok_or("absolute program")?)?;
    let digest = eqm_domain::Sha256Digest::hash_content(&fs::read(program)?);
    let definition = RunnerDefinition::new(
        RunnerId::new("runner.security")?,
        Revision::new(1)?,
        vec!["owner://team/security".parse()?],
        RunnerBackend::Local,
        RunnerProgram::Repository(path.clone()),
        args,
        None,
        Vec::new(),
        secrets,
        RunnerLimits::new(
            DurationMillis::new(timeout)?,
            PositiveCount::new(cap)?,
            None,
        )?,
        Vec::new(),
        Extensions::default(),
    )?;
    Ok(resolve_runner(
        &definition,
        &RunnerResolutionAuthority {
            id: RunnerId::new("runner.security")?,
            revision: Revision::new(1)?,
            backends: BTreeSet::from([RunnerBackend::Local]),
            repository_programs: BTreeMap::from([(path, digest)]),
            backend_guarantees: BTreeMap::from([(RunnerBackend::Local, BTreeSet::new())]),
            maximum_timeout: DurationMillis::new(timeout)?,
            maximum_output_bytes: PositiveCount::new(cap)?,
            maximum_concurrency: PositiveCount::ONE,
        },
    )?)
}

fn bindings(root: &Path) -> Result<InvocationBindings, Box<dyn Error>> {
    fs::create_dir_all(root.join("target"))?;
    fs::create_dir_all(root.join("results"))?;
    Ok(InvocationBindings::new(
        root.join("target"),
        "{}",
        root.join("results/result.json"),
    )?)
}

fn context(
    workspace_root: PathBuf,
    secrets: BTreeMap<EnvironmentName, Box<str>>,
) -> LocalExecutionContext {
    LocalExecutionContext {
        workspace_root,
        trusted_path: "/usr/bin:/bin".into(),
        secrets,
        cancellation: CancellationToken::default(),
    }
}

#[test]
fn injection_is_literal_and_inherited_environment_is_absent() -> Result<(), Box<dyn Error>> {
    let root = tempfile::tempdir()?;
    let marker = root.path().join("injected");
    let payload = format!("$(touch {}) ; `false` | cat", marker.display());
    let echo = runner(
        "/bin/echo",
        vec![ArgumentTemplate::Literal(SelectorText::new(
            payload.as_str(),
        )?)],
        1_000,
        4_096,
        Vec::new(),
    )?;
    let report = execute_local_process(
        &echo,
        &bindings(root.path())?,
        &context(PathBuf::from("/"), BTreeMap::new()),
    )?;
    assert_eq!(report.outcome, ExecutionOutcome::Succeeded);
    assert_eq!(String::from_utf8(report.stdout)?.trim(), payload);
    assert!(!marker.exists());

    let environment = runner("/usr/bin/env", Vec::new(), 1_000, 16_384, Vec::new())?;
    let report = execute_local_process(
        &environment,
        &bindings(root.path())?,
        &context(PathBuf::from("/"), BTreeMap::new()),
    )?;
    let output = String::from_utf8(report.stdout)?;
    assert!(!output.contains("HOME="));
    assert!(!output.contains("PATH="));
    Ok(())
}

#[test]
fn cwd_escape_and_symlink_escape_fail_before_spawn() -> Result<(), Box<dyn Error>> {
    let workspace = tempfile::tempdir()?;
    let outside = tempfile::tempdir()?;
    let definition = RunnerDefinition::new(
        RunnerId::new("runner.security")?,
        Revision::new(1)?,
        vec!["owner://team/security".parse()?],
        RunnerBackend::Local,
        RunnerProgram::Repository(RepoPath::new("program")?),
        Vec::new(),
        None,
        Vec::new(),
        Vec::new(),
        RunnerLimits::new(DurationMillis::new(1_000)?, PositiveCount::new(128)?, None)?,
        Vec::new(),
        Extensions::default(),
    )?;
    let runner = resolve_runner(
        &definition,
        &RunnerResolutionAuthority {
            id: RunnerId::new("runner.security")?,
            revision: Revision::new(1)?,
            backends: BTreeSet::from([RunnerBackend::Local]),
            repository_programs: BTreeMap::from([(
                RepoPath::new("program")?,
                eqm_domain::Sha256Digest::hash_content(b"program"),
            )]),
            backend_guarantees: BTreeMap::from([(RunnerBackend::Local, BTreeSet::new())]),
            maximum_timeout: DurationMillis::new(1_000)?,
            maximum_output_bytes: PositiveCount::new(128)?,
            maximum_concurrency: PositiveCount::ONE,
        },
    )?;
    fs::create_dir_all(workspace.path().join("results"))?;
    let escaped = InvocationBindings::new(
        outside.path().to_path_buf(),
        "{}",
        workspace.path().join("results/result.json"),
    )?;
    assert_eq!(
        execute_local_process(
            &runner,
            &escaped,
            &context(workspace.path().to_path_buf(), BTreeMap::new())
        ),
        Err(LocalExecutionError::PathEscape)
    );
    std::os::unix::fs::symlink(outside.path(), workspace.path().join("target"))?;
    let symlinked = InvocationBindings::new(
        workspace.path().join("target"),
        "{}",
        workspace.path().join("results/result.json"),
    )?;
    assert_eq!(
        execute_local_process(
            &runner,
            &symlinked,
            &context(workspace.path().to_path_buf(), BTreeMap::new())
        ),
        Err(LocalExecutionError::PathEscape)
    );
    Ok(())
}

#[test]
fn either_output_cap_stops_and_reaps_local_worker_immediately() -> Result<(), Box<dyn Error>> {
    use rustix::io::Errno;
    use rustix::process::{Pid, test_kill_process};

    let root = tempfile::tempdir()?;
    let invocation = bindings(root.path())?;
    let pid_file = root.path().join("target/worker.pid");
    for file_descriptor in [1, 2] {
        let command = format!(
            r#"printf '%s' "$$" > worker.pid; printf '%0130d' 0 >&{file_descriptor}; exec /bin/sleep 12"#
        );
        let runner = runner(
            "/bin/sh",
            vec![
                ArgumentTemplate::Literal(SelectorText::new("-c")?),
                ArgumentTemplate::Literal(SelectorText::new(command)?),
            ],
            20_000,
            128,
            Vec::new(),
        )?;
        let start = Instant::now();
        let report = execute_local_process(
            &runner,
            &invocation,
            &context(PathBuf::from("/"), BTreeMap::new()),
        )?;
        assert_eq!(report.outcome, ExecutionOutcome::OutputLimitExceeded);
        assert!(start.elapsed() < Duration::from_secs(6));
        assert!(report.output_truncated);
        if file_descriptor == 1 {
            assert_eq!(report.stdout.len(), 128);
            assert!(report.stderr.is_empty());
        } else {
            assert!(report.stdout.is_empty());
            assert_eq!(report.stderr.len(), 128);
        }
        let pid = fs::read_to_string(&pid_file)?.trim().parse()?;
        assert_eq!(
            test_kill_process(Pid::from_raw(pid).ok_or("invalid local worker pid")?),
            Err(Errno::SRCH)
        );
        fs::remove_file(&pid_file)?;
    }
    Ok(())
}

#[test]
fn child_exit_keeps_deadline_while_descendant_holds_pipes() -> Result<(), Box<dyn Error>> {
    use rustix::io::Errno;
    use rustix::process::{Pid, test_kill_process};

    let root = tempfile::tempdir()?;
    let invocation = bindings(root.path())?;
    let worker = runner(
        "/bin/sh",
        vec![
            ArgumentTemplate::Literal(SelectorText::new("-c")?),
            ArgumentTemplate::Literal(SelectorText::new(
                "printf '%s' \"$$\" > owner.pid; /bin/sleep 12 & printf '%s' \"$!\" > descendant.pid; exit 0",
            )?),
        ],
        1_000,
        128,
        Vec::new(),
    )?;
    let start = Instant::now();
    let report = execute_local_process(
        &worker,
        &invocation,
        &context(PathBuf::from("/"), BTreeMap::new()),
    )?;
    assert_eq!(report.outcome, ExecutionOutcome::TimedOut);
    assert!(start.elapsed() < Duration::from_secs(6));

    let target = root.path().join("target");
    let leader = fs::read_to_string(target.join("owner.pid"))?.parse()?;
    assert_eq!(
        test_kill_process(Pid::from_raw(leader).ok_or("invalid owner pid")?),
        Err(Errno::SRCH)
    );
    assert_descendant_stopped(&target)?;
    Ok(())
}

#[test]
fn successful_leader_exit_stops_descendants_with_closed_pipes() -> Result<(), Box<dyn Error>> {
    let root = tempfile::tempdir()?;
    let worker = runner(
        "/bin/sh",
        vec![
            ArgumentTemplate::Literal(SelectorText::new("-c")?),
            ArgumentTemplate::Literal(SelectorText::new(
                "/bin/sleep 12 </dev/null >/dev/null 2>&1 & printf '%s' \"$!\" > descendant.pid; exit 0",
            )?),
        ],
        2_000,
        128,
        Vec::new(),
    )?;
    let report = execute_local_process(
        &worker,
        &bindings(root.path())?,
        &context(PathBuf::from("/"), BTreeMap::new()),
    )?;
    assert_eq!(report.outcome, ExecutionOutcome::Succeeded);
    assert_descendant_stopped(&root.path().join("target"))?;
    Ok(())
}

fn assert_descendant_stopped(target: &Path) -> Result<(), Box<dyn Error>> {
    let descendant = fs::read_to_string(target.join("descendant.pid"))?;
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(1) {
        let state = std::process::Command::new("/bin/ps")
            .args(["-o", "state=", "-p", &descendant])
            .output()?;
        let state = String::from_utf8(state.stdout)?;
        if state.trim().is_empty() || state.trim().starts_with('Z') {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(5));
    }
    Err("owned descendant remained alive".into())
}

#[test]
fn output_from_a_descendant_is_read_after_the_leader_exits() -> Result<(), Box<dyn Error>> {
    let root = tempfile::tempdir()?;
    let worker = runner(
        "/bin/sh",
        vec![
            ArgumentTemplate::Literal(SelectorText::new("-c")?),
            ArgumentTemplate::Literal(SelectorText::new(
                "(/bin/sleep 0.1; printf late-output) & exit 0",
            )?),
        ],
        2_000,
        128,
        Vec::new(),
    )?;
    let report = execute_local_process(
        &worker,
        &bindings(root.path())?,
        &context(PathBuf::from("/"), BTreeMap::new()),
    )?;
    assert_eq!(report.outcome, ExecutionOutcome::Succeeded);
    assert_eq!(report.stdout, b"late-output");
    Ok(())
}

#[test]
fn timeout_cancellation_and_output_flood_are_terminal() -> Result<(), Box<dyn Error>> {
    let root = tempfile::tempdir()?;
    let sleep = runner(
        "/bin/sleep",
        vec![ArgumentTemplate::Literal(SelectorText::new("1")?)],
        20,
        128,
        Vec::new(),
    )?;
    assert_eq!(
        execute_local_process(
            &sleep,
            &bindings(root.path())?,
            &context(PathBuf::from("/"), BTreeMap::new())
        )?
        .outcome,
        ExecutionOutcome::TimedOut
    );

    let sleep = runner(
        "/bin/sleep",
        vec![ArgumentTemplate::Literal(SelectorText::new("1")?)],
        2_000,
        128,
        Vec::new(),
    )?;
    let execution_context = context(PathBuf::from("/"), BTreeMap::new());
    let token = execution_context.cancellation.clone();
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(20));
        token.cancel();
    });
    assert_eq!(
        execute_local_process(&sleep, &bindings(root.path())?, &execution_context)?.outcome,
        ExecutionOutcome::Cancelled
    );

    let flood = runner("/usr/bin/yes", Vec::new(), 1_000, 64, Vec::new())?;
    let report = execute_local_process(
        &flood,
        &bindings(root.path())?,
        &context(PathBuf::from("/"), BTreeMap::new()),
    )?;
    assert_eq!(report.outcome, ExecutionOutcome::OutputLimitExceeded);
    assert_eq!(report.stdout.len(), 64);
    Ok(())
}

#[test]
fn secret_bearing_invocations_retain_no_stream_bytes() -> Result<(), Box<dyn Error>> {
    let root = tempfile::tempdir()?;
    let name = EnvironmentName::new("TOKEN")?;
    let secret = SecretBinding::new(
        name.clone(),
        SecretProviderRef::new("secret://vault/token")?,
    );
    let context = context(
        PathBuf::from("/"),
        BTreeMap::from([(name, Box::from("sensitive-value"))]),
    );
    let bindings = bindings(root.path())?;
    for (cap, outcome) in [
        (16_384, ExecutionOutcome::Succeeded),
        (9, ExecutionOutcome::OutputLimitExceeded),
    ] {
        let runner = runner("/usr/bin/env", Vec::new(), 1_000, cap, vec![secret.clone()])?;
        let report = execute_local_process(&runner, &bindings, &context)?;
        assert_eq!(report.outcome, outcome);
        assert_eq!(
            report.output_truncated,
            outcome == ExecutionOutcome::OutputLimitExceeded
        );
        assert!(report.stdout.is_empty());
        assert!(report.stderr.is_empty());
    }
    Ok(())
}

#[test]
fn split_secret_and_invalid_utf8_obey_retention_bounds() -> Result<(), Box<dyn Error>> {
    let root = tempfile::tempdir()?;
    let bindings = bindings(root.path())?;
    let first = EnvironmentName::new("FIRST")?;
    let second = EnvironmentName::new("SECOND")?;
    let secrets = vec![
        SecretBinding::new(
            first.clone(),
            SecretProviderRef::new("secret://fixture/first")?,
        ),
        SecretBinding::new(
            second.clone(),
            SecretProviderRef::new("secret://fixture/second")?,
        ),
    ];
    let sensitive = context(
        PathBuf::from("/"),
        BTreeMap::from([(first, "café-alpha".into()), (second, "alpha-βeta".into())]),
    );
    let literal = |value| SelectorText::new(value).map(ArgumentTemplate::Literal);
    let split =
        r"printf 'caf\303'; /bin/sleep 0.05; printf '\251-alpha-\316\262eta'; printf '\377' >&2";
    for (cap, expected) in [
        (128, ExecutionOutcome::Succeeded),
        (4, ExecutionOutcome::OutputLimitExceeded),
    ] {
        let program = runner(
            "/bin/sh",
            vec![literal("-c")?, literal(split)?],
            2_000,
            cap,
            secrets.clone(),
        )?;
        let report = execute_local_process(&program, &bindings, &sensitive)?;
        assert_eq!(report.outcome, expected);
        assert!(report.stdout.is_empty() && report.stderr.is_empty());
    }
    let program = runner(
        "/bin/sh",
        vec![literal("-c")?, literal(r"printf '\377\303\251'")?],
        2_000,
        3,
        Vec::new(),
    )?;
    let report = execute_local_process(
        &program,
        &bindings,
        &context(PathBuf::from("/"), BTreeMap::new()),
    )?;
    assert_eq!(report.outcome, ExecutionOutcome::Succeeded);
    assert!(report.output_truncated);
    assert_eq!(report.stdout, "\u{fffd}".as_bytes());
    Ok(())
}
