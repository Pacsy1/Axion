//! Small, dependency-free phase timing summaries for startup and shutdown.
//!
//! Phases are recorded once with a stable name and a bounded formatted line is
//! emitted when the server stops. Missing phases are simply absent, so a failed
//! startup reports only the work it actually performed.

use std::fmt::Write as _;
use std::time::Duration;

/// Maximum number of recorded phases retained in one summary.
pub const MAX_TIMING_PHASES: usize = 16;
/// Maximum length of a formatted summary line.
pub const MAX_SUMMARY_LEN: usize = 512;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PhaseTiming {
    name: &'static str,
    millis: u128,
}

/// Ordered per-phase durations for one server lifetime.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TimingSummary {
    phases: Vec<PhaseTiming>,
}

impl TimingSummary {
    /// Records one completed phase, replacing an earlier sample with the same
    /// name and ignoring phases beyond [`MAX_TIMING_PHASES`].
    pub fn record(&mut self, phase: &'static str, duration: Duration) {
        let millis = duration.as_millis();
        if let Some(existing) = self
            .phases
            .iter_mut()
            .find(|existing| existing.name == phase)
        {
            existing.millis = millis;
            return;
        }
        if self.phases.len() < MAX_TIMING_PHASES {
            self.phases.push(PhaseTiming {
                name: phase,
                millis,
            });
        }
    }

    /// Returns the recorded duration of `phase` in milliseconds.
    pub fn millis(&self, phase: &str) -> Option<u128> {
        self.phases
            .iter()
            .find(|entry| entry.name == phase)
            .map(|entry| entry.millis)
    }

    /// Iterates recorded `(name, milliseconds)` pairs in insertion order.
    pub fn iter(&self) -> impl Iterator<Item = (&'static str, u128)> + '_ {
        self.phases.iter().map(|entry| (entry.name, entry.millis))
    }

    /// Formats a compact `name=Nms` summary line bounded by
    /// [`MAX_SUMMARY_LEN`].
    pub fn line(&self) -> String {
        let mut out = String::with_capacity(64);
        for (index, entry) in self.phases.iter().enumerate() {
            let mut segment = String::with_capacity(32);
            if index > 0 {
                segment.push(' ');
            }
            let _ = write!(segment, "{}={}ms", entry.name, entry.millis);
            if out.len() + segment.len() > MAX_SUMMARY_LEN {
                break;
            }
            out.push_str(&segment);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_updates_and_formats_phases() {
        let mut summary = TimingSummary::default();
        summary.record("config", Duration::from_millis(3));
        summary.record("bind", Duration::from_millis(12));
        assert_eq!(summary.millis("config"), Some(3));
        assert_eq!(summary.line(), "config=3ms bind=12ms");

        summary.record("config", Duration::from_millis(5));
        assert_eq!(summary.line(), "config=5ms bind=12ms");
        assert_eq!(summary.iter().count(), 2);
    }

    #[test]
    fn recording_is_bounded() {
        let names = [
            "p00", "p01", "p02", "p03", "p04", "p05", "p06", "p07", "p08", "p09", "p10", "p11",
            "p12", "p13", "p14", "p15", "p16", "p17", "p18", "p19",
        ];
        let mut summary = TimingSummary::default();
        for (index, name) in names.iter().enumerate() {
            summary.record(name, Duration::from_millis(index as u64));
        }
        assert_eq!(summary.iter().count(), MAX_TIMING_PHASES);
        assert!(summary.line().len() <= MAX_SUMMARY_LEN);
    }
}
