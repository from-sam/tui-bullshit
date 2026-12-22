//! Direct stream lookup through InnerTube's VISIONOS client (signed out only).
//! Any failure returns `Err`, and the caller falls back to yt-dlp.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use serde_json::{json, Value};

use crate::prefetch::{StreamResolver, YtDlpResolver};

pub const USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Safari/605.1.15";
const VERSION: &str = "0.1";

#[derive(Default)]
pub struct Native {
    visitor: Mutex<Option<String>>,
}

impl Native {
    /// Loads the saved visitor id, or fetches one in the background (it is slow).
    pub fn start() -> Arc<Self> {
        let native = Arc::new(Self::default());
        match cache_file().and_then(|path| std::fs::read_to_string(path).ok()) {
            Some(saved) if !saved.trim().is_empty() => native.set(Some(saved.trim().to_string())),
            _ => native.refresh(),
        }
        native
    }

    fn set(&self, value: Option<String>) {
        *self.visitor.lock().unwrap_or_else(PoisonError::into_inner) = value;
    }

    fn refresh(self: &Arc<Self>) {
        let native = Arc::clone(self);
        thread::spawn(move || {
            if let Some(id) = fetch_visitor() {
                if let Some(path) = cache_file() {
                    if let Some(dir) = path.parent() {
                        let _ = std::fs::create_dir_all(dir);
                    }
                    let _ = std::fs::write(path, &id);
                }
                native.set(Some(id));
            }
        });
    }

    /// One `/player` request. Never waits for the visitor id.
    pub fn resolve(self: &Arc<Self>, video_id: &str) -> Result<String, String> {
        let visitor = self
            .visitor
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or("visitor id not ready")?;
        let body = json!({
            "context": { "client": {
                "clientName": "VISIONOS", "clientVersion": VERSION,
                "osName": "visionOS", "osVersion": "1.3.21O771",
                "deviceMake": "Apple", "deviceModel": "RealityDevice14,1",
                "visitorData": visitor, "hl": "en", "gl": "US"
            }},
            "videoId": video_id, "contentCheckOk": true, "racyCheckOk": true
        });
        let reply: Value =
            ureq::post("https://music.youtube.com/youtubei/v1/player?prettyPrint=false")
                .timeout(Duration::from_secs(3))
                .set("User-Agent", USER_AGENT)
                .set("X-YouTube-Client-Name", "101")
                .set("X-YouTube-Client-Version", VERSION)
                .set("X-Goog-Visitor-Id", &visitor)
                .send_json(body)
                .map_err(|error| error.to_string())?
                .into_json()
                .map_err(|error| error.to_string())?;

        // A refused visitor id is replaced for next time.
        if reply["playabilityStatus"]["status"] == "LOGIN_REQUIRED" {
            self.set(None);
            self.refresh();
        }
        best_audio(&reply).ok_or_else(|| "no direct audio stream".to_string())
    }
}

fn best_audio(reply: &Value) -> Option<String> {
    reply["streamingData"]["adaptiveFormats"]
        .as_array()?
        .iter()
        .filter(|f| {
            f["mimeType"]
                .as_str()
                .is_some_and(|m| m.starts_with("audio/"))
        })
        .filter(|f| f["url"].is_string())
        .max_by_key(|f| f["bitrate"].as_u64())
        .and_then(|f| f["url"].as_str())
        .map(str::to_string)
}

fn fetch_visitor() -> Option<String> {
    let text = ureq::get("https://music.youtube.com/sw.js_data")
        .timeout(Duration::from_secs(20))
        .call()
        .ok()?
        .into_string()
        .ok()?;
    let value: Value = serde_json::from_str(&text[text.find('[')?..]).ok()?;
    value[0][2]
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .find(|s| s.starts_with("Cgt") || s.starts_with("Cgs"))
        .map(str::to_string)
}

fn cache_file() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join(".cache/ytm-tui/visitor"))
}

/// Native lookup first (when signed out), then yt-dlp.
pub struct FallbackResolver {
    pub native: Option<Arc<Native>>,
    pub ytdlp: YtDlpResolver,
}

impl StreamResolver for FallbackResolver {
    fn resolve(&self, video_id: &str) -> Result<String, String> {
        match self.native.as_ref().map(|native| native.resolve(video_id)) {
            Some(Ok(url)) => Ok(url),
            _ => self.ytdlp.resolve(video_id),
        }
    }
}
