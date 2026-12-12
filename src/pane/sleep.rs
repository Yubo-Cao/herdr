//! Only the server thread changes sleep state or submits input. Timers and
//! blocking workers collect observations and have no authority to signal a PID.
use std::cell::RefCell;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, Notify, Semaphore};
use tokio::task::AbortHandle;

use crate::events::AppEvent;
use crate::layout::PaneId;
use crate::platform::{FrozenPaneProcesses, PaneCpuSample, PaneProcessTree};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SleepPolicy {
    pub(crate) agent: String,
    pub(crate) after: Duration,
    pub(crate) pageout: bool,
    pub(crate) automatic: bool,
}

#[derive(Debug)]
pub(crate) struct CpuObservation {
    started: Instant,
    finished: Instant,
    sample: Option<PaneCpuSample>,
}

struct IdleWindow<S> {
    baseline: Option<(Instant, S)>,
    reset_at: Instant,
}

impl<S: Eq> IdleWindow<S> {
    fn new(reset_at: Instant) -> Self {
        Self {
            baseline: None,
            reset_at,
        }
    }

    fn reset(&mut self, now: Instant) {
        self.baseline = None;
        self.reset_at = now;
    }

    fn observe(&mut self, started: Instant, finished: Instant, sample: S, after: Duration) -> bool {
        if started < self.reset_at {
            return false;
        }
        if let Some((since, previous)) = &self.baseline {
            if previous == &sample {
                return started.saturating_duration_since(*since) >= after;
            }
        }
        self.baseline = Some((finished, sample));
        false
    }
}

struct Pending {
    ticket: u64,
    task: AbortHandle,
    baseline: bool,
}

struct State {
    policy: Option<SleepPolicy>,
    window: IdleWindow<PaneCpuSample>,
    pending: Option<Pending>,
    frozen: Option<FrozenPaneProcesses>,
}

/// Park the detector while its entire source process tree is stopped.
#[derive(Default)]
pub(super) struct DetectorPause {
    paused: AtomicBool,
    resumed: Notify,
}

impl DetectorPause {
    pub(super) async fn wait_while_paused(&self) {
        while self.paused.load(Ordering::Acquire) {
            self.resumed.notified().await;
        }
    }

    fn resume(&self) {
        self.paused.store(false, Ordering::Release);
        // One detector per runtime. notify_one retains the permit if a wake
        // lands between the load above and registration of the waiter.
        self.resumed.notify_one();
    }
}

/// Kept on the runtime, separate from the client-visible TerminalState.
pub(crate) struct PaneSleep {
    pane: PaneId,
    tree: Option<Arc<PaneProcessTree>>,
    events: mpsc::Sender<AppEvent>,
    pub(super) detector_pause: Arc<DetectorPause>,
    input_epoch: Arc<AtomicU64>,
    state: RefCell<State>,
}

impl PaneSleep {
    pub(super) fn new(
        pane: PaneId,
        tree: Option<PaneProcessTree>,
        events: mpsc::Sender<AppEvent>,
    ) -> Self {
        Self {
            pane,
            tree: tree.map(Arc::new),
            events,
            detector_pause: Arc::default(),
            input_epoch: Arc::default(),
            state: RefCell::new(State {
                policy: None,
                window: IdleWindow::new(Instant::now()),
                pending: None,
                frozen: None,
            }),
        }
    }

    pub(crate) fn sleeping(&self) -> bool {
        self.state.borrow().frozen.is_some()
    }

    fn cancel_sample(state: &mut State) {
        if let Some(pending) = state.pending.take() {
            pending.task.abort();
        }
    }

    pub(crate) fn configure(&self, policy: Option<SleepPolicy>) -> io::Result<()> {
        let mut state = self.state.borrow_mut();
        if state.policy == policy {
            return Ok(());
        }
        self.resume(&mut state)?;
        Self::cancel_sample(&mut state);
        state.policy = policy;
        state.window.reset(Instant::now());
        self.schedule(&mut state, Duration::ZERO);
        Ok(())
    }

