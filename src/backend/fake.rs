//! Deterministic in-memory backend used by the automated tests.

use std::collections::VecDeque;
use std::time::Duration;

use super::{BackendError, BackendEvent, PlaybackBackend};
use crate::track::TrackSource;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FakeCommand {
    Load { token: u64, source: TrackSource },
    Play,
    Pause,
    Stop,
    Seek(Duration),
    Volume(u8),
}

#[derive(Debug, Default)]
pub struct FakeBackend {
    pub commands: Vec<FakeCommand>,
    pub events: VecDeque<BackendEvent>,
    pub position: Duration,
    pub duration: Option<Duration>,
    pub volume: u8,
    /// When set, every command fails with this message.
    pub fail_with: Option<String>,
    /// Every `prefetch` hint received, oldest first.
    pub prefetched: Vec<Vec<TrackSource>>,
    /// Every source passed to `forget`.
    pub forgotten: Vec<TrackSource>,
    /// What `used_prefetched_source` reports.
    pub used_prefetched: bool,
}

impl FakeBackend {
    pub fn new() -> Self {
        Self {
            volume: 70,
            ..Self::default()
        }
    }

    pub fn push_event(&mut self, event: BackendEvent) {
        self.events.push_back(event);
    }

    pub fn emit_started(&mut self, token: u64) {
        self.push_event(BackendEvent::Started { token });
    }

    pub fn emit_loaded(&mut self, token: u64, duration: Option<Duration>) {
        self.push_event(BackendEvent::Loaded { token, duration });
    }

    pub fn emit_buffering(&mut self, token: u64, active: bool) {
        self.push_event(BackendEvent::Buffering { token, active });
    }

    pub fn emit_ended(&mut self, token: u64) {
        self.push_event(BackendEvent::Ended { token });
    }

    pub fn emit_error(&mut self, token: u64, message: impl Into<String>) {
        self.push_event(BackendEvent::Error {
            token,
            message: message.into(),
        });
    }

    pub fn take_commands(&mut self) -> Vec<FakeCommand> {
        std::mem::take(&mut self.commands)
    }

    pub fn last_command(&self) -> Option<&FakeCommand> {
        self.commands.last()
    }

    fn check(&self) -> Result<(), BackendError> {
        match &self.fail_with {
            Some(message) => Err(BackendError::new(message.clone())),
            None => Ok(()),
        }
    }
}

impl PlaybackBackend for FakeBackend {
    fn load(&mut self, token: u64, source: &TrackSource) -> Result<(), BackendError> {
        self.check()?;
        self.commands.push(FakeCommand::Load {
            token,
            source: source.clone(),
        });
        self.position = Duration::ZERO;
        self.duration = None;
        Ok(())
    }

    fn play(&mut self) -> Result<(), BackendError> {
        self.check()?;
        self.commands.push(FakeCommand::Play);
        Ok(())
    }

    fn pause(&mut self) -> Result<(), BackendError> {
        self.check()?;
        self.commands.push(FakeCommand::Pause);
        Ok(())
    }

    fn stop(&mut self) -> Result<(), BackendError> {
        self.check()?;
        self.commands.push(FakeCommand::Stop);
        self.position = Duration::ZERO;
        Ok(())
    }

    fn seek(&mut self, position: Duration) -> Result<(), BackendError> {
        self.check()?;
        self.commands.push(FakeCommand::Seek(position));
        self.position = position;
        Ok(())
    }

    fn set_volume(&mut self, volume: u8) -> Result<(), BackendError> {
        self.check()?;
        self.commands.push(FakeCommand::Volume(volume));
        self.volume = volume;
        Ok(())
    }

    fn poll(&mut self) -> Vec<BackendEvent> {
        self.events.drain(..).collect()
    }

    fn position(&self) -> Duration {
        self.position
    }

    fn duration(&self) -> Option<Duration> {
        self.duration
    }

    fn name(&self) -> &str {
        "fake"
    }

    fn prefetch(&mut self, upcoming: &[TrackSource]) {
        self.prefetched.push(upcoming.to_vec());
    }

    fn used_prefetched_source(&self) -> bool {
        self.used_prefetched
    }

    fn forget(&mut self, source: &TrackSource) {
        self.forgotten.push(source.clone());
    }
}
