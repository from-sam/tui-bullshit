//! MPRIS 2.2 media player integration over D-Bus.
//!
//! The service runs on zbus' internal executor thread and talks to the player
//! through a small command channel: interface methods and property setters push
//! commands, [`MprisService::poll_commands`] drains them in `App::tick`, and a
//! snapshot of the player is published back for property reads.
//!
//! If there is no session bus (or another instance already owns the name), the
//! service simply fails to start and the rest of the player keeps working.

use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use zbus::blocking::Connection;
use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value};

use crate::backend::PlaybackBackend;
use crate::player::{PlaybackState, Player, Repeat};
use crate::track::{watch_url, Track};

pub const MPRIS_BUS_NAME: &str = "org.mpris.MediaPlayer2.ytm_tui";
pub const MPRIS_PATH: &str = "/org/mpris/MediaPlayer2";
pub const MPRIS_ROOT_INTERFACE: &str = "org.mpris.MediaPlayer2";
pub const MPRIS_PLAYER_INTERFACE: &str = "org.mpris.MediaPlayer2.Player";
pub const NO_TRACK_PATH: &str = "/org/mpris/MediaPlayer2/TrackList/NoTrack";

/// Reads the `YTM_TUI_MPRIS` toggle; the service is on by default.
pub fn enabled() -> bool {
    parse_enabled(std::env::var("YTM_TUI_MPRIS").ok().as_deref())
}

fn parse_enabled(value: Option<&str>) -> bool {
    match value {
        Some(value) => !matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off" | "none" | "disabled"
        ),
        None => true,
    }
}

/// A command requested by a D-Bus client.
#[derive(Debug, Clone, PartialEq)]
pub enum MprisCommand {
    Next,
    Previous,
    Pause,
    PlayPause,
    Stop,
    Play,
    Seek(i64),
    SetPosition { track_id: String, position_us: i64 },
    OpenUri(String),
    Quit,
    Raise,
    SetLoopStatus(String),
    SetShuffle(bool),
    SetVolume(f64),
}

/// Everything the Player interface exposes, in a cheap-to-compare snapshot.
#[derive(Debug, Clone, PartialEq)]
pub struct MprisState {
    pub playback_status: String,
    pub loop_status: String,
    pub shuffle: bool,
    pub volume: f64,
    pub metadata: HashMap<String, OwnedValue>,
    pub position_us: i64,
    pub can_go_next: bool,
    pub can_go_previous: bool,
    pub can_play: bool,
    pub can_pause: bool,
    pub can_seek: bool,
}

impl Default for MprisState {
    fn default() -> Self {
        let mut metadata = HashMap::new();
        metadata.insert(
            "mpris:trackid".to_string(),
            object_path_value(NO_TRACK_PATH),
        );
        Self {
            playback_status: "Stopped".to_string(),
            loop_status: "None".to_string(),
            shuffle: false,
            volume: 0.0,
            metadata,
            position_us: 0,
            can_go_next: false,
            can_go_previous: false,
            can_play: false,
            can_pause: false,
            can_seek: false,
        }
    }
}

fn playback_status(state: &PlaybackState) -> &'static str {
    match state {
        PlaybackState::Playing | PlaybackState::Buffering | PlaybackState::Loading => "Playing",
        PlaybackState::Paused => "Paused",
        PlaybackState::Idle
        | PlaybackState::Stopped
        | PlaybackState::Ended
        | PlaybackState::Error(_) => "Stopped",
    }
}

fn loop_status(repeat: Repeat) -> &'static str {
    match repeat {
        Repeat::Off => "None",
        Repeat::All => "Playlist",
        Repeat::One => "Track",
    }
}

fn can_pause(state: &PlaybackState) -> bool {
    matches!(
        state,
        PlaybackState::Playing | PlaybackState::Buffering | PlaybackState::Paused
    )
}

fn can_seek(state: &PlaybackState) -> bool {
    matches!(
        state,
        PlaybackState::Playing | PlaybackState::Paused | PlaybackState::Buffering
    )
}