    // Each eligible pane samples at the endpoints of the configured window.
    // Identity or counter changes at the second endpoint start a new window.
    fn schedule(&self, state: &mut State, delay: Duration) {
        let Some(tree) = self.tree.as_ref().filter(|_| state.policy.is_some()) else {
            return;
        };
        static NEXT_TICKET: AtomicU64 = AtomicU64::new(0);
        // A handoff or config reload can arm many panes simultaneously.
        static SAMPLERS: Semaphore = Semaphore::const_new(2);
        let ticket = NEXT_TICKET.fetch_add(1, Ordering::Relaxed);
        let events = self.events.clone();
        let pane_id = self.pane;
        let tree = Arc::clone(tree);
        let baseline = state.window.baseline.is_none();
        let input_epoch = self.input_epoch.clone();
        let mut previous = input_epoch.load(Ordering::Relaxed);
        let handle = tokio::spawn(async move {
            loop {
                tokio::time::sleep(delay).await;
                let current = input_epoch.load(Ordering::Relaxed);
                if !baseline || current == previous || delay.is_zero() {
                    break;
                }
                previous = current;
            }
            let Ok(permit) = SAMPLERS.acquire().await else {
                return;
            };
            let observation = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                let started = Instant::now();
                let sample = tree.sample().ok();
                CpuObservation {
                    started,
                    finished: Instant::now(),
                    sample,
                }
            })
            .await;
            if let Ok(observation) = observation {
                let _ = events
                    .send(AppEvent::PaneCpuSampled {
                        pane_id,
                        ticket,
                        observation,
                    })
                    .await;
            }
        });
        state.pending = Some(Pending {
            ticket,
            task: handle.abort_handle(),
            baseline,
        });
    }

    fn freeze(&self, state: &mut State, expected: &PaneCpuSample, pageout: bool) -> io::Result<()> {
        let tree = self.tree.as_ref().ok_or_else(unsupported)?;
        self.detector_pause.paused.store(true, Ordering::Release);
        match tree.freeze(expected, pageout) {
            Ok(frozen) => {
                state.frozen = Some(frozen);
                Self::cancel_sample(state);
                state.window.baseline = None;
                Ok(())
            }
            Err(err) => {
                self.detector_pause.resume();
                Err(err)
            }
        }
    }

    pub(crate) fn observed(
        &self,
        ticket: u64,
        observation: CpuObservation,
        input_drained: impl FnOnce() -> bool,
    ) {
        let mut state = self.state.borrow_mut();
        if state
            .pending
            .as_ref()
            .is_none_or(|pending| pending.ticket != ticket)
        {
            return; // This result belonged to a replaced runtime, policy, or timer.
        }
        state.pending = None;
        let Some(policy) = state.policy.clone() else {
            return;
        };
        let Some(sample) = observation.sample else {
            state.window.baseline = None;
            self.schedule(&mut state, policy.after.min(Duration::from_secs(5)));
            return;
        };
        let ready = state.window.observe(
            observation.started,
            observation.finished,
            sample.clone(),
            policy.after,
        );
        if ready {
            if !policy.automatic {
                return; // Manual request revalidates the baseline at the point of STOP.
            }
            if input_drained() && self.freeze(&mut state, &sample, policy.pageout).is_ok() {
                return;
            }
            state.window.baseline = None;
        }
        let delay = if state.window.baseline.is_some() {
            policy.after
        } else {
            Duration::from_secs(1)
        };
        self.schedule(&mut state, delay);
    }

    pub(crate) fn sleep_now(
        &self,
        policy: SleepPolicy,
        input_drained: impl FnOnce() -> bool,
    ) -> io::Result<()> {
        self.tree.as_ref().ok_or_else(unsupported)?;
        if self.sleeping() {
            return Ok(());
        }
        self.configure(Some(policy.clone()))?;
        let mut state = self.state.borrow_mut();
        let Some((since, baseline)) = &state.window.baseline else {
            return Err(observing());
        };
        if since.elapsed() < policy.after {
            return Err(observing());
        }
        if !input_drained() {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "pane has outstanding PTY input",
            ));
        }
        let expected = baseline.clone();
        if let Err(err) = self.freeze(&mut state, &expected, policy.pageout) {
            state.window.baseline = None;
            Self::cancel_sample(&mut state);
            self.schedule(&mut state, Duration::ZERO);
            return Err(err);
        }
        Ok(())
    }

    pub(crate) fn wake(&self) -> io::Result<()> {
        let mut state = self.state.borrow_mut();
        self.resume(&mut state)?;
        if let Some(policy) = state.policy.as_ref() {
            let debounce = (policy.after / 4).min(Duration::from_secs(5));
            self.input_epoch.fetch_add(1, Ordering::Relaxed);
            state.window.reset(Instant::now());
            // A pending baseline sample checks reset_at before acceptance. Key repeat
            // can reuse that timer rather than spawning one worker per input byte.
            if state.pending.as_ref().is_none_or(|p| !p.baseline) {
                Self::cancel_sample(&mut state);
                self.schedule(&mut state, debounce);
            }
        }
        Ok(())
    }

    fn resume(&self, state: &mut State) -> io::Result<()> {
        let Some(frozen) = state.frozen.as_mut() else {
            return Ok(());
        };
        frozen.wake()?;
        state.frozen = None;
        self.detector_pause.resume();
        // Input and client focus can wake directly through a runtime reference.
        // Reconcile from the live runtime to tolerate a stale event after respawn.
        let event = AppEvent::PaneSleepChanged { pane_id: self.pane };
        if let Err(mpsc::error::TrySendError::Full(event)) = self.events.try_send(event) {
            let events = self.events.clone();
            tokio::spawn(async move {
                let _ = events.send(event).await;
            });
        }
        Ok(())
    }
}

