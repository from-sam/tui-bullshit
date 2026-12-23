//! Blocking client for YouTube Music's InnerTube web API.
//!
//! This is the same API `music.youtube.com` itself calls, and the one both
//! `ytmusicapi` (used by ytm-player) and ytm-rs are built on. It is
//! undocumented, so [`parse`](super::parse) is written to tolerate change.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use super::auth::{Auth, ORIGIN};
use super::{parse, MusicService, SearchFilter, ServiceError};
use crate::track::{Collection, Track, TrackInfo};

const ENDPOINT: &str = "https://music.youtube.com/youtubei/v1";
const CLIENT_VERSION: &str = "1.20250101.01.00";
/// Search filter that returns song releases only, no videos.
const SONG_PARAMS: &str = "EgWKAQIIAWoMEA4QChADEAQQCRAF";
const USER_AGENT: &str =
    "Mozilla/5.0 (X11; Linux x86_64; rv:128.0) Gecko/20100101 Firefox/128.0";

pub struct YtmClient {
    agent: ureq::Agent,
    auth: Option<Auth>,
    endpoint: String,
}

impl YtmClient {
    pub fn new(auth: Option<Auth>) -> Self {
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(8))
            .timeout(Duration::from_secs(20))
            .build();
        Self {
            agent,
            auth,
            endpoint: ENDPOINT.to_string(),
        }
    }

    pub fn is_authenticated(&self) -> bool {
        self.auth.is_some()
    }

    /// Overrides the API base URL (used by tests against a local server).
    pub fn with_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint = endpoint.into();
        self
    }

    fn post(&self, path: &str, body: &Value) -> Result<Value, ServiceError> {
        let url = format!("{}/{path}?prettyPrint=false", self.endpoint);
        let mut request = self
            .agent
            .post(&url)
            .set("User-Agent", USER_AGENT)
            .set("Content-Type", "application/json")
            .set("Accept-Language", "en-US,en;q=0.5")
            .set("Origin", ORIGIN)
            .set("Referer", &format!("{ORIGIN}/"));

        if let Some(auth) = &self.auth {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|elapsed| elapsed.as_secs())
                .unwrap_or(0);
            request = request
                .set("Cookie", auth.cookie_header())
                .set("Authorization", &auth.authorization(now))
                .set("X-Goog-AuthUser", "0")
                .set("X-Origin", ORIGIN);
        }

        match request.send_json(body) {
            Ok(response) => response
                .into_json::<Value>()
                .map_err(|error| ServiceError::new(format!("unreadable response: {error}"))),
            Err(ureq::Error::Status(code, _)) => Err(ServiceError::new(match code {
                401 | 403 => format!("YouTube Music rejected the request ({code}); cookies may have expired"),
                429 => "YouTube Music is rate limiting requests (429); wait a moment".to_string(),
                _ => format!("YouTube Music returned HTTP {code}"),
            })),
            Err(error) => Err(ServiceError::new(format!("network error: {error}"))),
        }
    }
}

pub fn context() -> Value {
    json!({
        "client": {
            "clientName": "WEB_REMIX",
            "clientVersion": CLIENT_VERSION,
            "hl": "en",
            "gl": "US"
        }
    })
}

pub fn search_body(query: &str) -> Value {
    json!({ "context": context(), "query": query })
}

/// A search restricted to one result type (`params` comes from [`SearchFilter`]).
pub fn filtered_search_body(query: &str, params: &str) -> Value {
    json!({ "context": context(), "query": query, "params": params })
}

pub fn browse_body(browse_id: &str) -> Value {
    json!({ "context": context(), "browseId": browse_id })
}

pub fn details_body(video_id: &str) -> Value {
    json!({
        "context": context(),
        "videoId": video_id,
        "playlistId": format!("RDAMVM{video_id}"),
        "isAudioOnly": true
    })
}

impl MusicService for YtmClient {
    fn details(&self, video_id: &str) -> Result<TrackInfo, ServiceError> {
        let response = self.post("next", &details_body(video_id))?;
        parse::track_details(&response, video_id)
            .ok_or_else(|| ServiceError::new("no details found for this track"))
    }

    fn cover(&self, title: &str, artist: &str) -> Result<Option<String>, ServiceError> {
        let query = format!("{artist} {title}");
        let response = self.post("search", &filtered_search_body(&query, SONG_PARAMS))?;
        Ok(parse::matching_cover(
            &parse::search_results(&response),
            title,
            artist,
        ))
    }

    fn radio(&self, video_id: &str) -> Result<Vec<Track>, ServiceError> {
        // The same watch queue the details come from; the rest of it is the radio.
        let response = self.post("next", &details_body(video_id))?;
        Ok(parse::radio_tracks(&response, video_id))
    }

    fn search_collections(
        &self,
        query: &str,
        filter: SearchFilter,
    ) -> Result<Vec<Collection>, ServiceError> {
        let query = query.trim();
        let (Some(kind), Some(params)) = (filter.collection_kind(), filter.params()) else {
            return Ok(Vec::new());
        };
        if query.is_empty() {
            return Ok(Vec::new());
        }
        let response = self.post("search", &filtered_search_body(query, params))?;
        Ok(parse::collection_results(&response, kind))
    }

    fn collection_tracks(&self, collection: &Collection) -> Result<Vec<Track>, ServiceError> {
        let response = self.post("browse", &browse_body(&collection.browse_id))?;
        let tracks = parse::collection_tracks(&response, collection);
        if tracks.is_empty() {
            Err(ServiceError::new(format!("no tracks found for {}", collection.name)))
        } else {
            Ok(tracks)
        }
    }

    fn search(&self, query: &str) -> Result<Vec<Track>, ServiceError> {
        let query = query.trim();
        if query.is_empty() {
            return Ok(Vec::new());
        }
        let response = self.post("search", &search_body(query))?;
        Ok(parse::search_results(&response))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_body_uses_the_web_remix_client() {
        let body = search_body("daft punk");
        assert_eq!(body["query"], "daft punk");
        assert_eq!(body["context"]["client"]["clientName"], "WEB_REMIX");
    }

    #[test]
    fn filtered_and_browse_bodies_carry_their_ids() {
        let body = filtered_search_body("daft punk", "PARAMS");
        assert_eq!(body["query"], "daft punk");
        assert_eq!(body["params"], "PARAMS");
        assert_eq!(browse_body("MPREb_x")["browseId"], "MPREb_x");
    }

    #[test]
    fn details_body_asks_for_the_watch_queue_of_the_track() {
        let body = details_body("dQw4w9WgXcQ");
        assert_eq!(body["videoId"], "dQw4w9WgXcQ");
        assert_eq!(body["playlistId"], "RDAMVMdQw4w9WgXcQ");
    }

    #[test]
    fn blank_queries_do_not_hit_the_network() {
        // The endpoint is unroutable; reaching it would error rather than succeed.
        let client = YtmClient::new(None).with_endpoint("http://127.0.0.1:9");
        assert_eq!(client.search("   ").unwrap(), Vec::new());
    }

    #[test]
    fn network_failures_become_service_errors() {
        let client = YtmClient::new(None).with_endpoint("http://127.0.0.1:9");
        let error = client.search("x").unwrap_err();
        assert!(error.0.contains("network error"), "{error}");
    }
}
