//! Last.fm scrobbling.
//!
//! Credentials come from `~/.config/ytm-tui/scrobble.conf` (or
//! `$XDG_CONFIG_HOME/ytm-tui/scrobble.conf` / `$YTM_TUI_SCROBBLE_CONFIG`) and
//! environment variables:
//!
//! ```text
//! # scrobble.conf
//! api_key = ...
//! api_secret = ...
//! session_key = ...
//! # optional: enabled = false, api_url = ...
//! ```
//!
//! Environment variables `YTM_TUI_LASTFM_API_KEY`, `YTM_TUI_LASTFM_API_SECRET`,
//! `YTM_TUI_LASTFM_SESSION_KEY` and `YTM_TUI_LASTFM_API_URL` override the file.
//! When the three required values are absent scrobbling is simply disabled.
//!
//! Network requests happen on a background thread. Failed scrobbles stay in a
//! small in-memory queue and are retried after the next track or on shutdown.

use std::collections::{HashMap, VecDeque};
use std::env;
use std::fs;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::backend::PlaybackBackend;
use crate::player::{PlaybackState, Player};

pub const DEFAULT_API_URL: &str = "https://ws.audioscrobbler.com/2.0/";
/// Last.fm ignores tracks shorter than this.
const MIN_TRACK_SECS: u64 = 30;
/// The scrobble threshold never exceeds four minutes.
const MAX_THRESHOLD_SECS: u64 = 240;
/// Upper bound on queued, not-yet-accepted scrobbles.
const MAX_PENDING: usize = 100;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LastFmConfig {
    pub api_key: String,
    pub api_secret: String,
    pub session_key: String,
    pub api_url: String,
}

impl LastFmConfig {
    pub fn new(
        api_key: impl Into<String>,
        api_secret: impl Into<String>,
        session_key: impl Into<String>,
    ) -> Self {
        Self {
            api_key: api_key.into(),
            api_secret: api_secret.into(),
            session_key: session_key.into(),
            api_url: DEFAULT_API_URL.to_string(),
        }
    }

    pub fn with_api_url(mut self, api_url: impl Into<String>) -> Self {
        self.api_url = api_url.into();
        self
    }
}

/// `$YTM_TUI_SCROBBLE_CONFIG`, else `$XDG_CONFIG_HOME/ytm-tui/scrobble.conf`,
/// else `~/.config/ytm-tui/scrobble.conf`.
pub fn config_path() -> Option<PathBuf> {
    if let Some(path) = env::var_os("YTM_TUI_SCROBBLE_CONFIG") {
        return Some(PathBuf::from(path));
    }
    let base = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))?;
    Some(base.join("ytm-tui").join("scrobble.conf"))
}

/// Parses `key = value` lines; blank lines and `#`/`;` comments are ignored.
pub fn parse_config(text: &str) -> Result<HashMap<String, String>, String> {
    let mut values = HashMap::new();
    for (index, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            return Err(format!("line {}: expected `key = value`", index + 1));
        };
        let key = key.trim().to_ascii_lowercase();
        if key.is_empty() {
            return Err(format!("line {}: missing key", index + 1));
        }
        let value = value.trim();
        let value = value
            .strip_prefix('"')
            .and_then(|value| value.strip_suffix('"'))
            .or_else(|| {
                value
                    .strip_prefix('\'')
                    .and_then(|value| value.strip_suffix('\''))
            })
            .unwrap_or(value);
        values.insert(key, value.to_string());
    }
    Ok(values)
}