impl Drop for PaneSleep {
    fn drop(&mut self) {
        Self::cancel_sample(self.state.get_mut());
        // FrozenPaneProcesses resumes any remaining processes on drop.
    }
}

fn observing() -> io::Error {
    io::Error::new(
        io::ErrorKind::WouldBlock,
        "observing pane CPU activity; retry after sleep_after seconds of continuous idle",
    )
}

fn unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "pane sleep requires a verified Linux PTY session and pidfd support",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_or_membership_changes_restart_the_entire_window() {
        let start = Instant::now();
        let after = Duration::from_secs(90);
        let mut window = IdleWindow::new(start);
        let mut observe = |offset, sample| {
            let now = start + Duration::from_secs(offset);
            window.observe(now, now, sample, after)
        };
        assert!(!observe(0, vec![(1, 0)]));
        assert!(!observe(40, vec![(1, 0)]));
        assert!(!observe(90, vec![(1, 1)]));
        assert!(!observe(180, vec![(1, 1), (2, 0)]));
        assert!(!observe(269, vec![(1, 1), (2, 0)]));
        assert!(observe(270, vec![(1, 1), (2, 0)]));
    }

    #[test]
    fn input_or_loss_of_idle_authority_invalidates_even_an_in_flight_sample() {
        let start = Instant::now();
        let after = Duration::from_secs(30);
        let mut window = IdleWindow::new(start);
        assert!(!window.observe(start, start, 2, after));
        let reset = start + after;
        window.reset(reset);
        assert!(!window.observe(start, reset, 2, after));
        assert!(window.baseline.is_none());
        assert!(!window.observe(reset, reset, 2, after));
        assert!(window.observe(reset + after, reset + after, 2, after));
    }

    #[test]
    fn starts_counting_only_after_baseline_collection_finishes() {
        let start = Instant::now();
        let after = Duration::from_secs(4);
        let mut window = IdleWindow::new(start);
        assert!(!window.observe(start, start + after, 4, after));
        assert!(!window.observe(start + after, start + after * 2, 4, after));
        assert!(window.observe(start + after * 2, start + after * 2, 4, after));
    }
}
