//! Tracks and where their audio comes from.
//!
//! Every track is a YouTube Music video id. Tracks are handed to mpv as `music.youtube.com` watch URLs and
//! mpv's yt-dlp hook resolves the actual audio stream, so the queue, player and
//! backend need no YouTube-specific code.

use std::fmt;
use std::time::Duration;

/// Where a track's audio comes from: a YouTube Music video id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackSource {
    video_id: String,
}

impl TrackSource {
    pub fn youtube_music(video_id: impl Into<String>) -> Self {
        Self {
            video_id: video_id.into(),
        }
    }

    pub fn video_id(&self) -> &str {
        &self.video_id
    }

    /// The string handed to mpv's `loadfile` command.
    pub fn target(&self) -> String {
        watch_url(&self.video_id)
    }

    pub fn display(&self) -> String {
        format!("ytm:{}", self.video_id)
    }
}

/// The URL mpv (via yt-dlp) opens for a YouTube Music video id.
pub fn watch_url(video_id: &str) -> String {
    format!("https://music.youtube.com/watch?v={video_id}")
}

/// Shown when the artist is not known yet.
pub const UNKNOWN_ARTIST: &str = "Unknown artist";

/// Metadata returned by a details lookup. Every field is optional because
/// YouTube Music does not report all of them for every track.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrackInfo {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub year: Option<String>,
    pub duration: Option<Duration>,
    /// URL of the album, single or episode cover.
    pub art: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Track {
    pub title: String,
    pub artist: String,
    pub album: Option<String>,
    /// Release year, when YouTube Music reports one.
    pub year: Option<String>,
    /// Known from the queue, tags, or a previous load. The backend may replace it
    /// with the real stream duration once the file is open.
    pub duration: Option<Duration>,
    pub source: TrackSource,
    /// URL of the cover, when YouTube Music has reported one.
    pub art: Option<String>,
}

impl Track {
    pub fn new(title: impl Into<String>, artist: impl Into<String>, source: TrackSource) -> Self {
        Self {
            title: title.into(),
            artist: artist.into(),
            album: None,
            year: None,
            duration: None,
            source,
            art: None,
        }
    }

    /// A stand-in for a track known only by id (pasted links, `ytm:ID`).
    /// [`needs_details`](Self::needs_details) is true until a lookup fills it in.
    pub fn placeholder(video_id: impl Into<String>) -> Self {
        let video_id = video_id.into();
        Self::new(
            format!("YouTube Music {video_id}"),
            UNKNOWN_ARTIST,
            TrackSource::youtube_music(video_id),
        )
    }

    /// True when a details lookup would add something essential.
    pub fn needs_details(&self) -> bool {
        self.artist == UNKNOWN_ARTIST || self.duration.is_none()
    }

    /// Merges looked-up metadata. Fields the lookup did not find are kept.
    pub fn apply(&mut self, info: &TrackInfo) {
        if let Some(title) = &info.title {
            self.title = title.clone();
        }
        if let Some(artist) = &info.artist {
            self.artist = artist.clone();
        }
        if info.album.is_some() {
            self.album = info.album.clone();
        }
        if info.year.is_some() {
            self.year = info.year.clone();
        }
        // Keep a cover that is already there: a lookup by video id may only know
        // the video's picture, not the album's.
        if self.art.is_none() {
            self.art = info.art.clone();
        }
        if info.duration.is_some() {
            self.duration = info.duration;
        }
    }

    pub fn with_album(mut self, album: impl Into<String>) -> Self {
        self.album = Some(album.into());
        self
    }

    pub fn with_duration(mut self, duration: Duration) -> Self {
        self.duration = Some(duration);
        self
    }

    pub fn duration_secs(&self) -> Option<u64> {
        self.duration.map(|duration| duration.as_secs())
    }

