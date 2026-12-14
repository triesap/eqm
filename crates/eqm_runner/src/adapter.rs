//! Bounded digest-pinned JSON adapter invocation.

use crate::CancellationToken;
use crate::execution::{OutputReaders, configure_process_group, terminate_process_tree};
use eqm_domain::{AdapterDefinition, Sha256Digest};
use eqm_protocol::{AdapterDtoError, AdapterRequestDto, AdapterResponseDto};
use std::error::Error;
use std::fmt::{self, Display, Formatter};
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const MAX_ADAPTER_STDERR: usize = 1024 * 1024;

/// Established limit for an executable checked during adapter pinning and launch.
pub const MAX_ADAPTER_EXECUTABLE_BYTES: usize = 64 * 1024 * 1024;

/// Trusted local executable and confinement authority for one locked adapter.
#[derive(Clone, Debug)]
pub struct AdapterExecutionAuthority {
    /// Exact executable installed by operator authority.
    pub executable: PathBuf,
    /// Repository root used only to confine the request target root.
    pub repository_root: PathBuf,
    /// Cooperative cancellation signal.
    pub cancellation: CancellationToken,
}

/// Invokes one exact locked adapter with one JSON request on stdin.
pub fn invoke_adapter(
    definition: &AdapterDefinition,
    request: &AdapterRequestDto,
    authority: &AdapterExecutionAuthority,
) -> Result<AdapterResponseDto, AdapterInvocationError> {
    let request_bytes = serde_json::to_vec(request).map_err(|_| AdapterInvocationError::Request)?;
    let validated = AdapterRequestDto::from_json(&request_bytes)
        .map_err(|_| AdapterInvocationError::Request)?;
    validate_request(definition, &validated)?;
    if request_bytes.len()
        > usize::try_from(definition.limits().max_input_bytes().get())
            .map_err(|_| AdapterInvocationError::Request)?
    {
        return Err(AdapterInvocationError::Request);
    }
    let repository = fs::canonicalize(&authority.repository_root)
        .map_err(|_| AdapterInvocationError::Confinement)?;
    let target = fs::canonicalize(Path::new(&request.target_root))
        .map_err(|_| AdapterInvocationError::Confinement)?;
    if !target.starts_with(&repository) {
        return Err(AdapterInvocationError::Confinement);
    }
    let parent = authority
        .executable
        .parent()
        .ok_or(AdapterInvocationError::ExecutableUnavailable)?;
    let name = authority
        .executable
        .file_name()
        .ok_or(AdapterInvocationError::ExecutableUnavailable)?;
    let executable_bytes = eqm_manifest::confined::read_confined(
        parent,
        Path::new(name),
        MAX_ADAPTER_EXECUTABLE_BYTES,
    )
    .map_err(|_| AdapterInvocationError::ExecutableUnavailable)?;
    if Sha256Digest::hash_content(&executable_bytes) != definition.digest() {
        return Err(AdapterInvocationError::PinMismatch);
    }

    let output_cap = usize::try_from(definition.limits().max_output_bytes().get())
        .map_err(|_| AdapterInvocationError::OutputLimit)?;
    let deadline = Instant::now()
        .checked_add(Duration::from_millis(definition.limits().timeout().get()))
        .ok_or(AdapterInvocationError::Timeout)?;
    let mut command = Command::new(&authority.executable);
    command
        .current_dir(target)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_process_group(&mut command);
    let mut child = command.spawn().map_err(|_| AdapterInvocationError::Spawn)?;
    let mut stdin = child.stdin.take();
    if !stdin.as_ref().is_some_and(nonblocking_input) {
        terminate_process_tree(&mut child);
        let _ = child.wait();
        return Err(AdapterInvocationError::InputWrite);
    }
    let output = OutputReaders::start(&mut child, output_cap, MAX_ADAPTER_STDERR)
        .map_err(|_| AdapterInvocationError::OutputRead)?;
    let mut pending = request_bytes.as_slice();
    let status = loop {
        if output.exceeded() {
            break Err(AdapterInvocationError::OutputLimit);
        }
        if authority.cancellation.is_cancelled() {
            break Err(AdapterInvocationError::Cancelled);
        }
        if Instant::now() >= deadline {
            break Err(AdapterInvocationError::Timeout);
        }
        if write_request_chunk(&mut stdin, &mut pending).is_err() {
            break Err(AdapterInvocationError::InputWrite);
        }
        // Keep the child identity until delivery completes or fails. An early
        // exit closes the input pipe and takes the same cleanup path as any
        // other write failure. If another worker still owns the read end, the
        // deadline and cancellation remain active.
        if stdin.is_none() {
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) => {}
                Err(_) => break Err(AdapterInvocationError::Wait),
            }
        }
        if wait_for_input_progress(stdin.as_ref()).is_err() {
            break Err(AdapterInvocationError::InputWrite);
        }
    };
    drop(stdin);
    if status.is_err() {
        terminate_process_tree(&mut child);
        let _ = child.wait();
    }
    let captured = output.collect();
    let status = status?;
    let (stdout, stderr) = captured.map_err(|_| AdapterInvocationError::OutputRead)?;
    if stdout.truncated || stderr.truncated {
        return Err(AdapterInvocationError::OutputLimit);
    }
    if !status.success() {
        return Err(AdapterInvocationError::NonzeroExit(status.code()));
    }
    let response =
        AdapterResponseDto::from_json(&stdout.bytes).map_err(AdapterInvocationError::Response)?;
    response
        .matches_request(request)
        .map_err(AdapterInvocationError::Response)?;
    Ok(response)
}