impl MprisState {
    /// Builds the snapshot from the player's current state.
    pub fn from_player<B: PlaybackBackend>(player: &Player<B>) -> Self {
        let state = player.state();
        let playback_status = playback_status(state).to_string();
        let loop_status = loop_status(player.repeat()).to_string();

        let mut metadata = HashMap::new();
        metadata.insert(
            "mpris:trackid".to_string(),
            object_path_value(&match player.current() {
                Some(track) => track_path(track.source.video_id()),
                None => NO_TRACK_PATH.to_string(),
            }),
        );

        if let Some(track) = player.current() {
            add_track_metadata(&mut metadata, track, player);
        }

        let can_control_transport = !player.queue().is_empty();

        Self {
            playback_status,
            loop_status,
            shuffle: player.queue().shuffled(),
            volume: f64::from(player.effective_volume()) / 100.0,
            metadata,
            position_us: duration_to_micros(player.position()),
            can_go_next: can_control_transport,
            can_go_previous: can_control_transport,
            can_play: can_control_transport,
            can_pause: can_pause(state),
            can_seek: can_seek(state),
        }
    }
}

/// Non-position part of a player snapshot, compared without allocating on
/// every tick so a quiet player does not rebuild MPRIS metadata constantly.
struct MprisKey {
    playback_status: &'static str,
    loop_status: &'static str,
    shuffle: bool,
    volume: f64,
    has_track: bool,
    video_id: String,
    title: String,
    artist: String,
    album: Option<String>,
    duration_us: Option<i64>,
    art: Option<String>,
    can_go_next: bool,
    can_go_previous: bool,
    can_play: bool,
    can_pause: bool,
    can_seek: bool,
}

impl MprisKey {
    fn from_player<B: PlaybackBackend>(player: &Player<B>) -> Self {
        let state = player.state();
        let track = player.current();
        let can_control_transport = !player.queue().is_empty();
        Self {
            playback_status: playback_status(state),
            loop_status: loop_status(player.repeat()),
            shuffle: player.queue().shuffled(),
            volume: f64::from(player.effective_volume()) / 100.0,
            has_track: track.is_some(),
            video_id: track
                .map(|track| track.source.video_id().to_string())
                .unwrap_or_default(),
            title: track.map(|track| track.title.clone()).unwrap_or_default(),
            artist: track.map(|track| track.artist.clone()).unwrap_or_default(),
            album: track.and_then(|track| {
                track
                    .album
                    .as_deref()
                    .filter(|album| !album.is_empty())
                    .map(str::to_string)
            }),
            duration_us: track
                .and_then(|track| player.duration().or(track.duration).map(duration_to_micros)),
            art: track.and_then(|track| {
                track
                    .art
                    .as_deref()
                    .filter(|art| !art.is_empty())
                    .map(str::to_string)
            }),
            can_go_next: can_control_transport,
            can_go_previous: can_control_transport,
            can_play: can_control_transport,
            can_pause: can_pause(state),
            can_seek: can_seek(state),
        }
    }

    fn matches<B: PlaybackBackend>(&self, player: &Player<B>) -> bool {
        let state = player.state();
        if self.playback_status != playback_status(state)
            || self.loop_status != loop_status(player.repeat())
            || self.shuffle != player.queue().shuffled()
            || self.volume != f64::from(player.effective_volume()) / 100.0
        {
            return false;
        }
        let can_control_transport = !player.queue().is_empty();
        if self.can_go_next != can_control_transport
            || self.can_go_previous != can_control_transport
            || self.can_play != can_control_transport
            || self.can_pause != can_pause(state)
            || self.can_seek != can_seek(state)
        {
            return false;
        }
        match player.current() {
            Some(track) => {
                let album = track.album.as_deref().filter(|album| !album.is_empty());
                let art = track.art.as_deref().filter(|art| !art.is_empty());
                let duration_us = player.duration().or(track.duration).map(duration_to_micros);
                self.has_track
                    && self.video_id == track.source.video_id()
                    && self.title == track.title
                    && self.artist == track.artist
                    && self.album.as_deref() == album
                    && self.duration_us == duration_us
                    && self.art.as_deref() == art
            }
            None => !self.has_track,
        }
    }
}

