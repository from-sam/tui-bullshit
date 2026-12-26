//! Application controller: turns key presses into player actions and tracks
//! which queue entry is highlighted.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use crate::art::{cover_key_matches, ArtFetcher, BlockArtCache, Cover, Slot};
use crate::backend::PlaybackBackend;
use crate::lyrics::{Lyrics, LyricsFetcher, LyricsQuery, LyricsReply};
use crate::mpris::{track_path, MprisCommand, MprisService};
use crate::notify::Notifier;
use crate::player::{PlaybackState, Player, Repeat, SEEK_STEP_SECS, VOLUME_STEP};
use crate::scrobble::{LastFmScrobbler, ScrobbleEvent, ScrobbleTracker};
use crate::track::{Collection, Track};
use crate::ytm::worker::{Reply, ServiceWorker};
use crate::ytm::{parse, video_id_from_input, SearchFilter};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant, SystemTime};

/// How long a now-playing notification waits for the display cover to load
/// before it is sent without artwork.
const NOTIFICATION_ART_WAIT: Duration = Duration::from_secs(3);

/// One-line key hints shown in the footer. Kept here so the UI and `--list-keys`
/// cannot drift apart.
pub const KEY_HINTS: &[(&str, &str)] = &[
    ("space", "play/pause"),
    ("s", "stop"),
    ("n", "next"),
    ("p", "previous"),
    ("←/→", "seek 5s"),
    ("↑/↓", "volume"),
    ("m", "mute"),
    ("enter", "play selected"),
    ("j/k", "select"),
    ("tab", "queue/lyrics"),
    ("z", "shuffle"),
    ("x", "repeat"),
    ("R", "radio"),
    ("/", "search"),
    ("?", "help"),
    ("q", "quit"),
];

/// Hints for the search overlay while typing a query.
pub const SEARCH_INPUT_HINTS: &[(&str, &str)] =
    &[("enter", "search"), ("tab", "filter"), ("esc", "back")];

/// Hints for the search overlay while browsing results.
pub const SEARCH_RESULT_HINTS: &[(&str, &str)] = &[
    ("enter", "open/play"),
    ("a", "add to queue"),
    ("tab", "filter"),
    ("j/k", "select"),
    ("/", "new search"),
    ("esc", "back"),
];

/// Full key binding reference shown by the in-app help overlay.
pub const HELP_LINES: &[(&str, &str)] = &[
    ("space", "Play, pause, resume, or reload the current track"),
    ("s", "Stop playback (keeps the current track selected)"),
    ("n", "Next queue entry"),
    (
        "p",
        "Previous queue entry (restarts the current one after 3s)",
    ),
    ("← / h", "Seek backward 5 seconds"),
    ("→ / l", "Seek forward 5 seconds"),
    ("↑ / +", "Volume up 5%"),
    ("↓ / -", "Volume down 5%"),
    ("m", "Toggle mute"),
    (
        "enter",
        "Play the highlighted queue entry (seek to a line in lyrics)",
    ),
    (
        "j / k",
        "Move the queue highlight down / up (scroll in lyrics)",
    ),
    (
        "g / G",
        "Jump to the first / last queue entry (g re-centres lyrics)",
    ),
    ("tab / L", "Switch between the queue and the lyrics"),
    ("r", "Retry the current track after an error"),
    ("z", "Toggle shuffle"),
    ("x", "Repeat: off, all, one"),
    ("R", "Toggle autoplay radio when the queue runs out"),
    ("/", "Search YouTube Music (enter runs it, esc cancels)"),
    (
        "a",
        "In search results: add the highlighted track to the queue",
    ),
    (
        "tab",
        "In search: switch filter between songs, albums and artists",
    ),
    (
        "enter",
        "In album/artist results: open it; esc goes back to the list",
    ),
    ("?", "Toggle this help"),
    ("q", "Quit"),
];

/// Where keyboard input goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Queue,
    /// Typing a search query.
    SearchInput,
    /// Browsing search results.
    SearchResults,
}

/// Which pane fills the right-hand side of the main screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pane {
    Queue,
    Lyrics,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LyricsStatus {
    /// Nothing requested yet (no track, or lyrics not enabled).
    Idle,
    Loading,
    NotFound,
    Failed(String),
}

/// Lyrics for the current track plus the scroll position in the lyrics pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LyricsState {
    pub video_id: Option<String>,
    pub lyrics: Option<Lyrics>,
    pub status: LyricsStatus,
    /// Synced: lines away from the current one. Plain: first visible line.
    pub scroll: isize,
    /// Provider replies still outstanding for `video_id`.
    waiting: usize,
    errors: Vec<String>,
    /// When the user last scrolled; synced lyrics re-centre after a pause.
    touched: Option<Instant>,
}

impl LyricsState {
    fn new() -> Self {
        Self {
            video_id: None,
            lyrics: None,
            status: LyricsStatus::Idle,
            scroll: 0,
            waiting: 0,
            errors: Vec::new(),
            touched: None,
        }
    }

    fn reset(&mut self, video_id: String, status: LyricsStatus, waiting: usize) {
        *self = Self::new();
        self.video_id = Some(video_id);
        self.status = status;
        self.waiting = waiting;
    }
}

/// How long synced lyrics stay where the user scrolled them.
const SCROLL_HOLD: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchStatus {
    Idle,
    Searching,
    Failed(String),
    Done,
}

/// Which list the search overlay is showing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResultsView {
    /// Playable tracks: song search results, or the contents of an opened
    /// album or artist.
    Tracks,
    /// Albums or artists from a filtered search.
    Collections,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchState {
    pub query: String,
    pub status: SearchStatus,
    pub results: Vec<Track>,
    pub selected: usize,
    pub filter: SearchFilter,
    pub view: ResultsView,
    pub collections: Vec<Collection>,
    /// Name of the album or artist whose tracks are listed, if one was opened.
    pub heading: Option<String>,
    /// Highlight to restore in `collections` when backing out of `heading`.
    parent_selected: usize,
    /// Id of the newest submitted request; replies with other ids are stale.
    pending: Option<u64>,
}

impl SearchState {
    fn new() -> Self {
        Self {
            query: String::new(),
            status: SearchStatus::Idle,
            results: Vec::new(),
            selected: 0,
            filter: SearchFilter::Songs,
            view: ResultsView::Tracks,
            collections: Vec::new(),
            heading: None,
            parent_selected: 0,
            pending: None,
        }
    }

    /// Number of rows in the list currently on screen.
    pub fn visible_len(&self) -> usize {
        match self.view {
            ResultsView::Tracks => self.results.len(),
            ResultsView::Collections => self.collections.len(),
        }
    }
}

struct PendingNotification {
    token: u64,
    video_id: String,
    title: String,
    artist: String,
    album: Option<String>,
    deadline: Instant,
}

pub struct App<B: PlaybackBackend> {
    pub player: Player<B>,
    pub selected: usize,
    pub show_help: bool,
    pub should_quit: bool,
    pub frame: u64,
    pub mode: Mode,
    pub search: SearchState,
    /// One-line message shown in the footer area (search unavailable, etc.).
    pub notice: Option<String>,
    worker: Option<ServiceWorker>,
    /// Video ids already sent for a details lookup (each is tried once).
    details_requested: HashSet<String>,
    last_current: Option<usize>,
    pub pane: Pane,
    pub lyrics: LyricsState,
    lyrics_fetcher: Option<LyricsFetcher>,
    lyrics_cache: HashMap<String, Lyrics>,
    lyrics_missing: HashSet<String>,
    /// Add related tracks when the queue runs out.
    pub radio: bool,
    /// Video ids radio has already been asked about.
    radio_requested: HashSet<String>,
    art: Option<ArtFetcher>,
    /// Video ids whose details lookup has been answered.
    details_done: HashSet<String>,
    /// Video ids already searched for a proper cover.
    covers_requested: HashSet<String>,
    /// Artwork of the current track, once it has arrived.
    pub cover: Option<Cover>,
    /// Draw artwork with the kitty graphics protocol instead of block cells.
    pub kitty: bool,
    /// Where the last frame left room for a kitty image.
    pub art_slot: Cell<Option<Slot>>,
    /// Last resized half-block cover, reused across redraws.
    pub(crate) block_art: RefCell<BlockArtCache>,
    mpris: Option<MprisService>,
    notifier: Option<Notifier>,
    scrobbler: Option<LastFmScrobbler>,
    scrobble_tracker: ScrobbleTracker,
    last_notified_error: Option<String>,
    pending_notification: Option<PendingNotification>,
}

