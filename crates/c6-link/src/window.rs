//! Sizing the data plane's window from what the link actually carries.

use std::time::{Duration, Instant};

/// Least bytes in flight: enough for a chunk and its successor.
pub const MIN_WINDOW: u64 = 512 * 1024;
/// Most bytes in flight, whatever the estimate.
pub const MAX_WINDOW: u64 = 8 * 1024 * 1024;
/// Before any estimate.
pub const INITIAL_WINDOW: u64 = 1024 * 1024;
/// Credit samples closer together than this are merged.
const SAMPLE: Duration = Duration::from_millis(200);

/// Keeps about twice the bandwidth-delay product in flight: enough to fill
/// the link, little enough that the path's queues (shared with the control
/// connection) stay short (docs/control-plane.md §4.3).
///
/// While the window limits the sender, acknowledged bytes arrive at about
/// window/RTT, so the estimate doubles until the link, not the window, sets
/// the rate. Then it settles at twice what the link carries per round trip.
#[derive(Debug)]
pub struct Window {
    rtt: Option<Duration>,
    /// Bytes per second, smoothed.
    rate: Option<f64>,
    last: Option<(Instant, u64)>,
}

impl Default for Window {
    fn default() -> Self {
        Self::new()
    }
}

impl Window {
    pub fn new() -> Self {
        Self { rtt: None, rate: None, last: None }
    }

    /// A round trip measured on the control plane.
    pub fn rtt(&mut self, rtt: Duration) {
        self.rtt = Some(rtt);
    }

    /// The peer has received `acked` bytes in total at `now`.
    pub fn acked(&mut self, now: Instant, acked: u64) {
        match self.last {
            None => self.last = Some((now, acked)),
            Some((then, before)) => {
                let elapsed = now.saturating_duration_since(then);
                if elapsed < SAMPLE {
                    return;
                }
                let sample = acked.saturating_sub(before) as f64 / elapsed.as_secs_f64();
                self.rate = Some(match self.rate {
                    Some(rate) => rate * 0.75 + sample * 0.25,
                    None => sample,
                });
                self.last = Some((now, acked));
            }
        }
    }

    /// The window to use now.
    pub fn bytes(&self) -> u64 {
        match (self.rtt, self.rate) {
            (Some(rtt), Some(rate)) => ((2.0 * rate * rtt.as_secs_f64()) as u64).clamp(MIN_WINDOW, MAX_WINDOW),
            _ => INITIAL_WINDOW,
        }
    }
}
