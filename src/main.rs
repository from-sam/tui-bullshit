use std::io::{self, IsTerminal};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use crossterm::event::{self, Event, KeyEventKind};
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use crossterm::{cursor, execute};
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;

use ytm_tui::app::{App, LyricsStatus, SearchStatus, HELP_LINES, KEY_HINTS};
use ytm_tui::art::{self, ArtFetcher, ArtMode, KittyPainter};
use ytm_tui::backend::mpv::MpvBackend;
use ytm_tui::player::{Player, DEFAULT_PREFETCH, MAX_PREFETCH, PlaybackState};
use ytm_tui::track::Track;
use ytm_tui::ui;
use ytm_tui::ytm::auth::{self, Auth};
use ytm_tui::ytm::client::YtmClient;
use ytm_tui::lyrics::LyricsFetcher;
use ytm_tui::ytm::worker::ServiceWorker;
use ytm_tui::ytm::{video_id_from_input, MusicService};
use ytm_tui::mpris::{self, MprisService};
use ytm_tui::notify::{self, Notifier};
use ytm_tui::scrobble::LastFmScrobbler;

const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, PartialEq, Eq)]
struct Options {
    paths: Vec<String>,
    volume: u8,
    prefetch: usize,
    help: bool,
    version: bool,
    list_keys: bool,
    search: Option<String>,
    cookies: Option<PathBuf>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            paths: Vec::new(),
            volume: 70,
            prefetch: DEFAULT_PREFETCH,
            help: false,
            version: false,
            list_keys: false,
            search: None,
            cookies: None,
        }
    }
}

fn parse_args(args: impl IntoIterator<Item = String>) -> Result<Options> {
    let mut options = Options::default();
    let mut args = args.into_iter();
    let mut positional_only = false;

    while let Some(arg) = args.next() {
        if positional_only {
            options.paths.push(arg);
            continue;
        }
        match arg.as_str() {
            "--" => positional_only = true,
            "-h" | "--help" => options.help = true,
            "-V" | "--version" => options.version = true,
            "--list-keys" => options.list_keys = true,
            "--search" => {
                options.search = Some(
                    args.next()
                        .ok_or_else(|| anyhow!("--search needs a query"))?,
                );
            }
            "--cookies" => {
                options.cookies = Some(PathBuf::from(
                    args.next()
                        .ok_or_else(|| anyhow!("--cookies needs a file path"))?,
                ));
            }
            _ if arg.starts_with("--search=") => {
                options.search = Some(arg["--search=".len()..].to_string());
            }
            _ if arg.starts_with("--cookies=") => {
                options.cookies = Some(PathBuf::from(&arg["--cookies=".len()..]));
            }
            "--volume" => {
                let value = args
                    .next()
                    .ok_or_else(|| anyhow!("--volume needs a value between 0 and 100"))?;
                options.volume = parse_volume(&value)?;
            }
            _ if arg.starts_with("--volume=") => {
                options.volume = parse_volume(&arg["--volume=".len()..])?;
            }
            "--prefetch" => {
                let value = args.next().ok_or_else(|| {
                    anyhow!("--prefetch needs a value between 0 and {MAX_PREFETCH}")
                })?;
                options.prefetch = parse_prefetch(&value)?;
            }
            _ if arg.starts_with("--prefetch=") => {
                options.prefetch = parse_prefetch(&arg["--prefetch=".len()..])?;
            }
            _ if arg.starts_with('-') && arg.len() > 1 => {
                bail!("unknown option `{arg}` (try --help)");
            }
            _ => options.paths.push(arg),
        }
    }
    Ok(options)
}

fn parse_volume(value: &str) -> Result<u8> {
    let volume: u8 = value
        .parse()
        .map_err(|_| anyhow!("invalid volume `{value}`: expected 0-100"))?;
    if volume > 100 {
        bail!("invalid volume `{value}`: expected 0-100");
    }
    Ok(volume)
}

fn parse_prefetch(value: &str) -> Result<usize> {
    let count: usize = value
        .parse()
        .map_err(|_| anyhow!("invalid prefetch `{value}`: expected 0-{MAX_PREFETCH}"))?;
    if count > MAX_PREFETCH {
        bail!("invalid prefetch `{value}`: expected 0-{MAX_PREFETCH}");
    }
    Ok(count)
}

