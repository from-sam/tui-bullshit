//! Exercises the real HTTP path of `YtmClient` against a local mock server.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::thread;

use ytm_tui::track::TrackSource;
use ytm_tui::ytm::auth::Auth;
use ytm_tui::ytm::client::YtmClient;
use ytm_tui::ytm::{MusicService, SearchFilter};

const BODY: &str = r#"{"contents":{"items":[{"musicResponsiveListItemRenderer":{
  "playlistItemData":{"videoId":"dQw4w9WgXcQ"},
  "flexColumns":[
    {"musicResponsiveListItemFlexColumnRenderer":{"text":{"runs":[{"text":"Never Gonna Give You Up"}]}}},
    {"musicResponsiveListItemFlexColumnRenderer":{"text":{"runs":[
      {"text":"Song"},{"text":" • "},{"text":"Rick Astley"},{"text":" • "},{"text":"3:33"}]}}}
  ]}}]}}"#;

/// Serves one canned response and returns the raw request it received.
fn serve_once(status: &str, body: &'static str) -> (String, thread::JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let status = status.to_string();
    let handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let read = stream.read(&mut chunk).unwrap();
            request.extend_from_slice(&chunk[..read]);
            let text = String::from_utf8_lossy(&request);
            if let Some(split) = text.find("\r\n\r\n") {
                let length = text[..split]
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|v| v.trim().parse::<usize>().unwrap())
                    })
                    .unwrap_or(0);
                if request.len() >= split + 4 + length {
                    break;
                }
            }
        }
        write!(
            stream,
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        String::from_utf8_lossy(&request).into_owned()
    });
    (url, handle)
}

#[test]
fn anonymous_search_posts_the_query_and_parses_tracks() {
    let (url, server) = serve_once("200 OK", BODY);
    let tracks = YtmClient::new(None)
        .with_endpoint(url)
        .search("never gonna")
        .unwrap();

    let request = server.join().unwrap();
    assert!(
        request.starts_with("POST /search?prettyPrint=false"),
        "{request}"
    );
    assert!(request.contains("\"query\":\"never gonna\""));
    assert!(request.contains("WEB_REMIX"));
    assert!(!request.to_ascii_lowercase().contains("authorization:"));

    assert_eq!(tracks.len(), 1);
    assert_eq!(tracks[0].artist, "Rick Astley");
    assert_eq!(tracks[0].source, TrackSource::youtube_music("dQw4w9WgXcQ"));
}

#[test]
fn authenticated_search_signs_the_request() {
    let (url, server) = serve_once("200 OK", BODY);
    let auth = Auth::parse("SAPISID=secret; SID=abc").unwrap();
    YtmClient::new(Some(auth))
        .with_endpoint(url)
        .search("x")
        .unwrap();

    let request = server.join().unwrap().to_ascii_lowercase();
    assert!(
        request.contains("cookie: sapisid=secret; sid=abc"),
        "{request}"
    );
    assert!(request.contains("authorization: sapisidhash "));
    assert!(request.contains("x-origin: https://music.youtube.com"));
}

#[test]
fn http_errors_are_reported_readably() {
    let (url, server) = serve_once("403 Forbidden", "{}");
    let error = YtmClient::new(None)
        .with_endpoint(url)
        .search("x")
        .unwrap_err();
    server.join().unwrap();
    assert!(error.0.contains("cookies may have expired"), "{error}");
}

const ALBUMS_BODY: &str = r#"{"contents":{"items":[{"musicResponsiveListItemRenderer":{
  "navigationEndpoint":{"browseEndpoint":{"browseId":"MPREb_abc"}},
  "flexColumns":[
    {"musicResponsiveListItemFlexColumnRenderer":{"text":{"runs":[{"text":"Abbey Road"}]}}},
    {"musicResponsiveListItemFlexColumnRenderer":{"text":{"runs":[
      {"text":"Album"},{"text":" • "},{"text":"The Beatles"},{"text":" • "},{"text":"1969"}]}}}
  ]}}]}}"#;

