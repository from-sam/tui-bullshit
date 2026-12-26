//! Playback state machine.
//!
//! All policy lives here, away from the terminal and away from mpv. The backend
//! receives commands and reports events; tests drive the same code with a fake.

use std::time::Duration;

use crate::backend::{BackendError, BackendEvent, PlaybackBackend};
use crate::queue::Queue;
use crate::track::{Track, TrackInfo};

/// Pressing previous this far into a track restarts it instead of going back.
pub const PREVIOUS_RESTART_AFTER: Duration = Duration::from_secs(3);
pub const SEEK_STEP_SECS: i64 = 5;
pub const VOLUME_STEP: u8 = 5;
/// Most upcoming tracks that are prefetched at once.
pub const MAX_PREFETCH: usize = 5;
/// Tracks prefetched ahead of the current one unless configured otherwise.
pub const DEFAULT_PREFETCH: usize = 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlaybackState {
    /// Nothing has been selected yet.
    Idle,
    /// A source was handed to the backend and is opening.
    Loading,
    /// Playback wants to run but the backend is waiting for data.
    Buffering,
    Playing,
    Paused,
    /// Stopped by the user; the track is still selected.
    Stopped,
    /// The queue ran out. The last track stays visible.
    Ended,
    /// The backend could not open or decode the source.
    Error(String),
}

impl PlaybackState {
    pub fn label(&self) -> &str {
        match self {
            PlaybackState::Idle => "Idle",
            PlaybackState::Loading => "Loading",
            PlaybackState::Buffering => "Buffering",
            PlaybackState::Playing => "Playing",
            PlaybackState::Paused => "Paused",
            PlaybackState::Stopped => "Stopped",
            PlaybackState::Ended => "Ended",
            PlaybackState::Error(_) => "Error",
        }
    }

    pub fn is_active(&self) -> bool {
        matches!(
            self,
            PlaybackState::Loading
                | PlaybackState::Buffering
                | PlaybackState::Playing
                | PlaybackState::Paused
        )
    }

