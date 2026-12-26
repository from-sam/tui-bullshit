//! Desktop notifications through the freedesktop notification daemon.
//!
//! Sending happens on a small background thread, and a missing or restarting
//! notification daemon is never allowed to affect playback. Notifications are
//! disabled with `YTM_TUI_NOTIFY=off`.
//!
//! Now-playing notifications reuse the exact cover image shown in the
//! terminal. The worker encodes that image to a cached JPEG and passes it to
//! the daemon through the standard `image-path` hint. The image is optional:
//! if it cannot be written the notification is sent without it.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, SystemTime};

use image::codecs::jpeg::JpegEncoder;
use zbus::zvariant::{OwnedValue, Value};

use crate::art::Cover;

pub const APP_NAME: &str = "ytm-tui";
const NOTIFICATIONS_NAME: &str = "org.freedesktop.Notifications";
const NOTIFICATIONS_PATH: &str = "/org/freedesktop/Notifications";
const NOTIFICATIONS_INTERFACE: &str = "org.freedesktop.Notifications";
const ICON: &str = "audio-x-generic";
const NOW_PLAYING_TIMEOUT_MS: i32 = 4000;
const ERROR_TIMEOUT_MS: i32 = 8000;
const ART_JPEG_QUALITY: u8 = 90;
const ART_CACHE_KEEP: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    NowPlaying,
    Error,
}

#[derive(Clone)]
struct Notification {
    kind: Kind,
    summary: String,
    body: String,
    art: Option<Cover>,
}

/// Handle to the background notification worker.
pub struct Notifier {
    sender: Sender<Notification>,
}

impl Notifier {
    pub fn spawn() -> Self {
        let (sender, receiver) = mpsc::channel();
        let _ = thread::Builder::new()
            .name("ytm-notify".to_string())
            .spawn(move || worker(receiver));
        Self { sender }
    }

    /// Queues a notification. Failures are ignored; nothing blocks the UI.
    pub fn notify(&self, kind: Kind, summary: impl Into<String>, body: impl Into<String>) {
        let _ = self.sender.send(Notification {
            kind,
            summary: summary.into(),
            body: body.into(),
            art: None,
        });
    }

    pub fn now_playing(&self, title: &str, artist: &str, album: Option<&str>, art: Option<&Cover>) {
        let notification = now_playing_notification(title, artist, album, art);
        let _ = self.sender.send(notification);
    }

    pub fn error(&self, message: &str) {
        self.notify(Kind::Error, "Playback failed", message);
    }
}

fn now_playing_notification(
    title: &str,
    artist: &str,
    album: Option<&str>,
    art: Option<&Cover>,
) -> Notification {
    let (summary, body) = now_playing_text(title, artist, album);
    Notification {
        kind: Kind::NowPlaying,
        summary,
        body,
        art: art.cloned(),
    }
}

/// The title/summary and artist/album body shown for a track.
pub fn now_playing_text(title: &str, artist: &str, album: Option<&str>) -> (String, String) {
    let body = match album.map(str::trim).filter(|album| !album.is_empty()) {
        Some(album) => format!("{artist} — {album}"),
        None => artist.to_string(),
    };
    (title.to_string(), body)
}

/// Reads the `YTM_TUI_NOTIFY` toggle; notifications are on by default.
pub fn enabled() -> bool {
    parse_enabled(std::env::var("YTM_TUI_NOTIFY").ok().as_deref())
}

fn parse_enabled(value: Option<&str>) -> bool {
    match value {
        Some(value) => !matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off" | "none" | "disabled"
        ),
        None => true,
    }
}

fn connect() -> Option<zbus::blocking::Connection> {
    zbus::blocking::connection::Builder::session()
        .ok()?
        .method_timeout(Duration::from_secs(2))
        .build()
        .ok()
}

fn worker(receiver: Receiver<Notification>) {
    let mut connection: Option<zbus::blocking::Connection> = None;
    let mut ids: HashMap<Kind, u32> = HashMap::new();
    let art_cache = notify_art_dir();

    while let Ok(notification) = receiver.recv() {
        if connection.is_none() {
            connection = connect();
        }
        let Some(active) = connection.as_ref() else {
            continue;
        };

        let replaces_id = ids.get(&notification.kind).copied().unwrap_or(0);
        let art = notification
            .art
            .as_ref()
            .and_then(|cover| cached_cover_art(cover, art_cache.as_deref()));
        match send_notification(active, &notification, replaces_id, art.as_deref()) {
            Ok(id) => {
                if let Some(id) = id {
                    ids.insert(notification.kind, id);
                }
            }
            Err(()) => {
                // The daemon may not be running yet; reconnect on the next one.
                connection = None;
            }
        }
    }
}

fn send_notification(
    connection: &zbus::blocking::Connection,
    notification: &Notification,
    replaces_id: u32,
    art: Option<&Path>,
) -> Result<Option<u32>, ()> {
    let hints = build_hints(notification, art);
    let actions: Vec<String> = Vec::new();
    let timeout = match notification.kind {
        Kind::NowPlaying => NOW_PLAYING_TIMEOUT_MS,
        Kind::Error => ERROR_TIMEOUT_MS,
    };
    let body = (
        APP_NAME,
        replaces_id,
        ICON,
        notification.summary.as_str(),
        notification.body.as_str(),
        actions,
        hints,
        timeout,
    );

    let reply = connection
        .call_method(
            Some(NOTIFICATIONS_NAME),
            NOTIFICATIONS_PATH,
            Some(NOTIFICATIONS_INTERFACE),
            "Notify",
            &body,
        )
        .map_err(|_| ())?;
    Ok(reply.body().deserialize::<u32>().ok())
}