fn help_text() -> String {
    format!(
        "\
ytm-tui {VERSION} — a terminal YouTube Music player

USAGE:
    ytm-tui [OPTIONS] [VIDEO_ID_OR_LINK]...

    With no arguments, ytm-tui opens with an empty queue and the search
    prompt ready. Press / at any time to search again.

OPTIONS:
    --search <QUERY>   Search YouTube Music and queue the results
    --cookies <FILE>   Browser cookies for signed-in playback (Premium quality,
                       age-restricted tracks). A Cookie header or Netscape
                       cookies.txt. Default: ~/.config/ytm-tui/cookies.txt
    --volume <0-100>   Initial volume (default: 70)
    --prefetch <0-5>   Resolve this many upcoming tracks' streams in the
                       background so skipping is instant (default: 1, 0 = off)
    --list-keys        Print the key bindings and exit
    -h, --help         Print this help
    -V, --version      Print the version

TRACKS:
    `ytm:VIDEO_ID`, or a music.youtube.com / youtube.com / youtu.be watch link.

ENVIRONMENT:
    YTM_TUI_MPV        mpv executable to use (default: mpv)
    YTM_TUI_YTDLP      yt-dlp executable used for prefetching (default: yt-dlp)
    YTM_TUI_COOKIES    Cookie file to use instead of the default path
    YTM_TUI_ART        Cover art: kitty, blocks or off (default: detected)
    YTM_TUI_MPRIS      Set to 0/off to disable the MPRIS D-Bus service
    YTM_TUI_NOTIFY     Set to 0/off to disable desktop notifications
    YTM_TUI_SCROBBLE_CONFIG  Last.fm credentials file
                       (default: ~/.config/ytm-tui/scrobble.conf)
    YTM_TUI_LASTFM_API_KEY, YTM_TUI_LASTFM_API_SECRET,
    YTM_TUI_LASTFM_SESSION_KEY  Last.fm credentials; scrobbling stays off
                       until these (or scrobble.conf) are configured

REQUIREMENTS:
    mpv and yt-dlp must be installed, and mpv must be able to open an audio
    output device.
"
    )
}

fn print_keys() {
    println!("Key bindings:");
    for (keys, description) in HELP_LINES {
        println!("  {keys:<8}  {description}");
    }
    println!();
    println!("Footer hints: {}", footer_hint_text());
}

fn footer_hint_text() -> String {
    KEY_HINTS
        .iter()
        .map(|(key, label)| format!("{key} {label}"))
        .collect::<Vec<_>>()
        .join("  ")
}

fn run() -> Result<()> {
    let options = parse_args(std::env::args().skip(1))?;
    if options.help {
        print!("{}", help_text());
        return Ok(());
    }
    if options.version {
        println!("ytm-tui {VERSION}");
        return Ok(());
    }
    if options.list_keys {
        print_keys();
        return Ok(());
    }

    let auth = load_auth(&options)?;
    let client = YtmClient::new(auth.clone());

    let mut tracks = collect_tracks(&options.paths)?;
    if let Some(query) = &options.search {
        eprintln!("ytm-tui: searching YouTube Music for `{query}`...");
        let results = client
            .search(query)
            .map_err(|error| anyhow!("search failed: {error}"))?;
        if results.is_empty() {
            bail!("no playable results for `{query}`");
        }
        tracks.extend(results);
    }

    run_tui(tracks, options.volume, options.prefetch, client, auth.as_ref())
}

/// Cookies from `--cookies`, else the default file if it exists. An explicit
/// path that fails to load is an error; a broken default only warns, so a stale
/// file never stops the player from starting.
fn load_auth(options: &Options) -> Result<Option<Auth>> {
    if let Some(path) = &options.cookies {
        let auth = Auth::from_file(path).map_err(|error| anyhow!("--cookies: {error}"))?;
        return Ok(Some(auth));
    }
    let Some(path) = auth::default_cookie_path().filter(|path| path.is_file()) else {
        return Ok(None);
    };
    match Auth::from_file(&path) {
        Ok(auth) => Ok(Some(auth)),
        Err(error) => {
            eprintln!("ytm-tui: ignoring {}: {error}", path.display());
            Ok(None)
        }
    }
}

