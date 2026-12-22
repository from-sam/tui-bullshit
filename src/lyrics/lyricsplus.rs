//! LyricsPlus (the YouLy+ / KPOE backend): line- and word-synced lyrics from
//! several upstream sources, served by a handful of community mirrors that are
//! tried in turn.

use std::time::{Duration, Instant};

use serde_json::Value;

use super::{get_json, Fetched, LyricLine, LyricWord, Lyrics, LyricsProvider, LyricsQuery, Timing};

pub const MIRRORS: &[&str] = &[
    "https://lyricsplus.binimum.org",
    "https://lyricsplus.atomix.one",
    "https://lyricsplus-seven.vercel.app",
    "https://lyricsplus.prjktla.workers.dev",
    "https://lyrics-plus-backend.vercel.app",
];

const SOURCES: &str = "apple,lyricsplus,musixmatch,spotify,musixmatch-word";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(6);
const TOTAL_BUDGET: Duration = Duration::from_secs(12);

pub struct LyricsPlus {
    mirrors: Vec<String>,
}

impl LyricsPlus {
    pub fn new() -> Self {
        Self::with_mirrors(MIRRORS.iter().map(|m| m.to_string()).collect())
    }

    pub fn with_mirrors(mirrors: Vec<String>) -> Self {
        Self {
            mirrors: mirrors
                .into_iter()
                .map(|m| m.trim_end_matches('/').to_string())
                .collect(),
        }
    }
}

impl Default for LyricsPlus {
    fn default() -> Self {
        Self::new()
    }
}

fn millis(value: Option<&Value>) -> Option<Duration> {
    let value = value?;
    let ms = value
        .as_f64()
        .or_else(|| value.as_str().and_then(|s| s.trim().parse::<f64>().ok()))?;
    (ms >= 0.0).then(|| Duration::from_secs_f64(ms / 1000.0))
}

/// Converts a LyricsPlus response (times in milliseconds) into lyrics.
pub fn parse_lyricsplus(response: &Value) -> Option<Lyrics> {
    let entries = response.get("lyrics")?.as_array()?;
    let mut lines = Vec::new();
    let mut has_words = false;

    for entry in entries {
        let start = millis(entry.get("time")).unwrap_or(Duration::ZERO);
        let mut words = Vec::new();
        if let Some(syllables) = entry.get("syllabus").and_then(Value::as_array) {
            for syllable in syllables {
                let Some(text) = syllable.get("text").and_then(Value::as_str) else {
                    continue;
                };
                let word_start = millis(syllable.get("time")).unwrap_or(start);
                let length = millis(syllable.get("duration")).unwrap_or(Duration::ZERO);
                words.push(LyricWord {
                    start: word_start,
                    end: word_start + length,
                    text: text.to_string(),
                });
            }
        }

        let text = match entry.get("text").and_then(Value::as_str) {
            Some(text) if !text.trim().is_empty() => text.trim().to_string(),
            _ => words
                .iter()
                .map(|word| word.text.as_str())
                .collect::<String>()
                .trim()
                .to_string(),
        };
        has_words |= !words.is_empty();
        lines.push(LyricLine { start, text, words });
    }

    if lines.is_empty() || lines.iter().all(|line| line.text.is_empty()) {
        return None;
    }
    lines.sort_by_key(|line| line.start);

    let origin = response
        .get("metadata")
        .and_then(|m| m.get("source"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    Some(Lyrics {
        source: match origin {
            Some(origin) => format!("LyricsPlus · {origin}"),
            None => "LyricsPlus".to_string(),
        },
        timing: if has_words { Timing::Word } else { Timing::Line },
        lines,
    })
}

impl LyricsProvider for LyricsPlus {
    fn name(&self) -> &'static str {
        "LyricsPlus"
    }

    fn fetch(&self, query: &LyricsQuery) -> Result<Option<Lyrics>, String> {
        let mut params = vec![
            ("title", query.title.clone()),
            ("artist", query.artist.clone()),
            ("source", SOURCES.to_string()),
        ];
        if let Some(album) = &query.album {
            params.push(("album", album.clone()));
        }
        if let Some(seconds) = query.duration_secs() {
            params.push(("duration", seconds.to_string()));
        }

        let started = Instant::now();
        let mut last_error = String::from("no mirrors configured");
        for mirror in &self.mirrors {
            if started.elapsed() >= TOTAL_BUDGET {
                break;
            }
            let url = format!("{mirror}/v2/lyrics/get");
            match get_json(&url, &params, REQUEST_TIMEOUT) {
                Fetched::Found(response) => match parse_lyricsplus(&response) {
                    Some(lyrics) => return Ok(Some(lyrics)),
                    None => last_error = format!("{mirror}: unrecognised response"),
                },
                Fetched::Missing => return Ok(None),
                Fetched::Failed(message) => last_error = format!("{mirror}: {message}"),
            }
        }
        Err(last_error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_word_synced_response() {
        let response = json!({
            "type": "Word",
            "metadata": {"source": "Apple"},
            "lyrics": [
                {"time": 2000, "duration": 1000, "text": "Hello world",
                 "syllabus": [
                    {"time": 2000, "duration": 400, "text": "Hello "},
                    {"time": 2500, "duration": 500, "text": "world"}]},
                {"time": 500, "duration": 1000, "text": "Intro", "syllabus": []}
            ]
        });
        let lyrics = parse_lyricsplus(&response).unwrap();
        assert_eq!(lyrics.timing, Timing::Word);
        assert_eq!(lyrics.source, "LyricsPlus · Apple");
        assert_eq!(lyrics.lines[0].text, "Intro");
        assert_eq!(lyrics.lines[1].start, Duration::from_millis(2000));
        assert_eq!(lyrics.lines[1].words[1].start, Duration::from_millis(2500));
        assert_eq!(lyrics.lines[1].words[1].end, Duration::from_millis(3000));
    }

    #[test]
    fn line_type_and_string_times_are_accepted() {
        let response = json!({"lyrics": [{"time": "1500", "duration": "900", "text": "Hi"}]});
        let lyrics = parse_lyricsplus(&response).unwrap();
        assert_eq!(lyrics.timing, Timing::Line);
        assert_eq!(lyrics.source, "LyricsPlus");
        assert_eq!(lyrics.lines[0].start, Duration::from_millis(1500));
    }

    #[test]
    fn empty_or_malformed_responses_are_rejected() {
        assert!(parse_lyricsplus(&json!({"lyrics": []})).is_none());
        assert!(parse_lyricsplus(&json!({"error": "nope"})).is_none());
        assert!(parse_lyricsplus(&json!({"lyrics": [{"time": 1, "text": " "}]})).is_none());
    }
}