fn build_hints(notification: &Notification, art: Option<&Path>) -> HashMap<String, OwnedValue> {
    let mut hints: HashMap<String, OwnedValue> = HashMap::new();
    if notification.kind == Kind::Error {
        // 2 = critical, so an error is not silently timed out.
        hints.insert("urgency".to_string(), OwnedValue::from(2u8));
    }
    if let Some(path) = art.and_then(Path::to_str) {
        hints.insert("image-path".to_string(), string_value(path));
    }
    hints
}

fn string_value(value: &str) -> OwnedValue {
    OwnedValue::try_from(Value::from(value)).expect("string is a valid value")
}

fn notify_art_dir() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|home| !home.is_empty())
                .map(|home| PathBuf::from(home).join(".cache"))
        })?;
    Some(base.join("ytm-tui").join("notify-art"))
}

fn cached_cover_art(cover: &Cover, dir: Option<&Path>) -> Option<PathBuf> {
    let dir = dir?;
    let hash = format!("{:x}", md5::compute(cover.image.as_raw()));
    let path = dir.join(format!("{hash}.jpg"));
    if fs::metadata(&path)
        .map(|meta| meta.len() > 0)
        .unwrap_or(false)
    {
        return Some(path);
    }

    fs::create_dir_all(dir).ok()?;
    let temporary = dir.join(format!("{hash}.{}.tmp", std::process::id()));
    let encoded = {
        let mut file = match fs::File::create(&temporary) {
            Ok(file) => file,
            Err(_) => return None,
        };
        let mut encoder = JpegEncoder::new_with_quality(&mut file, ART_JPEG_QUALITY);
        encoder.encode_image(cover.image.as_ref()).is_ok()
    };
    if !encoded {
        let _ = fs::remove_file(&temporary);
        return None;
    }
    if fs::rename(&temporary, &path).is_err() {
        let _ = fs::remove_file(&temporary);
        return None;
    }
    prune_art_cache(dir, ART_CACHE_KEEP);
    Some(path)
}

fn prune_art_cache(dir: &Path, keep: usize) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(SystemTime, PathBuf)> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("jpg") {
                return None;
            }
            let modified = entry.metadata().ok()?.modified().ok()?;
            Some((modified, path))
        })
        .collect();
    if files.len() <= keep {
        return;
    }
    files.sort_by(|left, right| right.0.cmp(&left.0));
    for (_, path) in files.into_iter().skip(keep) {
        let _ = fs::remove_file(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgb, RgbImage};
    use std::sync::Arc;

    fn cover(key: &str, color: [u8; 3]) -> Cover {
        Cover {
            key: key.to_string(),
            image: Arc::new(RgbImage::from_pixel(4, 4, Rgb(color))),
        }
    }

    #[test]
    fn now_playing_text_includes_album_when_present() {
        assert_eq!(
            now_playing_text("Song", "Artist", Some("Album")),
            ("Song".to_string(), "Artist — Album".to_string())
        );
        assert_eq!(
            now_playing_text("Song", "Artist", None),
            ("Song".to_string(), "Artist".to_string())
        );
        assert_eq!(
            now_playing_text("Song", "Artist", Some("  ")),
            ("Song".to_string(), "Artist".to_string())
        );
    }

    #[test]
    fn now_playing_notifications_carry_the_displayed_cover() {
        let displayed = cover("https://example.test/cover.jpg", [10, 20, 30]);
        let with_art = now_playing_notification("Song", "Artist", Some("Album"), Some(&displayed));
        assert_eq!(
            with_art.art.as_ref().map(|art| art.key.as_str()),
            Some(displayed.key.as_str())
        );

        let without_art = now_playing_notification("Song", "Artist", None, None);
        assert!(without_art.art.is_none());

        let error = Notification {
            kind: Kind::Error,
            summary: "Playback failed".into(),
            body: "decoder failed".into(),
            art: None,
        };
        let hints = build_hints(&error, None);
        assert_eq!(u8::try_from(hints["urgency"].clone()).unwrap(), 2);
        assert!(!hints.contains_key("image-path"));
    }

    #[test]
    fn notify_toggle_defaults_on_and_accepts_common_off_values() {
        assert!(parse_enabled(None));
        assert!(parse_enabled(Some("on")));
        assert!(parse_enabled(Some("1")));
        for value in ["0", "false", "FALSE", "no", "off", "none", "disabled"] {
            assert!(
                !parse_enabled(Some(value)),
                "{value} should disable notifications"
            );
        }
    }

    #[test]
    fn spawning_and_dropping_a_notifier_is_harmless() {
        // No notification is queued here, so this stays offline even on a
        // desktop with a running notification daemon.
        let notifier = Notifier::spawn();
        drop(notifier);
    }

    #[test]
    fn displayed_cover_is_encoded_to_cached_jpeg_for_image_path_hint() {
        let cover = cover("cover-key", [220, 40, 20]);
        let dir =
            std::env::temp_dir().join(format!("ytm-tui-notify-art-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);

        let first = cached_cover_art(&cover, Some(&dir)).expect("cover is cached");
        assert_eq!(first.extension().and_then(|ext| ext.to_str()), Some("jpg"));
        let bytes = fs::read(&first).unwrap();
        let decoded = image::load_from_memory(&bytes).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (4, 4));

        let second = cached_cover_art(&cover, Some(&dir)).expect("cover comes from cache");
        assert_eq!(first, second);

        let notification = now_playing_notification("Song", "Artist", None, Some(&cover));
        let hints = build_hints(&notification, Some(&second));
        assert_eq!(
            String::try_from(hints["image-path"].clone()).unwrap(),
            second.to_str().unwrap()
        );
        assert!(!hints.contains_key("urgency"));
        assert!(cached_cover_art(&cover, None).is_none());

        let _ = fs::remove_dir_all(&dir);
    }
}
