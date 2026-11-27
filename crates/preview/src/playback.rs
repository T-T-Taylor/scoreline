//! Pause/resume state shared between the window (which owns the
//! controls) and the player/audio threads.
//!
//! One atomic flag is enough because pausing freezes the clock: the
//! audio callback stops advancing it, the silent ticker stops ticking,
//! and the frame loop stops waiting on it. Resuming continues from the
//! exact sample/frame the reviewer stopped at, so a report's timestamp
//! and screenshot describe the same instant.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// The live playback switch. Cloning shares the flag.
#[derive(Debug, Clone, Default)]
pub struct Playback {
    paused: Arc<AtomicBool>,
}

impl Playback {
    pub fn new() -> Self {
        Self::default()
    }

    /// True while the preview is frozen.
    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Acquire)
    }

    /// Freezes (or resumes) playback. The audio callback reads this on
    /// every buffer; the player checks it before presenting a frame.
    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Release);
    }

    pub fn pause(&self) {
        self.set_paused(true);
    }

    pub fn resume(&self) {
        self.set_paused(false);
    }

    /// Flips the state and returns the new value.
    pub fn toggle(&self) -> bool {
        let next = !self.is_paused();
        self.set_paused(next);
        next
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clones_share_the_switch() {
        let playback = Playback::new();
        let clone = playback.clone();
        assert!(!clone.is_paused());
        playback.pause();
        assert!(clone.is_paused());
        clone.resume();
        assert!(!playback.is_paused());
    }

    #[test]
    fn toggle_reports_the_new_state() {
        let playback = Playback::new();
        assert!(playback.toggle());
        assert!(playback.is_paused());
        assert!(!playback.toggle());
        assert!(!playback.is_paused());
    }
}
