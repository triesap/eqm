//! Bounded scheduling and exclusive resource ownership among one host owner's plans.

use crate::CancellationToken;
use eqm_domain::Sha256Digest;
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fmt::{self, Display, Formatter};
use std::num::NonZeroUsize;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

/// One approved invocation and its canonical operator-selected resource identities.
pub struct ScheduledJob<T> {
    /// Resources held exclusively until the invocation has returned and cleaned up.
    pub resources: BTreeSet<Sha256Digest>,
    /// Inputs passed to the trusted invocation supervisor.
    pub input: T,
}

/// Result for one input position in an admitted plan.
#[derive(Debug, Eq, PartialEq)]
pub enum ScheduledOutcome<T> {
    /// The supervisor returned its terminal result.
    Finished(T),
    /// Cancellation won before any worker was invoked for this position.
    CancelledBeforeStart,
    /// The supervisor closed admission before this position started.
    SupervisorUnavailable,
    /// The trusted supervisor panicked while owning this position.
    SupervisorPanicked,
}

/// An entire plan was refused before any invocation was dispatched.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScheduleError {
    /// The plan's requested concurrency exceeds independent host authority.
    Concurrency,
    /// The host has insufficient remaining queue capacity for the plan.
    QueueFull,
    /// At least one requested resource is outside the host authority.
    ResourceUnavailable,
    /// The scheduler has closed admission.
    SupervisorUnavailable,
}

impl Display for ScheduleError {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Concurrency => "acquisition plan exceeds host concurrency authority",
            Self::QueueFull => "acquisition queue cannot admit the entire plan",
            Self::ResourceUnavailable => "acquisition resource is not authorized on this host",
            Self::SupervisorUnavailable => "acquisition supervisor has closed admission",
        })
    }
}

impl Error for ScheduleError {}

#[derive(Default)]
struct State {
    queued: usize,
    active: usize,
    leased: BTreeSet<Sha256Digest>,
    closed: bool,
    next_plan: usize,
    plans: BTreeMap<usize, CancellationToken>,
}

/// Shared scheduler for the acquisition plans owned by one host supervisor.
/// Resource identities come from the independent host configuration. All plans
/// using a resource under the same supervisor must share this instance.
pub struct AcquisitionScheduler {
    maximum_active: NonZeroUsize,
    maximum_queued: NonZeroUsize,
    approved_resources: BTreeSet<Sha256Digest>,
    state: Mutex<State>,
    changed: Condvar,
}

impl AcquisitionScheduler {
    /// Configures explicit host limits and canonical resource identities.
    #[must_use]
    pub fn new(
        maximum_active: NonZeroUsize,
        maximum_queued: NonZeroUsize,
        approved_resources: BTreeSet<Sha256Digest>,
    ) -> Self {
        Self {
            maximum_active,
            maximum_queued,
            approved_resources,
            state: Mutex::new(State::default()),
            changed: Condvar::new(),
        }
    }