impl<B: PlaybackBackend> App<B> {
    pub fn new(player: Player<B>) -> Self {
        let current = player.queue().current_index();
        Self {
            selected: current.unwrap_or(0),
            last_current: current,
            player,
            show_help: false,
            should_quit: false,
            frame: 0,
            mode: Mode::Queue,
            search: SearchState::new(),
            notice: None,
            worker: None,
            details_requested: HashSet::new(),
            pane: Pane::Queue,
            lyrics: LyricsState::new(),
            lyrics_fetcher: None,
            lyrics_cache: HashMap::new(),
            lyrics_missing: HashSet::new(),
            radio: true,
            radio_requested: HashSet::new(),
            art: None,
            details_done: HashSet::new(),
            covers_requested: HashSet::new(),
            cover: None,
            kitty: false,
            art_slot: Cell::new(None),
            block_art: RefCell::new(BlockArtCache::default()),
            mpris: None,
            notifier: None,
            scrobbler: None,
            scrobble_tracker: ScrobbleTracker::default(),
            last_notified_error: None,
            pending_notification: None,
        }
    }

    /// Publishes playback state and accepts remote control over MPRIS.
    pub fn with_mpris(mut self, service: MprisService) -> Self {
        self.mpris = Some(service);
        self
    }

    /// Sends desktop notifications for track changes and playback errors.
    pub fn with_notifier(mut self, notifier: Notifier) -> Self {
        self.notifier = Some(notifier);
        self
    }

    /// Enables Last.fm now-playing updates and scrobbling.
    pub fn with_scrobbler(mut self, scrobbler: LastFmScrobbler) -> Self {
        self.scrobbler = Some(scrobbler);
        self
    }

    /// True while an MPRIS service is attached. The event loop polls a little
    /// more often so remote commands stay responsive while idle or paused.
    pub fn mpris_active(&self) -> bool {
        self.mpris.is_some()
    }

    /// Enables cover art by attaching a fetcher.
    pub fn with_art(mut self, fetcher: ArtFetcher, kitty: bool) -> Self {
        self.art = Some(fetcher);
        self.kitty = kitty;
        self
    }

    /// Looks for the release cover of the current and next track when all they
    /// have is a video's picture, or nothing.
    fn request_covers(&mut self) {
        if self.art.is_none() {
            return;
        }
        let Some(worker) = self.worker.as_mut() else {
            return;
        };
        let current = self.player.current().into_iter();
        for track in current.chain(self.player.queue().upcoming(1)) {
            let lacking = track.art.as_deref().map_or(true, parse::is_video_thumbnail);
            let video_id = track.source.video_id();
            if lacking
                && track.artist != crate::track::UNKNOWN_ARTIST
                && !self.covers_requested.contains(video_id)
            {
                self.covers_requested.insert(video_id.to_string());
                worker.submit_cover(track);
            }
        }
    }

    /// Returns true when the displayed cover changed.
    fn update_art(&mut self) -> bool {
        let next = {
            let Some(art) = self.art.as_mut() else {
                return false;
            };
            self.player.current().and_then(|track| {
                let looked_up =
                    self.worker.is_none() || self.details_done.contains(track.source.video_id());
                art.get(track, looked_up)
            })
        };
        let changed =
            self.cover.as_ref().map(|c| c.key.as_str()) != next.as_ref().map(|c| c.key.as_str());
        self.cover = next;
        changed
    }

    /// Asks for related tracks once the last queued one is on, so they are
    /// there before it finishes.
    fn request_radio(&mut self) {
        if !self.radio || self.player.repeat() != Repeat::Off || !self.player.state().is_active() {
            return;
        }
        if !self.player.queue().upcoming(1).is_empty() {
            return;
        }
        let Some(worker) = self.worker.as_mut() else {
            return;
        };
        let Some(track) = self.player.current() else {
            return;
        };
        let video_id = track.source.video_id();
        if !self.radio_requested.contains(video_id) {
            let seed = video_id.to_string();
            self.radio_requested.insert(seed.clone());
            worker.submit_radio(seed);
        }
    }

    fn apply_radio(&mut self, seed: &str, result: Result<Vec<Track>, String>) {
        // The user may have switched radio off or moved on while it loaded.
        let current = self.player.current().map(|track| track.source.video_id());
        if !self.radio || current != Some(seed) || !self.player.queue().upcoming(1).is_empty() {
            // Allow another request if this seed comes round again.
            self.radio_requested.remove(seed);
            return;
        }
        let tracks = match result {
            Ok(tracks) => tracks,
            Err(message) => {
                self.notice = Some(format!("Radio failed: {message}"));
                return;
            }
        };
        let queued: HashSet<String> = self
            .player
            .queue()
            .tracks()
            .iter()
            .map(|track| track.source.video_id().to_string())
            .collect();
        let first_new = self.player.queue().len();
        for track in tracks
            .into_iter()
            .filter(|track| !queued.contains(track.source.video_id()))
            .take(25)
        {
            self.player.queue_mut().push(track);
        }
        if self.player.queue().len() == first_new {
            self.notice = Some("Radio found nothing new".to_string());
        } else if self.player.state() == &PlaybackState::Ended {
            // The last track finished before the suggestions arrived.
            self.player.play_index(first_new);
        } else if self.player.state().is_active() {
            self.player.refresh_prefetch();
        }
    }

    /// Enables the lyrics pane by attaching a fetcher.
    pub fn with_lyrics(mut self, fetcher: LyricsFetcher) -> Self {
        self.lyrics_fetcher = Some(fetcher);
        self
    }

    pub fn lyrics_enabled(&self) -> bool {
        self.lyrics_fetcher.is_some()
    }

    /// Index of the lyric line being sung right now (synced lyrics only).
    pub fn lyrics_line(&self) -> Option<usize> {
        self.lyrics
            .lyrics
            .as_ref()
            .and_then(|lyrics| lyrics.line_at(self.player.position()))
    }

    /// Enables search by attaching a background worker around a music service.
    pub fn with_search(mut self, worker: ServiceWorker) -> Self {
        self.worker = Some(worker);
        self
    }

    /// Opens with the search prompt focused (used when there is nothing queued).
    pub fn start_in_search(mut self) -> Self {
        if self.search_enabled() {
            self.mode = Mode::SearchInput;
        }
        self
    }

    pub fn search_enabled(&self) -> bool {
        self.worker.is_some()
    }

    /// Called on every event-loop tick: drains backend events and keeps the
    /// queue highlight following automatic track changes. Returns true when
    /// something worth an immediate redraw changed (pure clock advances are
    /// left to the event loop's animation interval).
    pub fn tick(&mut self) -> bool {
        self.frame = self.frame.wrapping_add(1);
        let worker_changed = self.poll_worker();
        self.request_missing_details();
        let lyrics_changed = self.update_lyrics();
        let (_, player_changed) = self.player.poll_detailed();
        let mpris_changed = self.poll_mpris();
        self.request_radio();
        self.request_covers();
        let art_changed = self.update_art();
        let current = self.player.queue().current_index();
        let selection_changed = current != self.last_current;
        if selection_changed {
            self.last_current = current;
            if let Some(index) = current {
                self.selected = index;
            }
        }
        let published = self.publish_mpris();
        self.update_integrations();
        self.flush_pending_notification();
        worker_changed
            || lyrics_changed
            || player_changed
            || mpris_changed
            || published
            || art_changed
            || selection_changed
    }

    // -- MPRIS, notifications and scrobbling -----------------------------

