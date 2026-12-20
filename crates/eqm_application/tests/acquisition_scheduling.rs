//! Scheduler acceptance with synthetic resource identities and owned invocations.

use eqm_application::acquisition::{
    AcquisitionScheduler, ScheduleError, ScheduledJob, ScheduledOutcome,
};
use eqm_domain::Sha256Digest;
use eqm_runner::CancellationToken;
use std::collections::BTreeSet;
use std::error::Error;
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

fn device() -> Sha256Digest {
    Sha256Digest::hash_content(b"qualified synthetic device")
}

#[test]
fn waiting_plan_cancellation_releases_shared_queue_capacity() -> Result<(), Box<dyn Error>> {
    let one = NonZeroUsize::MIN;
    let two = NonZeroUsize::new(2).ok_or("fixture limit")?;
    let scheduler = AcquisitionScheduler::new(two, two, BTreeSet::from([device()]));
    let running = CancellationToken::default();
    let waiting = CancellationToken::default();
    let denied = CancellationToken::default();
    denied.cancel();
    let (start, active) = mpsc::channel();
    let (release, unblock) = mpsc::channel();
    let unblock = Mutex::new(unblock);
    thread::scope(|scope| -> Result<(), Box<dyn Error>> {
        let running = scope.spawn(|| {
            scheduler.run(&[job(1, device())], one, &running, |_, _| {
                start.send(()).is_ok()
                    && unblock
                        .lock()
                        .is_ok_and(|unblock| unblock.recv_timeout(Duration::from_secs(5)).is_ok())
            })
        });
        active.recv_timeout(Duration::from_secs(5))?;
        let queued = scope.spawn(|| {
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                match scheduler.run(&[job(2, device())], one, &waiting, |_, _| 2) {
                    // A zero-work capacity probe may win the first reservation.
                    Err(ScheduleError::QueueFull) if Instant::now() < deadline => {
                        thread::yield_now()
                    }
                    outcome => return outcome,
                }
            }
        });
        let probe = || {
            scheduler.run(
                &[job(3, device()), job(4, device())],
                two,
                &denied,
                |_, _| 3,
            )
        };
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if probe() == Err(ScheduleError::QueueFull) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "waiting plan never occupied the shared queue"
            );
            thread::sleep(Duration::from_millis(5));
        }
        waiting.cancel();
        assert_eq!(
            queued.join().map_err(|_| "queued scheduler panicked")??,
            [ScheduledOutcome::CancelledBeforeStart]
        );
        assert_eq!(
            probe()?,
            [
                ScheduledOutcome::CancelledBeforeStart,
                ScheduledOutcome::CancelledBeforeStart
            ]
        );
        release.send(())?;
        assert_eq!(
            running.join().map_err(|_| "active scheduler panicked")??,
            [ScheduledOutcome::Finished(true)]
        );
        Ok(())
    })
}