    /// Admits the whole ordered plan and joins every worker before returning.
    /// The trusted supervisor must observe the supplied cancellation token and
    /// retain process ownership until cleanup is complete. Results follow input
    /// order, including positions that cancellation prevented from starting.
    pub fn run<T: Sync, R: Send>(
        &self,
        jobs: &[ScheduledJob<T>],
        plan_concurrency: NonZeroUsize,
        cancellation: &CancellationToken,
        supervise: impl Fn(&T, &CancellationToken) -> R + Sync,
    ) -> Result<Vec<ScheduledOutcome<R>>, ScheduleError> {
        if plan_concurrency > self.maximum_active {
            return Err(ScheduleError::Concurrency);
        }
        if jobs.len() > self.maximum_queued.get() {
            return Err(ScheduleError::QueueFull);
        }
        if jobs
            .iter()
            .any(|job| !job.resources.is_subset(&self.approved_resources))
        {
            return Err(ScheduleError::ResourceUnavailable);
        }
        let plan = {
            let mut state = self.lock_state();
            if state.closed {
                return Err(ScheduleError::SupervisorUnavailable);
            }
            if jobs.len() > self.maximum_queued.get() - state.queued {
                return Err(ScheduleError::QueueFull);
            }
            if jobs.is_empty() {
                return Ok(Vec::new());
            }
            let id = state.next_plan;
            state.next_plan = id
                .checked_add(1)
                .ok_or(ScheduleError::SupervisorUnavailable)?;
            state.plans.insert(id, cancellation.clone());
            state.queued += jobs.len();
            id
        };
        let reservation = Reservation {
            scheduler: self,
            plan,
            remaining: AtomicUsize::new(jobs.len()),
        };
        let next = AtomicUsize::new(0);
        let worker = || {
            let mut outcomes = Vec::new();
            loop {
                let position = next.fetch_add(1, Ordering::Relaxed);
                let Some(job) = jobs.get(position) else { break };
                let outcome = match reservation.acquire(&job.resources, cancellation) {
                    Ok(Some(_lease)) if !cancellation.is_cancelled() => {
                        match catch_unwind(AssertUnwindSafe(|| supervise(&job.input, cancellation)))
                        {
                            Ok(result) => ScheduledOutcome::Finished(result),
                            Err(_) => {
                                self.close_admission(&mut self.lock_state());
                                ScheduledOutcome::SupervisorPanicked
                            }
                        }
                    }
                    Ok(_) => ScheduledOutcome::CancelledBeforeStart,
                    Err(()) => ScheduledOutcome::SupervisorUnavailable,
                };
                outcomes.push((position, outcome));
            }
            outcomes
        };
        let mut results = thread::scope(|scope| {
            let mut peers = Vec::new();
            for _ in 1..plan_concurrency.get().min(jobs.len()) {
                let Ok(handle) = thread::Builder::new().spawn_scoped(scope, worker) else {
                    break;
                };
                peers.push(handle);
            }
            let mut outcomes = worker();
            for peer in peers {
                match peer.join() {
                    Ok(results) => outcomes.extend(results),
                    Err(panic) => std::panic::resume_unwind(panic),
                }
            }
            outcomes
        });
        results.sort_unstable_by_key(|(position, _)| *position);
        Ok(results.into_iter().map(|(_, outcome)| outcome).collect())
    }

    fn lock_state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Closes admission, cancels every owned plan and waits for worker cleanup.
    /// The host owner calls this outside any running invocation callback.
    pub fn shutdown(&self) {
        let mut state = self.lock_state();
        self.close_admission(&mut state);
        while !state.plans.is_empty() {
            state = self
                .changed
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn close_admission(&self, state: &mut State) {
        state.closed = true;
        for token in state.plans.values() {
            token.cancel();
        }
        self.changed.notify_all();
    }
}

struct Reservation<'a> {
    scheduler: &'a AcquisitionScheduler,
    plan: usize,
    remaining: AtomicUsize,
}

impl Reservation<'_> {
    fn acquire<'a>(
        &'a self,
        resources: &'a BTreeSet<Sha256Digest>,
        cancellation: &CancellationToken,
    ) -> Result<Option<Lease<'a>>, ()> {
        let mut state = self.scheduler.lock_state();
        while !state.closed && !cancellation.is_cancelled() {
            if state.active < self.scheduler.maximum_active.get()
                && resources.is_disjoint(&state.leased)
            {
                state.queued -= 1;
                self.remaining.fetch_sub(1, Ordering::Relaxed);
                state.active += 1;
                state.leased.extend(resources);
                return Ok(Some(Lease {
                    scheduler: self.scheduler,
                    resources,
                }));
            }
            // A token may be cancelled independently of a lease release.
            (state, _) = self
                .scheduler
                .changed
                .wait_timeout(state, Duration::from_millis(10))
                .unwrap_or_else(PoisonError::into_inner);
        }
        state.queued -= 1;
        self.remaining.fetch_sub(1, Ordering::Relaxed);
        if state.closed { Err(()) } else { Ok(None) }
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        let mut state = self.scheduler.lock_state();
        state.queued -= *self.remaining.get_mut();
        state.plans.remove(&self.plan);
        self.scheduler.changed.notify_all();
    }
}

struct Lease<'a> {
    scheduler: &'a AcquisitionScheduler,
    resources: &'a BTreeSet<Sha256Digest>,
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        let mut state = self.scheduler.lock_state();
        state.active -= 1;
        for resource in self.resources {
            state.leased.remove(resource);
        }
        self.scheduler.changed.notify_all();
    }
}