    fn poll_mpris(&mut self) -> bool {
        let commands = match self.mpris.as_ref() {
            Some(service) => service.poll_commands(),
            None => return false,
        };
        let mut changed = false;
        for command in commands {
            changed |= self.handle_mpris_command(command);
        }
        changed
    }

    /// Applies one remote MPRIS request. Returns true when something changed.
    pub fn handle_mpris_command(&mut self, command: MprisCommand) -> bool {
        match command {
            MprisCommand::Next => {
                let handled = self.player.next();
                self.sync_selection();
                handled
            }
            MprisCommand::Previous => {
                let handled = self.player.previous();
                self.sync_selection();
                handled
            }
            MprisCommand::Pause => self.player.pause(),
            MprisCommand::PlayPause => self.player.toggle_pause(),
            MprisCommand::Stop => self.player.stop(),
            MprisCommand::Play => {
                let handled = self.player.play();
                self.sync_selection();
                handled
            }
            MprisCommand::Seek(offset_us) => {
                let current_us = self.player.position().as_micros().min(i64::MAX as u128) as i128;
                let target_us = (current_us + i128::from(offset_us)).max(0);
                let target = Duration::from_micros(target_us.min(u64::MAX as i128) as u64);
                self.player.seek_to(target)
            }
            MprisCommand::SetPosition {
                track_id,
                position_us,
            } => {
                if position_us < 0 {
                    return false;
                }
                let Some(track) = self.player.current() else {
                    return false;
                };
                if track_id != track_path(track.source.video_id()) {
                    return false;
                }
                self.player
                    .seek_to(Duration::from_micros(position_us as u64))
            }
            MprisCommand::OpenUri(uri) => {
                let Some(video_id) = video_id_from_input(&uri) else {
                    return false;
                };
                let index = self.player.queue().len();
                self.player.queue_mut().push(Track::placeholder(&video_id));
                let handled = self.player.play_index(index);
                self.sync_selection();
                handled
            }
            MprisCommand::Quit => {
                self.should_quit = true;
                true
            }
            MprisCommand::Raise => false,
            MprisCommand::SetLoopStatus(status) => {
                let repeat = match status.as_str() {
                    "None" => Repeat::Off,
                    "Track" => Repeat::One,
                    "Playlist" => Repeat::All,
                    _ => return false,
                };
                self.player.set_repeat(repeat);
                true
            }
            MprisCommand::SetShuffle(on) => {
                self.player.set_shuffle(on);
                self.sync_selection();
                true
            }
            MprisCommand::SetVolume(volume) => {
                if !volume.is_finite() {
                    return false;
                }
                let volume = volume.clamp(0.0, 1.0);
                if volume > 0.0 && self.player.muted() {
                    self.player.set_muted(false);
                }
                self.player.set_volume((volume * 100.0).round() as u8);
                true
            }
        }
    }

    fn publish_mpris(&mut self) -> bool {
        let Some(service) = self.mpris.as_mut() else {
            return false;
        };
        service.publish_player(&self.player)
    }

    fn track_metadata_ready(&self) -> bool {
        let Some(track) = self.player.current() else {
            return true;
        };
        self.worker.is_none()
            || !track.needs_details()
            || self.details_done.contains(track.source.video_id())
    }

    fn update_integrations(&mut self) {
        if self.notifier.is_none() && self.scrobbler.is_none() {
            return;
        }
        let ready = self.track_metadata_ready();
        let events = self
            .scrobble_tracker
            .update(&self.player, SystemTime::now(), ready);
        for event in events {
            match event {
                ScrobbleEvent::NowPlaying(now_playing) => {
                    if self.notifier.is_some() {
                        self.send_now_playing_notification(
                            &now_playing.title,
                            &now_playing.artist,
                            now_playing.album.as_deref(),
                        );
                    }
                    if let Some(scrobbler) = &self.scrobbler {
                        scrobbler.now_playing(now_playing);
                    }
                }
                ScrobbleEvent::Scrobble(scrobble) => {
                    if let Some(scrobbler) = &self.scrobbler {
                        scrobbler.scrobble(scrobble);
                    }
                }
            }
        }
        if let Some(notifier) = &self.notifier {
            match self.player.state() {
                PlaybackState::Error(message) => {
                    if self.last_notified_error.as_deref() != Some(message.as_str()) {
                        notifier.error(message);
                        self.last_notified_error = Some(message.clone());
                        self.pending_notification = None;
                    }
                }
                _ => self.last_notified_error = None,
            }
        }
    }

    /// Sends a now-playing notification with the displayed cover immediately,
    /// or waits for that cover to finish loading before sending it.
    fn send_now_playing_notification(&mut self, title: &str, artist: &str, album: Option<&str>) {
        if self.notifier.is_none() {
            return;
        }
        let Some(track) = self.player.current() else {
            if let Some(notifier) = &self.notifier {
                notifier.now_playing(title, artist, album, None);
            }
            return;
        };
        if self.art.is_none() {
            if let Some(notifier) = &self.notifier {
                notifier.now_playing(title, artist, album, None);
            }
            self.pending_notification = None;
            return;
        }
        if self
            .cover
            .as_ref()
            .is_some_and(|cover| cover_key_matches(track, &cover.key))
        {
            if let Some(notifier) = &self.notifier {
                notifier.now_playing(title, artist, album, self.cover.as_ref());
            }
            self.pending_notification = None;
            return;
        }
        self.pending_notification = Some(PendingNotification {
            token: self.player.token(),
            video_id: track.source.video_id().to_string(),
            title: title.to_string(),
            artist: artist.to_string(),
            album: album.map(str::to_string),
            deadline: Instant::now() + NOTIFICATION_ART_WAIT,
        });
    }

    fn flush_pending_notification(&mut self) {
        let Some(pending) = self.pending_notification.as_ref() else {
            return;
        };
        let same_track = self.player.current().is_some_and(|track| {
            self.player.token() == pending.token
                && track.source.video_id() == pending.video_id
                && self.player.state().is_active()
        });
        if !same_track {
            self.pending_notification = None;
            return;
        }
        let track = self.player.current().expect("track checked above");
        let looked_up =
            self.worker.is_none() || self.details_done.contains(track.source.video_id());
        let art_ready = self.art.is_some()
            && self
                .cover
                .as_ref()
                .is_some_and(|cover| cover_key_matches(track, &cover.key));
        let art_finished = self.art.is_none()
            || art_ready
            || self
                .art
                .as_ref()
                .is_some_and(|art| art.cover_failed(track, looked_up));
        let expired = Instant::now() >= pending.deadline;
        if !art_finished && !expired {
            return;
        }
        let pending = self
            .pending_notification
            .take()
            .expect("pending checked above");
        let cover = if art_ready { self.cover.as_ref() } else { None };
        if let Some(notifier) = &self.notifier {
            notifier.now_playing(
                &pending.title,
                &pending.artist,
                pending.album.as_deref(),
                cover,
            );
        }
    }

    /// Stops playback and lets pending scrobbles finish before the process exits.
    pub fn shutdown(&mut self) {
        if self.notifier.is_some() || self.scrobbler.is_some() {
            // Capture progress since the last tick before finalizing.
            self.update_integrations();
        }
        if let Some(scrobble) = self.scrobble_tracker.finish() {
            if let Some(scrobbler) = &self.scrobbler {
                scrobbler.scrobble(scrobble);
            }
        }
        self.player.shutdown();
        if let Some(scrobbler) = &self.scrobbler {
            scrobbler.flush(Duration::from_secs(2));
        }
    }