#[test]
fn owner_failure_cancels_other_active_plans_and_shutdown_joins_them() -> Result<(), Box<dyn Error>>
{
    let one = NonZeroUsize::MIN;
    let two = NonZeroUsize::new(2).ok_or("fixture limit")?;
    let other_device = Sha256Digest::hash_content(b"independent synthetic device");
    let scheduler = AcquisitionScheduler::new(two, two, BTreeSet::from([device(), other_device]));
    let other = CancellationToken::default();
    let (start, active) = mpsc::channel();
    let (observed_cancel, cancellation) = mpsc::channel();
    let (permit_cleanup, cleanup) = mpsc::channel();
    let cleanup = Mutex::new(cleanup);
    let (shutdown_done, shutdown_observed) = mpsc::channel();
    thread::scope(|scope| -> Result<(), Box<dyn Error>> {
        let other = scope.spawn(|| {
            scheduler.run(&[job(1, other_device)], one, &other, |_, token| {
                let deadline = Instant::now() + Duration::from_secs(5);
                if start.send(()).is_err() {
                    return false;
                }
                while !token.is_cancelled() && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(5));
                }
                token.is_cancelled()
                    && observed_cancel.send(()).is_ok()
                    && cleanup
                        .lock()
                        .is_ok_and(|cleanup| cleanup.recv_timeout(Duration::from_secs(5)).is_ok())
            })
        });
        active.recv_timeout(Duration::from_secs(5))?;
        let failed = scheduler.run(
            &[job(2, device())],
            one,
            &CancellationToken::default(),
            |_, _| -> () { std::panic::resume_unwind(Box::new("synthetic fault")) },
        )?;
        assert_eq!(failed, [ScheduledOutcome::SupervisorPanicked]);
        cancellation.recv_timeout(Duration::from_secs(5))?;
        let shutdown = scope.spawn(|| {
            scheduler.shutdown();
            shutdown_done.send(())
        });
        assert!(matches!(
            shutdown_observed.recv_timeout(Duration::from_millis(100)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        permit_cleanup.send(())?;
        shutdown_observed.recv_timeout(Duration::from_secs(5))?;
        shutdown.join().map_err(|_| "shutdown fixture panicked")??;
        assert_eq!(
            other.join().map_err(|_| "other plan panicked")??,
            [ScheduledOutcome::Finished(true)]
        );
        Ok(())
    })
}

fn job<T>(input: T, resource: Sha256Digest) -> ScheduledJob<T> {
    ScheduledJob {
        resources: BTreeSet::from([resource]),
        input,
    }
}

#[test]
fn independent_plans_cannot_overlap_on_the_same_device() -> Result<(), Box<dyn Error>> {
    let one = NonZeroUsize::MIN;
    let two = NonZeroUsize::new(2).ok_or("fixture limit")?;
    let scheduler = AcquisitionScheduler::new(two, two, BTreeSet::from([device()]));
    let first = [job(11, device())];
    let second = [job(22, device())];
    let cancellation = CancellationToken::default();
    let (started, active) = mpsc::channel();
    let (release, released) = mpsc::channel();
    let released = Mutex::new(released);
    thread::scope(|scope| -> Result<(), Box<dyn Error>> {
        let first = scope.spawn(|| {
            scheduler.run(&first, one, &cancellation, |value, _| {
                started.send(*value)?;
                released
                    .lock()
                    .map_err(|_| "release channel unavailable")?
                    .recv_timeout(Duration::from_secs(5))?;
                Ok::<_, Box<dyn Error + Send + Sync>>(*value)
            })
        });
        assert_eq!(active.recv_timeout(Duration::from_secs(5))?, 11);
        let second = scope.spawn(|| {
            scheduler.run(&second, one, &cancellation, |value, _| {
                started.send(*value).is_ok()
            })
        });
        assert!(matches!(
            active.recv_timeout(Duration::from_millis(100)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        release.send(())?;
        assert_eq!(active.recv_timeout(Duration::from_secs(5))?, 22);
        let first = first.join().map_err(|_| "first scheduler panicked")??;
        assert!(matches!(
            first.as_slice(),
            [ScheduledOutcome::Finished(Ok(11))]
        ));
        assert_eq!(
            second.join().map_err(|_| "second scheduler panicked")??,
            [ScheduledOutcome::Finished(true)]
        );
        Ok(())
    })
}

#[test]
fn separate_devices_run_concurrently_and_results_retain_plan_order() -> Result<(), Box<dyn Error>> {
    let first = device();
    let second = Sha256Digest::hash_content(b"second qualified synthetic device");
    let two = NonZeroUsize::new(2).ok_or("fixture limit")?;
    let scheduler = AcquisitionScheduler::new(two, two, BTreeSet::from([first, second]));
    let (unblock, wait) = mpsc::channel();
    let wait = Mutex::new(wait);
    let result = scheduler.run(
        &[job(1, first), job(2, second)],
        two,
        &CancellationToken::default(),
        |input, _| {
            if *input == 1 {
                wait.lock()
                    .is_ok_and(|wait| wait.recv_timeout(Duration::from_secs(5)).is_ok())
                    .then_some(*input)
            } else {
                unblock.send(()).is_ok().then_some(*input)
            }
        },
    )?;
    assert_eq!(
        result,
        [
            ScheduledOutcome::Finished(Some(1)),
            ScheduledOutcome::Finished(Some(2))
        ]
    );
    Ok(())
}

#[test]
fn refusal_cancellation_and_supervisor_failure_account_for_every_position()
-> Result<(), Box<dyn Error>> {
    let one = NonZeroUsize::MIN;
    let two = NonZeroUsize::new(2).ok_or("fixture limit")?;
    let cancellation = CancellationToken::default();
    let scheduler = AcquisitionScheduler::new(one, two, BTreeSet::from([device()]));
    let jobs = [job(1, device()), job(2, device()), job(3, device())];
    let ran_refused = AtomicBool::new(false);
    let refused = |_: &i32, _: &CancellationToken| ran_refused.store(true, Ordering::Relaxed);
    assert_eq!(
        scheduler.run(&jobs, one, &cancellation, refused),
        Err(ScheduleError::QueueFull)
    );
    assert_eq!(
        scheduler.run(&jobs[..1], two, &cancellation, refused),
        Err(ScheduleError::Concurrency)
    );
    let foreign = [job(1, Sha256Digest::hash_content(b"unknown resource"))];
    assert_eq!(
        scheduler.run(&foreign, one, &cancellation, refused),
        Err(ScheduleError::ResourceUnavailable)
    );
    let result = scheduler.run(&jobs[..2], one, &cancellation, |value, token| {
        let already_cancelled = CancellationToken::default();
        already_cancelled.cancel();
        assert_eq!(
            scheduler.run(&jobs[..2], one, &already_cancelled, refused),
            Err(ScheduleError::QueueFull)
        );
        token.cancel();
        *value
    })?;
    assert_eq!(
        result,
        [
            ScheduledOutcome::Finished(1),
            ScheduledOutcome::CancelledBeforeStart
        ]
    );
    assert!(!ran_refused.load(Ordering::Relaxed));
    let cancellation = CancellationToken::default();
    let result = scheduler.run(&jobs[..2], one, &cancellation, |_, _| -> () {
        std::panic::resume_unwind(Box::new("synthetic supervisor failure"))
    })?;
    assert_eq!(
        result,
        [
            ScheduledOutcome::SupervisorPanicked,
            ScheduledOutcome::SupervisorUnavailable
        ]
    );
    assert_eq!(
        scheduler.run(&jobs[..1], one, &CancellationToken::default(), |_, _| ()),
        Err(ScheduleError::SupervisorUnavailable)
    );
    Ok(())
}