    pub fn is_playing(&self) -> bool {
        matches!(self, PlaybackState::Playing)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Repeat {
    #[default]
    Off,
    All,
    One,
}

pub struct Player<B: PlaybackBackend> {
    backend: B,
    queue: Queue,
    state: PlaybackState,
    current: Option<Track>,
    token: u64,
    position: Duration,
    /// Counts successful seeks so MPRIS can announce even short jumps.
    seek_count: u64,
    duration: Option<Duration>,
    volume: u8,
    muted: bool,
    auto_advance: bool,
    last_error: Option<String>,
    prefetch_ahead: usize,
    /// True once the current track has been retried without its prefetched
    /// stream, so a genuinely broken track is not reloaded forever.
    retried_fresh: bool,
    repeat: Repeat,
}

impl<B: PlaybackBackend> Player<B> {
    pub fn new(backend: B, tracks: Vec<Track>, volume: u8) -> Self {
        Self {
            backend,
            queue: Queue::new(tracks),
            state: PlaybackState::Idle,
            current: None,
            token: 0,
            position: Duration::ZERO,
            seek_count: 0,
            duration: None,
            volume: volume.min(100),
            muted: false,
            auto_advance: true,
            last_error: None,
            prefetch_ahead: DEFAULT_PREFETCH,
            retried_fresh: false,
            repeat: Repeat::Off,
        }
    }

    // -- Read-only state -------------------------------------------------

    pub fn backend(&self) -> &B {
        &self.backend
    }

    pub fn backend_mut(&mut self) -> &mut B {
        &mut self.backend
    }

    pub fn queue(&self) -> &Queue {
        &self.queue
    }

    pub fn queue_mut(&mut self) -> &mut Queue {
        &mut self.queue
    }

    pub fn state(&self) -> &PlaybackState {
        &self.state
    }

    pub fn current(&self) -> Option<&Track> {
        self.current.as_ref()
    }

    pub fn position(&self) -> Duration {
        self.position
    }

    /// Incremented by every successful seek (including relative seeks).
    pub fn seek_count(&self) -> u64 {
        self.seek_count
    }

    pub fn duration(&self) -> Option<Duration> {
        self.duration
    }

    pub fn volume(&self) -> u8 {
        self.volume
    }

    pub fn muted(&self) -> bool {
        self.muted
    }

    pub fn effective_volume(&self) -> u8 {
        if self.muted {
            0
        } else {
            self.volume
        }
    }

    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    pub fn auto_advance(&self) -> bool {
        self.auto_advance
    }

    pub fn set_auto_advance(&mut self, enabled: bool) {
        self.auto_advance = enabled;
    }

    pub fn repeat(&self) -> Repeat {
        self.repeat
    }

    /// Off → all → one → off.
    pub fn cycle_repeat(&mut self) -> bool {
        self.repeat = match self.repeat {
            Repeat::Off => Repeat::All,
            Repeat::All => Repeat::One,
            Repeat::One => Repeat::Off,
        };
        self.refresh_if_active();
        true
    }

    /// Sets the repeat mode directly. Returns true when it changed.
    pub fn set_repeat(&mut self, repeat: Repeat) -> bool {
        if self.repeat == repeat {
            return false;
        }
        self.repeat = repeat;
        self.refresh_if_active();
        true
    }

    pub fn toggle_shuffle(&mut self) -> bool {
        let on = !self.queue.shuffled();
        self.queue.set_shuffle(on);
        self.refresh_if_active();
        true
    }

    /// Turns shuffle on or off directly. Returns true when it changed.
    pub fn set_shuffle(&mut self, on: bool) -> bool {
        if self.queue.shuffled() == on {
            return false;
        }
        self.queue.set_shuffle(on);
        self.refresh_if_active();
        true
    }

    /// Swaps in a new queue and plays the chosen entry of it.
    pub fn replace_and_play(&mut self, tracks: Vec<Track>, index: usize) -> bool {
        self.queue.replace(tracks);
        match self.queue.start_at(index) {
            Some(index) => self.play_index(index),
            None => false,
        }
    }

    fn refresh_if_active(&mut self) {
        if self.state.is_active() {
            self.refresh_prefetch();
        }
    }

    /// How many upcoming tracks are prefetched (0 turns prefetching off).
    pub fn prefetch_ahead(&self) -> usize {
        self.prefetch_ahead
    }

    pub fn set_prefetch_ahead(&mut self, count: usize) {
        self.prefetch_ahead = count.min(MAX_PREFETCH);
    }

    /// Tells the backend which queued tracks will probably play next. Called
    /// when a track starts and when the queue grows while something plays.
    pub fn refresh_prefetch(&mut self) {
        if self.prefetch_ahead == 0 {
            return;
        }
        let upcoming: Vec<crate::track::TrackSource> = match (self.repeat, self.queue.current()) {
            (Repeat::One, Some(track)) => vec![track.source.clone()],
            (repeat, _) => {
                let wrapped = if repeat == Repeat::All {
                    self.queue.tracks()
                } else {
                    &[]
                };
                self.queue
                    .upcoming(self.prefetch_ahead)
                    .iter()
                    .chain(wrapped)
                    .take(self.prefetch_ahead)
                    .map(|track| track.source.clone())
                    .collect()
            }
        };
        self.backend.prefetch(&upcoming);
    }

    /// Token of the currently loaded source. Events with any other token are stale.
    pub fn token(&self) -> u64 {
        self.token
    }

    pub fn progress_ratio(&self) -> f64 {
        match self.duration {
            Some(duration) if !duration.is_zero() => {
                (self.position.as_secs_f64() / duration.as_secs_f64()).clamp(0.0, 1.0)
            }
            _ => 0.0,
        }
    }

    /// Applies looked-up metadata to the queue and the current track.
    pub fn apply_details(&mut self, video_id: &str, info: &TrackInfo) {
        self.queue.apply_details(video_id, info);
        if let Some(current) = self.current.as_mut() {
            if current.source.video_id() == video_id {
                current.apply(info);
                if self.duration.is_none() {
                    self.duration = info.duration;
                }
            }
        }
    }

    /// Replaces a track's cover, in the queue and on the current track.
    pub fn set_art(&mut self, video_id: &str, url: &str) {
        self.queue.set_art(video_id, url);
        if let Some(current) = self.current.as_mut() {
            if current.source.video_id() == video_id {
                current.art = Some(url.to_string());
            }
        }
    }

    // -- Transport -------------------------------------------------------

    /// Selects and loads an entry from the queue. Returns false for a bad index.
    pub fn play_index(&mut self, index: usize) -> bool {
        if !self.queue.set_current(index) {
            return false;
        }
        let Some(track) = self.queue.current().cloned() else {
            return false;
        };
        self.start_track(track);
        true
    }

    /// Plays, resumes, or reloads depending on the current state.
    pub fn play(&mut self) -> bool {
        match self.state.clone() {
            PlaybackState::Idle => {
                if let Some(track) = self.current.clone() {
                    self.start_track(track);
                    true
                } else if self.queue.is_empty() {
                    false
                } else {
                    self.play_index(self.queue.current_index().unwrap_or(0))
                }
            }
            PlaybackState::Loading => false,
            PlaybackState::Playing | PlaybackState::Buffering => false,
            PlaybackState::Paused => self.resume(),
            PlaybackState::Stopped | PlaybackState::Ended | PlaybackState::Error(_) => {
                if let Some(track) = self.current.clone() {
                    self.start_track(track);
                    true
                } else if self.queue.is_empty() {
                    false
                } else {
                    self.play_index(self.queue.current_index().unwrap_or(0))
                }
            }
        }
    }

    /// Pauses playback. No-op unless a track is actually playing or buffering.
    pub fn pause(&mut self) -> bool {
        if !matches!(
            self.state,
            PlaybackState::Playing | PlaybackState::Buffering
        ) {
            return false;
        }
        match self.backend.pause() {
            Ok(()) => {
                self.state = PlaybackState::Paused;
            }
            Err(error) => self.fail(error),
        }
        true
    }

    pub fn resume(&mut self) -> bool {
        if !matches!(self.state, PlaybackState::Paused) {
            return false;
        }
        match self.backend.play() {
            Ok(()) => {
                self.state = PlaybackState::Playing;
            }
            Err(error) => self.fail(error),
        }
        true
    }

    pub fn toggle_pause(&mut self) -> bool {
        match self.state {
            PlaybackState::Playing | PlaybackState::Buffering => self.pause(),
            PlaybackState::Paused => self.resume(),
            PlaybackState::Loading => false,
            _ => self.play(),
        }
    }

    /// Stops audio but keeps the selected track. Stale backend events are dropped.
    pub fn stop(&mut self) -> bool {
        if matches!(self.state, PlaybackState::Idle) && self.current.is_none() {
            return false;
        }
        self.token = self.token.wrapping_add(1);
        match self.backend.stop() {
            Ok(()) => {
                self.state = PlaybackState::Stopped;
                self.position = Duration::ZERO;
            }
            Err(error) => self.fail(error),
        }
        true
    }

    /// Advances the queue. At the end, stops and reports `Ended`.
    #[allow(clippy::should_implement_trait)] // `next` is the natural transport name.
    pub fn next(&mut self) -> bool {
        if self.queue.is_empty() {
            return false;
        }
        if self.current.is_none() {
            return self.play_index(0);
        }
        match self.queue.advance() {
            Some(index) => self.play_index(index),
            None if self.repeat == Repeat::All => self.play_index(0),
            None => self.finish_queue(),
        }
    }

    /// Restarts the current track if we are more than three seconds in; otherwise
    /// goes to the previous entry. At the first entry, restarts it.
    pub fn previous(&mut self) -> bool {
        if self.queue.is_empty() {
            return false;
        }
        let active = self.state.is_active();
        if active && self.position > PREVIOUS_RESTART_AFTER {
            return self.seek_to(Duration::ZERO);
        }
        match self.queue.rewind() {
            Some(index) => self.play_index(index),
            None if active => self.seek_to(Duration::ZERO),
            None => {
                let index = self.queue.current_index().unwrap_or(0);
                self.play_index(index)
            }
        }
    }

    // -- Seeking and volume ---------------------------------------------

    pub fn seek_to(&mut self, position: Duration) -> bool {
        if !matches!(
            self.state,
            PlaybackState::Playing | PlaybackState::Paused | PlaybackState::Buffering
        ) {
            return false;
        }
        let position = match self.duration {
            Some(duration) if !duration.is_zero() => position.min(duration),
            _ => position,
        };
        match self.backend.seek(position) {
            Ok(()) => {
                self.position = position;
                self.seek_count = self.seek_count.wrapping_add(1);
                true
            }
            Err(error) => {
                self.fail(error);
                true
            }
        }
    }

    pub fn seek_relative(&mut self, delta_secs: i64) -> bool {
        if !matches!(
            self.state,
            PlaybackState::Playing | PlaybackState::Paused | PlaybackState::Buffering
        ) {
            return false;
        }
        let current_ms = self.position.as_millis() as i128;
        let target_ms = (current_ms + delta_secs as i128 * 1000).max(0);
        self.seek_to(Duration::from_millis(target_ms as u64))
    }

    pub fn set_volume(&mut self, volume: u8) -> bool {
        self.volume = volume.min(100);
        self.apply_volume()
    }

    pub fn change_volume(&mut self, delta: i16) -> bool {
        let volume = (self.volume as i16 + delta).clamp(0, 100) as u8;
        self.set_volume(volume)
    }

    pub fn toggle_mute(&mut self) -> bool {
        self.muted = !self.muted;
        self.apply_volume()
    }

    /// Sets mute directly. Returns true when it changed.
    pub fn set_muted(&mut self, muted: bool) -> bool {
        if self.muted == muted {
            return false;
        }
        self.muted = muted;
        self.apply_volume();
        true
    }

    fn apply_volume(&mut self) -> bool {
        match self.backend.set_volume(self.effective_volume()) {
            Ok(()) => true,
            Err(error) => {
                self.fail(error);
                true
            }
        }
    }

    /// Reloads the selected track after an error.
    pub fn retry(&mut self) -> bool {
        if let Some(track) = self.current.clone() {
            self.start_track(track);
            true
        } else if self.queue.is_empty() {
            false
        } else {
            self.play_index(self.queue.current_index().unwrap_or(0))
        }
    }

    // -- Backend events --------------------------------------------------

    /// Drains backend events and refreshes the playback clock.
    pub fn poll(&mut self) -> bool {
        self.poll_detailed().0
    }

    /// Like [`poll`](Self::poll), also reporting whether anything besides the
    /// continuously advancing playback clock changed. Rendering can wait for
    /// its animation interval for clock-only updates.
    pub(crate) fn poll_detailed(&mut self) -> (bool, bool) {
        let mut changed = false;
        let mut visual = false;
        for event in self.backend.poll() {
            let event_changed = self.handle_event(event);
            changed |= event_changed;
            visual |= event_changed;
        }

        if matches!(
            self.state,
            PlaybackState::Playing | PlaybackState::Paused | PlaybackState::Buffering
        ) {
            let position = self.backend.position();
            if position != self.position {
                self.position = position;
                changed = true;
            }
            if let Some(duration) = self.backend.duration() {
                if !duration.is_zero() && self.duration != Some(duration) {
                    self.duration = Some(duration);
                    changed = true;
                    visual = true;
                }
            }
        }
        (changed, visual)
    }

    pub fn handle_event(&mut self, event: BackendEvent) -> bool {
        if event.token() != self.token {
            return false;
        }
        match event {
            BackendEvent::Loaded { duration, .. } => match duration {
                Some(duration) if !duration.is_zero() => {
                    self.duration = Some(duration);
                    true
                }
                _ => false,
            },
            BackendEvent::Started { .. } => match self.state {
                PlaybackState::Loading | PlaybackState::Buffering => {
                    self.state = PlaybackState::Playing;
                    // Audio is flowing, so resolving the next streams no longer
                    // competes with this track's own start-up.
                    self.refresh_prefetch();
                    true
                }
                _ => false,
            },
            BackendEvent::Buffering { active, .. } => match (active, self.state.clone()) {
                (true, PlaybackState::Playing | PlaybackState::Loading) => {
                    self.state = PlaybackState::Buffering;
                    true
                }
                (false, PlaybackState::Buffering) => {
                    self.state = PlaybackState::Playing;
                    true
                }
                _ => false,
            },
            BackendEvent::Ended { .. } => {
                if matches!(
                    self.state,
                    PlaybackState::Playing | PlaybackState::Paused | PlaybackState::Buffering
                ) {
                    self.on_track_ended();
                    true
                } else {
                    false
                }
            }
            BackendEvent::Error { message, .. } => {
                if !self.retry_without_prefetch() {
                    self.fail(BackendError::new(message));
                }
                true
            }
        }
    }

    /// Stop audio without changing the visible state. Used on shutdown.
    pub fn shutdown(&mut self) {
        let _ = self.backend.stop();
    }

    // -- Internals -------------------------------------------------------

    fn start_track(&mut self, track: Track) {
        self.retried_fresh = false;
        self.load_track(track);
    }

    /// A prefetched stream URL can be stale or refused. When one fails, reload
    /// the track once and let the backend resolve it the normal way. Returns
    /// false when there is nothing to retry.
    fn retry_without_prefetch(&mut self) -> bool {
        if self.retried_fresh || !self.backend.used_prefetched_source() {
            return false;
        }
        let Some(track) = self.current.clone() else {
            return false;
        };
        self.retried_fresh = true;
        self.backend.forget(&track.source);
        self.load_track(track);
        true
    }

    fn load_track(&mut self, track: Track) {
        self.token = self.token.wrapping_add(1);
        self.state = PlaybackState::Loading;
        self.duration = track.duration;
        self.position = Duration::ZERO;
        self.last_error = None;
        self.current = Some(track.clone());

        if let Err(error) = self.backend.load(self.token, &track.source) {
            self.fail(error);
        }
    }

    fn finish_queue(&mut self) -> bool {
        self.token = self.token.wrapping_add(1);
        self.position = self.duration.unwrap_or(self.position);
        match self.backend.stop() {
            Ok(()) => self.state = PlaybackState::Ended,
            Err(error) => self.fail(error),
        }
        true
    }

    fn on_track_ended(&mut self) {
        self.position = self.duration.unwrap_or(self.position);
        if self.auto_advance {
            let next = match self.repeat {
                Repeat::One => self.queue.current_index(),
                Repeat::All => self.queue.advance().or(Some(0)),
                Repeat::Off => self.queue.advance(),
            };
            if let Some(index) = next {
                self.play_index(index);
                return;
            }
        }
        // Invalidate duplicates and any late EOF from the finished source.
        self.token = self.token.wrapping_add(1);
        self.state = PlaybackState::Ended;
    }

    fn fail(&mut self, error: BackendError) {
        self.last_error = Some(error.0.clone());
        self.state = PlaybackState::Error(error.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::fake::{FakeBackend, FakeCommand};
    use crate::track::TrackSource;

    fn tracks(count: usize) -> Vec<Track> {
        (0..count)
            .map(|index| {
                Track::new(
                    format!("Track {index}"),
                    "Test Artist",
                    TrackSource::youtube_music(format!("{index:0>11}")),
                )
                .with_duration(Duration::from_secs(60))
            })
            .collect()
    }

    fn player(count: usize) -> Player<FakeBackend> {
        Player::new(FakeBackend::new(), tracks(count), 70)
    }

    fn playing_player(count: usize) -> Player<FakeBackend> {
        let mut player = player(count);
        assert!(player.play());
        let token = player.token();
        player.backend_mut().emit_started(token);
        assert!(player.poll());
        assert_eq!(player.state(), &PlaybackState::Playing);
        player
    }

    fn set_position(player: &mut Player<FakeBackend>, seconds: u64) {
        player.backend_mut().position = Duration::from_secs(seconds);
        player.poll();
    }

    fn finish_track(player: &mut Player<FakeBackend>) {
        let token = player.token();
        player.backend_mut().emit_started(token);
        player.poll();
        player.handle_event(BackendEvent::Ended { token });
    }

    #[test]
    fn repeat_one_replays_and_repeat_all_wraps() {
        let mut player = playing_player(2);
        player.cycle_repeat();
        player.cycle_repeat();
        assert_eq!(player.repeat(), Repeat::One);
        finish_track(&mut player);
        assert_eq!(player.queue().current_index(), Some(0));
        assert_eq!(player.state(), &PlaybackState::Loading);

        player.cycle_repeat();
        player.cycle_repeat();
        assert_eq!(player.repeat(), Repeat::All);
        player.play_index(1);
        finish_track(&mut player);
        assert_eq!(player.queue().current_index(), Some(0));
    }

    #[test]
    fn starts_idle_and_loads_the_first_track() {
        let mut player = player(2);
        assert_eq!(player.state(), &PlaybackState::Idle);
        assert!(player.current().is_none());

        assert!(player.play());
        assert_eq!(player.state(), &PlaybackState::Loading);
        assert_eq!(player.current().unwrap().title, "Track 0");
        assert_eq!(
            player.backend().last_command(),
            Some(&FakeCommand::Load {
                token: 1,
                source: TrackSource::youtube_music("00000000000")
            })
        );

        player.backend_mut().emit_started(1);
        assert!(player.poll());
        assert_eq!(player.state(), &PlaybackState::Playing);
    }

    #[test]
    fn pause_resume_and_toggle() {
        let mut player = playing_player(1);

        assert!(player.pause());
        assert_eq!(player.state(), &PlaybackState::Paused);
        assert_eq!(player.backend().last_command(), Some(&FakeCommand::Pause));

        assert!(player.play());
        assert_eq!(player.state(), &PlaybackState::Playing);
        assert_eq!(player.backend().last_command(), Some(&FakeCommand::Play));

        assert!(player.toggle_pause());
        assert_eq!(player.state(), &PlaybackState::Paused);
        assert!(player.toggle_pause());
        assert_eq!(player.state(), &PlaybackState::Playing);
    }

    #[test]
    fn pause_is_ignored_while_idle_or_loading() {
        let mut player = player(1);
        assert!(!player.pause());
        assert_eq!(player.state(), &PlaybackState::Idle);

        player.play();
        assert!(!player.pause());
        assert_eq!(player.state(), &PlaybackState::Loading);
    }

    #[test]
    fn stop_keeps_the_track_and_ignores_late_events() {
        let mut player = playing_player(1);
        let old_token = player.token();
        set_position(&mut player, 4);

        assert!(player.stop());
        assert_eq!(player.state(), &PlaybackState::Stopped);
        assert_eq!(player.position(), Duration::ZERO);
        assert_eq!(player.current().unwrap().title, "Track 0");

        player.backend_mut().emit_started(old_token);
        player.backend_mut().emit_ended(old_token);
        assert!(!player.poll());
        assert_eq!(player.state(), &PlaybackState::Stopped);
    }

    #[test]
    fn play_from_stopped_reloads_the_current_track() {
        let mut player = playing_player(1);
        player.stop();
        let old_token = player.token();

        assert!(player.play());
        assert_eq!(player.state(), &PlaybackState::Loading);
        assert!(player.token() > old_token);
        assert_eq!(
            player.backend().last_command(),
            Some(&FakeCommand::Load {
                token: player.token(),
                source: TrackSource::youtube_music("00000000000")
            })
        );
    }

    #[test]
    fn next_moves_forward_and_auto_advances_at_the_end_of_a_track() {
        let mut player = playing_player(3);
        assert!(player.next());
        assert_eq!(player.current().unwrap().title, "Track 1");
        assert_eq!(player.state(), &PlaybackState::Loading);

        let token = player.token();
        player.backend_mut().emit_started(token);
        player.poll();
        player.backend_mut().emit_ended(token);
        assert!(player.poll());

        assert_eq!(player.current().unwrap().title, "Track 2");
        assert_eq!(player.state(), &PlaybackState::Loading);
    }

    #[test]
    fn next_on_the_last_track_stops_at_end_of_queue() {
        let mut player = playing_player(1);
        assert!(player.next());
        assert_eq!(player.state(), &PlaybackState::Ended);
        assert_eq!(player.position(), Duration::from_secs(60));
        assert_eq!(player.backend().last_command(), Some(&FakeCommand::Stop));
    }

    #[test]
    fn previous_restarts_a_track_past_the_threshold() {
        let mut player = player(3);
        player.play_index(1);
        let token = player.token();
        player.backend_mut().emit_started(token);
        player.poll();
        set_position(&mut player, 10);

        assert!(player.previous());
        assert_eq!(player.current().unwrap().title, "Track 1");
        assert_eq!(player.position(), Duration::ZERO);
        assert_eq!(
            player.backend().last_command(),
            Some(&FakeCommand::Seek(Duration::ZERO))
        );
    }

    #[test]
    fn previous_goes_back_when_early_in_the_track() {
        let mut player = player(3);
        player.play_index(1);
        let token = player.token();
        player.backend_mut().emit_started(token);
        player.poll();
        set_position(&mut player, 1);

        assert!(player.previous());
        assert_eq!(player.current().unwrap().title, "Track 0");
        assert_eq!(player.state(), &PlaybackState::Loading);
    }

    #[test]
    fn previous_at_the_first_track_restarts_it() {
        let mut player = playing_player(3);
        set_position(&mut player, 1);
        assert!(player.previous());
        assert_eq!(player.current().unwrap().title, "Track 0");
        assert_eq!(
            player.backend().last_command(),
            Some(&FakeCommand::Seek(Duration::ZERO))
        );
    }

    #[test]
    fn seeking_clamps_to_the_track_bounds() {
        let mut player = playing_player(1);
        set_position(&mut player, 2);

        assert!(player.seek_relative(-10));
        assert_eq!(player.position(), Duration::ZERO);
        assert_eq!(
            player.backend().last_command(),
            Some(&FakeCommand::Seek(Duration::ZERO))
        );

        assert!(player.seek_relative(10_000));
        assert_eq!(player.position(), Duration::from_secs(60));
        assert_eq!(
            player.backend().last_command(),
            Some(&FakeCommand::Seek(Duration::from_secs(60)))
        );
    }

    #[test]
    fn seeking_is_ignored_when_nothing_is_active() {
        let mut player = player(1);
        assert!(!player.seek_to(Duration::from_secs(5)));
        assert!(!player.seek_relative(5));
        assert!(player.backend_mut().take_commands().is_empty());
    }

    #[test]
    fn volume_clamps_and_mute_uses_zero() {
        let mut player = player(1);

        assert!(player.set_volume(150));
        assert_eq!(player.volume(), 100);
        assert_eq!(
            player.backend().last_command(),
            Some(&FakeCommand::Volume(100))
        );

        assert!(player.change_volume(-500));
        assert_eq!(player.volume(), 0);
        assert_eq!(
            player.backend().last_command(),
            Some(&FakeCommand::Volume(0))
        );

        assert!(player.set_volume(70));
        assert!(player.toggle_mute());
        assert!(player.muted());
        assert_eq!(player.effective_volume(), 0);
        assert_eq!(
            player.backend().last_command(),
            Some(&FakeCommand::Volume(0))
        );

        assert!(player.toggle_mute());
        assert!(!player.muted());
        assert_eq!(player.effective_volume(), 70);
        assert_eq!(
            player.backend().last_command(),
            Some(&FakeCommand::Volume(70))
        );
    }

    #[test]
    fn exact_setters_report_changes_once() {
        let mut player = playing_player(2);
        assert!(!player.set_repeat(Repeat::Off));
        assert!(player.set_repeat(Repeat::All));
        assert!(!player.set_repeat(Repeat::All));
        assert_eq!(player.repeat(), Repeat::All);

        assert!(!player.set_shuffle(false));
        assert!(player.set_shuffle(true));
        assert!(player.queue().shuffled());
        assert!(!player.set_shuffle(true));
        assert!(player.set_shuffle(false));
        assert!(!player.queue().shuffled());

        assert!(!player.set_muted(false));
        assert!(player.set_muted(true));
        assert_eq!(player.effective_volume(), 0);
        assert!(!player.set_muted(true));
        assert!(player.set_muted(false));
        assert!(!player.set_muted(false));
        assert_eq!(player.effective_volume(), 70);
    }

    #[test]
    fn seek_count_tracks_successful_seeks_only() {
        let mut player = player(1);
        assert_eq!(player.seek_count(), 0);
        assert!(!player.seek_to(Duration::from_secs(5)));
        assert_eq!(player.seek_count(), 0, "nothing is playing");

        let mut player = playing_player(1);
        assert!(player.seek_to(Duration::from_secs(5)));
        assert!(player.seek_relative(5));
        assert_eq!(player.position(), Duration::from_secs(10));
        assert_eq!(player.seek_count(), 2);
        assert!(player.seek_relative(500));
        assert_eq!(
            player.position(),
            Duration::from_secs(60),
            "clamped to duration"
        );
        assert_eq!(player.seek_count(), 3);

        player.backend_mut().fail_with = Some("seek failed".into());
        assert!(player.seek_to(Duration::from_secs(1)));
        assert!(matches!(player.state(), PlaybackState::Error(_)));
        assert_eq!(player.seek_count(), 3, "failed seeks do not count");
    }

    #[test]
    fn buffering_toggles_and_pause_wins() {
        let mut player = playing_player(1);
        let token = player.token();

        player.backend_mut().emit_buffering(token, true);
        player.poll();
        assert_eq!(player.state(), &PlaybackState::Buffering);

        assert!(player.pause());
        assert_eq!(player.state(), &PlaybackState::Paused);

        player.backend_mut().emit_buffering(token, false);
        player.poll();
        assert_eq!(player.state(), &PlaybackState::Paused);

        assert!(player.toggle_pause());
        assert_eq!(player.state(), &PlaybackState::Playing);
    }

    #[test]
    fn buffering_can_resolve_back_to_playing() {
        let mut player = playing_player(1);
        let token = player.token();
        player.backend_mut().emit_buffering(token, true);
        player.poll();
        player.backend_mut().emit_buffering(token, false);
        player.poll();
        assert_eq!(player.state(), &PlaybackState::Playing);
    }

    #[test]
    fn errors_enter_the_error_state_and_retry_reloads() {
        let mut player = playing_player(1);
        let token = player.token();
        player.backend_mut().emit_error(token, "decoder exploded");
        assert!(player.poll());
        assert_eq!(
            player.state(),
            &PlaybackState::Error("decoder exploded".into())
        );
        assert_eq!(player.last_error(), Some("decoder exploded"));

        assert!(player.retry());
        assert_eq!(player.state(), &PlaybackState::Loading);
        assert!(player.token() > token);
        assert_eq!(player.last_error(), None);
    }

    #[test]
    fn starting_a_track_prefetches_the_next_ones_in_queue_order() {
        let mut player = player(5);
        player.set_prefetch_ahead(2);
        assert!(player.play());
        assert!(
            player.backend().prefetched.is_empty(),
            "nothing is prefetched while the track is still loading"
        );
        let token = player.token();
        player.backend_mut().emit_started(token);
        player.poll();
        assert_eq!(
            player.backend().prefetched.last(),
            Some(&vec![
                TrackSource::youtube_music(format!("{:0>11}", 1)),
                TrackSource::youtube_music(format!("{:0>11}", 2)),
            ])
        );
    }

    #[test]
    fn prefetching_can_be_turned_off_and_is_capped() {
        let mut player = player(3);
        player.set_prefetch_ahead(0);
        assert!(player.play());
        let token = player.token();
        player.backend_mut().emit_started(token);
        player.poll();
        assert!(player.backend().prefetched.is_empty());

        player.set_prefetch_ahead(99);
        assert_eq!(player.prefetch_ahead(), MAX_PREFETCH);
    }

    #[test]
    fn the_last_track_has_nothing_to_prefetch() {
        let player = playing_player(1);
        assert_eq!(player.backend().prefetched.last(), Some(&Vec::new()));
    }

    #[test]
    fn a_failed_prefetched_stream_is_retried_once_through_the_backend() {
        let mut player = player(1);
        player.backend_mut().used_prefetched = true;
        assert!(player.play());
        let first = player.token();
        player.backend_mut().emit_error(first, "403 forbidden");
        assert!(player.poll());
        assert_eq!(player.state(), &PlaybackState::Loading);
        assert!(player.token() > first);
        assert_eq!(player.backend().forgotten.len(), 1);
        let loads = player
            .backend()
            .commands
            .iter()
            .filter(|command| matches!(command, FakeCommand::Load { .. }))
            .count();
        assert_eq!(loads, 2);

        // A second failure is real and is reported.
        let second = player.token();
        player.backend_mut().emit_error(second, "403 forbidden");
        player.poll();
        assert_eq!(
            player.state(),
            &PlaybackState::Error("403 forbidden".into())
        );
    }

    #[test]
    fn errors_without_a_prefetched_stream_are_not_retried() {
        let mut player = playing_player(1);
        let token = player.token();
        player.backend_mut().emit_error(token, "boom");
        player.poll();
        assert_eq!(player.state(), &PlaybackState::Error("boom".into()));
        assert!(player.backend().forgotten.is_empty());
    }

    #[test]
    fn command_failures_enter_the_error_state() {
        let mut player = player(1);
        player.backend_mut().fail_with = Some("mpv is not running".into());
        assert!(player.play());
        assert_eq!(
            player.state(),
            &PlaybackState::Error("mpv is not running".into())
        );
    }

    #[test]
    fn stale_events_from_a_replaced_track_are_ignored() {
        let mut player = playing_player(2);
        let old_token = player.token();
        player.next();
        let new_token = player.token();

        player.backend_mut().emit_ended(old_token);
        player.backend_mut().emit_started(old_token);
        assert!(!player.poll());
        assert_eq!(player.state(), &PlaybackState::Loading);
        assert_eq!(player.current().unwrap().title, "Track 1");

        player.backend_mut().emit_started(new_token);
        assert!(player.poll());
        assert_eq!(player.state(), &PlaybackState::Playing);
    }

    #[test]
    fn duplicate_end_events_advance_only_once() {
        let mut player = playing_player(2);
        let token = player.token();
        player.backend_mut().emit_ended(token);
        player.backend_mut().emit_ended(token);
        player.poll();
        assert_eq!(player.current().unwrap().title, "Track 1");
        assert_eq!(player.state(), &PlaybackState::Loading);
    }

    #[test]
    fn end_of_track_is_ignored_while_loading() {
        let mut player = player(1);
        player.play();
        let token = player.token();
        player.backend_mut().emit_ended(token);
        assert!(!player.poll());
        assert_eq!(player.state(), &PlaybackState::Loading);
    }

    #[test]
    fn loaded_event_updates_duration() {
        let mut player = player(1);
        player.play();
        let token = player.token();
        player
            .backend_mut()
            .emit_loaded(token, Some(Duration::from_secs(123)));
        assert!(player.poll());
        assert_eq!(player.duration(), Some(Duration::from_secs(123)));
    }

    #[test]
    fn auto_advance_can_be_disabled() {
        let mut player = playing_player(2);
        player.set_auto_advance(false);
        let token = player.token();
        player.backend_mut().emit_ended(token);
        player.poll();
        assert_eq!(player.state(), &PlaybackState::Ended);
        assert_eq!(player.current().unwrap().title, "Track 0");
    }

    #[test]
    fn empty_queue_controls_are_noops() {
        let mut player = player(0);
        assert!(!player.play());
        assert!(!player.next());
        assert!(!player.previous());
        assert!(!player.stop());
        assert!(!player.retry());
        assert_eq!(player.state(), &PlaybackState::Idle);
    }

    #[test]
    fn play_index_rejects_out_of_range_entries() {
        let mut player = player(2);
        assert!(!player.play_index(2));
        assert_eq!(player.state(), &PlaybackState::Idle);
        assert!(player.backend_mut().take_commands().is_empty());
    }

    #[test]
    fn progress_ratio_is_bounded() {
        let mut player = playing_player(1);
        assert_eq!(player.progress_ratio(), 0.0);
        player.backend_mut().position = Duration::from_secs(30);
        player.poll();
        assert!((player.progress_ratio() - 0.5).abs() < f64::EPSILON);
    }
}
