//! LRCLIB (<https://lrclib.net>): free, keyless, plain and line-synced lyrics.

use std::cmp::Reverse;
use std::time::Duration;

use serde_json::Value;

use super::{
    get_json, parse_lrc, parse_plain, Fetched, LyricLine, Lyrics, LyricsProvider, LyricsQuery,
    Timing,
};

const DEFAULT_BASE: &str = "https://lrclib.net";
const TIMEOUT: Duration = Duration::from_secs(8);
/// Search hits further than this from the track length are other versions.
const SEARCH_TOLERANCE_SECS: f64 = 5.0;

pub struct Lrclib {
    base: String,
}

impl Lrclib {
    pub fn new() -> Self {
        Self::with_base_url(DEFAULT_BASE)
    }

    pub fn with_base_url(base: impl Into<String>) -> Self {
        Self {
            base: base.into().trim_end_matches('/').to_string(),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }
}

impl Default for Lrclib {
    fn default() -> Self {
        Self::new()
    }
}

/// Converts one LRCLIB record, preferring synced over plain text.
fn lyrics_from_record(record: &Value) -> Option<Lyrics> {
    let source = "LRCLIB".to_string();
    if record.get("instrumental").and_then(Value::as_bool) == Some(true) {
        return Some(Lyrics {
            source,
            timing: Timing::Plain,
            lines: vec![LyricLine::plain(Duration::ZERO, "♪ Instrumental ♪")],
        });
    }
    if let Some(synced) = record.get("syncedLyrics").and_then(Value::as_str) {
        let lines = parse_lrc(synced);
        if !lines.is_empty() {
            return Some(Lyrics {
                source,
                timing: Timing::Line,
                lines,
            });
        }
    }
    let plain = record.get("plainLyrics").and_then(Value::as_str)?;
    let lines = parse_plain(plain);
    (!lines.is_empty()).then_some(Lyrics {
        source,
        timing: Timing::Plain,
        lines,
    })
}

/// Picks the best record of a search: synced first, then closest in length.
fn best_of_search(records: &[Value], query: &LyricsQuery) -> Option<Lyrics> {
    let wanted = query.duration.map(|d| d.as_secs_f64());
    records
        .iter()
        .filter_map(|record| {
            let lyrics = lyrics_from_record(record)?;
            let length = record.get("duration").and_then(Value::as_f64);
            let gap = match (wanted, length) {
                (Some(wanted), Some(length)) => (wanted - length).abs(),
                _ => 0.0,
            };
            (gap <= SEARCH_TOLERANCE_SECS).then_some((lyrics, (gap * 1000.0) as u64))
        })
        .max_by_key(|(lyrics, gap)| (lyrics.rank(), Reverse(*gap)))
        .map(|(lyrics, _)| lyrics)
}

impl LyricsProvider for Lrclib {
    fn name(&self) -> &'static str {
        "LRCLIB"
    }

    fn fetch(&self, query: &LyricsQuery) -> Result<Option<Lyrics>, String> {
        let mut failure: Option<String> = None;

        // An exact match needs the album and length; it is the most precise call.
        if let (Some(album), Some(seconds)) = (&query.album, query.duration_secs()) {
            let params = [
                ("track_name", query.title.clone()),
                ("artist_name", query.artist.clone()),
                ("album_name", album.clone()),
                ("duration", seconds.to_string()),
            ];
            match get_json(&self.url("/api/get"), &params, TIMEOUT) {
                Fetched::Found(record) => {
                    if let Some(lyrics) = lyrics_from_record(&record) {
                        return Ok(Some(lyrics));
                    }
                }
                Fetched::Missing => {}
                Fetched::Failed(message) => failure = Some(message),
            }
        }

        let mut searches: Vec<Vec<(&str, String)>> = vec![vec![
            ("track_name", query.title.clone()),
            ("artist_name", query.artist.clone()),
        ]];
        searches.push(vec![(
            "q",
            format!("{} {}", query.title, query.artist).trim().to_string(),
        )]);

        for params in searches {
            match get_json(&self.url("/api/search"), &params, TIMEOUT) {
                Fetched::Found(Value::Array(records)) => {
                    if let Some(lyrics) = best_of_search(&records, query) {
                        return Ok(Some(lyrics));
                    }
                }
                Fetched::Found(_) | Fetched::Missing => {}
                Fetched::Failed(message) => failure = Some(message),
            }
        }

        match failure {
            Some(message) => Err(message),
            None => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn query(seconds: u64) -> LyricsQuery {
        LyricsQuery {
            title: "Song".into(),
            artist: "Artist".into(),
            album: None,
            duration: Some(Duration::from_secs(seconds)),
        }
    }

    #[test]
    fn prefers_synced_text_and_handles_instrumentals() {
        let record = json!({"syncedLyrics": "[00:01.00] hi", "plainLyrics": "hi"});
        let lyrics = lyrics_from_record(&record).unwrap();
        assert_eq!(lyrics.timing, Timing::Line);
        assert_eq!(lyrics.lines[0].text, "hi");

        let plain = lyrics_from_record(&json!({"syncedLyrics": null, "plainLyrics": "a\nb"})).unwrap();
        assert_eq!(plain.timing, Timing::Plain);
        assert_eq!(plain.lines.len(), 2);

        let instrumental = lyrics_from_record(&json!({"instrumental": true})).unwrap();
        assert!(instrumental.lines[0].text.contains("Instrumental"));
        assert!(lyrics_from_record(&json!({"plainLyrics": null})).is_none());
    }

    #[test]
    fn search_skips_other_lengths_and_prefers_synced() {
        let records = vec![
            json!({"duration": 300.0, "syncedLyrics": "[00:01.00] far"}),
            json!({"duration": 181.0, "plainLyrics": "near plain"}),
            json!({"duration": 183.0, "syncedLyrics": "[00:01.00] near synced"}),
        ];
        let best = best_of_search(&records, &query(180)).unwrap();
        assert_eq!(best.lines[0].text, "near synced");
    }
}