fn env_nonempty(name: &str) -> Option<String> {
    env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

pub fn load_config() -> Result<Option<LastFmConfig>, String> {
    let mut values = HashMap::new();
    if let Some(path) = config_path() {
        match fs::read_to_string(&path) {
            Ok(text) => values = parse_config(&text)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!("cannot read `{}`: {error}", path.display()));
            }
        }
    }
    for (key, variable) in [
        ("api_key", "YTM_TUI_LASTFM_API_KEY"),
        ("api_secret", "YTM_TUI_LASTFM_API_SECRET"),
        ("session_key", "YTM_TUI_LASTFM_SESSION_KEY"),
        ("api_url", "YTM_TUI_LASTFM_API_URL"),
    ] {
        if let Some(value) = env_nonempty(variable) {
            values.insert(key.to_string(), value);
        }
    }

    if let Some(enabled) = values.get("enabled") {
        if !parse_enabled(enabled) {
            return Ok(None);
        }
    }

    let required = ["api_key", "api_secret", "session_key"];
    let present: Vec<&str> = required
        .iter()
        .copied()
        .filter(|key| values.get(*key).is_some_and(|value| !value.is_empty()))
        .collect();
    if present.is_empty() {
        return Ok(None);
    }
    if present.len() != required.len() {
        let missing: Vec<&str> = required
            .iter()
            .copied()
            .filter(|key| !present.contains(key))
            .collect();
        return Err(format!(
            "incomplete Last.fm configuration: missing {}",
            missing.join(", ")
        ));
    }

    let api_url = values
        .get("api_url")
        .filter(|url| !url.is_empty())
        .cloned()
        .unwrap_or_else(|| DEFAULT_API_URL.to_string());
    Ok(Some(LastFmConfig {
        api_key: values["api_key"].clone(),
        api_secret: values["api_secret"].clone(),
        session_key: values["session_key"].clone(),
        api_url,
    }))
}

