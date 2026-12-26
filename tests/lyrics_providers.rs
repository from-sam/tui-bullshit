//! Exercises the real HTTP path of both lyrics providers against local mock servers.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::thread;
use std::time::Duration;

use ytm_tui::lyrics::lrclib::Lrclib;
use ytm_tui::lyrics::lyricsplus::LyricsPlus;
use ytm_tui::lyrics::{LyricsProvider, LyricsQuery, Timing};

/// Serves the given responses in order (one connection each) and returns the
/// request lines it saw.
fn serve(
    responses: Vec<(&'static str, &'static str)>,
) -> (String, thread::JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let handle = thread::spawn(move || {
        let mut seen = Vec::new();
        for (status, body) in responses {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut chunk = [0u8; 4096];
            while !String::from_utf8_lossy(&request).contains("\r\n\r\n") {
                let read = stream.read(&mut chunk).unwrap();
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&chunk[..read]);
            }
            let text = String::from_utf8_lossy(&request).into_owned();
            seen.push(text.lines().next().unwrap_or_default().to_string());
            write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
        seen
    });
    (url, handle)
}

fn query(album: Option<&str>) -> LyricsQuery {
    LyricsQuery {
        title: "Song".into(),
        artist: "Artist".into(),
        album: album.map(str::to_string),
        duration: Some(Duration::from_secs(180)),
    }
}

#[test]
fn lrclib_exact_match_uses_the_get_endpoint() {
    let (url, server) = serve(vec![(
        "200 OK",
        r#"{"duration":180,"instrumental":false,"syncedLyrics":"[00:01.00] hello","plainLyrics":"hello"}"#,
    )]);
    let lyrics = Lrclib::with_base_url(url)
        .fetch(&query(Some("Album")))
        .unwrap()
        .unwrap();
    assert_eq!(lyrics.timing, Timing::Line);
    assert_eq!(lyrics.lines[0].text, "hello");

    let seen = server.join().unwrap();
    assert!(seen[0].starts_with("GET /api/get?"), "{seen:?}");
    assert!(seen[0].contains("duration=180"), "{seen:?}");
    assert!(seen[0].contains("album_name=Album"), "{seen:?}");
}

#[test]
fn lrclib_falls_back_to_search_when_get_misses() {
    let (url, server) = serve(vec![
        ("404 Not Found", r#"{"message":"not found"}"#),
        ("200 OK", r#"[{"duration":181,"plainLyrics":"a\nb"}]"#),
    ]);
    let lyrics = Lrclib::with_base_url(url)
        .fetch(&query(Some("Album")))
        .unwrap()
        .unwrap();
    assert_eq!(lyrics.timing, Timing::Plain);
    assert_eq!(lyrics.lines.len(), 2);

    let seen = server.join().unwrap();
    assert!(
        seen[1].starts_with("GET /api/search?track_name=Song"),
        "{seen:?}"
    );
}

#[test]
fn lrclib_reports_nothing_found_as_none() {
    let (url, server) = serve(vec![("200 OK", "[]"), ("200 OK", "[]")]);
    assert_eq!(
        Lrclib::with_base_url(url).fetch(&query(None)).unwrap(),
        None
    );
    server.join().unwrap();
}

#[test]
fn lyricsplus_skips_a_failing_mirror() {
    let (bad, bad_server) = serve(vec![("503 Service Unavailable", "{}")]);
    let (good, good_server) = serve(vec![(
        "200 OK",
        r#"{"type":"Line","metadata":{"source":"Apple"},"lyrics":[{"time":1000,"duration":500,"text":"Hi"}]}"#,
    )]);
    let provider = LyricsPlus::with_mirrors(vec![bad, good]);
    let lyrics = provider.fetch(&query(Some("Album"))).unwrap().unwrap();
    assert_eq!(lyrics.lines[0].start, Duration::from_millis(1000));

    bad_server.join().unwrap();
    let seen = good_server.join().unwrap();
    assert!(seen[0].starts_with("GET /v2/lyrics/get?"), "{seen:?}");
    assert!(seen[0].contains("title=Song"), "{seen:?}");
    assert!(seen[0].contains("duration=180"), "{seen:?}");
    assert!(seen[0].contains("source=apple"), "{seen:?}");
}

#[test]
fn lyricsplus_404_means_no_lyrics_and_stops() {
    let (url, server) = serve(vec![("404 Not Found", "{}")]);
    let provider = LyricsPlus::with_mirrors(vec![url, "http://127.0.0.1:9".into()]);
    assert_eq!(provider.fetch(&query(None)).unwrap(), None);
    server.join().unwrap();
}