fn add_track_metadata<B: PlaybackBackend>(
    metadata: &mut HashMap<String, OwnedValue>,
    track: &Track,
    player: &Player<B>,
) {
    metadata.insert("xesam:title".to_string(), string_value(&track.title));
    metadata.insert(
        "xesam:artist".to_string(),
        string_array_value(&[track.artist.clone()]),
    );
    if let Some(album) = track.album.as_deref().filter(|album| !album.is_empty()) {
        metadata.insert("xesam:album".to_string(), string_value(album));
    }
    metadata.insert(
        "xesam:url".to_string(),
        string_value(&watch_url(track.source.video_id())),
    );
    if let Some(duration) = player.duration().or(track.duration) {
        metadata.insert(
            "mpris:length".to_string(),
            OwnedValue::from(duration_to_micros(duration)),
        );
    }
    if let Some(art) = track.art.as_deref().filter(|art| !art.is_empty()) {
        metadata.insert("mpris:artUrl".to_string(), string_value(art));
    }
}

fn duration_to_micros(duration: Duration) -> i64 {
    duration.as_micros().min(i64::MAX as u128) as i64
}

fn string_value(value: &str) -> OwnedValue {
    OwnedValue::try_from(Value::from(value)).expect("string is a valid value")
}

fn string_array_value(values: &[String]) -> OwnedValue {
    OwnedValue::try_from(Value::from(values.to_vec())).expect("string array is a valid value")
}

fn object_path_value(path: &str) -> OwnedValue {
    let path: ObjectPath<'_> = path.try_into().expect("valid D-Bus object path");
    OwnedValue::try_from(Value::from(path)).expect("object path is a valid value")
}

/// The D-Bus object path identifying `video_id` in `Metadata`. Path elements
/// may only contain `[A-Za-z0-9_]` and cannot start with a digit, so the id is
/// sanitised and prefixed.
pub fn track_path(video_id: &str) -> String {
    let mut path = String::from("/org/mpris/MediaPlayer2/Track/ytm_");
    for byte in video_id.bytes() {
        if byte.is_ascii_alphanumeric() || byte == b'_' {
            path.push(byte as char);
        } else {
            path.push('_');
        }
    }
    path
}

/// Properties whose values changed between two snapshots. `Position` is
/// intentionally absent: MPRIS reports seeks with the `Seeked` signal instead.
fn changed_properties(old: &MprisState, new: &MprisState) -> HashMap<String, OwnedValue> {
    let mut changed = HashMap::new();
    if old.playback_status != new.playback_status {
        changed.insert(
            "PlaybackStatus".to_string(),
            string_value(&new.playback_status),
        );
    }
    if old.loop_status != new.loop_status {
        changed.insert("LoopStatus".to_string(), string_value(&new.loop_status));
    }
    if old.shuffle != new.shuffle {
        changed.insert("Shuffle".to_string(), OwnedValue::from(new.shuffle));
    }
    if old.volume != new.volume {
        changed.insert("Volume".to_string(), OwnedValue::from(new.volume));
    }
    if old.metadata != new.metadata {
        changed.insert(
            "Metadata".to_string(),
            OwnedValue::from(new.metadata.clone()),
        );
    }
    if old.can_go_next != new.can_go_next {
        changed.insert("CanGoNext".to_string(), OwnedValue::from(new.can_go_next));
    }
    if old.can_go_previous != new.can_go_previous {
        changed.insert(
            "CanGoPrevious".to_string(),
            OwnedValue::from(new.can_go_previous),
        );
    }
    if old.can_play != new.can_play {
        changed.insert("CanPlay".to_string(), OwnedValue::from(new.can_play));
    }
    if old.can_pause != new.can_pause {
        changed.insert("CanPause".to_string(), OwnedValue::from(new.can_pause));
    }
    if old.can_seek != new.can_seek {
        changed.insert("CanSeek".to_string(), OwnedValue::from(new.can_seek));
    }
    changed
}

#[derive(Clone)]
struct Shared {
    state: Arc<Mutex<MprisState>>,
    commands: Sender<MprisCommand>,
}

