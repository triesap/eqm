//! Deadline-aware supervision shared by native runners and adapters.

use crate::CancellationToken;
use std::process::{Command, ExitStatus};
use std::time::Instant;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ProcessError {
    Spawn,
    Pipes,
    Input,
    Output,
    Observe,
    Signal,
    Reap,
    CleanupTimeout,
}

#[derive(Debug)]
pub(crate) enum ProcessOutcome {
    Exited(ExitStatus),
    Cancelled,
    TimedOut,
    Overflow,
}

pub(crate) struct ProcessReport {
    pub(crate) outcome: ProcessOutcome,
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: Vec<u8>,
}

pub(crate) fn supervise(
    command: Command,
    input: Option<&[u8]>,
    output_caps: (usize, usize),
    deadline: Instant,
    cancellation: &CancellationToken,
) -> Result<ProcessReport, ProcessError> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        native::supervise(command, input, output_caps, deadline, cancellation)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (command, input, output_caps, deadline, cancellation);
        Err(ProcessError::Pipes)
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod native {
    use super::*;
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
    use rustix::io::Errno;
    use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, kill_process_group, waitid};
    use std::io::{self, Read, Write};
    use std::os::fd::AsFd;
    use std::os::unix::process::CommandExt as _;
    use std::process::{Child, ChildStderr, ChildStdin, ChildStdout};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
    use std::thread;
    use std::time::Duration;

    const SUPERVISION_INTERVAL: Duration = Duration::from_millis(5);
    const CLEANUP_WINDOW: Duration = Duration::from_secs(1);

    #[derive(Clone, Copy)]
    enum Cleanup {
        Group,
        #[cfg(target_os = "macos")]
        Helper(Instant),
    }

    impl Cleanup {
        fn deadline(self) -> Instant {
            match self {
                Self::Group => Instant::now() + CLEANUP_WINDOW,
                #[cfg(target_os = "macos")]
                Self::Helper(deadline) => deadline,
            }
        }
    }

    pub(super) fn supervise(
        command: Command,
        input: Option<&[u8]>,
        output_caps: (usize, usize),
        deadline: Instant,
        cancellation: &CancellationToken,
    ) -> Result<ProcessReport, ProcessError> {
        run(
            command,
            input,
            output_caps,
            deadline,
            cancellation,
            Cleanup::Group,
        )
    }

    fn run(
        mut command: Command,
        input: Option<&[u8]>,
        output_caps: (usize, usize),
        deadline: Instant,
        cancellation: &CancellationToken,
        cleanup: Cleanup,
    ) -> Result<ProcessReport, ProcessError> {
        let empty = |outcome| ProcessReport {
            outcome,
            stdout: Vec::new(),
            stderr: Vec::new(),
        };
        if cancellation.is_cancelled() {
            return Ok(empty(ProcessOutcome::Cancelled));
        }
        command.process_group(0);
        let (custody, pipes) =
            WorkerCustody::launch(move || command, deadline, cancellation, cleanup)?;
        let Some(pipes) = pipes else {
            let outcome = if cancellation.is_cancelled() {
                ProcessOutcome::Cancelled
            } else {
                ProcessOutcome::TimedOut
            };
            custody.cancel_launch(cleanup.deadline())?;
            return Ok(empty(outcome));
        };
        let mut io = match WorkerIo::new(pipes, input, output_caps) {
            Ok(io) => io,
            Err(error) => {
                custody.finish(cleanup.deadline())?;
                return Err(error);
            }
        };
        let stop = io.monitor(deadline, cancellation);
        let (stdout, stderr) = io.close();
        let status = custody
            .finish(cleanup.deadline())?
            .ok_or(ProcessError::Reap)?;
        let outcome = match stop? {
            Stop::Exited => ProcessOutcome::Exited(status),
            Stop::Overflow => ProcessOutcome::Overflow,
            Stop::Cancelled => ProcessOutcome::Cancelled,
            Stop::TimedOut => ProcessOutcome::TimedOut,
        };
        Ok(ProcessReport {
            outcome,
            stdout,
            stderr,
        })
    }

    /// The custodian starts the worker and owns its child handle until reaping
    /// finishes, even if the caller's cleanup deadline expires.
    struct WorkerCustody {
        launch_available: Arc<AtomicBool>,
        stop: Sender<Instant>,
        reaped: Receiver<Result<Option<ExitStatus>, ProcessError>>,
    }

    impl WorkerCustody {
        fn launch(
            prepare: impl FnOnce() -> Command + Send + 'static,
            deadline: Instant,
            cancellation: &CancellationToken,
            cleanup: Cleanup,
        ) -> Result<(Self, Option<WorkerPipes>), ProcessError> {
            let (ready, started) = mpsc::sync_channel(1);
            let (stop, release) = mpsc::channel();
            let (reap, reaped) = mpsc::sync_channel(1);
            let launch_available = Arc::new(AtomicBool::new(true));
            let permit = Arc::clone(&launch_available);
            let cancelled = cancellation.clone();
            thread::Builder::new()
                .name("eqm-worker-custodian".into())
                .spawn(move || {
                    let mut command = prepare();
                    if !permit.swap(false, Ordering::AcqRel)
                        || cancelled.is_cancelled()
                        || Instant::now() >= deadline
                    {
                        let _ = ready.send(Ok(None));
                        let _ = reap.send(Ok(None));
                        return;
                    }
                    let Ok(mut child) = command.spawn() else {
                        let _ = ready.send(Err(ProcessError::Spawn));
                        let _ = reap.send(Ok(None));
                        return;
                    };
                    let pipes = WorkerPipes {
                        pid: Pid::from_child(&child),
                        stdin: child.stdin.take(),
                        stdout: child.stdout.take(),
                        stderr: child.stderr.take(),
                    };
                    let _ = ready.send(Ok(Some(pipes)));
                    let deadline = release.recv().unwrap_or_else(|_| cleanup.deadline());
                    let result = match cleanup {
                        Cleanup::Group => {
                            stop_and_reap(&mut child, |pid| signal_group(pid, deadline))
                        }
                        #[cfg(target_os = "macos")]
                        Cleanup::Helper(_) => reap_helper(&mut child),
                    };
                    let _ = reap.send(result.map(Some));
                })
                .map_err(|_| ProcessError::Spawn)?;
            let custody = Self {
                launch_available,
                stop,
                reaped,
            };
            loop {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() || cancellation.is_cancelled() {
                    return Ok((custody, None));
                }
                match started.recv_timeout(remaining.min(SUPERVISION_INTERVAL)) {
                    Ok(pipes) => return Ok((custody, pipes?)),
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => return Err(ProcessError::Spawn),
                }
            }
        }

        fn cancel_launch(self, deadline: Instant) -> Result<(), ProcessError> {
            if self.revoke_launch() {
                return Ok(());
            }
            self.finish(deadline).map(|_| ())
        }

        fn revoke_launch(&self) -> bool {
            self.launch_available.swap(false, Ordering::AcqRel)
        }

        fn finish(self, deadline: Instant) -> Result<Option<ExitStatus>, ProcessError> {
            let Self { stop, reaped, .. } = self;
            // Dropping the caller also releases the pre-existing custodian.
            let _ = stop.send(deadline);
            reaped
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .map_err(|error| match error {
                    RecvTimeoutError::Timeout => ProcessError::CleanupTimeout,
                    RecvTimeoutError::Disconnected => ProcessError::Reap,
                })?
        }
    }

    fn exited(pid: Pid) -> io::Result<bool> {
        let options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
        loop {
            match waitid(WaitId::Pid(pid), options) {
                Ok(status) => return Ok(status.is_some()),
                Err(Errno::INTR) => continue,
                Err(error) => return Err(error.into()),
            }
        }
    }

    fn signal_group(pid: Pid, deadline: Instant) -> io::Result<()> {
        #[cfg(not(target_os = "macos"))]
        let _ = deadline;
        match kill_process_group(pid, Signal::KILL) {
            #[cfg(target_os = "macos")]
            // Darwin can return EPERM when the waitable leader and all other
            // members are already zombies. Confirm the precise group snapshot.
            Err(Errno::PERM) if group_contains_only_zombies(pid, deadline)? => Ok(()),
            result => Ok(result?),
        }
    }

    #[cfg(target_os = "macos")]
    fn group_contains_only_zombies(pid: Pid, deadline: Instant) -> io::Result<bool> {
        use std::process::Stdio;

        let group = pid.as_raw_nonzero().get().to_string();
        let mut command = Command::new("/bin/ps");
        command
            .args(["-x", "-g", &group, "-o", "pgid=", "-o", "state="])
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let report = run_snapshot(command, deadline)?;
        if !matches!(report.outcome, ProcessOutcome::Exited(status) if status.success()) {
            return Ok(false);
        }
        let text = String::from_utf8(report.stdout)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        let mut rows = text.lines().peekable();
        Ok(rows.peek().is_some()
            && rows.all(|row| {
                let mut columns = row.split_whitespace();
                columns.next() == Some(group.as_str())
                    && columns.next().is_some_and(|state| state.starts_with('Z'))
                    && columns.next().is_none()
            }))
    }

    #[cfg(target_os = "macos")]
    fn run_snapshot(command: Command, deadline: Instant) -> io::Result<ProcessReport> {
        let now = Instant::now();
        let budget = deadline.saturating_duration_since(now) / 2;
        run(
            command,
            None,
            (4_096, 4_096),
            now + budget,
            &CancellationToken::default(),
            Cleanup::Helper(deadline),
        )
        .map_err(|_| io::ErrorKind::Other.into())
    }

    #[cfg(target_os = "macos")]
    fn reap_helper(child: &mut Child) -> Result<ExitStatus, ProcessError> {
        let signaled = exited(Pid::from_child(child))
            .map_err(|_| ProcessError::Observe)
            .and_then(|exited| {
                if exited {
                    return Ok(());
                }
                child.kill().map_err(|_| ProcessError::Signal)
            });
        let reaped = child.wait().map_err(|_| ProcessError::Reap);
        signaled.and(reaped)
    }

    fn stop_and_reap(
        child: &mut Child,
        signal: impl FnOnce(Pid) -> io::Result<()>,
    ) -> Result<ExitStatus, ProcessError> {
        let pid = Pid::from_child(child);
        // Confirm that the custodian still has a waitable child before using
        // its PID as a group identifier. The local host policy requires the
        // custodian to remain the only reaper for that child.
        exited(pid).map_err(|_| ProcessError::Observe)?;
        let group = match signal(pid) {
            Ok(()) => Ok(()),
            Err(error) if error.raw_os_error() == Some(Errno::SRCH.raw_os_error()) => {
                if exited(pid).map_err(|_| ProcessError::Observe)? {
                    Ok(())
                } else {
                    let _ = child.kill();
                    Err(ProcessError::Signal)
                }
            }
            Err(_) => {
                if !exited(pid).map_err(|_| ProcessError::Observe)? {
                    let _ = child.kill();
                }
                Err(ProcessError::Signal)
            }
        };
        let reaped = child.wait().map_err(|_| ProcessError::Reap);
        group.and(reaped)
    }

    struct WorkerPipes {
        pid: Pid,
        stdin: Option<ChildStdin>,
        stdout: Option<ChildStdout>,
        stderr: Option<ChildStderr>,
    }

    struct WorkerIo<'a> {
        pid: Pid,
        stdin: Option<ChildStdin>,
        pending: &'a [u8],
        stdout: Output<ChildStdout>,
        stderr: Output<ChildStderr>,
    }

    enum Stop {
        Exited,
        Overflow,
        Cancelled,
        TimedOut,
    }

    impl<'a> WorkerIo<'a> {
        fn new(
            pipes: WorkerPipes,
            input: Option<&'a [u8]>,
            (stdout_cap, stderr_cap): (usize, usize),
        ) -> Result<Self, ProcessError> {
            let stdin = if input.is_some_and(|bytes| !bytes.is_empty()) {
                let stdin = pipes.stdin.ok_or(ProcessError::Input)?;
                set_nonblocking(&stdin).map_err(|_| ProcessError::Input)?;
                Some(stdin)
            } else {
                None
            };
            Ok(Self {
                pid: pipes.pid,
                stdin,
                pending: input.unwrap_or_default(),
                stdout: Output::new(pipes.stdout, stdout_cap)?,
                stderr: Output::new(pipes.stderr, stderr_cap)?,
            })
        }

        fn monitor(
            &mut self,
            deadline: Instant,
            cancellation: &CancellationToken,
        ) -> Result<Stop, ProcessError> {
            loop {
                if self.stdout.read()? || self.stderr.read()? {
                    return Ok(Stop::Overflow);
                }
                if cancellation.is_cancelled() {
                    return Ok(Stop::Cancelled);
                }
                if Instant::now() >= deadline {
                    return Ok(Stop::TimedOut);
                }
                self.write_input()?;
                if self.stdin.is_none()
                    && self.stdout.pipe.is_none()
                    && self.stderr.pipe.is_none()
                    && exited(self.pid).map_err(|_| ProcessError::Observe)?
                {
                    return Ok(Stop::Exited);
                }
                self.wait_for_progress(deadline)?;
            }
        }

        fn write_input(&mut self) -> Result<(), ProcessError> {
            let Some(stdin) = self.stdin.as_mut() else {
                return Ok(());
            };
            match stdin.write(self.pending) {
                Ok(0) => return Err(ProcessError::Input),
                Ok(count) => self.pending = &self.pending[count..],
                Err(error) if try_again(&error) => {}
                Err(_) => return Err(ProcessError::Input),
            }
            if self.pending.is_empty() {
                self.stdin = None;
            }
            Ok(())
        }

        fn wait_for_progress(&self, deadline: Instant) -> Result<(), ProcessError> {
            let mut pipes = Vec::with_capacity(3);
            if let Some(stdin) = &self.stdin {
                pipes.push(PollFd::new(stdin, PollFlags::OUT));
            }
            if let Some(stdout) = &self.stdout.pipe {
                pipes.push(PollFd::new(stdout, PollFlags::IN));
            }
            if let Some(stderr) = &self.stderr.pipe {
                pipes.push(PollFd::new(stderr, PollFlags::IN));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            let interval = Timespec {
                tv_sec: 0,
                tv_nsec: remaining.min(SUPERVISION_INTERVAL).subsec_nanos().into(),
            };
            match poll(&mut pipes, Some(&interval)) {
                Ok(_) | Err(Errno::INTR) => Ok(()),
                Err(_) => Err(ProcessError::Observe),
            }
        }

        fn close(self) -> (Vec<u8>, Vec<u8>) {
            (self.stdout.bytes, self.stderr.bytes)
        }
    }

    struct Output<T> {
        pipe: Option<T>,
        bytes: Vec<u8>,
        cap: usize,
    }

    impl<T: Read + AsFd> Output<T> {
        fn new(pipe: Option<T>, cap: usize) -> Result<Self, ProcessError> {
            let pipe = pipe.ok_or(ProcessError::Pipes)?;
            set_nonblocking(&pipe).map_err(|_| ProcessError::Pipes)?;
            Ok(Self {
                pipe: Some(pipe),
                bytes: Vec::with_capacity(cap.min(64 * 1024)),
                cap,
            })
        }

        /// Read one bounded chunk so input and the other stream get a turn.
        fn read(&mut self) -> Result<bool, ProcessError> {
            let Some(pipe) = &mut self.pipe else {
                return Ok(false);
            };
            let mut buffer = [0; 8 * 1024];
            let count = match pipe.read(&mut buffer) {
                Ok(0) => {
                    self.pipe = None;
                    return Ok(false);
                }
                Ok(count) => count,
                Err(error) if try_again(&error) => return Ok(false),
                Err(_) => return Err(ProcessError::Output),
            };
            let kept = count.min(self.cap - self.bytes.len());
            self.bytes.extend_from_slice(&buffer[..kept]);
            Ok(count > kept)
        }
    }

    fn set_nonblocking(pipe: impl AsFd) -> io::Result<()> {
        let flags = fcntl_getfl(&pipe)?;
        Ok(fcntl_setfl(pipe, flags | OFlags::NONBLOCK)?)
    }

    fn try_again(error: &io::Error) -> bool {
        matches!(
            error.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
        )
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[cfg(target_os = "macos")]
        #[test]
        fn stalled_group_snapshot_helper_is_stopped_and_reaped()
        -> Result<(), Box<dyn std::error::Error>> {
            use rustix::process::test_kill_process;
            use std::process::Stdio;

            let root = tempfile::tempdir()?;
            let marker = root.path().join("helper.pid");
            let mut command = Command::new("/bin/sh");
            command
                .args([
                    "-c",
                    "printf '%s' \"$$\" > \"$1\"; exec /bin/sleep 12",
                    "snapshot-fixture",
                ])
                .arg(&marker)
                .env_clear()
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let start = Instant::now();
            let report = run_snapshot(command, start + CLEANUP_WINDOW)?;
            assert!(matches!(report.outcome, ProcessOutcome::TimedOut));
            assert!(start.elapsed() < CLEANUP_WINDOW);
            let raw = std::fs::read_to_string(marker)?.parse()?;
            assert_eq!(
                test_kill_process(Pid::from_raw(raw).ok_or("invalid helper PID")?),
                Err(Errno::SRCH)
            );
            Ok(())
        }

        #[test]
        fn delayed_custodian_skips_revoked_launch() -> Result<(), Box<dyn std::error::Error>> {
            let root = tempfile::tempdir()?;
            for cancel in [false, true] {
                let marker = root.path().join("spawned");
                let mut command = Command::new("/usr/bin/touch");
                command.arg(&marker);
                let (resume, held) = mpsc::channel();
                let cancellation = CancellationToken::default();
                let signal = cancellation.clone();
                let deadline = Instant::now() + Duration::from_millis(100);
                let (custody, pipes) = WorkerCustody::launch(
                    move || {
                        if cancel {
                            signal.cancel();
                        }
                        let _ = held.recv();
                        command
                    },
                    deadline,
                    &cancellation,
                    Cleanup::Group,
                )
                .map_err(|error| format!("launch returned {error:?}"))?;
                assert!(pipes.is_none());
                assert!(custody.revoke_launch());
                resume.send(())?;
                assert!(
                    custody
                        .finish(Instant::now() + CLEANUP_WINDOW)
                        .map_err(|error| format!("cleanup returned {error:?}"))?
                        .is_none()
                );
                assert!(!marker.exists());
            }
            Ok(())
        }

        #[test]
        fn missing_group_after_loss_of_leader_is_an_observation_failure() -> io::Result<()> {
            let mut child = Command::new("/bin/sh")
                .args(["-c", "exit 0"])
                .process_group(0)
                .spawn()?;
            let pid = Pid::from_child(&child);
            let start = Instant::now();
            while !exited(pid)? {
                if start.elapsed() >= CLEANUP_WINDOW {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(io::ErrorKind::TimedOut.into());
                }
                thread::sleep(SUPERVISION_INTERVAL);
            }
            let reaped = stop_and_reap(&mut child, |group| {
                assert_eq!(group, pid);
                rustix::process::waitpid(Some(pid), rustix::process::WaitOptions::empty())?;
                Err(Errno::SRCH.into())
            });
            assert_eq!(reaped.err(), Some(ProcessError::Observe));
            Ok(())
        }

        #[test]
        fn signal_failure_is_reported_even_after_a_successful_leader_exit() -> io::Result<()> {
            let mut child = Command::new("/bin/sh")
                .args(["-c", "exit 0"])
                .process_group(0)
                .spawn()?;
            let pid = Pid::from_child(&child);
            let start = Instant::now();
            let observed = loop {
                match exited(pid) {
                    Ok(false) if start.elapsed() < CLEANUP_WINDOW => {
                        thread::sleep(SUPERVISION_INTERVAL)
                    }
                    result => break result,
                }
            };
            let reaped = stop_and_reap(&mut child, |group| {
                assert_eq!(group, pid);
                Err(Errno::PERM.into())
            });
            assert!(observed?);
            assert_eq!(reaped.err(), Some(ProcessError::Signal));
            assert!(child.try_wait()?.is_some_and(|status| status.success()));
            Ok(())
        }
    }
}