#[cfg(unix)]
fn nonblocking_input(stdin: &ChildStdin) -> bool {
    use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
    fcntl_getfl(stdin)
        .and_then(|flags| fcntl_setfl(stdin, flags | OFlags::NONBLOCK))
        .is_ok()
}

#[cfg(not(unix))]
fn nonblocking_input(_stdin: &ChildStdin) -> bool {
    false
}

fn write_request_chunk(stdin: &mut Option<ChildStdin>, pending: &mut &[u8]) -> io::Result<()> {
    let Some(writer) = stdin.as_mut() else {
        return Ok(());
    };
    match writer.write(pending) {
        Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
        Ok(count) => *pending = &pending[count..],
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ) => {}
        Err(error) => return Err(error),
    }
    if pending.is_empty() {
        *stdin = None;
    }
    Ok(())
}

fn wait_for_input_progress(stdin: Option<&ChildStdin>) -> io::Result<()> {
    #[cfg(unix)]
    if let Some(stdin) = stdin {
        use rustix::event::{PollFd, PollFlags, Timespec, poll};
        use rustix::io::Errno;

        let mut input = [PollFd::new(stdin, PollFlags::OUT)];
        let interval = Timespec {
            tv_sec: 0,
            tv_nsec: 5_000_000,
        };
        return match poll(&mut input, Some(&interval)) {
            Ok(_) | Err(Errno::INTR) => Ok(()),
            Err(error) => Err(error.into()),
        };
    }
    #[cfg(not(unix))]
    let _ = stdin;
    thread::sleep(Duration::from_millis(5));
    Ok(())
}

fn validate_request(
    definition: &AdapterDefinition,
    request: &AdapterRequestDto,
) -> Result<(), AdapterInvocationError> {
    let limits = definition.limits();
    if request.adapter != definition.id().as_str()
        || request.adapter_digest != definition.digest().to_string()
        || request.limits.timeout_ms != limits.timeout().get()
        || request.limits.max_input_bytes != limits.max_input_bytes().get()
        || request.limits.max_output_bytes != limits.max_output_bytes().get()
        || request.limits.max_entries != limits.max_entries().get()
        || request.limits.max_depth != limits.max_depth().get()
    {
        return Err(AdapterInvocationError::RequestMismatch);
    }
    Ok(())
}