fn parse_enabled(value: &str) -> bool {
    !matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "0" | "false" | "no" | "off" | "none" | "disabled"
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NowPlaying {
    pub artist: String,
    pub title: String,
    pub album: Option<String>,
    pub duration: Option<u64>,
}

impl NowPlaying {
    fn from_active(active: &ActivePlay) -> Self {
        Self {
            artist: active.artist.clone(),
            title: active.title.clone(),
            album: active.album.clone(),
            duration: active.duration.map(|duration| duration.as_secs()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scrobble {
    pub artist: String,
    pub title: String,
    pub album: Option<String>,
    pub duration: Option<u64>,
    pub timestamp: u64,
}

/// The Last.fm API request signature: all parameters except `format`,
/// `callback` and `api_sig`, sorted by key, concatenated as `keyvalue` with the
/// shared secret appended, MD5-hex encoded.
pub fn api_signature(params: &[(String, String)], api_secret: &str) -> String {
    let mut pairs: Vec<(&str, &str)> = params
        .iter()
        .filter(|(key, _)| !matches!(key.as_str(), "format" | "callback" | "api_sig"))
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect();
    pairs.sort_by(|left, right| left.0.cmp(right.0));
    let mut input = String::new();
    for (key, value) in pairs {
        input.push_str(key);
        input.push_str(value);
    }
    input.push_str(api_secret);
    format!("{:x}", md5::compute(input))
}

#[derive(Debug)]
struct PostFailure {
    #[allow(dead_code)]
    message: String,
    retryable: bool,
}

enum Command {
    NowPlaying(NowPlaying),
    Scrobble(Scrobble),
    Flush(Sender<()>),
}

/// Handle to the Last.fm worker thread.
pub struct LastFmScrobbler {
    sender: Sender<Command>,
}

impl LastFmScrobbler {
    pub fn start(config: LastFmConfig) -> Self {
        let (sender, receiver) = mpsc::channel();
        let _ = thread::Builder::new()
            .name("ytm-scrobble".to_string())
            .spawn(move || worker(config, receiver));
        Self { sender }
    }

    /// Loads the configuration; `Ok(None)` means scrobbling is not configured.
    pub fn from_env() -> Result<Option<Self>, String> {
        Ok(load_config()?.map(Self::start))
    }

    pub fn now_playing(&self, now_playing: NowPlaying) {
        let _ = self.sender.send(Command::NowPlaying(now_playing));
    }

    pub fn scrobble(&self, scrobble: Scrobble) {
        let _ = self.sender.send(Command::Scrobble(scrobble));
    }

    /// Waits for the worker to process everything queued so far, up to
    /// `timeout`. Returns false if the timeout expired (for example while an
    /// offline request is still timing out).
    pub fn flush(&self, timeout: Duration) -> bool {
        let (ack_sender, ack_receiver) = mpsc::channel();
        if self.sender.send(Command::Flush(ack_sender)).is_err() {
            return false;
        }
        ack_receiver.recv_timeout(timeout).is_ok()
    }
}

fn worker(config: LastFmConfig, receiver: Receiver<Command>) {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(4))
        .timeout(Duration::from_secs(8))
        .build();
    let mut pending: VecDeque<Scrobble> = VecDeque::new();

    while let Ok(command) = receiver.recv() {
        match command {
            Command::NowPlaying(now_playing) => {
                let _ = send_now_playing(&agent, &config, &now_playing);
            }
            Command::Scrobble(scrobble) => {
                if pending.len() >= MAX_PENDING {
                    pending.pop_front();
                }
                pending.push_back(scrobble);
                drain_pending(&agent, &config, &mut pending);
            }
            Command::Flush(ack) => {
                drain_pending(&agent, &config, &mut pending);
                let _ = ack.send(());
            }
        }
    }
}

fn drain_pending(agent: &ureq::Agent, config: &LastFmConfig, pending: &mut VecDeque<Scrobble>) {
    while let Some(entry) = pending.front() {
        match post_scrobble(agent, config, entry) {
            Ok(()) => {
                pending.pop_front();
            }
            Err(failure) if failure.retryable => break,
            Err(_) => {
                // Invalid credentials or a rejected scrobble will never succeed;
                // drop it instead of blocking the queue forever.
                pending.pop_front();
            }
        }
    }
}

fn track_params(
    method: &str,
    config: &LastFmConfig,
    artist: &str,
    title: &str,
    album: Option<&str>,
    duration: Option<u64>,
) -> Vec<(String, String)> {
    let mut params = vec![
        ("method".to_string(), method.to_string()),
        ("api_key".to_string(), config.api_key.clone()),
        ("sk".to_string(), config.session_key.clone()),
        ("artist".to_string(), artist.to_string()),
        ("track".to_string(), title.to_string()),
    ];
    if let Some(album) = album.filter(|album| !album.is_empty()) {
        params.push(("album".to_string(), album.to_string()));
    }
    if let Some(duration) = duration {
        params.push(("duration".to_string(), duration.to_string()));
    }
    params
}

fn send_now_playing(
    agent: &ureq::Agent,
    config: &LastFmConfig,
    now_playing: &NowPlaying,
) -> Result<(), PostFailure> {
    let params = track_params(
        "track.updateNowPlaying",
        config,
        &now_playing.artist,
        &now_playing.title,
        now_playing.album.as_deref(),
        now_playing.duration,
    );
    post_signed(agent, config, &params)
}

fn post_scrobble(
    agent: &ureq::Agent,
    config: &LastFmConfig,
    scrobble: &Scrobble,
) -> Result<(), PostFailure> {
    let mut params = track_params(
        "track.scrobble",
        config,
        &scrobble.artist,
        &scrobble.title,
        scrobble.album.as_deref(),
        scrobble.duration,
    );
    params.push(("timestamp".to_string(), scrobble.timestamp.to_string()));
    post_signed(agent, config, &params)
}

fn post_signed(
    agent: &ureq::Agent,
    config: &LastFmConfig,
    params: &[(String, String)],
) -> Result<(), PostFailure> {
    let signature = api_signature(params, &config.api_secret);
    let mut form: Vec<(&str, &str)> = params
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect();
    form.push(("api_sig", &signature));
    form.push(("format", "json"));

    let response = match agent.post(&config.api_url).send_form(&form) {
        Ok(response) => response,
        Err(ureq::Error::Status(code, response)) => {
            let body = response.into_string().unwrap_or_default();
            let body = body.trim();
            let message = if body.is_empty() {
                format!("Last.fm HTTP {code}")
            } else {
                format!("Last.fm HTTP {code}: {body}")
            };
            return Err(PostFailure {
                message,
                retryable: code == 429 || code >= 500,
            });
        }
        Err(error) => {
            return Err(PostFailure {
                message: error.to_string(),
                retryable: true,
            });
        }
    };

    let body = response.into_string().map_err(|error| PostFailure {
        message: format!("failed to read Last.fm response: {error}"),
        retryable: true,
    })?;
    let json = serde_json::from_str::<serde_json::Value>(&body).map_err(|error| PostFailure {
        message: format!("invalid Last.fm response: {error}"),
        retryable: true,
    })?;
    if let Some(code) = json.get("error").and_then(|value| value.as_i64()) {
        let message = json
            .get("message")
            .and_then(|value| value.as_str())
            .unwrap_or("unknown Last.fm error");
        return Err(PostFailure {
            message: format!("Last.fm error {code}: {message}"),
            // Authentication, malformed requests and invalid sessions are
            // permanent; service-side errors and rate limits are retried.
            retryable: !matches!(code, 4 | 6 | 9 | 10 | 13 | 14 | 26),
        });
    }
    Ok(())
}

/// Event produced by [`ScrobbleTracker`] when playback crosses a milestone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScrobbleEvent {
    NowPlaying(NowPlaying),
    Scrobble(Scrobble),
}

/// Minimum position at which a track counts as played, or `None` when the
/// track is too short to scrobble. Last.fm requires at least 30 seconds and
/// half the track or four minutes, whichever comes first.
pub fn scrobble_threshold(duration: Option<Duration>) -> Option<Duration> {
    let duration = duration?;
    if duration < Duration::from_secs(MIN_TRACK_SECS) {
        return None;
    }
    Some((duration / 2).min(Duration::from_secs(MAX_THRESHOLD_SECS)))
}

#[derive(Debug, Clone)]
struct ActivePlay {
    key: (u64, String),
    title: String,
    artist: String,
    album: Option<String>,
    duration: Option<Duration>,
}

/// Follows the player and emits Last.fm events at the right moments without
/// doing any I/O itself.
#[derive(Debug, Default)]
pub struct ScrobbleTracker {
    active: Option<ActivePlay>,
    metadata_ready: bool,
    started_unix: Option<u64>,
    max_position: Duration,
    now_playing_sent: bool,
    scrobbled: bool,
}

impl ScrobbleTracker {
    /// Feeds the current player state in. `metadata_ready` is false while the
    /// track is still a placeholder with a lookup pending, so notifications
    /// and scrobbles do not use made-up titles/artists.
    pub fn update<B: PlaybackBackend>(
        &mut self,
        player: &Player<B>,
        now: SystemTime,
        metadata_ready: bool,
    ) -> Vec<ScrobbleEvent> {
        let mut events = Vec::new();
        let now_unix = now
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs())
            .unwrap_or(0);
        let current = player.current();
        let same_track = match (current, self.active.as_ref()) {
            (Some(track), Some(active)) => {
                active.key.0 == player.token() && active.key.1 == track.source.video_id()
            }
            (None, None) => true,
            _ => false,
        };

        if !same_track {
            if let Some(scrobble) = self.finish() {
                events.push(ScrobbleEvent::Scrobble(scrobble));
            }
            if let Some(track) = current {
                self.active = Some(ActivePlay {
                    key: (player.token(), track.source.video_id().to_string()),
                    title: track.title.clone(),
                    artist: track.artist.clone(),
                    album: non_empty_album(track.album.as_deref()),
                    duration: player.duration().or(track.duration),
                });
            }
        } else if let (Some(active), Some(track)) = (self.active.as_mut(), current) {
            // Metadata usually arrives once; avoid reallocating on every tick.
            if active.title != track.title {
                active.title.clone_from(&track.title);
            }
            if active.artist != track.artist {
                active.artist.clone_from(&track.artist);
            }
            let album = non_empty_album(track.album.as_deref());
            if active.album != album {
                active.album = album;
            }
            if let Some(duration) = player.duration().or(track.duration) {
                if active.duration != Some(duration) {
                    active.duration = Some(duration);
                }
            }
        }
        self.metadata_ready = metadata_ready;

        let position = player.position();
        if self.active.is_some() {
            // Progress also counts when the track is paused (or buffering) at
            // the moment the threshold is crossed; a later finish() can then
            // scrobble it rather than losing the last tick of playback.
            self.max_position = self.max_position.max(position);
        }
        if player.state() == &PlaybackState::Playing {
            if self.started_unix.is_none() {
                self.started_unix = Some(now_unix.saturating_sub(position.as_secs()));
            }
            if !self.now_playing_sent && self.metadata_ready {
                if let Some(active) = &self.active {
                    self.now_playing_sent = true;
                    events.push(ScrobbleEvent::NowPlaying(NowPlaying::from_active(active)));
                }
            }
        }

        if !self.scrobbled {
            if let Some(scrobble) = self.pending_scrobble() {
                self.scrobbled = true;
                events.push(ScrobbleEvent::Scrobble(scrobble));
            }
        }
        events
    }

    /// Called when playback is about to end: scrobbles the current track if it
    /// crossed the threshold (for example while paused right after it did).
    pub fn finish(&mut self) -> Option<Scrobble> {
        let scrobble = if self.scrobbled {
            None
        } else {
            self.pending_scrobble()
        };
        self.active = None;
        self.metadata_ready = false;
        self.started_unix = None;
        self.max_position = Duration::ZERO;
        self.now_playing_sent = false;
        self.scrobbled = false;
        scrobble
    }

    fn pending_scrobble(&self) -> Option<Scrobble> {
        if self.scrobbled || !self.metadata_ready {
            return None;
        }
        let active = self.active.as_ref()?;
        let threshold = scrobble_threshold(active.duration)?;
        if self.max_position < threshold {
            return None;
        }
        Some(Scrobble {
            artist: active.artist.clone(),
            title: active.title.clone(),
            album: active.album.clone(),
            duration: active.duration.map(|duration| duration.as_secs()),
            timestamp: self.started_unix?,
        })
    }
}

fn non_empty_album(album: Option<&str>) -> Option<String> {
    album
        .map(str::trim)
        .filter(|album| !album.is_empty())
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::fake::FakeBackend;
    use crate::track::{Track, TrackSource};
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn track(title: &str, seconds: u64) -> Track {
        Track::new(title, "Artist", TrackSource::youtube_music("dQw4w9WgXcQ"))
            .with_album("Album")
            .with_duration(Duration::from_secs(seconds))
    }

    fn unix(seconds: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(seconds)
    }

    fn playing_player(seconds: u64) -> Player<FakeBackend> {
        let mut player = Player::new(FakeBackend::new(), vec![track("Song", seconds)], 70);
        assert!(player.play());
        let token = player.token();
        player.backend_mut().emit_started(token);
        player.poll();
        assert_eq!(player.state(), &PlaybackState::Playing);
        player
    }

    fn set_position(player: &mut Player<FakeBackend>, seconds: u64) {
        player.backend_mut().position = Duration::from_secs(seconds);
        player.poll();
    }

    #[test]
    fn thresholds_follow_lastfm_rules() {
        assert_eq!(scrobble_threshold(None), None);
        assert_eq!(scrobble_threshold(Some(Duration::from_secs(29))), None);
        assert_eq!(
            scrobble_threshold(Some(Duration::from_secs(30))),
            Some(Duration::from_secs(15))
        );
        assert_eq!(
            scrobble_threshold(Some(Duration::from_secs(60))),
            Some(Duration::from_secs(30))
        );
        assert_eq!(
            scrobble_threshold(Some(Duration::from_secs(100))),
            Some(Duration::from_secs(50))
        );
        // Half of 10 minutes would be 5 minutes, capped at 4.
        assert_eq!(
            scrobble_threshold(Some(Duration::from_secs(600))),
            Some(Duration::from_secs(240))
        );
    }

    #[test]
    fn signatures_sort_parameters_and_skip_format() {
        let params = vec![
            ("b".to_string(), "2".to_string()),
            ("a".to_string(), "1".to_string()),
            ("format".to_string(), "json".to_string()),
        ];
        assert_eq!(
            api_signature(&params, "secret"),
            "670699129dd49818b5abd9e7c2fd6569"
        );
    }

    #[test]
    fn tracker_announces_then_scrobbles_once() {
        let mut player = playing_player(60);
        let mut tracker = ScrobbleTracker::default();

        let events = tracker.update(&player, unix(1_000), true);
        assert_eq!(
            events,
            vec![ScrobbleEvent::NowPlaying(NowPlaying {
                artist: "Artist".into(),
                title: "Song".into(),
                album: Some("Album".into()),
                duration: Some(60),
            })]
        );

        set_position(&mut player, 29);
        assert!(tracker.update(&player, unix(1_029), true).is_empty());

        set_position(&mut player, 30);
        let events = tracker.update(&player, unix(1_030), true);
        assert_eq!(
            events,
            vec![ScrobbleEvent::Scrobble(Scrobble {
                artist: "Artist".into(),
                title: "Song".into(),
                album: Some("Album".into()),
                duration: Some(60),
                timestamp: 1_000,
            })]
        );

        set_position(&mut player, 45);
        assert!(
            tracker.update(&player, unix(1_045), true).is_empty(),
            "a track is scrobbled only once"
        );
    }

    #[test]
    fn short_tracks_are_never_scrobbled() {
        let mut player = playing_player(20);
        let mut tracker = ScrobbleTracker::default();
        tracker.update(&player, unix(10), true);
        set_position(&mut player, 19);
        assert!(tracker.update(&player, unix(29), true).is_empty());
        assert!(tracker.finish().is_none());
    }

    #[test]
    fn switching_tracks_before_the_threshold_does_not_scrobble() {
        let mut player = Player::new(
            FakeBackend::new(),
            vec![track("One", 60), track("Two", 60)],
            70,
        );
        let mut tracker = ScrobbleTracker::default();
        assert!(player.play());
        let token = player.token();
        player.backend_mut().emit_started(token);
        player.poll();
        tracker.update(&player, unix(100), true);
        set_position(&mut player, 29);
        tracker.update(&player, unix(129), true);

        assert!(player.next());
        let events = tracker.update(&player, unix(130), true);
        assert!(
            events.is_empty(),
            "skipping before half the track must not scrobble"
        );
    }

    #[test]
    fn placeholder_metadata_defers_events_until_it_is_ready() {
        let mut player = playing_player(60);
        let mut tracker = ScrobbleTracker::default();
        assert!(tracker.update(&player, unix(500), false).is_empty());

        set_position(&mut player, 30);
        assert!(
            tracker.update(&player, unix(530), false).is_empty(),
            "placeholder titles are not sent"
        );

        let events = tracker.update(&player, unix(531), true);
        assert_eq!(
            events,
            vec![
                ScrobbleEvent::NowPlaying(NowPlaying {
                    artist: "Artist".into(),
                    title: "Song".into(),
                    album: Some("Album".into()),
                    duration: Some(60),
                }),
                ScrobbleEvent::Scrobble(Scrobble {
                    artist: "Artist".into(),
                    title: "Song".into(),
                    album: Some("Album".into()),
                    duration: Some(60),
                    timestamp: 500,
                }),
            ]
        );
    }

    #[test]
    fn paused_track_can_still_finish_a_pending_scrobble() {
        let mut player = playing_player(60);
        let mut tracker = ScrobbleTracker::default();
        tracker.update(&player, unix(500), false);
        set_position(&mut player, 30);
        tracker.update(&player, unix(530), false);
        assert!(player.pause());
        // Metadata becomes ready after playback paused.
        let events = tracker.update(&player, unix(540), true);
        assert_eq!(
            events,
            vec![ScrobbleEvent::Scrobble(Scrobble {
                artist: "Artist".into(),
                title: "Song".into(),
                album: Some("Album".into()),
                duration: Some(60),
                timestamp: 500,
            })]
        );
    }

    #[test]
    fn progress_reported_after_pausing_still_counts_toward_the_threshold() {
        let mut player = playing_player(60);
        let mut tracker = ScrobbleTracker::default();
        let first = tracker.update(&player, unix(500), true);
        assert_eq!(first.len(), 1, "now playing is announced");

        set_position(&mut player, 31);
        assert!(player.pause());
        let events = tracker.update(&player, unix(531), true);
        assert_eq!(
            events,
            vec![ScrobbleEvent::Scrobble(Scrobble {
                artist: "Artist".into(),
                title: "Song".into(),
                album: Some("Album".into()),
                duration: Some(60),
                timestamp: 500,
            })]
        );
    }

    #[test]
    fn finish_scrobbles_an_eligible_track() {
        let mut player = playing_player(60);
        let mut tracker = ScrobbleTracker::default();
        tracker.update(&player, unix(500), true);
        set_position(&mut player, 30);
        // Simulate the threshold being crossed without another update.
        tracker.max_position = Duration::from_secs(30);
        let scrobble = tracker.finish().unwrap();
        assert_eq!(scrobble.timestamp, 500);
        assert!(tracker.finish().is_none());
    }

    #[test]
    fn config_parser_handles_comments_quotes_and_errors() {
        let parsed = parse_config(
            "# comment\n\
             ; another\n\
             api_key = \"abc\"\n\
             API_SECRET=shh\n\
             session_key = 'sk'\n",
        )
        .unwrap();
        assert_eq!(parsed["api_key"], "abc");
        assert_eq!(parsed["api_secret"], "shh");
        assert_eq!(parsed["session_key"], "sk");
        assert!(parse_config("not a key value line").is_err());
        assert!(parse_config("=value").is_err());
    }

    #[test]
    fn base_config_url_defaults_to_lastfm() {
        let config = LastFmConfig::new("key", "secret", "session");
        assert_eq!(config.api_url, DEFAULT_API_URL);
        assert_eq!(
            config.with_api_url("http://localhost/2.0/").api_url,
            "http://localhost/2.0/"
        );
    }

    fn serve(
        requests: usize,
        statuses: Vec<&'static str>,
    ) -> (String, Receiver<String>, thread::JoinHandle<()>) {
        let responses: Vec<(&'static str, &'static str)> = (0..requests)
            .map(|index| {
                let status = statuses.get(index).copied().unwrap_or("200 OK");
                let body = if status.starts_with("200") {
                    r#"{"ok":1}"#
                } else {
                    r#"{"error":16,"message":"temporary"}"#
                };
                (status, body)
            })
            .collect();
        serve_responses(responses)
    }

    fn serve_responses(
        responses: Vec<(&'static str, &'static str)>,
    ) -> (String, Receiver<String>, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (sender, receiver) = mpsc::channel();
        let handle = thread::spawn(move || {
            for (status, body) in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buffer = Vec::new();
                let mut chunk = [0u8; 1024];
                let mut header_end = None;
                let mut content_length = 0usize;
                loop {
                    let read = stream.read(&mut chunk).unwrap();
                    if read == 0 {
                        break;
                    }
                    buffer.extend_from_slice(&chunk[..read]);
                    if header_end.is_none() {
                        if let Some(position) =
                            buffer.windows(4).position(|window| window == b"\r\n\r\n")
                        {
                            header_end = Some(position + 4);
                            let headers = String::from_utf8_lossy(&buffer[..position]);
                            for line in headers.lines() {
                                if let Some((name, value)) = line.split_once(':') {
                                    if name.eq_ignore_ascii_case("content-length") {
                                        content_length = value.trim().parse().unwrap_or(0);
                                    }
                                }
                            }
                        }
                    }
                    if let Some(end) = header_end {
                        if buffer.len() >= end + content_length {
                            break;
                        }
                    }
                }
                sender
                    .send(String::from_utf8_lossy(&buffer).into_owned())
                    .unwrap();
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });
        (format!("http://{address}/2.0/"), receiver, handle)
    }

    #[test]
    fn worker_signs_and_posts_now_playing_and_scrobbles() {
        let (url, requests, server) = serve(2, vec!["200 OK", "200 OK"]);
        let config = LastFmConfig::new("key", "secret", "session").with_api_url(url);
        let scrobbler = LastFmScrobbler::start(config);

        scrobbler.now_playing(NowPlaying {
            artist: "Artist".into(),
            title: "Song".into(),
            album: Some("Album".into()),
            duration: Some(180),
        });
        scrobbler.scrobble(Scrobble {
            artist: "Artist".into(),
            title: "Song".into(),
            album: Some("Album".into()),
            duration: Some(180),
            timestamp: 12_345,
        });
        assert!(scrobbler.flush(Duration::from_secs(5)));

        let first = requests.recv_timeout(Duration::from_secs(2)).unwrap();
        let second = requests.recv_timeout(Duration::from_secs(2)).unwrap();
        server.join().unwrap();

        let now_playing_signature = api_signature(
            &[
                ("method".into(), "track.updateNowPlaying".into()),
                ("api_key".into(), "key".into()),
                ("sk".into(), "session".into()),
                ("artist".into(), "Artist".into()),
                ("track".into(), "Song".into()),
                ("album".into(), "Album".into()),
                ("duration".into(), "180".into()),
            ],
            "secret",
        );
        assert!(first.contains("method=track.updateNowPlaying"));
        assert!(first.contains("track=Song"));
        assert!(first.contains("artist=Artist"));
        assert!(first.contains("album=Album"));
        assert!(first.contains("duration=180"));
        assert!(first.contains("format=json"));
        assert!(first.contains(&format!("api_sig={now_playing_signature}")));

        let scrobble_signature = api_signature(
            &[
                ("method".into(), "track.scrobble".into()),
                ("api_key".into(), "key".into()),
                ("sk".into(), "session".into()),
                ("artist".into(), "Artist".into()),
                ("track".into(), "Song".into()),
                ("album".into(), "Album".into()),
                ("duration".into(), "180".into()),
                ("timestamp".into(), "12345".into()),
            ],
            "secret",
        );
        assert!(second.contains("method=track.scrobble"));
        assert!(second.contains("timestamp=12345"));
        assert!(second.contains(&format!("api_sig={scrobble_signature}")));
    }

    #[test]
    fn permanent_failures_are_dropped_without_blocking_later_scrobbles() {
        let (url, requests, server) = serve(2, vec!["400 Bad Request", "200 OK"]);
        let config = LastFmConfig::new("key", "secret", "session").with_api_url(url);
        let scrobbler = LastFmScrobbler::start(config);
        let entry = |timestamp| Scrobble {
            artist: "Artist".into(),
            title: "Song".into(),
            album: None,
            duration: Some(180),
            timestamp,
        };
        scrobbler.scrobble(entry(1));
        scrobbler.scrobble(entry(2));
        assert!(scrobbler.flush(Duration::from_secs(5)));
        let first = requests.recv_timeout(Duration::from_secs(2)).unwrap();
        let second = requests.recv_timeout(Duration::from_secs(2)).unwrap();
        server.join().unwrap();
        assert!(first.contains("timestamp=1"));
        assert!(
            second.contains("timestamp=2"),
            "a rejected scrobble must not wedge the queue"
        );
    }

    #[test]
    fn app_ticks_send_now_playing_then_scrobble_and_flush_on_shutdown() {
        use crate::app::App;

        let (url, requests, server) = serve(2, vec!["200 OK", "200 OK"]);
        let config = LastFmConfig::new("key", "secret", "session").with_api_url(url);
        let scrobbler = LastFmScrobbler::start(config);

        let mut player = Player::new(FakeBackend::new(), vec![track("Song", 40)], 70);
        assert!(player.play());
        let token = player.token();
        player.backend_mut().emit_started(token);
        player.backend_mut().duration = Some(Duration::from_secs(40));

        let mut app = App::new(player).with_scrobbler(scrobbler);
        app.tick();
        app.player.backend_mut().position = Duration::from_secs(20);
        app.tick();
        app.shutdown();

        let first = requests.recv_timeout(Duration::from_secs(2)).unwrap();
        let second = requests.recv_timeout(Duration::from_secs(2)).unwrap();
        server.join().unwrap();
        assert!(first.contains("method=track.updateNowPlaying"));
        assert!(first.contains("track=Song"));
        assert!(second.contains("method=track.scrobble"));
        assert!(second.contains("duration=40"));
        assert!(second.contains("timestamp="));
    }

    #[test]
    fn retryable_api_errors_inside_http_200_are_retried() {
        let (url, requests, server) = serve_responses(vec![
            ("200 OK", r#"{"error":16,"message":"temporary"}"#),
            ("200 OK", r#"{"ok":1}"#),
            ("200 OK", r#"{"ok":1}"#),
        ]);
        let config = LastFmConfig::new("key", "secret", "session").with_api_url(url);
        let scrobbler = LastFmScrobbler::start(config);
        let entry = |timestamp| Scrobble {
            artist: "Artist".into(),
            title: "Song".into(),
            album: None,
            duration: Some(180),
            timestamp,
        };
        scrobbler.scrobble(entry(1));
        scrobbler.scrobble(entry(2));
        assert!(scrobbler.flush(Duration::from_secs(5)));
        let first = requests.recv_timeout(Duration::from_secs(2)).unwrap();
        let second = requests.recv_timeout(Duration::from_secs(2)).unwrap();
        let third = requests.recv_timeout(Duration::from_secs(2)).unwrap();
        server.join().unwrap();
        assert!(first.contains("timestamp=1"));
        assert!(second.contains("timestamp=1"));
        assert!(third.contains("timestamp=2"));
    }

    #[test]
    fn failed_scrobbles_are_retried_in_order() {
        // First attempt fails with a retryable server error, then the retry and
        // the next scrobble succeed.
        let (url, requests, server) =
            serve(3, vec!["500 Internal Server Error", "200 OK", "200 OK"]);
        let config = LastFmConfig::new("key", "secret", "session").with_api_url(url);
        let scrobbler = LastFmScrobbler::start(config);
        let entry = |timestamp| Scrobble {
            artist: "Artist".into(),
            title: "Song".into(),
            album: None,
            duration: Some(180),
            timestamp,
        };
        scrobbler.scrobble(entry(1));
        scrobbler.scrobble(entry(2));
        assert!(scrobbler.flush(Duration::from_secs(5)));
        let first = requests.recv_timeout(Duration::from_secs(2)).unwrap();
        let second = requests.recv_timeout(Duration::from_secs(2)).unwrap();
        let third = requests.recv_timeout(Duration::from_secs(2)).unwrap();
        server.join().unwrap();
        assert!(first.contains("timestamp=1"));
        assert!(
            second.contains("timestamp=1"),
            "retry sends the oldest pending scrobble first"
        );
        assert!(third.contains("timestamp=2"));
    }
}