#[test]
fn album_search_sends_the_filter_params_and_parses_albums() {
    let (url, server) = serve_once("200 OK", ALBUMS_BODY);
    let albums = YtmClient::new(None)
        .with_endpoint(url)
        .search_collections("abbey road", SearchFilter::Albums)
        .unwrap();

    let request = server.join().unwrap();
    assert!(
        request.starts_with("POST /search?prettyPrint=false"),
        "{request}"
    );
    assert!(request.contains("\"query\":\"abbey road\""));
    assert!(request.contains("\"params\":\"EgWKAQIYAWoMEA4QChADEAQQCRAF\""));

    assert_eq!(albums.len(), 1);
    assert_eq!(albums[0].name, "Abbey Road");
    assert_eq!(albums[0].browse_id, "MPREb_abc");
    assert_eq!(albums[0].artist.as_deref(), Some("The Beatles"));
}

const ALBUM_PAGE_BODY: &str = r#"{"contents":{"items":[{"musicResponsiveListItemRenderer":{
  "playlistItemData":{"videoId":"dQw4w9WgXcQ"},
  "flexColumns":[
    {"musicResponsiveListItemFlexColumnRenderer":{"text":{"runs":[{"text":"Come Together"}]}}}
  ],
  "fixedColumns":[{"musicResponsiveListItemFixedColumnRenderer":{"text":{"runs":[{"text":"4:19"}]}}}]
}}]}}"#;

#[test]
fn opening_an_album_browses_it_and_fills_in_the_album_artist() {
    use ytm_tui::track::{Collection, CollectionKind};
    let (url, server) = serve_once("200 OK", ALBUM_PAGE_BODY);
    let album = Collection {
        kind: CollectionKind::Album,
        name: "Abbey Road".into(),
        subtitle: String::new(),
        browse_id: "MPREb_abc".into(),
        artist: Some("The Beatles".into()),
        year: Some("1969".into()),
    };
    let tracks = YtmClient::new(None)
        .with_endpoint(url)
        .collection_tracks(&album)
        .unwrap();

    let request = server.join().unwrap();
    assert!(
        request.starts_with("POST /browse?prettyPrint=false"),
        "{request}"
    );
    assert!(request.contains("\"browseId\":\"MPREb_abc\""));

    assert_eq!(tracks.len(), 1);
    assert_eq!(tracks[0].title, "Come Together");
    assert_eq!(tracks[0].artist, "The Beatles");
    assert_eq!(tracks[0].album.as_deref(), Some("Abbey Road"));
    assert_eq!(
        tracks[0].duration,
        Some(std::time::Duration::from_secs(259))
    );
}

const NEXT_BODY: &str = r#"{"contents":{"panel":{"contents":[{"playlistPanelVideoRenderer":{
  "videoId":"dQw4w9WgXcQ",
  "title":{"runs":[{"text":"Never Gonna Give You Up"}]},
  "longBylineText":{"runs":[{"text":"Rick Astley"},{"text":" • "},{"text":"Whenever You Need Somebody"},{"text":" • "},{"text":"1987"}]},
  "lengthText":{"runs":[{"text":"3:33"}]}
}}]}}}"#;

#[test]
fn details_posts_to_next_and_parses_metadata() {
    use ytm_tui::ytm::MusicService as _;
    let (url, server) = serve_once("200 OK", NEXT_BODY);
    let info = YtmClient::new(None)
        .with_endpoint(url)
        .details("dQw4w9WgXcQ")
        .unwrap();

    let request = server.join().unwrap();
    assert!(
        request.starts_with("POST /next?prettyPrint=false"),
        "{request}"
    );
    assert!(request.contains("\"videoId\":\"dQw4w9WgXcQ\""));

    assert_eq!(info.artist.as_deref(), Some("Rick Astley"));
    assert_eq!(info.album.as_deref(), Some("Whenever You Need Somebody"));
    assert_eq!(info.year.as_deref(), Some("1987"));
    assert_eq!(info.duration, Some(std::time::Duration::from_secs(213)));
}