/// Adapter setup, execution, or response classification.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AdapterInvocationError {
    /// Request could not be encoded or validate under its bound.
    Request,
    /// Request authority differs from the locked definition.
    RequestMismatch,
    /// Target root escaped repository confinement.
    Confinement,
    /// Configured executable was unavailable, a symlink, or not a file.
    ExecutableUnavailable,
    /// Installed executable content differed from its lock digest.
    PinMismatch,
    /// Process could not be created.
    Spawn,
    /// Complete request could not be written.
    InputWrite,
    /// Adapter exceeded its deadline.
    Timeout,
    /// Adapter was cancelled.
    Cancelled,
    /// Process supervision failed.
    Wait,
    /// Stdout or stderr exceeded its independent cap.
    OutputLimit,
    /// Bounded stream reading failed.
    OutputRead,
    /// Adapter returned a nonzero status.
    NonzeroExit(Option<i32>),
    /// Response was malformed, mismatched, or semantically inconsistent.
    Response(AdapterDtoError),
}

impl Display for AdapterInvocationError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        write!(formatter, "{self:?}")
    }
}

impl Error for AdapterInvocationError {}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use eqm_domain::{
        AdapterId, AdapterLimits, InventoryCompleteness, RepositoryIdentity, Revision, SelectorText,
    };
    use eqm_protocol::{
        ADAPTER_REQUEST_SCHEMA, AdapterLimitsDto, AdapterOperationDto, EvidenceSubjectDto,
        ScopeSubjectDto,
    };
    use std::error::Error;
    use std::os::unix::fs::PermissionsExt as _;

    fn script(root: &Path, body: &str) -> Result<PathBuf, Box<dyn Error>> {
        let path = root.join("adapter");
        fs::write(&path, format!("#!/bin/sh\n{body}\n"))?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
        Ok(path)
    }

    fn definition_fixture(executable: &Path) -> Result<AdapterDefinition, Box<dyn Error>> {
        definition_fixture_with_timeout(executable, 30_000)
    }

    fn definition_fixture_with_timeout(
        executable: &Path,
        timeout_ms: u64,
    ) -> Result<AdapterDefinition, Box<dyn Error>> {
        definition_fixture_with_limits(executable, timeout_ms, 1_024)
    }

    fn definition_fixture_with_limits(
        executable: &Path,
        timeout_ms: u64,
        output_bytes: u64,
    ) -> Result<AdapterDefinition, Box<dyn Error>> {
        Ok(AdapterDefinition::new(
            AdapterId::new("adapter.test")?,
            SelectorText::new("1.0.0")?,
            "https://example.com/adapters/test".parse::<RepositoryIdentity>()?,
            Sha256Digest::hash_content(&fs::read(executable)?),
            Revision::new(1)?,
            InventoryCompleteness::Complete,
            AdapterLimits::new(
                eqm_domain::DurationMillis::new(timeout_ms)?,
                eqm_domain::PositiveCount::new(4 * 1024 * 1024)?,
                eqm_domain::PositiveCount::new(output_bytes)?,
                eqm_domain::PositiveCount::new(10)?,
                eqm_domain::PositiveCount::new(8)?,
            )?,
        )?)
    }

    fn request_fixture(definition: &AdapterDefinition, target: &Path) -> AdapterRequestDto {
        let limits = definition.limits();
        AdapterRequestDto {
            schema: ADAPTER_REQUEST_SCHEMA.to_string(),
            request_id: "request-1".to_owned(),
            adapter: definition.id().as_str().to_owned(),
            adapter_digest: definition.digest().to_string(),
            operation: AdapterOperationDto::Discover,
            subject: EvidenceSubjectDto {
                repository: "https://example.com/team/project".to_owned(),
                repository_id_digest:
                    "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                        .to_owned(),
                scope: ScopeSubjectDto::Target {
                    target: "web".to_owned(),
                },
                source_commit: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned(),
                build_id: None,
                artifact_digest: None,
                target_configuration_digest:
                    "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
                        .to_owned(),
            },
            target: "web".to_owned(),
            target_root: target.to_string_lossy().into_owned(),
            limits: AdapterLimitsDto {
                timeout_ms: limits.timeout().get(),
                max_input_bytes: limits.max_input_bytes().get(),
                max_output_bytes: limits.max_output_bytes().get(),
                max_entries: limits.max_entries().get(),
                max_depth: limits.max_depth().get(),
            },
        }
    }

    fn authority(executable: PathBuf, repository: &Path) -> AdapterExecutionAuthority {
        AdapterExecutionAuthority {
            executable,
            repository_root: repository.to_path_buf(),
            cancellation: CancellationToken::default(),
        }
    }

    fn large_request(definition: &AdapterDefinition, target: &Path) -> AdapterRequestDto {
        let mut request = request_fixture(definition, target);
        // This transport field makes the request larger than the native pipe
        // capacity while remaining within the checked request byte limit.
        request.request_id = "r".repeat(2 * 1024 * 1024);
        request
    }

    fn assert_worker_reaped(target: &Path) -> Result<(), Box<dyn Error>> {
        use rustix::io::Errno;
        use rustix::process::{Pid, test_kill_process};

        let pid = fs::read_to_string(target.join("adapter.pid"))?
            .trim()
            .parse()?;
        assert_eq!(
            test_kill_process(Pid::from_raw(pid).ok_or("invalid adapter pid")?),
            Err(Errno::SRCH)
        );
        Ok(())
    }

    #[test]
    fn request_larger_than_pipe_arrives_after_early_output() -> Result<(), Box<dyn Error>> {
        let root = tempfile::tempdir()?;
        let target = root.path().join("target");
        fs::create_dir(&target)?;
        let executable = script(
            root.path(),
            "/usr/bin/head -c 2097152 /dev/zero; /usr/bin/wc -c > delivered; exit 9",
        )?;
        let definition = definition_fixture_with_limits(&executable, 5_000, 3 * 1024 * 1024)?;
        let request = large_request(&definition, &target);
        let bytes = serde_json::to_vec(&request)?.len();
        assert_eq!(
            invoke_adapter(&definition, &request, &authority(executable, root.path())),
            Err(AdapterInvocationError::NonzeroExit(Some(9)))
        );
        assert_eq!(
            fs::read_to_string(target.join("delivered"))?
                .trim()
                .parse::<usize>()?,
            bytes
        );
        Ok(())
    }

    #[test]
    fn blocked_request_delivery_obeys_deadline_and_cancellation() -> Result<(), Box<dyn Error>> {
        let root = tempfile::tempdir()?;
        let target = root.path().join("target");
        fs::create_dir(&target)?;
        let executable = script(
            root.path(),
            r#"printf '%s' "$$" > adapter.pid
/bin/dd bs=1 count=1 of=/dev/null 2>/dev/null
: > started-reading
exec /bin/sleep 12"#,
        )?;

        let definition = definition_fixture_with_timeout(&executable, 1_000)?;
        let start = Instant::now();
        assert_eq!(
            invoke_adapter(
                &definition,
                &large_request(&definition, &target),
                &authority(executable.clone(), root.path()),
            ),
            Err(AdapterInvocationError::Timeout)
        );
        assert!(start.elapsed() < Duration::from_secs(6));
        assert!(target.join("started-reading").exists());
        assert_worker_reaped(&target)?;
        fs::remove_file(target.join("started-reading"))?;

        let definition = definition_fixture(&executable)?;
        let authority = authority(executable, root.path());
        let cancellation = authority.cancellation.clone();
        let ready = target.join("started-reading");
        let start = Instant::now();
        let signal = thread::spawn(move || {
            while start.elapsed() < Duration::from_secs(6) {
                if ready.exists() {
                    cancellation.cancel();
                    return true;
                }
                thread::sleep(Duration::from_millis(5));
            }
            cancellation.cancel();
            false
        });
        let outcome = invoke_adapter(
            &definition,
            &large_request(&definition, &target),
            &authority,
        );
        assert!(signal.join().map_err(|_| "cancellation fixture panicked")?);
        assert_eq!(outcome, Err(AdapterInvocationError::Cancelled));
        assert!(start.elapsed() < Duration::from_secs(6));
        assert_worker_reaped(&target)?;
        Ok(())
    }

    #[test]
    fn incomplete_input_and_output_overflow_reap_workers() -> Result<(), Box<dyn Error>> {
        let root = tempfile::tempdir()?;
        let target = root.path().join("target");
        fs::create_dir(&target)?;
        for (action, expected) in [
            ("exec 0<&-", AdapterInvocationError::InputWrite),
            ("exit 7", AdapterInvocationError::InputWrite),
            ("printf '%01025d' 0", AdapterInvocationError::OutputLimit),
        ] {
            let executable = script(
                root.path(),
                &format!(r#"printf '%s' "$$" > adapter.pid; {action}; exec /bin/sleep 12"#),
            )?;
            let definition = definition_fixture(&executable)?;
            let request = large_request(&definition, &target);
            let start = Instant::now();
            assert_eq!(
                invoke_adapter(&definition, &request, &authority(executable, root.path())),
                Err(expected)
            );
            assert!(start.elapsed() < Duration::from_secs(6));
            assert_worker_reaped(&target)?;
            fs::remove_file(target.join("adapter.pid"))?;
        }
        Ok(())
    }

    #[test]
    fn success_malformed_nonzero_timeout_cap_and_pin_mismatch_classify()
    -> Result<(), Box<dyn Error>> {
        let root = tempfile::tempdir()?;
        let target = root.path().join("target");
        fs::create_dir(&target)?;
        let executable = script(
            root.path(),
            r#"input=$(/bin/cat)
digest=$(printf '%s' "$input" | /usr/bin/sed -n 's/.*"adapter_digest":"\([^"]*\)".*/\1/p')
printf '{"schema":"https://raw.githubusercontent.com/triesap/eqm/master/schemas/v1/protocol/adapter-response.schema.json","request_id":"request-1","adapter":"adapter.test","adapter_digest":"%s","status":"error","inventory":null,"diagnostics":[]}' "$digest""#,
        )?;
        let definition = definition_fixture(&executable)?;
        let initial_request = request_fixture(&definition, &target);
        let returned = invoke_adapter(
            &definition,
            &initial_request,
            &authority(executable.clone(), root.path()),
        )?;
        assert!(matches!(
            returned.status,
            eqm_protocol::AdapterStatusDto::Error
        ));

        let malformed = script(root.path(), "/bin/cat >/dev/null; printf '{'")?;
        let malformed_definition = definition_fixture(&malformed)?;
        assert!(matches!(
            invoke_adapter(
                &malformed_definition,
                &request_fixture(&malformed_definition, &target),
                &authority(malformed, root.path())
            ),
            Err(AdapterInvocationError::Response(_))
        ));
        let nonzero = script(root.path(), "/bin/cat >/dev/null; exit 7")?;
        let nonzero_definition = definition_fixture(&nonzero)?;
        assert_eq!(
            invoke_adapter(
                &nonzero_definition,
                &request_fixture(&nonzero_definition, &target),
                &authority(nonzero, root.path())
            ),
            Err(AdapterInvocationError::NonzeroExit(Some(7)))
        );
        let timeout = script(root.path(), "/bin/cat >/dev/null; /bin/sleep 3")?;
        let timeout_definition = definition_fixture_with_timeout(&timeout, 2_000)?;
        assert_eq!(
            invoke_adapter(
                &timeout_definition,
                &request_fixture(&timeout_definition, &target),
                &authority(timeout, root.path())
            ),
            Err(AdapterInvocationError::Timeout)
        );
        let flood = script(root.path(), "/bin/cat >/dev/null; /usr/bin/yes")?;
        let flood_definition = definition_fixture(&flood)?;
        assert_eq!(
            invoke_adapter(
                &flood_definition,
                &request_fixture(&flood_definition, &target),
                &authority(flood.clone(), root.path())
            ),
            Err(AdapterInvocationError::OutputLimit)
        );
        fs::write(&flood, "changed")?;
        assert_eq!(
            invoke_adapter(
                &flood_definition,
                &request_fixture(&flood_definition, &target),
                &authority(flood, root.path())
            ),
            Err(AdapterInvocationError::PinMismatch)
        );
        Ok(())
    }
}