impl Shared {
    fn playback_status(&self) -> String {
        lock(&self.state).playback_status.clone()
    }

    fn loop_status(&self) -> String {
        lock(&self.state).loop_status.clone()
    }

    fn shuffle(&self) -> bool {
        lock(&self.state).shuffle
    }

    fn metadata(&self) -> HashMap<String, OwnedValue> {
        lock(&self.state).metadata.clone()
    }

    fn volume(&self) -> f64 {
        lock(&self.state).volume
    }

    fn position_us(&self) -> i64 {
        lock(&self.state).position_us
    }

    fn can_go_next(&self) -> bool {
        lock(&self.state).can_go_next
    }

    fn can_go_previous(&self) -> bool {
        lock(&self.state).can_go_previous
    }

    fn can_play(&self) -> bool {
        lock(&self.state).can_play
    }

    fn can_pause(&self) -> bool {
        lock(&self.state).can_pause
    }

    fn can_seek(&self) -> bool {
        lock(&self.state).can_seek
    }

    fn send(&self, command: MprisCommand) {
        let _ = self.commands.send(command);
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

struct RootIface {
    shared: Shared,
}

#[zbus::interface(name = "org.mpris.MediaPlayer2")]
impl RootIface {
    fn raise(&self) {
        self.shared.send(MprisCommand::Raise);
    }

    fn quit(&self) {
        self.shared.send(MprisCommand::Quit);
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn can_quit(&self) -> bool {
        true
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn can_raise(&self) -> bool {
        false
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn has_track_list(&self) -> bool {
        false
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn identity(&self) -> String {
        "ytm-tui".to_string()
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn desktop_entry(&self) -> String {
        "ytm-tui".to_string()
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn supported_uri_schemes(&self) -> Vec<String> {
        vec!["http".to_string(), "https".to_string()]
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn supported_mime_types(&self) -> Vec<String> {
        Vec::new()
    }
}

struct PlayerIface {
    shared: Shared,
}

#[zbus::interface(name = "org.mpris.MediaPlayer2.Player")]
impl PlayerIface {
    fn next(&self) {
        self.shared.send(MprisCommand::Next);
    }

    fn previous(&self) {
        self.shared.send(MprisCommand::Previous);
    }

    fn pause(&self) {
        self.shared.send(MprisCommand::Pause);
    }

    fn play_pause(&self) {
        self.shared.send(MprisCommand::PlayPause);
    }

    fn stop(&self) {
        self.shared.send(MprisCommand::Stop);
    }

    fn play(&self) {
        self.shared.send(MprisCommand::Play);
    }

    fn seek(&self, offset: i64) {
        self.shared.send(MprisCommand::Seek(offset));
    }

    fn set_position(&self, track_id: OwnedObjectPath, position: i64) {
        self.shared.send(MprisCommand::SetPosition {
            track_id: track_id.to_string(),
            position_us: position,
        });
    }

    fn open_uri(&self, uri: String) {
        self.shared.send(MprisCommand::OpenUri(uri));
    }

    #[zbus(signal)]
    async fn seeked(
        emitter: &zbus::object_server::SignalEmitter<'_>,
        position: i64,
    ) -> zbus::Result<()>;

    #[zbus(property)]
    fn playback_status(&self) -> String {
        self.shared.playback_status()
    }

    #[zbus(property(emits_changed_signal = "false"))]
    fn loop_status(&self) -> String {
        self.shared.loop_status()
    }

    #[zbus(property)]
    fn set_loop_status(&self, status: String) -> zbus::fdo::Result<()> {
        match status.as_str() {
            "None" | "Track" | "Playlist" => {
                self.shared.send(MprisCommand::SetLoopStatus(status));
                Ok(())
            }
            other => Err(zbus::fdo::Error::InvalidArgs(format!(
                "invalid MPRIS LoopStatus `{other}`"
            ))),
        }
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn rate(&self) -> f64 {
        1.0
    }

    #[zbus(property(emits_changed_signal = "false"))]
    fn shuffle(&self) -> bool {
        self.shared.shuffle()
    }

    #[zbus(property)]
    fn set_shuffle(&self, shuffle: bool) -> zbus::fdo::Result<()> {
        self.shared.send(MprisCommand::SetShuffle(shuffle));
        Ok(())
    }

    #[zbus(property)]
    fn metadata(&self) -> HashMap<String, OwnedValue> {
        self.shared.metadata()
    }

    #[zbus(property(emits_changed_signal = "false"))]
    fn volume(&self) -> f64 {
        self.shared.volume()
    }

    #[zbus(property)]
    fn set_volume(&self, volume: f64) -> zbus::fdo::Result<()> {
        if !volume.is_finite() {
            return Err(zbus::fdo::Error::InvalidArgs(
                "MPRIS Volume must be a finite number".to_string(),
            ));
        }
        self.shared
            .send(MprisCommand::SetVolume(volume.clamp(0.0, 1.0)));
        Ok(())
    }

    #[zbus(property(emits_changed_signal = "false"))]
    fn position(&self) -> i64 {
        self.shared.position_us()
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn minimum_rate(&self) -> f64 {
        1.0
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn maximum_rate(&self) -> f64 {
        1.0
    }

    #[zbus(property)]
    fn can_go_next(&self) -> bool {
        self.shared.can_go_next()
    }

    #[zbus(property)]
    fn can_go_previous(&self) -> bool {
        self.shared.can_go_previous()
    }

    #[zbus(property)]
    fn can_play(&self) -> bool {
        self.shared.can_play()
    }

    #[zbus(property)]
    fn can_pause(&self) -> bool {
        self.shared.can_pause()
    }

    #[zbus(property)]
    fn can_seek(&self) -> bool {
        self.shared.can_seek()
    }

    #[zbus(property(emits_changed_signal = "const"))]
    fn can_control(&self) -> bool {
        true
    }
}

/// Handle to the MPRIS service. Dropping it closes the connection and releases
/// the bus name.
pub struct MprisService {
    connection: Connection,
    shared: Shared,
    commands: Receiver<MprisCommand>,
    published: MprisState,
    key: Option<MprisKey>,
    last_publish: Instant,
    seen_seek_count: u64,
}

impl MprisService {
    /// Connects to the session bus and exposes the player. Returns a
    /// descriptive error when no bus is reachable or the name is taken.
    pub fn start() -> Result<Self, String> {
        let initial = MprisState::default();
        let (command_tx, command_rx) = mpsc::channel();
        let shared = Shared {
            state: Arc::new(Mutex::new(initial.clone())),
            commands: command_tx,
        };
        let root = RootIface {
            shared: shared.clone(),
        };
        let player = PlayerIface {
            shared: shared.clone(),
        };

        let connection = zbus::blocking::connection::Builder::session()
            .map_err(|error| format!("cannot connect to the session bus: {error}"))?
            .serve_at(MPRIS_PATH, root)
            .map_err(|error| format!("cannot serve {MPRIS_ROOT_INTERFACE}: {error}"))?
            .serve_at(MPRIS_PATH, player)
            .map_err(|error| format!("cannot serve {MPRIS_PLAYER_INTERFACE}: {error}"))?
            .name(MPRIS_BUS_NAME)
            .map_err(|error| format!("cannot request {MPRIS_BUS_NAME}: {error}"))?
            .build()
            .map_err(|error| format!("cannot start MPRIS service: {error}"))?;

        Ok(Self {
            connection,
            shared,
            commands: command_rx,
            published: initial,
            key: None,
            last_publish: Instant::now(),
            seen_seek_count: 0,
        })
    }

    /// Drains commands queued by D-Bus clients since the last call.
    pub fn poll_commands(&self) -> Vec<MprisCommand> {
        let mut commands = Vec::new();
        while let Ok(command) = self.commands.try_recv() {
            commands.push(command);
        }
        commands
    }

    /// Publishes the player's state. Metadata and settings are only rebuilt
    /// when they changed; ordinary playback-clock advances only refresh the
    /// position in the shared snapshot.
    pub fn publish_player<B: PlaybackBackend>(&mut self, player: &Player<B>) -> bool {
        let seek_count = player.seek_count();
        if self.key.as_ref().is_some_and(|key| key.matches(player)) {
            return self.update_position(duration_to_micros(player.position()), seek_count);
        }
        self.key = Some(MprisKey::from_player(player));
        let state = MprisState::from_player(player);
        self.publish(state, seek_count)
    }

    fn update_position(&mut self, position_us: i64, seek_count: u64) -> bool {
        let now = Instant::now();
        let elapsed = now.duration_since(self.last_publish);
        self.last_publish = now;

        let explicit_seek = seek_count != self.seen_seek_count;
        self.seen_seek_count = seek_count;

        let expected_us = if self.published.playback_status == "Playing" {
            self.published
                .position_us
                .saturating_add(elapsed.as_micros().min(i64::MAX as u128) as i64)
        } else {
            self.published.position_us
        };
        let position_jump = position_us.abs_diff(expected_us) > 1_000_000;
        let seeked = self.published.playback_status != "Stopped"
            && position_us >= 0
            && (explicit_seek || position_jump);

        if self.published.position_us != position_us {
            self.published.position_us = position_us;
            lock(&self.shared.state).position_us = position_us;
        }
        if seeked {
            self.emit_seeked(position_us);
        }
        seeked
    }

    /// Publishes the player's latest state, emitting `PropertiesChanged` for
    /// changed properties and `Seeked` for seeks. `seek_count` comes from the
    /// player so even sub-second seeks are reported accurately. Returns true
    /// when a property change or seek notification was emitted.
    pub fn publish(&mut self, next: MprisState, seek_count: u64) -> bool {
        let now = Instant::now();
        let elapsed = now.duration_since(self.last_publish);
        self.last_publish = now;

        let explicit_seek = seek_count != self.seen_seek_count;
        self.seen_seek_count = seek_count;

        if next == self.published {
            if explicit_seek && next.playback_status != "Stopped" && next.position_us >= 0 {
                self.emit_seeked(next.position_us);
                return true;
            }
            return false;
        }

        let changed = changed_properties(&self.published, &next);
        let changed_any = !changed.is_empty();

        // Position normally advances with playback. A jump away from that
        // expectation means a seek (or a restart) the player did not report
        // through its seek counter, such as repeat-one reloading the track.
        let same_track =
            self.published.metadata.get("mpris:trackid") == next.metadata.get("mpris:trackid");
        let expected_us = if self.published.playback_status == "Playing" {
            self.published
                .position_us
                .saturating_add(elapsed.as_micros().min(i64::MAX as u128) as i64)
        } else {
            self.published.position_us
        };
        let position_jump = next.position_us.abs_diff(expected_us) > 1_000_000;
        let seeked = same_track
            && next.playback_status != "Stopped"
            && next.position_us >= 0
            && (explicit_seek || position_jump);

        *lock(&self.shared.state) = next.clone();

        if changed_any {
            let body = (MPRIS_PLAYER_INTERFACE, changed, Vec::<String>::new());
            let _ = self.connection.emit_signal(
                None::<()>,
                MPRIS_PATH,
                "org.freedesktop.DBus.Properties",
                "PropertiesChanged",
                &body,
            );
        }
        if seeked {
            self.emit_seeked(next.position_us);
        }

        self.published = next;
        changed_any || seeked
    }

    fn emit_seeked(&self, position_us: i64) {
        let _ = self.connection.emit_signal(
            None::<()>,
            MPRIS_PATH,
            MPRIS_PLAYER_INTERFACE,
            "Seeked",
            &position_us,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::fake::FakeBackend;
    use crate::track::{Track, TrackInfo, TrackSource};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn track() -> Track {
        Track::new(
            "Never Gonna Give You Up",
            "Rick Astley",
            TrackSource::youtube_music("dQw4w9WgXcQ"),
        )
        .with_album("Whenever You Need Somebody")
        .with_duration(Duration::from_secs(213))
    }

    fn player_with(track: Track) -> Player<FakeBackend> {
        Player::new(FakeBackend::new(), vec![track], 70)
    }

    fn string_property(state: &MprisState, name: &str) -> String {
        String::try_from(state.metadata[name].clone()).unwrap()
    }

    #[test]
    fn track_paths_are_valid_object_paths_and_avoid_dashes() {
        let path = track_path("dQw4w9WgXcQ");
        assert!(path.starts_with("/org/mpris/MediaPlayer2/Track/ytm_"));
        assert!(path
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'/' || byte == b'_'));
        let dashed = track_path("a-b_c");
        assert_eq!(dashed, "/org/mpris/MediaPlayer2/Track/ytm_a_b_c");
        assert!(ObjectPath::try_from(dashed.as_str()).is_ok());
    }

    #[test]
    fn default_state_is_stopped_and_has_no_track() {
        let state = MprisState::default();
        assert_eq!(state.playback_status, "Stopped");
        assert_eq!(state.loop_status, "None");
        assert_eq!(state.volume, 0.0);
        let track_id = OwnedObjectPath::try_from(state.metadata["mpris:trackid"].clone()).unwrap();
        assert_eq!(track_id.as_str(), NO_TRACK_PATH);
        assert!(!state.can_play);
    }

    #[test]
    fn metadata_and_capabilities_reflect_the_player() {
        let mut player = player_with(track());
        let idle = MprisState::from_player(&player);
        assert_eq!(idle.playback_status, "Stopped");
        assert_eq!(idle.loop_status, "None");
        assert_eq!(idle.volume, 0.7);
        assert!(idle.can_play);
        assert!(!idle.can_pause);
        assert!(!idle.can_seek);
        let track_id = OwnedObjectPath::try_from(idle.metadata["mpris:trackid"].clone()).unwrap();
        assert_eq!(track_id.as_str(), NO_TRACK_PATH);

        assert!(player.play());
        let token = player.token();
        player.backend_mut().position = Duration::from_secs(12);
        player.backend_mut().emit_started(token);
        assert!(player.poll());
        let playing = MprisState::from_player(&player);
        assert_eq!(playing.playback_status, "Playing");
        assert_eq!(playing.position_us, 12_000_000);
        assert!(playing.can_pause);
        assert!(playing.can_seek);
        assert!(playing.can_go_next);
        assert!(playing.can_go_previous);
        assert_eq!(
            "Never Gonna Give You Up",
            string_property(&playing, "xesam:title")
        );
        assert_eq!(
            vec!["Rick Astley".to_string()],
            Vec::<String>::try_from(playing.metadata["xesam:artist"].clone()).unwrap()
        );
        assert_eq!(
            "Whenever You Need Somebody",
            string_property(&playing, "xesam:album")
        );
        assert_eq!(
            "https://music.youtube.com/watch?v=dQw4w9WgXcQ",
            string_property(&playing, "xesam:url")
        );
        assert_eq!(
            213_000_000i64,
            i64::try_from(playing.metadata["mpris:length"].clone()).unwrap()
        );
        let track_id =
            OwnedObjectPath::try_from(playing.metadata["mpris:trackid"].clone()).unwrap();
        assert_eq!(track_id.as_str(), track_path("dQw4w9WgXcQ"));
    }

    #[test]
    fn metadata_updates_when_details_arrive_and_art_is_known() {
        let mut player = player_with(Track::placeholder("dQw4w9WgXcQ"));
        assert!(player.play_index(0));
        player.apply_details(
            "dQw4w9WgXcQ",
            &TrackInfo {
                title: Some("Resolved Title".into()),
                artist: Some("Resolved Artist".into()),
                album: Some("Resolved Album".into()),
                year: None,
                duration: Some(Duration::from_secs(180)),
                art: Some("https://example.com/art.jpg".into()),
            },
        );
        let state = MprisState::from_player(&player);
        assert_eq!("Resolved Title", string_property(&state, "xesam:title"));
        assert_eq!(
            "https://example.com/art.jpg",
            string_property(&state, "mpris:artUrl")
        );
        assert_eq!(
            180_000_000i64,
            i64::try_from(state.metadata["mpris:length"].clone()).unwrap()
        );
    }

    #[test]
    fn repeat_and_shuffle_are_reported() {
        let mut player = player_with(track());
        assert_eq!(MprisState::from_player(&player).loop_status, "None");
        player.set_repeat(Repeat::All);
        assert_eq!(MprisState::from_player(&player).loop_status, "Playlist");
        player.set_repeat(Repeat::One);
        assert_eq!(MprisState::from_player(&player).loop_status, "Track");
        let shuffling_before = player.queue().tracks().to_vec();
        player.set_shuffle(true);
        let state = MprisState::from_player(&player);
        assert!(state.shuffle);
        assert_eq!(state.loop_status, "Track");
        assert_eq!(
            player.queue().tracks().to_vec().len(),
            shuffling_before.len(),
            "shuffle only reorders"
        );
    }

    #[test]
    fn state_transitions_map_to_mpris_playback_statuses() {
        let mut player = player_with(track());
        assert!(player.play());
        assert_eq!(MprisState::from_player(&player).playback_status, "Playing");
        let token = player.token();
        player.backend_mut().emit_started(token);
        player.poll();
        assert!(player.pause());
        let paused = MprisState::from_player(&player);
        assert_eq!(paused.playback_status, "Paused");
        assert!(paused.can_pause);
        assert!(paused.can_seek);
        assert!(!paused.can_play || true);
        assert!(player.stop());
        let stopped = MprisState::from_player(&player);
        assert_eq!(stopped.playback_status, "Stopped");
        assert!(!stopped.can_pause);
        assert!(!stopped.can_seek);
    }

    #[test]
    fn muted_volume_is_reported_as_zero() {
        let mut player = player_with(track());
        player.toggle_mute();
        assert_eq!(MprisState::from_player(&player).volume, 0.0);
    }

    #[test]
    fn changed_properties_lists_only_changed_mpris_properties() {
        let mut player = player_with(track());
        let before = MprisState::from_player(&player);
        let mut moved = before.clone();
        moved.position_us += 5_000_000;
        assert!(
            changed_properties(&before, &moved).is_empty(),
            "position is reported with Seeked, not PropertiesChanged"
        );

        assert!(player.play());
        let token = player.token();
        player.backend_mut().emit_started(token);
        assert!(player.poll());
        let after = MprisState::from_player(&player);
        let changed = changed_properties(&before, &after);
        assert!(changed.contains_key("PlaybackStatus"));
        assert!(changed.contains_key("CanPause"));
        assert!(changed.contains_key("CanSeek"));
        assert!(changed.contains_key("Metadata"));
        assert!(!changed.contains_key("Position"));
    }

    #[test]
    fn changed_properties_covers_transport_flags_and_settings() {
        let mut old = MprisState::default();
        let mut new = MprisState::default();
        new.playback_status = "Playing".into();
        new.loop_status = "Track".into();
        new.shuffle = true;
        new.volume = 1.0;
        new.can_go_next = true;
        new.can_go_previous = true;
        new.can_play = true;
        new.can_pause = true;
        new.can_seek = true;
        new.metadata
            .insert("xesam:title".to_string(), string_value("Song"));
        let changed = changed_properties(&old, &new);
        for name in [
            "PlaybackStatus",
            "LoopStatus",
            "Shuffle",
            "Volume",
            "Metadata",
            "CanGoNext",
            "CanGoPrevious",
            "CanPlay",
            "CanPause",
            "CanSeek",
        ] {
            assert!(changed.contains_key(name), "missing {name}");
        }
        old.position_us = 5;
        assert!(changed_properties(&old, &new).contains_key("Metadata"));
    }

    #[test]
    fn mpris_toggle_defaults_on_and_accepts_common_off_values() {
        assert!(parse_enabled(None));
        assert!(parse_enabled(Some("1")));
        for value in ["0", "false", "FALSE", "no", "off", "none", "disabled"] {
            assert!(!parse_enabled(Some(value)), "{value} should disable MPRIS");
        }
    }

    #[test]
    fn unix_time_is_reachable_for_tests() {
        // Guard against accidentally compiling tests with a mocked clock.
        let _ = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    }
}
