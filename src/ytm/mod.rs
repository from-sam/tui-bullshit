//! YouTube Music integration.
//!
//! Layering, bottom to top:
//!
//! * [`parse`]  – pure functions that turn InnerTube JSON into [`Track`]s.
//! * [`auth`]   – optional browser-cookie authentication.
//! * [`client`] – the blocking HTTP client for `music.youtube.com/youtubei`.
//! * [`worker`] – a background thread so network calls never block the UI.
//!
//! Playback is not handled here. A [`Track`] with a
//! [`TrackSource::YouTubeMusic`](crate::track::TrackSource) source is opened by
//! mpv, whose yt-dlp hook resolves the audio stream.
//!
//! The service sits behind [`MusicService`] so the app can be tested without
//! the network, exactly like `PlaybackBackend` and `FakeBackend`.

use std::fmt;

use crate::track::{Collection, CollectionKind, Track, TrackInfo};

pub mod auth;
pub mod client;
pub mod parse;
pub mod worker;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceError(pub String);

impl ServiceError {
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for ServiceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ServiceError {}

/// What a search looks for. `Songs` is YouTube Music's default search, which
/// returns playable songs and videos; the others are its album and artist
/// filters, whose results are opened to reach their tracks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchFilter {
    Songs,
    Albums,
    Artists,
}

impl SearchFilter {
    pub const ALL: [SearchFilter; 3] = [Self::Songs, Self::Albums, Self::Artists];

    pub fn label(self) -> &'static str {
        match self {
            Self::Songs => "Songs",
            Self::Albums => "Albums",
            Self::Artists => "Artists",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Songs => Self::Albums,
            Self::Albums => Self::Artists,
            Self::Artists => Self::Songs,
        }
    }

    pub fn previous(self) -> Self {
        match self {
            Self::Songs => Self::Artists,
            Self::Albums => Self::Songs,
            Self::Artists => Self::Albums,
        }
    }

    /// The `params` value YouTube Music's search uses for this filter.
    pub fn params(self) -> Option<&'static str> {
        match self {
            Self::Songs => None,
            Self::Albums => Some("EgWKAQIYAWoMEA4QChADEAQQCRAF"),
            Self::Artists => Some("EgWKAQIgAWoMEA4QChADEAQQCRAF"),
        }
    }

    pub fn collection_kind(self) -> Option<CollectionKind> {
        match self {
            Self::Songs => None,
            Self::Albums => Some(CollectionKind::Album),
            Self::Artists => Some(CollectionKind::Artist),
        }
    }
}

/// Anything that can look up playable tracks. Called from a worker thread.
pub trait MusicService: Send + 'static {
    fn search(&self, query: &str) -> Result<Vec<Track>, ServiceError>;

    /// Albums or artists matching `query`, for the album and artist filters.
    fn search_collections(
        &self,
        query: &str,
        filter: SearchFilter,
    ) -> Result<Vec<Collection>, ServiceError> {
        let _ = (query, filter);
        Err(ServiceError::new("album and artist search is not supported"))
    }

    /// The tracks of an album, or an artist's top songs.
    fn collection_tracks(&self, collection: &Collection) -> Result<Vec<Track>, ServiceError> {
        let _ = collection;
        Err(ServiceError::new("opening albums and artists is not supported"))
    }

    /// Related tracks to carry on with after `video_id` (YouTube Music radio).
    fn radio(&self, video_id: &str) -> Result<Vec<Track>, ServiceError> {
        let _ = video_id;
        Err(ServiceError::new("radio is not supported"))
    }

    /// The cover of the song release matching this title and artist, for
    /// tracks that only have a video's picture.
    fn cover(&self, title: &str, artist: &str) -> Result<Option<String>, ServiceError> {
        let _ = (title, artist);
        Ok(None)
    }

    /// Title, artist, album, year and length for one video id.
    fn details(&self, video_id: &str) -> Result<TrackInfo, ServiceError> {
        let _ = video_id;
        Err(ServiceError::new("details are not supported"))
    }
}

/// Extracts a YouTube video id from the forms users are likely to paste:
/// `ytm:ID`, `music.youtube.com/watch?v=ID`, `youtube.com/watch?v=ID`,
/// `youtu.be/ID`. Playlist-only URLs return `None`.
pub fn video_id_from_input(input: &str) -> Option<String> {
    let input = input.trim();
    if let Some(id) = input.strip_prefix("ytm:") {
        return valid_id(id).then(|| id.to_string());
    }
    let rest = input
        .strip_prefix("https://")
        .or_else(|| input.strip_prefix("http://"))?;
    let (host, path_and_query) = rest.split_once('/').unwrap_or((rest, ""));
    let host = host.strip_prefix("www.").unwrap_or(host);
    match host {
        "music.youtube.com" | "youtube.com" | "m.youtube.com" => {
            let query = path_and_query.split_once('?')?.1;
            let query = query.split('#').next().unwrap_or(query);
            query
                .split('&')
                .find_map(|pair| pair.strip_prefix("v="))
                .filter(|id| valid_id(id))
                .map(str::to_string)
        }
        "youtu.be" => {
            let id = path_and_query.split(['?', '#', '/']).next()?;
            valid_id(id).then(|| id.to_string())
        }
        _ => None,
    }
}

fn valid_id(id: &str) -> bool {
    id.len() == 11
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_ids_from_common_inputs() {
        let id = Some("dQw4w9WgXcQ".to_string());
        assert_eq!(video_id_from_input("ytm:dQw4w9WgXcQ"), id);
        assert_eq!(
            video_id_from_input("https://music.youtube.com/watch?v=dQw4w9WgXcQ&list=RDAMVM"),
            id
        );
        assert_eq!(
            video_id_from_input("https://www.youtube.com/watch?feature=share&v=dQw4w9WgXcQ"),
            id
        );
        assert_eq!(video_id_from_input("https://youtu.be/dQw4w9WgXcQ?t=5"), id);
    }

    #[test]
    fn filters_cycle_both_ways_and_only_album_and_artist_have_params() {
        let mut filter = SearchFilter::Songs;
        for _ in 0..3 {
            filter = filter.next();
        }
        assert_eq!(filter, SearchFilter::Songs);
        assert_eq!(SearchFilter::Songs.previous(), SearchFilter::Artists);
        assert_eq!(SearchFilter::Songs.params(), None);
        assert!(SearchFilter::Albums.params().is_some());
        assert_ne!(SearchFilter::Albums.params(), SearchFilter::Artists.params());
        assert_eq!(SearchFilter::Songs.collection_kind(), None);
    }

    #[test]
    fn rejects_non_video_inputs() {
        assert_eq!(video_id_from_input("ytm:short"), None);
        assert_eq!(
            video_id_from_input("https://music.youtube.com/playlist?list=PL123"),
            None
        );
        assert_eq!(video_id_from_input("https://example.test/watch?v=dQw4w9WgXcQ"), None);
        assert_eq!(video_id_from_input("song.mp3"), None);
    }
}