fn run_tui(
    tracks: Vec<Track>,
    volume: u8,
    prefetch: usize,
    client: YtmClient,
    auth: Option<&Auth>,
) -> Result<()> {
    if !io::stdout().is_terminal() {
        bail!("ytm-tui is an interactive TUI; run it in a terminal");
    }

    let cookies = auth.and_then(Auth::netscape_path);
    let backend = MpvBackend::spawn_with(volume, cookies).map_err(|error| anyhow!("{error}"))?;
    let start_with_search = tracks.is_empty();
    let mut player = Player::new(backend, tracks, volume);
    player.set_prefetch_ahead(prefetch);
    let mut app = App::new(player)
        .with_search(ServiceWorker::spawn(client))
        .with_lyrics(LyricsFetcher::standard());
    let art_mode = art::detect_mode();
    if art_mode != ArtMode::Off {
        app = app.with_art(ArtFetcher::spawn(), art_mode == ArtMode::Kitty);
    }
    if start_with_search {
        app = app.start_in_search();
    }
    if mpris::enabled() {
        match MprisService::start() {
            Ok(service) => app = app.with_mpris(service),
            Err(error) => eprintln!("ytm-tui: MPRIS unavailable: {error}"),
        }
    }
    if notify::enabled() {
        app = app.with_notifier(Notifier::spawn());
    }
    match LastFmScrobbler::from_env() {
        Ok(Some(scrobbler)) => app = app.with_scrobbler(scrobbler),
        Ok(None) => {}
        Err(error) => eprintln!("ytm-tui: scrobbling disabled: {error}"),
    }

    enable_raw_mode().context("failed to enable raw mode")?;
    let mut stdout = io::stdout();
    if let Err(error) = execute!(stdout, EnterAlternateScreen, cursor::Hide) {
        let _ = disable_raw_mode();
        return Err(error).context("failed to enter the alternate screen");
    }

    let mut terminal = match Terminal::new(CrosstermBackend::new(stdout)) {
        Ok(terminal) => terminal,
        Err(error) => {
            let _ = disable_raw_mode();
            let _ = execute!(io::stdout(), LeaveAlternateScreen, cursor::Show);
            return Err(error).context("failed to create the terminal");
        }
    };

    let result = event_loop(&mut terminal, &mut app);

    let _ = disable_raw_mode();
    let _ = execute!(terminal.backend_mut(), LeaveAlternateScreen, cursor::Show);
    let _ = terminal.show_cursor();
    app.shutdown();
    result
}

fn event_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut App<MpvBackend>,
) -> Result<()> {
    let mut painter = KittyPainter::default();
    // Redraw at least this often while something is animating (playback or a
    // pending async lookup showing a spinner) so the UI stays smooth.
    let active_draw_interval = Duration::from_millis(200);
    let mut last_draw = Instant::now();
    // Set on startup, after terminal input, and after a resize so the screen is
    // always redrawn for changes that don't come through `tick`.
    let mut dirty = true;
    while !app.should_quit {
        let changed = app.tick();
        let playing = matches!(
            app.player.state(),
            PlaybackState::Playing | PlaybackState::Buffering | PlaybackState::Loading
        );
        let pending = app.search.status == SearchStatus::Searching
            || matches!(app.lyrics.status, LyricsStatus::Loading);
        let animating = playing || pending;

        let should_draw =
            dirty || changed || (animating && last_draw.elapsed() >= active_draw_interval);
        if should_draw {
            dirty = false;
            terminal
                .draw(|frame| ui::draw(frame, app))
                .context("failed to draw the interface")?;
            painter
                .sync(&mut io::stdout(), app.art_slot.get(), app.cover.as_ref())
                .context("failed to draw the cover art")?;
            last_draw = Instant::now();
        }

        // Poll quickly while something is happening (position updates, backend
        // events, search/lyrics spinners). While an MPRIS service is attached,
        // keep the idle poll short enough that remote commands feel immediate.
        // Otherwise sleep longer while completely idle so the CPU can rest;
        // input still wakes us immediately.
        let timeout = if playing {
            Duration::from_millis(50)
        } else if pending || app.mpris_active() {
            Duration::from_millis(100)
        } else {
            Duration::from_millis(1000)
        };
        if event::poll(timeout).context("failed to poll terminal events")? {
            match event::read().context("failed to read a terminal event")? {
                Event::Key(key)
                    if matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) =>
                {
                    app.handle_key(key);
                    dirty = true;
                }
                // Resizing clears the screen, images included.
                Event::Resize(..) => {
                    painter.reset(&mut io::stdout())?;
                    dirty = true;
                }
                _ => {}
            }
        }
    }
    painter.reset(&mut io::stdout())?;
    Ok(())
}

