//! Lyrics: provider-independent types, parsers and the provider trait.
//!
//! Two providers ship with the player: LRCLIB (`lrclib`, plain and line-synced
//! lyrics) and LyricsPlus (`lyricsplus`, line- and word-synced lyrics). The
//! `fetcher` asks all providers in parallel and keeps the best-synced answer.

pub mod fetcher;
pub mod lrclib;
pub mod lyricsplus;

use std::time::Duration;

use serde_json::Value;

use crate::track::{Track, UNKNOWN_ARTIST};

pub use fetcher::{LyricsFetcher, LyricsReply};

/// How precisely the lyrics line up with the audio.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Timing {
    /// Unsynchronised text; scrolled by hand.
    Plain,
    /// Every line has a start time.
    Line,
    /// Lines carry per-word timings.
    Word,
}

impl Timing {
    pub fn label(self) -> &'static str {
        match self {
            Timing::Plain => "plain",
            Timing::Line => "line-synced",
            Timing::Word => "word-synced",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LyricWord {
    pub start: Duration,
    pub end: Duration,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LyricLine {
    pub start: Duration,
    pub text: String,
    /// Per-word timings; empty unless the lyrics are word-synced.
    pub words: Vec<LyricWord>,
}

impl LyricLine {
    pub fn plain(start: Duration, text: impl Into<String>) -> Self {
        Self {
            start,
            text: text.into(),
            words: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lyrics {
    /// Provider name, for the footer line.
    pub source: String,
    pub timing: Timing,
    pub lines: Vec<LyricLine>,
}

impl Lyrics {
    /// Higher is better: word-synced beats line-synced beats plain.
    pub fn rank(&self) -> u8 {
        match self.timing {
            Timing::Word => 3,
            Timing::Line => 2,
            Timing::Plain => 1,
        }
    }

    pub fn is_synced(&self) -> bool {
        self.timing != Timing::Plain
    }

    /// Index of the line being sung at `position`, if any has started.
    pub fn line_at(&self, position: Duration) -> Option<usize> {
        if !self.is_synced() {
            return None;
        }
        self.lines
            .partition_point(|line| line.start <= position)
            .checked_sub(1)
    }
}

/// What to look up. Built from a track with the usual YouTube noise removed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LyricsQuery {
    pub title: String,
    pub artist: String,
    pub album: Option<String>,
    pub duration: Option<Duration>,
}

impl LyricsQuery {
    pub fn from_track(track: &Track) -> Self {
        let artist = if track.artist == UNKNOWN_ARTIST {
            String::new()
        } else {
            primary_artist(&track.artist)
        };
        Self {
            title: clean_title(&track.title),
            artist,
            album: track
                .album
                .as_ref()
                .map(|album| album.trim().to_string())
                .filter(|album| !album.is_empty()),
            duration: track.duration,
        }
    }

    pub fn duration_secs(&self) -> Option<u64> {
        self.duration.map(|d| d.as_secs_f64().round() as u64)
    }
}

/// A source of lyrics. `Ok(None)` means "looked, nothing there"; `Err` means
/// the provider could not be reached or answered nonsense.
pub trait LyricsProvider: Send + Sync {
    fn name(&self) -> &'static str;
    fn fetch(&self, query: &LyricsQuery) -> Result<Option<Lyrics>, String>;
}

// -- Parsing ---------------------------------------------------------------

/// Parses `mm:ss.xx` (or `mm:ss`) into a duration.
fn parse_timestamp(text: &str) -> Option<Duration> {
    let (minutes, seconds) = text.split_once(':')?;
    if minutes.is_empty() || !minutes.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let minutes: u64 = minutes.parse().ok()?;
    if seconds.is_empty() || !seconds.chars().all(|c| c.is_ascii_digit() || c == '.') {
        return None;
    }
    let seconds: f64 = seconds.parse().ok()?;
    Some(Duration::from_secs_f64(minutes as f64 * 60.0 + seconds))
}

/// Removes inline `<mm:ss.xx>` word tags (enhanced LRC).
fn strip_word_tags(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find('<') {
        let Some(close) = rest[open..].find('>') else {
            break;
        };
        let inner = &rest[open + 1..open + close];
        if parse_timestamp(inner).is_some() {
            out.push_str(&rest[..open]);
            rest = &rest[open + close + 1..];
        } else {
            out.push_str(&rest[..open + close + 1]);
            rest = &rest[open + close + 1..];
        }
    }
    out.push_str(rest);
    out
}

/// Parses LRC text. Lines with several leading timestamps repeat; tags such as
/// `[ar:Artist]` are ignored. The result is sorted by start time.
pub fn parse_lrc(text: &str) -> Vec<LyricLine> {
    let mut lines = Vec::new();
    for raw in text.lines() {
        let mut rest = raw.trim_start();
        let mut stamps = Vec::new();
        while let Some(stripped) = rest.strip_prefix('[') {
            let Some(end) = stripped.find(']') else {
                break;
            };
            match parse_timestamp(&stripped[..end]) {
                Some(stamp) => stamps.push(stamp),
                None if stamps.is_empty() => {
                    // Metadata tag such as [ti:Title]: the whole line is skipped.
                    rest = "";
                    break;
                }
                None => break,
            }
            rest = &stripped[end + 1..];
        }
        if stamps.is_empty() {
            continue;
        }
        let content = strip_word_tags(rest).trim().to_string();
        for stamp in stamps {
            lines.push(LyricLine::plain(stamp, content.clone()));
        }
    }
    lines.sort_by_key(|line| line.start);
    lines
}

/// One line per row of text, all at time zero.
pub fn parse_plain(text: &str) -> Vec<LyricLine> {
    let mut lines: Vec<LyricLine> = text
        .lines()
        .map(|line| LyricLine::plain(Duration::ZERO, line.trim_end()))
        .collect();
    while lines.last().is_some_and(|line| line.text.is_empty()) {
        lines.pop();
    }
    lines
}

const NOISE_WORDS: &[&str] = &[
    "official", "video", "audio", "lyric", "lyrics", "visualizer", "visualiser", "explicit",
    "hd", "hq", "4k", "mv", "feat", "ft", "featuring", "clean", "music",
];

fn is_noise(inner: &str) -> bool {
    inner
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .any(|word| NOISE_WORDS.contains(&word) || word.starts_with("remaster"))
}

/// Strips the decorations YouTube titles carry — `(Official Video)`,
/// `[Remastered 2011]`, `- 2011 Remaster`, `(feat. X)` — which break lookups.
pub fn clean_title(title: &str) -> String {
    let chars: Vec<char> = title.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        let closer = match chars[i] {
            '(' => Some(')'),
            '[' => Some(']'),
            _ => None,
        };
        if let Some(closer) = closer {
            if let Some(offset) = chars[i + 1..].iter().position(|&c| c == closer) {
                let inner: String = chars[i + 1..i + 1 + offset].iter().collect();
                if is_noise(&inner) {
                    i += offset + 2;
                    continue;
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }

    let mut cleaned = out.split_whitespace().collect::<Vec<_>>().join(" ");
    if let Some(index) = cleaned.find(" - ") {
        if cleaned[index..].to_lowercase().contains("remaster") {
            cleaned.truncate(index);
        }
    }
    let cleaned = cleaned.trim().to_string();
    if cleaned.is_empty() {
        title.trim().to_string()
    } else {
        cleaned
    }
}

/// `"A, B & C"` → `"A"`: lyric databases index by the lead artist.
pub fn primary_artist(artist: &str) -> String {
    let lower = artist.to_lowercase();
    let mut end = artist.len();
    for separator in [", ", " & ", " x ", " feat", " ft.", " with "] {
        if let Some(index) = lower.find(separator) {
            end = end.min(index);
        }
    }
    let primary = artist[..end].trim();
    if primary.is_empty() {
        artist.trim().to_string()
    } else {
        primary.to_string()
    }
}

// -- HTTP helper -----------------------------------------------------------

pub(crate) const USER_AGENT: &str = concat!(
    "ytm-tui/",
    env!("CARGO_PKG_VERSION"),
    " (https://github.com/ytm-tui)"
);

pub(crate) enum Fetched {
    Found(Value),
    /// The server answered 4xx: there is nothing for this query.
    Missing,
    /// Network error, 5xx, or a body that is not JSON.
    Failed(String),
}

pub(crate) fn get_json(url: &str, params: &[(&str, String)], timeout: Duration) -> Fetched {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(5).min(timeout))
        .timeout(timeout)
        .user_agent(USER_AGENT)
        .build();
    let mut request = agent.get(url);
    for (key, value) in params {
        request = request.query(key, value);
    }
    match request.call() {
        Ok(response) => match response.into_json::<Value>() {
            Ok(value) => Fetched::Found(value),
            Err(error) => Fetched::Failed(format!("invalid response: {error}")),
        },
        Err(ureq::Error::Status(code, _)) if (400..500).contains(&code) => Fetched::Missing,
        Err(ureq::Error::Status(code, _)) => Fetched::Failed(format!("server error {code}")),
        Err(error) => Fetched::Failed(error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs(s: f64) -> Duration {
        Duration::from_secs_f64(s)
    }

    #[test]
    fn parses_lrc_with_metadata_and_repeated_stamps() {
        let text = "[ti:Song]\n[ar:Someone]\n[00:12.50] Hello\n[00:05.00][01:00.25]Chorus\n\n[00:20.00]\n";
        let lines = parse_lrc(text);
        let got: Vec<(Duration, &str)> = lines.iter().map(|l| (l.start, l.text.as_str())).collect();
        assert_eq!(
            got,
            vec![
                (secs(5.0), "Chorus"),
                (secs(12.5), "Hello"),
                (secs(20.0), ""),
                (secs(60.25), "Chorus"),
            ]
        );
    }

    #[test]
    fn lrc_strips_enhanced_word_tags() {
        let lines = parse_lrc("[00:01.00]<00:01.00>Hel<00:01.50>lo <b>x</b>");
        assert_eq!(lines[0].text, "Hello <b>x</b>");
    }

    #[test]
    fn plain_lyrics_drop_trailing_blank_lines() {
        let lines = parse_plain("one\n\ntwo\n\n\n");
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[2].text, "two");
    }

    #[test]
    fn cleans_youtube_titles() {
        assert_eq!(clean_title("Song (Official Video)"), "Song");
        assert_eq!(clean_title("Song [Remastered 2011] (feat. Someone)"), "Song");
        assert_eq!(clean_title("Song - 2011 Remaster"), "Song");
        assert_eq!(clean_title("Song (Live at Wembley)"), "Song (Live at Wembley)");
        assert_eq!(clean_title("(Official Video)"), "(Official Video)");
        assert_eq!(clean_title("Dashboard Confessional"), "Dashboard Confessional");
    }

    #[test]
    fn picks_the_lead_artist() {
        assert_eq!(primary_artist("A, B & C"), "A");
        assert_eq!(primary_artist("Simon & Garfunkel"), "Simon");
        assert_eq!(primary_artist("Solo Artist"), "Solo Artist");
    }

    #[test]
    fn finds_the_current_line() {
        let lyrics = Lyrics {
            source: "t".into(),
            timing: Timing::Line,
            lines: vec![
                LyricLine::plain(secs(5.0), "a"),
                LyricLine::plain(secs(10.0), "b"),
            ],
        };
        assert_eq!(lyrics.line_at(secs(1.0)), None);
        assert_eq!(lyrics.line_at(secs(5.0)), Some(0));
        assert_eq!(lyrics.line_at(secs(9.9)), Some(0));
        assert_eq!(lyrics.line_at(secs(99.0)), Some(1));
        let plain = Lyrics { timing: Timing::Plain, ..lyrics };
        assert_eq!(plain.line_at(secs(99.0)), None);
    }

    #[test]
    fn query_uses_cleaned_title_and_lead_artist() {
        use crate::track::TrackSource;
        let track = Track::new(
            "Song (Official Audio)",
            "Lead, Guest",
            TrackSource::youtube_music("aaaaaaaaaaa"),
        )
        .with_duration(Duration::from_millis(152_400));
        let query = LyricsQuery::from_track(&track);
        assert_eq!(query.title, "Song");
        assert_eq!(query.artist, "Lead");
        assert_eq!(query.duration_secs(), Some(152));
    }
}