    /// Handles one key press. Returns true when the key was consumed.
    pub fn handle_key(&mut self, key: KeyEvent) -> bool {
        if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
            return false;
        }
        self.notice = None;
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('C'))
        {
            self.should_quit = true;
            return true;
        }

        match self.mode {
            Mode::SearchInput => return self.handle_search_input(key),
            Mode::SearchResults if !self.show_help && key.code != KeyCode::Char('?') => {
                return self.handle_search_results(key)
            }
            _ => {}
        }

        if key.code == KeyCode::Char('?') {
            self.show_help = !self.show_help;
            return true;
        }
        if self.show_help {
            match key.code {
                KeyCode::Esc => {
                    self.show_help = false;
                    return true;
                }
                KeyCode::Char('q') => {
                    self.should_quit = true;
                    return true;
                }
                _ => return false,
            }
        }

        if matches!(key.code, KeyCode::Tab | KeyCode::Char('L')) {
            return self.toggle_pane();
        }
        if self.pane == Pane::Lyrics {
            if let Some(handled) = self.handle_lyrics_key(key.code) {
                return handled;
            }
        }

        match key.code {
            KeyCode::Char(' ') => self.player.toggle_pause(),
            KeyCode::Char('s') => self.player.stop(),
            KeyCode::Char('n') => {
                let handled = self.player.next();
                self.sync_selection();
                handled
            }
            KeyCode::Char('p') => {
                let handled = self.player.previous();
                self.sync_selection();
                handled
            }
            KeyCode::Char('r') => self.player.retry(),
            KeyCode::Char('m') => self.player.toggle_mute(),
            KeyCode::Char('+') | KeyCode::Char('=') | KeyCode::Up => {
                self.player.change_volume(VOLUME_STEP as i16)
            }
            KeyCode::Char('-') | KeyCode::Char('_') | KeyCode::Down => {
                self.player.change_volume(-(VOLUME_STEP as i16))
            }
            KeyCode::Left | KeyCode::Char('h') => self.player.seek_relative(-SEEK_STEP_SECS),
            KeyCode::Right | KeyCode::Char('l') => self.player.seek_relative(SEEK_STEP_SECS),
            KeyCode::Char('z') => {
                let handled = self.player.toggle_shuffle();
                self.sync_selection();
                handled
            }
            KeyCode::Char('x') => self.player.cycle_repeat(),
            KeyCode::Char('R') => {
                self.radio = !self.radio;
                self.radio_requested.clear();
                let state = if self.radio { "on" } else { "off" };
                self.notice = Some(format!("Autoplay radio {state}"));
                true
            }
            KeyCode::Char('/') => self.open_search(),
            KeyCode::Char('j') => self.select_next(),
            KeyCode::Char('k') => self.select_previous(),
            KeyCode::Char('g') => self.select_first(),
            KeyCode::Char('G') => self.select_last(),
            KeyCode::Enter => {
                let handled = self.player.play_index(self.selected);
                self.sync_selection();
                handled
            }
            KeyCode::Char('q') => {
                self.should_quit = true;
                true
            }
            KeyCode::Esc => {
                self.show_help = false;
                true
            }
            _ => false,
        }
    }

    // -- Lyrics ----------------------------------------------------------

    fn toggle_pane(&mut self) -> bool {
        if !self.lyrics_enabled() {
            self.notice = Some("Lyrics are unavailable in this session".to_string());
            return true;
        }
        self.pane = match self.pane {
            Pane::Queue => Pane::Lyrics,
            Pane::Lyrics => Pane::Queue,
        };
        self.lyrics.scroll = 0;
        true
    }

    /// Keys that mean something different while the lyrics are showing.
    /// `None` lets the normal bindings handle the key.
    fn handle_lyrics_key(&mut self, code: KeyCode) -> Option<bool> {
        match code {
            KeyCode::Char('j') => Some(self.scroll_lyrics(1)),
            KeyCode::Char('k') => Some(self.scroll_lyrics(-1)),
            KeyCode::Char('g') | KeyCode::Char('G') => {
                self.lyrics.scroll = 0;
                self.lyrics.touched = None;
                Some(true)
            }
            KeyCode::Esc => {
                self.pane = Pane::Queue;
                Some(true)
            }
            KeyCode::Enter => Some(self.seek_to_scrolled_line()),
            _ => None,
        }
    }

    fn scroll_lyrics(&mut self, delta: isize) -> bool {
        let Some(lyrics) = &self.lyrics.lyrics else {
            return false;
        };
        let last = lyrics.lines.len() as isize - 1;
        let current = if lyrics.is_synced() {
            self.lyrics_line().map_or(0, |line| line as isize)
        } else {
            0
        };
        // Synced scroll is relative to the current line; keep it inside the text.
        let (low, high) = if lyrics.is_synced() {
            (-current, last - current)
        } else {
            (0, last)
        };
        self.lyrics.scroll = (self.lyrics.scroll + delta).clamp(low.min(high), high.max(low));
        self.lyrics.touched = Some(Instant::now());
        true
    }

    /// Enter on synced lyrics jumps playback to the highlighted line.
    fn seek_to_scrolled_line(&mut self) -> bool {
        let Some(lyrics) = &self.lyrics.lyrics else {
            return false;
        };
        if !lyrics.is_synced() || lyrics.lines.is_empty() {
            return false;
        }
        let current = self.lyrics_line().map_or(0, |line| line as isize);
        let index = (current + self.lyrics.scroll).clamp(0, lyrics.lines.len() as isize - 1);
        let target = lyrics.lines[index as usize].start;
        self.lyrics.scroll = 0;
        self.lyrics.touched = None;
        self.player.seek_to(target)
    }

    /// Collects provider replies and, while the lyrics pane is open, starts a
    /// lookup when the current track changes. Returns true when the lyrics
    /// state changed.
    fn update_lyrics(&mut self) -> bool {
        let replies = match &self.lyrics_fetcher {
            Some(fetcher) => fetcher.poll(),
            None => return false,
        };
        let mut changed = false;
        for reply in replies {
            changed = true;
            self.apply_lyrics_reply(reply);
        }

        if let Some(touched) = self.lyrics.touched {
            let synced = self.lyrics.lyrics.as_ref().is_some_and(Lyrics::is_synced);
            if synced && touched.elapsed() >= SCROLL_HOLD {
                self.lyrics.scroll = 0;
                self.lyrics.touched = None;
                changed = true;
            }
        }

        if self.pane != Pane::Lyrics {
            return changed;
        }
        let Some(track) = self.player.current() else {
            return changed;
        };
        let video_id = track.source.video_id();
        if self.lyrics.video_id.as_deref() == Some(video_id) {
            return changed;
        }
        // Without an artist the lookups are guesses; wait for track details.
        if track.needs_details()
            && track.artist == crate::track::UNKNOWN_ARTIST
            && self.worker.is_some()
        {
            return changed;
        }

        if let Some(lyrics) = self.lyrics_cache.get(video_id) {
            let lyrics = lyrics.clone();
            self.lyrics
                .reset(video_id.to_string(), LyricsStatus::Idle, 0);
            self.lyrics.lyrics = Some(lyrics);
            return true;
        }
        if self.lyrics_missing.contains(video_id) {
            self.lyrics
                .reset(video_id.to_string(), LyricsStatus::NotFound, 0);
            return true;
        }
        let query = LyricsQuery::from_track(track);
        let waiting = match &self.lyrics_fetcher {
            Some(fetcher) => fetcher.request(video_id, &query),
            None => return changed,
        };
        let status = if waiting == 0 {
            LyricsStatus::NotFound
        } else {
            LyricsStatus::Loading
        };
        self.lyrics.reset(video_id.to_string(), status, waiting);
        true
    }

    fn apply_lyrics_reply(&mut self, reply: LyricsReply) {
        if self.lyrics.video_id.as_deref() != Some(reply.video_id.as_str()) {
            return;
        }
        self.lyrics.waiting = self.lyrics.waiting.saturating_sub(1);
        match reply.result {
            Ok(Some(found)) => {
                let better = self
                    .lyrics
                    .lyrics
                    .as_ref()
                    .map_or(true, |have| found.rank() > have.rank());
                if better {
                    self.lyrics.lyrics = Some(found);
                }
            }
            Ok(None) => {}
            Err(error) => self
                .lyrics
                .errors
                .push(format!("{}: {error}", reply.provider)),
        }

        if self.lyrics.waiting > 0 {
            return;
        }
        let video_id = reply.video_id;
        match self.lyrics.lyrics.clone() {
            Some(lyrics) => {
                self.lyrics.status = LyricsStatus::Idle;
                self.lyrics_cache.insert(video_id, lyrics);
            }
            None if self.lyrics.errors.is_empty() => {
                self.lyrics.status = LyricsStatus::NotFound;
                self.lyrics_missing.insert(video_id);
            }
            None => {
                self.lyrics.status = LyricsStatus::Failed(self.lyrics.errors.join("; "));
            }
        }
    }

    // -- Search ----------------------------------------------------------

    fn open_search(&mut self) -> bool {
        if !self.search_enabled() {
            self.notice = Some("Search is unavailable in this session".to_string());
            return true;
        }
        self.notice = None;
        self.mode = Mode::SearchInput;
        true
    }

    fn handle_search_input(&mut self, key: KeyEvent) -> bool {
        match key.code {
            KeyCode::Esc => {
                self.mode = if self.search.visible_len() == 0 {
                    Mode::Queue
                } else {
                    Mode::SearchResults
                };
            }
            KeyCode::Tab => self.cycle_filter(true),
            KeyCode::BackTab => self.cycle_filter(false),
            KeyCode::Enter => self.submit_search(),
            KeyCode::Backspace => {
                self.search.query.pop();
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.search.query.push(c);
            }
            _ => return false,
        }
        true
    }

    fn submit_search(&mut self) {
        let query = self.search.query.trim().to_string();
        if query.is_empty() {
            return;
        }
        let filter = self.search.filter;
        let Some(worker) = self.worker.as_mut() else {
            return;
        };
        self.search.pending = Some(match filter {
            SearchFilter::Songs => worker.submit_search(query),
            _ => worker.submit_collections(query, filter),
        });
        self.search.status = SearchStatus::Searching;
        self.mode = Mode::SearchResults;
    }

    /// Switches the search filter. While browsing results the current query is
    /// searched again with the new filter.
    fn cycle_filter(&mut self, forward: bool) {
        self.search.filter = if forward {
            self.search.filter.next()
        } else {
            self.search.filter.previous()
        };
        if self.mode == Mode::SearchResults {
            self.submit_search();
        }
    }

    /// Loads the tracks of the highlighted album or artist.
    fn open_selected_collection(&mut self) {
        let Some(collection) = self.search.collections.get(self.search.selected).cloned() else {
            return;
        };
        let Some(worker) = self.worker.as_mut() else {
            return;
        };
        self.search.parent_selected = self.search.selected;
        self.search.pending = Some(worker.submit_open(collection));
        self.search.status = SearchStatus::Searching;
    }

    /// One level up: from an opened album/artist to the list it came from,
    /// otherwise out of search.
    fn search_back(&mut self) {
        if self.search.heading.take().is_some() {
            self.search.view = ResultsView::Collections;
            self.search.selected = self.search.parent_selected;
        } else {
            self.mode = Mode::Queue;
        }
    }

    fn handle_search_results(&mut self, key: KeyEvent) -> bool {
        let len = self.search.visible_len();
        let collections = self.search.view == ResultsView::Collections;
        match key.code {
            KeyCode::Esc => self.search_back(),
            KeyCode::Char('q') => self.mode = Mode::Queue,
            KeyCode::Char('/') => self.mode = Mode::SearchInput,
            KeyCode::Tab => self.cycle_filter(true),
            KeyCode::BackTab => self.cycle_filter(false),
            KeyCode::Char('j') | KeyCode::Down if len > 0 => {
                self.search.selected = (self.search.selected + 1).min(len - 1);
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.search.selected = self.search.selected.saturating_sub(1);
            }
            KeyCode::Char('g') => self.search.selected = 0,
            KeyCode::Char('G') if len > 0 => self.search.selected = len - 1,
            KeyCode::Enter if len > 0 && collections => self.open_selected_collection(),
            // Replace the queue with the results and start at the highlight,
            // so next/previous walk through the rest of the results.
            KeyCode::Enter if len > 0 => {
                let index = self.search.selected;
                let tracks = self.search.results.clone();
                self.player.replace_and_play(tracks, index);
                self.sync_selection();
                self.mode = Mode::Queue;
            }
            KeyCode::Char('a') if len > 0 && !collections => {
                let track = self.search.results[self.search.selected].clone();
                self.notice = Some(format!("Queued: {track}"));
                self.player.queue_mut().push(track);
                // The new entry may now be one of the next tracks.
                if self.player.state().is_active() {
                    self.player.refresh_prefetch();
                }
            }
            KeyCode::Char('?') => self.show_help = true,
            _ => return false,
        }
        true
    }

    /// Returns true when any replies were processed.
    fn poll_worker(&mut self) -> bool {
        let Some(worker) = self.worker.as_mut() else {
            return false;
        };
        let replies = worker.poll();
        let mut changed = false;
        for reply in replies {
            changed = true;
            match reply {
                Reply::Cover { video_id, url } => {
                    if let Some(url) = url {
                        self.player.set_art(&video_id, &url);
                    }
                }
                Reply::Radio(reply) => self.apply_radio(&reply.seed, reply.result),
                Reply::Search(reply) => {
                    if self.search.pending != Some(reply.id) {
                        continue;
                    }
                    self.search.pending = None;
                    match reply.result {
                        Ok(tracks) => {
                            self.search.selected = 0;
                            self.search.results = tracks;
                            self.search.view = ResultsView::Tracks;
                            self.search.heading = None;
                            self.search.status = SearchStatus::Done;
                        }
                        Err(message) => self.search.status = SearchStatus::Failed(message),
                    }
                }
                Reply::Collections(reply) => {
                    if self.search.pending != Some(reply.id) {
                        continue;
                    }
                    self.search.pending = None;
                    match reply.result {
                        Ok(collections) => {
                            self.search.selected = 0;
                            self.search.collections = collections;
                            self.search.view = ResultsView::Collections;
                            self.search.heading = None;
                            self.search.status = SearchStatus::Done;
                        }
                        Err(message) => self.search.status = SearchStatus::Failed(message),
                    }
                }
                Reply::Opened(reply) => {
                    if self.search.pending != Some(reply.id) {
                        continue;
                    }
                    self.search.pending = None;
                    match reply.result {
                        Ok(tracks) => {
                            self.search.selected = 0;
                            self.search.results = tracks;
                            self.search.view = ResultsView::Tracks;
                            self.search.heading = Some(reply.name);
                            self.search.status = SearchStatus::Done;
                        }
                        Err(message) => self.search.status = SearchStatus::Failed(message),
                    }
                }
                // A failed lookup is not worth interrupting playback for; the
                // track just keeps whatever metadata it already had.
                Reply::Details(reply) => {
                    self.details_done.insert(reply.video_id.clone());
                    if let Ok(info) = reply.result {
                        self.player.apply_details(&reply.video_id, &info);
                    }
                }
            }
        }
        changed
    }

    /// Looks up metadata for queued tracks that only have a placeholder.
    fn request_missing_details(&mut self) {
        let Some(worker) = self.worker.as_mut() else {
            return;
        };
        // Covers are only looked up for what is on or about to be, so a long
        // queue does not hold up searches.
        let current_soon = self
            .player
            .current()
            .filter(|track| track.art.is_none())
            .map(|track| track.source.video_id());
        let next_soon = self
            .player
            .queue()
            .upcoming(1)
            .first()
            .filter(|track| track.art.is_none())
            .map(|track| track.source.video_id());
        for track in self.player.queue().tracks() {
            let video_id = track.source.video_id();
            let soon = current_soon == Some(video_id) || next_soon == Some(video_id);
            if (track.needs_details() || soon) && !self.details_requested.contains(video_id) {
                self.details_requested.insert(video_id.to_string());
                worker.submit_details(video_id);
            }
        }
    }

    pub fn select_next(&mut self) -> bool {
        let len = self.player.queue().len();
        if len == 0 {
            return false;
        }
        self.selected = (self.selected.min(len - 1) + 1).min(len - 1);
        true
    }

    pub fn select_previous(&mut self) -> bool {
        let len = self.player.queue().len();
        if len == 0 {
            return false;
        }
        self.selected = self.selected.min(len - 1).saturating_sub(1);
        true
    }

    pub fn select_first(&mut self) -> bool {
        if self.player.queue().is_empty() {
            return false;
        }
        self.selected = 0;
        true
    }

    pub fn select_last(&mut self) -> bool {
        let len = self.player.queue().len();
        if len == 0 {
            return false;
        }
        self.selected = len - 1;
        true
    }

    pub fn selected_track(&self) -> Option<&crate::track::Track> {
        self.player.queue().get(self.selected)
    }

    fn sync_selection(&mut self) {
        if let Some(index) = self.player.queue().current_index() {
            self.selected = index;
        }
        self.last_current = self.player.queue().current_index();
        let len = self.player.queue().len();
        if len > 0 && self.selected >= len {
            self.selected = len - 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::fake::FakeBackend;
    use crate::player::PlaybackState;
    use crate::track::{Collection, CollectionKind, Track, TrackSource};
    use std::time::Duration;

    use crate::ytm::{MusicService, SearchFilter, ServiceError};

    struct FakeService;
    impl MusicService for FakeService {
        fn search_collections(
            &self,
            query: &str,
            _: SearchFilter,
        ) -> Result<Vec<Collection>, ServiceError> {
            Ok(vec![Collection {
                kind: CollectionKind::Album,
                name: format!("{query} album"),
                subtitle: "Artist · 2020".into(),
                browse_id: "MPREb_x".into(),
                artist: Some("Artist".into()),
                year: Some("2020".into()),
            }])
        }

        fn collection_tracks(&self, collection: &Collection) -> Result<Vec<Track>, ServiceError> {
            Ok((0..2)
                .map(|index| {
                    Track::new(
                        format!("{} track {index}", collection.name),
                        "Artist",
                        TrackSource::youtube_music(format!("{index:0>11}")),
                    )
                })
                .collect())
        }

        fn search(&self, query: &str) -> Result<Vec<Track>, ServiceError> {
            if query == "boom" {
                return Err(ServiceError::new("network error: offline"));
            }
            Ok((0..3)
                .map(|index| {
                    Track::new(
                        format!("{query} {index}"),
                        "Artist",
                        TrackSource::youtube_music(format!("{index:0>11}")),
                    )
                })
                .collect())
        }
    }

    fn make_search_app() -> App<FakeBackend> {
        make_app(1).with_search(ServiceWorker::spawn(FakeService))
    }

    fn type_text(app: &mut App<FakeBackend>, text: &str) {
        for c in text.chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
    }

    fn wait_for_results(app: &mut App<FakeBackend>) {
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while app.search.status == SearchStatus::Searching {
            assert!(
                std::time::Instant::now() < deadline,
                "search never finished"
            );
            std::thread::sleep(Duration::from_millis(5));
            app.tick();
        }
    }

    struct FixedLyrics(Option<crate::lyrics::Lyrics>);
    impl crate::lyrics::LyricsProvider for FixedLyrics {
        fn name(&self) -> &'static str {
            "fixed"
        }
        fn fetch(
            &self,
            _: &crate::lyrics::LyricsQuery,
        ) -> Result<Option<crate::lyrics::Lyrics>, String> {
            Ok(self.0.clone())
        }
    }

    fn synced() -> crate::lyrics::Lyrics {
        use crate::lyrics::{LyricLine, Lyrics, Timing};
        Lyrics {
            source: "fixed".into(),
            timing: Timing::Line,
            lines: vec![
                LyricLine::plain(Duration::from_secs(1), "first"),
                LyricLine::plain(Duration::from_secs(10), "second"),
            ],
        }
    }

    fn lyrics_app(result: Option<crate::lyrics::Lyrics>) -> App<FakeBackend> {
        let fetcher = LyricsFetcher::new(vec![std::sync::Arc::new(FixedLyrics(result))]);
        let mut app = make_app(2).with_lyrics(fetcher);
        app.handle_key(key(KeyCode::Char(' ')));
        app
    }

    fn wait_for_lyrics(app: &mut App<FakeBackend>) {
        for _ in 0..200 {
            app.tick();
            if app.lyrics.lyrics.is_some() || app.lyrics.status != LyricsStatus::Loading {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("lyrics never arrived");
    }

    #[test]
    fn tab_switches_pane_only_when_lyrics_are_enabled() {
        let mut app = make_app(1);
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.pane, Pane::Queue);
        assert!(app.notice.is_some());

        let mut app = lyrics_app(None);
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.pane, Pane::Lyrics);
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.pane, Pane::Queue);
    }

    #[test]
    fn lyrics_are_fetched_once_the_pane_is_open() {
        let mut app = lyrics_app(Some(synced()));
        app.tick();
        assert_eq!(app.lyrics.video_id, None, "nothing fetched while hidden");

        app.handle_key(key(KeyCode::Char('L')));
        app.tick();
        assert_eq!(app.lyrics.status, LyricsStatus::Loading);
        wait_for_lyrics(&mut app);
        assert_eq!(app.lyrics.lyrics.as_ref().unwrap().lines.len(), 2);
    }

    #[test]
    fn missing_lyrics_are_reported_and_remembered() {
        let mut app = lyrics_app(None);
        app.handle_key(key(KeyCode::Tab));
        wait_for_lyrics(&mut app);
        assert_eq!(app.lyrics.status, LyricsStatus::NotFound);
        assert!(app.lyrics.lyrics.is_none());
    }

    #[test]
    fn keys_scroll_lyrics_instead_of_the_queue() {
        let mut app = lyrics_app(Some(synced()));
        app.handle_key(key(KeyCode::Tab));
        wait_for_lyrics(&mut app);
        let selected = app.selected;

        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.lyrics.scroll, 1);
        assert_eq!(app.selected, selected);
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.lyrics.scroll, 1, "cannot scroll past the last line");
        app.handle_key(key(KeyCode::Char('g')));
        assert_eq!(app.lyrics.scroll, 0);
    }

    fn make_app(count: usize) -> App<FakeBackend> {
        let tracks: Vec<Track> = (0..count)
            .map(|index| {
                Track::new(
                    format!("Track {index}"),
                    "Artist",
                    TrackSource::youtube_music(format!("{index:0>11}")),
                )
                .with_duration(Duration::from_secs(30))
            })
            .collect();
        App::new(Player::new(FakeBackend::new(), tracks, 70))
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn space_toggles_play_and_pause() {
        let mut app = make_app(2);
        assert!(app.handle_key(key(KeyCode::Char(' '))));
        assert_eq!(app.player.state(), &PlaybackState::Loading);
        let token = app.player.token();
        app.player.backend_mut().emit_started(token);
        app.tick();
        assert_eq!(app.player.state(), &PlaybackState::Playing);

        app.handle_key(key(KeyCode::Char(' ')));
        assert_eq!(app.player.state(), &PlaybackState::Paused);
        app.handle_key(key(KeyCode::Char(' ')));
        assert_eq!(app.player.state(), &PlaybackState::Playing);
    }

    #[test]
    fn enter_plays_the_highlighted_entry() {
        let mut app = make_app(3);
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.selected, 1);
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.player.current().unwrap().title, "Track 1");
        assert_eq!(app.player.state(), &PlaybackState::Loading);
    }

    #[test]
    fn queue_selection_clamps_at_both_ends() {
        let mut app = make_app(2);
        assert!(app.handle_key(key(KeyCode::Char('j'))));
        assert_eq!(app.selected, 1);
        assert!(app.handle_key(key(KeyCode::Char('j'))));
        assert_eq!(app.selected, 1);
        assert!(app.handle_key(key(KeyCode::Char('k'))));
        assert_eq!(app.selected, 0);
        assert!(app.handle_key(key(KeyCode::Char('k'))));
        assert_eq!(app.selected, 0);
        assert!(app.handle_key(key(KeyCode::Char('G'))));
        assert_eq!(app.selected, 1);
        assert!(app.handle_key(key(KeyCode::Char('g'))));
        assert_eq!(app.selected, 0);
    }

    #[test]
    fn n_and_p_navigate_the_queue() {
        let mut app = make_app(3);
        app.handle_key(key(KeyCode::Char(' ')));
        app.handle_key(key(KeyCode::Char('n')));
        assert_eq!(app.player.current().unwrap().title, "Track 1");
        assert_eq!(app.selected, 1);
        app.handle_key(key(KeyCode::Char('p')));
        assert_eq!(app.player.current().unwrap().title, "Track 0");
        assert_eq!(app.selected, 0);
    }

    #[test]
    fn arrows_and_plus_minus_change_volume() {
        let mut app = make_app(1);
        app.handle_key(key(KeyCode::Up));
        assert_eq!(app.player.volume(), 75);
        app.handle_key(key(KeyCode::Down));
        assert_eq!(app.player.volume(), 70);
        app.handle_key(key(KeyCode::Char('+')));
        assert_eq!(app.player.volume(), 75);
        app.handle_key(key(KeyCode::Char('-')));
        assert_eq!(app.player.volume(), 70);
    }

    #[test]
    fn arrows_and_hl_seek() {
        let mut app = make_app(1);
        app.handle_key(key(KeyCode::Char(' ')));
        let token = app.player.token();
        app.player.backend_mut().emit_started(token);
        app.tick();
        app.player.backend_mut().position = Duration::from_secs(20);
        app.tick();

        assert!(app.handle_key(key(KeyCode::Right)));
        assert_eq!(app.player.position(), Duration::from_secs(25));
        assert!(app.handle_key(key(KeyCode::Char('h'))));
        assert_eq!(app.player.position(), Duration::from_secs(20));
    }

    #[test]
    fn s_stops_m_toggles_mute_and_r_retries() {
        let mut app = make_app(1);
        app.handle_key(key(KeyCode::Char(' ')));
        let token = app.player.token();
        app.player.backend_mut().emit_started(token);
        app.tick();
        app.handle_key(key(KeyCode::Char('s')));
        assert_eq!(app.player.state(), &PlaybackState::Stopped);

        app.handle_key(key(KeyCode::Char('m')));
        assert!(app.player.muted());
        app.handle_key(key(KeyCode::Char('m')));
        assert!(!app.player.muted());

        app.player.backend_mut().emit_error(token, "boom");
        app.tick();
        assert_eq!(app.player.state(), &PlaybackState::Stopped);
        app.handle_key(key(KeyCode::Char(' ')));
        assert_eq!(app.player.state(), &PlaybackState::Loading);
        let token = app.player.token();
        app.player.backend_mut().emit_error(token, "boom");
        app.tick();
        assert!(matches!(app.player.state(), PlaybackState::Error(_)));
        app.handle_key(key(KeyCode::Char('r')));
        assert_eq!(app.player.state(), &PlaybackState::Loading);
    }

    #[test]
    fn mpris_transport_commands_drive_the_player() {
        let mut app = make_app(3);
        assert!(app.handle_mpris_command(MprisCommand::Play));
        assert_eq!(app.player.state(), &PlaybackState::Loading);
        let token = app.player.token();
        app.player.backend_mut().emit_started(token);
        app.tick();
        assert_eq!(app.player.state(), &PlaybackState::Playing);

        assert!(app.handle_mpris_command(MprisCommand::Pause));
        assert_eq!(app.player.state(), &PlaybackState::Paused);
        assert!(app.handle_mpris_command(MprisCommand::PlayPause));
        assert_eq!(app.player.state(), &PlaybackState::Playing);

        assert!(app.handle_mpris_command(MprisCommand::Next));
        assert_eq!(app.player.current().unwrap().title, "Track 1");
        assert_eq!(app.selected, 1);
        assert!(app.handle_mpris_command(MprisCommand::Previous));
        assert_eq!(app.player.current().unwrap().title, "Track 0");
        assert_eq!(app.selected, 0);

        assert!(app.handle_mpris_command(MprisCommand::Stop));
        assert_eq!(app.player.state(), &PlaybackState::Stopped);
        assert!(app.handle_mpris_command(MprisCommand::Play));
        assert_eq!(app.player.state(), &PlaybackState::Loading);
        let token = app.player.token();
        app.player.backend_mut().emit_started(token);
        app.tick();
        assert_eq!(app.player.state(), &PlaybackState::Playing);

        app.player.backend_mut().position = Duration::from_secs(20);
        app.tick();
        assert!(app.handle_mpris_command(MprisCommand::Seek(5_000_000)));
        assert_eq!(app.player.position(), Duration::from_secs(25));
        assert!(app.handle_mpris_command(MprisCommand::Seek(-30_000_000)));
        assert_eq!(
            app.player.position(),
            Duration::ZERO,
            "negative targets clamp to zero"
        );

        let wrong_track = track_path("wrongtrack1");
        assert!(!app.handle_mpris_command(MprisCommand::SetPosition {
            track_id: wrong_track,
            position_us: 5_000_000,
        }));
        let right_track = track_path("00000000000");
        assert!(app.handle_mpris_command(MprisCommand::SetPosition {
            track_id: right_track.clone(),
            position_us: 12_000_000,
        }));
        assert_eq!(app.player.position(), Duration::from_secs(12));
        assert!(!app.handle_mpris_command(MprisCommand::SetPosition {
            track_id: right_track,
            position_us: -1,
        }));
        assert_eq!(app.player.position(), Duration::from_secs(12));

        assert!(app.handle_mpris_command(MprisCommand::Quit));
        assert!(app.should_quit);
    }

    #[test]
    fn mpris_settings_volume_and_open_uri_work() {
        let mut app = make_app(2);
        assert!(app.handle_mpris_command(MprisCommand::PlayPause));
        let token = app.player.token();
        app.player.backend_mut().emit_started(token);
        app.tick();

        app.handle_key(key(KeyCode::Char('m')));
        assert!(app.player.muted());
        assert!(app.handle_mpris_command(MprisCommand::SetVolume(0.5)));
        assert!(!app.player.muted(), "setting a non-zero volume unmutes");
        assert_eq!(app.player.volume(), 50);
        assert_eq!(app.player.effective_volume(), 50);
        assert!(!app.handle_mpris_command(MprisCommand::SetVolume(f64::NAN)));
        assert_eq!(app.player.volume(), 50);
        assert!(app.handle_mpris_command(MprisCommand::SetVolume(2.0)));
        assert_eq!(app.player.volume(), 100);

        for (status, expected) in [
            ("Track", Repeat::One),
            ("Playlist", Repeat::All),
            ("None", Repeat::Off),
        ] {
            assert!(app.handle_mpris_command(MprisCommand::SetLoopStatus(status.to_string())));
            assert_eq!(app.player.repeat(), expected);
        }
        assert!(!app.handle_mpris_command(MprisCommand::SetLoopStatus("Bogus".to_string())));

        assert!(app.handle_mpris_command(MprisCommand::SetShuffle(true)));
        assert!(app.player.queue().shuffled());
        assert!(app.handle_mpris_command(MprisCommand::SetShuffle(false)));
        assert!(!app.player.queue().shuffled());

        let before = app.player.queue().len();
        assert!(!app.handle_mpris_command(MprisCommand::OpenUri("not a link".to_string())));
        assert_eq!(app.player.queue().len(), before);
        assert!(app.handle_mpris_command(MprisCommand::OpenUri(
            "https://music.youtube.com/watch?v=dQw4w9WgXcQ".to_string()
        )));
        assert_eq!(app.player.queue().len(), before + 1);
        assert_eq!(
            app.player.current().unwrap().source.video_id(),
            "dQw4w9WgXcQ"
        );
        assert_eq!(app.player.state(), &PlaybackState::Loading);
        assert_eq!(app.selected, before);

        assert!(!app.handle_mpris_command(MprisCommand::Raise));
    }

    #[test]
    fn help_overlay_captures_keys_and_q_quits() {
        let mut app = make_app(1);
        app.handle_key(key(KeyCode::Char('?')));
        assert!(app.show_help);
        assert!(!app.handle_key(key(KeyCode::Char(' '))));
        assert_eq!(app.player.state(), &PlaybackState::Idle);
        app.handle_key(key(KeyCode::Esc));
        assert!(!app.show_help);

        app.handle_key(key(KeyCode::Char('?')));
        app.handle_key(key(KeyCode::Char('q')));
        assert!(app.should_quit);
    }

    #[test]
    fn q_and_ctrl_c_quit() {
        let mut app = make_app(1);
        app.handle_key(key(KeyCode::Char('q')));
        assert!(app.should_quit);
        let mut second = make_app(1);
        second.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(second.should_quit);
    }

    #[test]
    fn tick_follows_auto_advanced_tracks() {
        let mut app = make_app(2);
        app.handle_key(key(KeyCode::Char(' ')));
        let token = app.player.token();
        app.player.backend_mut().emit_started(token);
        app.tick();
        app.player.backend_mut().emit_ended(token);
        app.tick();
        assert_eq!(app.player.current().unwrap().title, "Track 1");
        assert_eq!(app.selected, 1);
    }

    #[test]
    fn key_release_events_are_ignored() {
        let mut app = make_app(1);
        let mut release = key(KeyCode::Char('q'));
        release.kind = KeyEventKind::Release;
        assert!(!app.handle_key(release));
        assert!(!app.should_quit);
    }

    #[test]
    fn slash_without_a_search_service_shows_a_notice() {
        let mut app = make_app(1);
        app.handle_key(key(KeyCode::Char('/')));
        assert_eq!(app.mode, Mode::Queue);
        assert!(app.notice.is_some());
    }

    #[test]
    fn typing_and_submitting_a_search_fills_results() {
        let mut app = make_search_app();
        app.handle_key(key(KeyCode::Char('/')));
        assert_eq!(app.mode, Mode::SearchInput);
        // Keys that are normally commands are plain text while typing.
        type_text(&mut app, "qj");
        app.handle_key(key(KeyCode::Backspace));
        assert_eq!(app.search.query, "q");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.mode, Mode::SearchResults);
        assert_eq!(app.search.status, SearchStatus::Searching);
        wait_for_results(&mut app);
        assert_eq!(app.search.status, SearchStatus::Done);
        assert_eq!(app.search.results.len(), 3);
        assert!(!app.should_quit);
    }

    #[test]
    fn search_failures_are_shown_not_fatal() {
        let mut app = make_search_app();
        app.handle_key(key(KeyCode::Char('/')));
        type_text(&mut app, "boom");
        app.handle_key(key(KeyCode::Enter));
        wait_for_results(&mut app);
        assert_eq!(
            app.search.status,
            SearchStatus::Failed("network error: offline".to_string())
        );
    }

    #[test]
    fn enter_on_a_result_replaces_the_queue_and_plays_it() {
        let mut app = make_search_app();
        app.handle_key(key(KeyCode::Char('/')));
        type_text(&mut app, "song");
        app.handle_key(key(KeyCode::Enter));
        wait_for_results(&mut app);

        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.mode, Mode::Queue);
        assert_eq!(app.player.queue().len(), 3);
        assert_eq!(app.player.current().unwrap().title, "song 1");
        assert_eq!(app.player.state(), &PlaybackState::Loading);
        assert_eq!(app.selected, 1);
    }

    #[test]
    fn tab_cycles_the_filter_and_albums_open_into_their_tracks() {
        let mut app = make_search_app();
        app.handle_key(key(KeyCode::Char('/')));
        assert_eq!(app.search.filter, SearchFilter::Songs);
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.search.filter, SearchFilter::Albums);
        type_text(&mut app, "abbey");
        app.handle_key(key(KeyCode::Enter));
        wait_for_results(&mut app);
        assert_eq!(app.search.view, ResultsView::Collections);
        assert_eq!(app.search.collections.len(), 1);

        // Track-only actions do nothing on an album row.
        app.handle_key(key(KeyCode::Char('a')));
        assert_eq!(app.player.queue().len(), 1);

        app.handle_key(key(KeyCode::Enter));
        wait_for_results(&mut app);
        assert_eq!(app.search.view, ResultsView::Tracks);
        assert_eq!(app.search.heading.as_deref(), Some("abbey album"));
        assert_eq!(app.search.results.len(), 2);

        // Esc steps back to the album list, then out of search.
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.search.view, ResultsView::Collections);
        assert_eq!(app.mode, Mode::SearchResults);
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.mode, Mode::Queue);
    }

    #[test]
    fn changing_the_filter_while_browsing_searches_again() {
        let mut app = make_search_app();
        app.handle_key(key(KeyCode::Char('/')));
        type_text(&mut app, "song");
        app.handle_key(key(KeyCode::Enter));
        wait_for_results(&mut app);
        assert_eq!(app.search.view, ResultsView::Tracks);

        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.search.status, SearchStatus::Searching);
        wait_for_results(&mut app);
        assert_eq!(app.search.view, ResultsView::Collections);

        app.handle_key(key(KeyCode::BackTab));
        assert_eq!(app.search.filter, SearchFilter::Songs);
        wait_for_results(&mut app);
        assert_eq!(app.search.view, ResultsView::Tracks);
    }

    #[test]
    fn a_appends_to_the_queue_without_interrupting_playback() {
        let mut app = make_search_app();
        app.handle_key(key(KeyCode::Char(' ')));
        app.handle_key(key(KeyCode::Char('/')));
        type_text(&mut app, "song");
        app.handle_key(key(KeyCode::Enter));
        wait_for_results(&mut app);

        let before = app.player.token();
        app.handle_key(key(KeyCode::Char('a')));
        assert_eq!(app.player.queue().len(), 2);
        assert_eq!(app.player.token(), before);
        assert!(app.notice.as_deref().unwrap().starts_with("Queued:"));
    }

    #[test]
    fn escape_leaves_search_and_stale_replies_are_ignored() {
        let mut app = make_search_app();
        app.handle_key(key(KeyCode::Char('/')));
        type_text(&mut app, "one");
        app.handle_key(key(KeyCode::Enter));
        app.handle_key(key(KeyCode::Char('/')));
        app.search.query = "two".into();
        app.handle_key(key(KeyCode::Enter));
        wait_for_results(&mut app);
        assert!(app.search.results[0].title.starts_with("two"));
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.mode, Mode::Queue);
    }

    #[test]
    fn placeholder_tracks_get_their_metadata_looked_up_once() {
        struct Details;
        impl MusicService for Details {
            fn search(&self, _: &str) -> Result<Vec<Track>, ServiceError> {
                Ok(Vec::new())
            }
            fn details(&self, video_id: &str) -> Result<crate::track::TrackInfo, ServiceError> {
                assert_eq!(video_id, "aaaaaaaaaaa");
                Ok(crate::track::TrackInfo {
                    title: Some("Real Title".into()),
                    artist: Some("Real Artist".into()),
                    album: Some("Real Album".into()),
                    year: Some("2001".into()),
                    duration: Some(Duration::from_secs(200)),
                    art: None,
                })
            }
        }
        let player = Player::new(
            FakeBackend::new(),
            vec![Track::placeholder("aaaaaaaaaaa")],
            70,
        );
        let mut app = App::new(player).with_search(ServiceWorker::spawn(Details));
        app.handle_key(key(KeyCode::Char(' ')));

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while app
            .player
            .current()
            .map_or(true, |track| track.needs_details())
        {
            assert!(
                std::time::Instant::now() < deadline,
                "details never arrived"
            );
            std::thread::sleep(Duration::from_millis(5));
            app.tick();
        }
        let current = app.player.current().unwrap();
        assert_eq!(current.title, "Real Title");
        assert_eq!(current.album_line().as_deref(), Some("Real Album · 2001"));
        assert_eq!(app.player.duration(), Some(Duration::from_secs(200)));
        // The queue entry was updated too, not just the playing copy.
        assert_eq!(app.player.queue().get(0).unwrap().artist, "Real Artist");
    }
}