    /// `Album · 2013`, or whichever part exists.
    pub fn album_line(&self) -> Option<String> {
        match (&self.album, &self.year) {
            (Some(album), Some(year)) => Some(format!("{album} · {year}")),
            (Some(album), None) => Some(album.clone()),
            (None, Some(year)) => Some(year.clone()),
            (None, None) => None,
        }
    }

    pub fn artist_line(&self) -> String {
        match &self.album {
            Some(album) if !album.is_empty() => format!("{} — {}", self.artist, album),
            _ => self.artist.clone(),
        }
    }
}

impl fmt::Display for Track {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} — {}", self.artist, self.title)
    }
}

/// What a non-track search result points at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CollectionKind {
    Album,
    Artist,
}

/// An album or artist found by a filtered search. Opening it loads its tracks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Collection {
    pub kind: CollectionKind,
    pub name: String,
    /// Second line shown in the list, e.g. `Artist · 2020`.
    pub subtitle: String,
    /// InnerTube browse id (`MPREb_…` for albums, `UC…` for artists).
    pub browse_id: String,
    /// Used for tracks that do not name their own artist.
    pub artist: Option<String>,
    pub year: Option<String>,
}

/// Formats a playback position as `m:ss` (or `h:mm:ss` past an hour).
pub fn format_time(duration: Duration) -> String {
    let total = duration.as_secs();
    let seconds = total % 60;
    let minutes = (total / 60) % 60;
    let hours = total / 3600;
    if hours > 0 {
        format!("{}:{:02}:{:02}", hours, minutes, seconds)
    } else {
        format!("{}:{:02}", minutes, seconds)
    }
}

pub fn format_optional_time(duration: Option<Duration>) -> String {
    duration
        .map(format_time)
        .unwrap_or_else(|| "--:--".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholders_need_details_until_applied() {
        let mut track = Track::placeholder("dQw4w9WgXcQ");
        assert!(track.needs_details());
        track.apply(&TrackInfo {
            title: Some("Never Gonna Give You Up".into()),
            artist: Some("Rick Astley".into()),
            album: Some("Whenever You Need Somebody".into()),
            year: Some("1987".into()),
            duration: Some(Duration::from_secs(213)),
            art: None,
        });
        assert!(!track.needs_details());
        assert_eq!(track.title, "Never Gonna Give You Up");
        assert_eq!(
            track.album_line().as_deref(),
            Some("Whenever You Need Somebody · 1987")
        );
    }

    #[test]
    fn apply_keeps_fields_the_lookup_lacks() {
        let mut track = Track::new("T", "A", TrackSource::youtube_music("aaaaaaaaaaa"))
            .with_album("Keep")
            .with_duration(Duration::from_secs(60));
        track.apply(&TrackInfo {
            artist: Some("B".into()),
            ..TrackInfo::default()
        });
        assert_eq!(track.artist, "B");
        assert_eq!(track.album.as_deref(), Some("Keep"));
        assert_eq!(track.duration, Some(Duration::from_secs(60)));
    }

    #[test]
    fn formats_short_and_long_durations() {
        assert_eq!(format_time(Duration::from_secs(0)), "0:00");
        assert_eq!(format_time(Duration::from_secs(65)), "1:05");
        assert_eq!(format_time(Duration::from_secs(3661)), "1:01:01");
        assert_eq!(format_optional_time(None), "--:--");
    }

    #[test]
    fn youtube_music_sources_resolve_to_watch_urls() {
        let source = TrackSource::youtube_music("dQw4w9WgXcQ");
        assert_eq!(
            source.target(),
            "https://music.youtube.com/watch?v=dQw4w9WgXcQ"
        );
        assert_eq!(source.display(), "ytm:dQw4w9WgXcQ");
    }

    #[test]
    fn artist_line_includes_album_when_present() {
        let track = Track::new(
            "Song",
            "Artist",
            TrackSource::youtube_music("aaaaaaaaaaa"),
        )
        .with_album("Album");
        assert_eq!(track.artist_line(), "Artist — Album");
    }
}