fn collect_tracks(inputs: &[String]) -> Result<Vec<Track>> {
    inputs
        .iter()
        .map(|input| {
            let video_id = video_id_from_input(input).ok_or_else(|| {
                anyhow!("`{input}` is not a YouTube Music track (use ytm:VIDEO_ID or a watch link)")
            })?;
            Ok(Track::placeholder(video_id))
        })
        .collect()
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("ytm-tui: {error:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ytm_tui::track::TrackSource;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|value| value.to_string()).collect()
    }

    #[test]
    fn defaults_to_volume_70_and_no_inputs() {
        let options = parse_args(args(&[])).unwrap();
        assert_eq!(options, Options::default());
        assert_eq!(options.volume, 70);
        assert!(options.paths.is_empty());
    }

    #[test]
    fn parses_volume_flags_and_inputs() {
        let options = parse_args(args(&["--volume", "80", "ytm:dQw4w9WgXcQ"])).unwrap();
        assert_eq!(options.volume, 80);
        assert_eq!(options.paths, vec!["ytm:dQw4w9WgXcQ"]);
        assert_eq!(parse_args(args(&["--volume=0"])).unwrap().volume, 0);
    }

    #[test]
    fn rejects_bad_volume_and_unknown_options() {
        assert!(parse_args(args(&["--volume", "101"])).is_err());
        assert!(parse_args(args(&["--volume", "abc"])).is_err());
        assert!(parse_args(args(&["--volume"])).is_err());
        assert!(parse_args(args(&["--nope"])).is_err());
        assert!(parse_args(args(&["--demo"])).is_err());
    }

    #[test]
    fn prefetch_defaults_to_one_and_accepts_zero_to_five() {
        assert_eq!(parse_args(args(&[])).unwrap().prefetch, 1);
        assert_eq!(parse_args(args(&["--prefetch", "0"])).unwrap().prefetch, 0);
        assert_eq!(parse_args(args(&["--prefetch=5"])).unwrap().prefetch, 5);
        assert!(parse_args(args(&["--prefetch", "6"])).is_err());
        assert!(parse_args(args(&["--prefetch", "-1"])).is_err());
        assert!(parse_args(args(&["--prefetch", "many"])).is_err());
        assert!(parse_args(args(&["--prefetch"])).is_err());
    }

    #[test]
    fn parses_search_and_cookies() {
        let options =
            parse_args(args(&["--search", "daft punk", "--cookies=/tmp/c.txt"])).unwrap();
        assert_eq!(options.search.as_deref(), Some("daft punk"));
        assert_eq!(options.cookies, Some(PathBuf::from("/tmp/c.txt")));
        assert!(parse_args(args(&["--search"])).is_err());
        assert!(parse_args(args(&["--cookies"])).is_err());
    }

    #[test]
    fn double_dash_treats_the_rest_as_inputs() {
        let options = parse_args(args(&["--", "--not-a-flag"])).unwrap();
        assert_eq!(options.paths, vec!["--not-a-flag"]);
    }

    #[test]
    fn youtube_links_become_youtube_music_tracks() {
        let tracks = collect_tracks(&[
            "ytm:dQw4w9WgXcQ".to_string(),
            "https://music.youtube.com/watch?v=aaaaaaaaaaa".to_string(),
        ])
        .unwrap();
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0].source, TrackSource::youtube_music("dQw4w9WgXcQ"));
        assert_eq!(tracks[1].source, TrackSource::youtube_music("aaaaaaaaaaa"));
        assert!(tracks.iter().all(Track::needs_details));
    }

    #[test]
    fn anything_else_is_rejected_with_a_hint() {
        let error = collect_tracks(&["song.mp3".to_string()]).unwrap_err();
        assert!(error.to_string().contains("not a YouTube Music track"));
    }
}
