//! Latency and in-flight counters that `status` reports.

use super::*;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

#[derive(Default)]
pub(super) struct Diagnostics {
    control: VecDeque<(Instant, Duration)>,
    forward: VecDeque<(Instant, Duration)>,
}

#[derive(Clone, Copy)]
pub(crate) struct DiagnosticsSnapshot {
    pub(crate) window_secs: u64,
    pub(crate) max_control_latency_ms: u128,
    pub(crate) max_forward_latency_ms: u128,
}

impl Diagnostics {
    pub(super) fn record_control(&mut self, elapsed: Duration, window: Duration) -> u128 {
        self.control.push_back((Instant::now(), elapsed));
        self.prune(window);
        self.max_control_latency_ms(window)
    }

    fn record_forward(&mut self, elapsed: Duration, window: Duration) -> u128 {
        self.forward.push_back((Instant::now(), elapsed));
        self.prune(window);
        self.max_forward_latency_ms(window)
    }

    pub(super) fn snapshot(&mut self, window: Duration) -> DiagnosticsSnapshot {
        self.prune(window);
        DiagnosticsSnapshot {
            window_secs: window.as_secs(),
            max_control_latency_ms: self.max_control_latency_ms(window),
            max_forward_latency_ms: self.max_forward_latency_ms(window),
        }
    }

    fn prune(&mut self, window: Duration) {
        let now = Instant::now();
        let cutoff = now.checked_sub(window).unwrap_or(now);
        while self
            .control
            .front()
            .map(|(recorded_at, _)| *recorded_at < cutoff)
            == Some(true)
        {
            self.control.pop_front();
        }
        while self
            .forward
            .front()
            .map(|(recorded_at, _)| *recorded_at < cutoff)
            == Some(true)
        {
            self.forward.pop_front();
        }
    }

    fn max_control_latency_ms(&self, window: Duration) -> u128 {
        Self::max_latency_ms(&self.control, window)
    }

    fn max_forward_latency_ms(&self, window: Duration) -> u128 {
        Self::max_latency_ms(&self.forward, window)
    }

    fn max_latency_ms(records: &VecDeque<(Instant, Duration)>, window: Duration) -> u128 {
        let now = Instant::now();
        let cutoff = now.checked_sub(window).unwrap_or(now);
        records
            .iter()
            .filter(|(recorded_at, _)| *recorded_at >= cutoff)
            .map(|(_, elapsed)| elapsed.as_millis())
            .max()
            .unwrap_or(0)
    }
}

pub(super) fn record_forward_diagnostic(
    diagnostics: &Mutex<Diagnostics>,
    session_id: Option<&str>,
    method: &str,
    tool: &str,
    total: Duration,
    in_flight_at_start: usize,
) {
    let max_ms = diagnostics
        .lock()
        .map(|mut diagnostics| diagnostics.record_forward(total, diagnostic_window()))
        .unwrap_or(0);
    if total >= forward_warn_latency() {
        eprintln!(
            "warning: slow forward method={} tool={} session={} total_ms={} in_flight_at_start={in_flight_at_start} max_forward_latency_ms={max_ms}",
            log_escape(method),
            log_escape(tool),
            session_id.unwrap_or(""),
            total.as_millis()
        );
    }
}

pub(crate) struct InFlightGuard {
    counter: Arc<AtomicUsize>,
}

impl InFlightGuard {
    pub(crate) fn enter(counter: &Arc<AtomicUsize>) -> (Self, usize) {
        let count = counter.fetch_add(1, Ordering::SeqCst) + 1;
        (
            Self {
                counter: Arc::clone(counter),
            },
            count,
        )
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::SeqCst);
    }
}
