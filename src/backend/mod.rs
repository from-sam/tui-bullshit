//! Playback backends.
//!
//! `Player` owns the state machine and talks to a backend through this trait.
//! The real implementation is mpv over JSON IPC; tests use an in-memory fake.

use std::fmt;
use std::time::Duration;

use crate::track::TrackSource;

pub mod fake;
#[cfg(unix)]
pub mod mpv;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendEvent {
    /// The source opened and its duration is known (when the backend can tell).
    Loaded {
        token: u64,
        duration: Option<Duration>,
    },
    /// Audio has actually started.
    Started { token: u64 },
    /// The backend is waiting for data (`active`) or has enough again.
    Buffering { token: u64, active: bool },
    /// Natural end of the source. Never sent for a user-requested stop.
    Ended { token: u64 },
    /// The source failed to open or decode.
    Error { token: u64, message: String },
}

impl BackendEvent {
    pub fn token(&self) -> u64 {
        match self {
            BackendEvent::Loaded { token, .. }
            | BackendEvent::Started { token }
            | BackendEvent::Buffering { token, .. }
            | BackendEvent::Ended { token }
            | BackendEvent::Error { token, .. } => *token,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendError(pub String);

impl BackendError {
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for BackendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BackendError {}

/// A backend accepts commands and reports asynchronous events.
///
/// `token` is chosen by `Player` for every load. Events carry the token they
/// belong to so a late event from a stopped or replaced track can be ignored.
pub trait PlaybackBackend {
    fn load(&mut self, token: u64, source: &TrackSource) -> Result<(), BackendError>;
    fn play(&mut self) -> Result<(), BackendError>;
    fn pause(&mut self) -> Result<(), BackendError>;
    fn stop(&mut self) -> Result<(), BackendError>;
    fn seek(&mut self, position: Duration) -> Result<(), BackendError>;
    fn set_volume(&mut self, volume: u8) -> Result<(), BackendError>;

    /// Non-blocking drain of events since the last call.
    fn poll(&mut self) -> Vec<BackendEvent>;
    fn position(&self) -> Duration;
    fn duration(&self) -> Option<Duration>;

    /// Short name shown in the UI (for example `mpv`).
    fn name(&self) -> &str;

    /// Hint that these sources, in order, will probably be loaded next, so the
    /// backend can get them ready. The default does nothing.
    fn prefetch(&mut self, upcoming: &[TrackSource]) {
        let _ = upcoming;
    }

    /// Whether the most recent `load` used a prefetched stream rather than
    /// letting the player resolve the track itself.
    fn used_prefetched_source(&self) -> bool {
        false
    }

    /// Drops anything prefetched for `source` (it failed to play), so the next
    /// `load` resolves it from scratch. The default does nothing.
    fn forget(&mut self, source: &TrackSource) {
        let _ = source;
    }
}
