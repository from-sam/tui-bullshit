//! mpv backend over its JSON IPC socket.
//!
//! mpv is spawned as a child process in idle mode with a temporary Unix socket.
//! A reader thread turns mpv events into [`BackendEvent`]s tagged with the token
//! of the source that was current when the event arrived. This mirrors the
//! reference player's use of mpv for decoding, seeking, volume and buffering,
//! without linking libmpv or depending on a Python stack.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::{BackendError, BackendEvent, PlaybackBackend};
use crate::prefetch::{Prefetcher, YtDlpResolver, DEFAULT_TTL};
use crate::stream::{FallbackResolver, Native, USER_AGENT};
use crate::track::TrackSource;

#[derive(Default)]
struct Shared {
    token: AtomicU64,
    /// True between issuing `loadfile` and mpv's `start-file` / `file-loaded`
    /// event. While set, any `end-file` belongs to the replaced track and is
    /// suppressed; mpv emits `start-file` for the new load even when it fails.
    loading: AtomicBool,
    position_ms: AtomicU64,
    duration_ms: AtomicU64,
}

pub struct MpvBackend {
    child: Child,
    writer: UnixStream,
    socket_path: PathBuf,
    events: Receiver<BackendEvent>,
    shared: Arc<Shared>,
    reader: Option<JoinHandle<()>>,
    /// Cookie file for the prefetcher's yt-dlp, same as mpv's.
    cookies: Option<PathBuf>,
    /// Started the first time something is prefetched.
    prefetcher: Option<Prefetcher>,
    used_prefetched: bool,
    /// Direct lookup; `None` when signed in, so cookies are still honoured.
    native: Option<Arc<Native>>,
    /// Set after a direct URL fails, so the retry goes through yt-dlp.
    skip_native: bool,
    /// User-Agent last sent to mpv, so we don't re-set it on every load.
    last_user_agent: Option<String>,
}

impl MpvBackend {
    /// Starts mpv with the given initial volume (0-100).
    pub fn spawn(volume: u8) -> Result<Self, BackendError> {
        Self::spawn_with(volume, None)
    }

    /// Like [`spawn`](Self::spawn), optionally giving mpv's yt-dlp hook a
    /// Netscape cookie file (needed for Premium and age-restricted tracks).
    pub fn spawn_with(volume: u8, cookies: Option<&Path>) -> Result<Self, BackendError> {
        let program = std::env::var("YTM_TUI_MPV").unwrap_or_else(|_| "mpv".to_string());
        let socket_path = socket_path();
        let _ = fs::remove_file(&socket_path);

        let mut command = Command::new(&program);
        command
            .arg("--no-config")
            .arg("--idle=yes")
            .arg("--pause=yes")
            .arg("--no-video")
            .arg("--force-window=no")
            .arg("--audio-display=no")
            .arg("--no-terminal")
            .arg("--really-quiet")
            .arg(format!("--input-ipc-server={}", socket_path.display()))
            .arg(format!("--volume={}", volume.min(100)))
            // For YouTube sources: fetch only an audio stream.
            .arg("--ytdl-format=bestaudio/best");
        if let Some(cookies) = cookies {
            command.arg(format!("--ytdl-raw-options=cookies={}", cookies.display()));
        }
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| {
                BackendError(format!(
                    "failed to start `{program}` (is mpv installed?): {error}"
                ))
            })?;

        let deadline = Instant::now() + Duration::from_secs(3);
        let stream = loop {
            match UnixStream::connect(&socket_path) {
                Ok(stream) => break stream,
                Err(error) => {
                    if let Ok(Some(status)) = child.try_wait() {
                        let _ = fs::remove_file(&socket_path);
                        return Err(BackendError(format!(
                            "`{program}` exited during startup ({status})"
                        )));
                    }
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        let _ = fs::remove_file(&socket_path);
                        return Err(BackendError(format!(
                            "timed out connecting to mpv IPC socket {}: {error}",
                            socket_path.display()
                        )));
                    }
                    thread::sleep(Duration::from_millis(20));
                }
            }
        };

        let read_stream = stream.try_clone().map_err(|error| {
            let _ = child.kill();
            let _ = child.wait();
            let _ = fs::remove_file(&socket_path);
            BackendError(format!("failed to clone mpv IPC socket: {error}"))
        })?;

        let (tx, rx) = mpsc::channel();
        let shared = Arc::new(Shared::default());
        let reader_shared = Arc::clone(&shared);
        let reader = thread::spawn(move || read_loop(read_stream, tx, reader_shared));

        let mut backend = Self {
            child,
            writer: stream,
            socket_path,
            events: rx,
            shared,
            reader: Some(reader),
            cookies: cookies.map(Path::to_path_buf),
            prefetcher: None,
            used_prefetched: false,
            native: cookies.is_none().then(Native::start),
            skip_native: false,
            last_user_agent: None,
        };
        backend.observe()?;
        Ok(backend)
    }

    fn observe(&mut self) -> Result<(), BackendError> {
        for (id, property) in [(1, "duration"), (2, "time-pos"), (3, "paused-for-cache")] {
            self.send(&json!({ "command": ["observe_property", id, property] }))?;
        }
        Ok(())
    }

    fn send(&mut self, value: &Value) -> Result<(), BackendError> {
        let mut line = serde_json::to_string(value)
            .map_err(|error| BackendError(format!("mpv IPC encoding failed: {error}")))?;
        line.push('\n');
        self.writer
            .write_all(line.as_bytes())
            .and_then(|()| self.writer.flush())
            .map_err(|error| BackendError(format!("mpv IPC write failed: {error}")))
    }
}

impl PlaybackBackend for MpvBackend {
    fn load(&mut self, token: u64, source: &TrackSource) -> Result<(), BackendError> {
        self.shared.token.store(token, Ordering::SeqCst);
        self.shared.loading.store(true, Ordering::SeqCst);
        self.shared.position_ms.store(0, Ordering::Relaxed);
        self.shared.duration_ms.store(0, Ordering::Relaxed);

        // Use the stream URL resolved ahead of time when there is one; otherwise
        // hand mpv the watch URL and let its yt-dlp hook resolve it.
        let prefetched = self
            .prefetcher
            .as_ref()
            .and_then(|prefetcher| prefetcher.get(source.video_id()));
        // Cold play: one short request (under a second) instead of yt-dlp.
        let skip_native = std::mem::take(&mut self.skip_native);
        let prefetched = prefetched.or_else(|| {
            let native = self.native.as_ref().filter(|_| !skip_native)?;
            native.resolve(source.video_id()).ok()
        });
        self.used_prefetched = prefetched.is_some();
        let target = prefetched.unwrap_or_else(|| source.target());

        // A direct URL is fetched with the same User-Agent that asked for it.
        let agent = if target.contains("c=VISIONOS") {
            USER_AGENT
        } else {
            "libmpv"
        };
        if self.last_user_agent.as_deref() != Some(agent) {
            self.send(&json!({ "command": ["set_property", "user-agent", agent] }))?;
            self.last_user_agent = Some(agent.to_string());
        }
        self.send(&json!({ "command": ["loadfile", target, "replace"] }))?;
        // mpv is started paused so audio cannot begin before the UI knows a load
        // is in flight; unpause only after handing over the file.
        self.send(&json!({ "command": ["set_property", "pause", false] }))
    }

    fn play(&mut self) -> Result<(), BackendError> {
        self.send(&json!({ "command": ["set_property", "pause", false] }))
    }

    fn pause(&mut self) -> Result<(), BackendError> {
        self.send(&json!({ "command": ["set_property", "pause", true] }))
    }

    fn stop(&mut self) -> Result<(), BackendError> {
        self.shared.loading.store(false, Ordering::SeqCst);
        self.shared.position_ms.store(0, Ordering::Relaxed);
        self.shared.duration_ms.store(0, Ordering::Relaxed);
        self.send(&json!({ "command": ["stop"] }))
    }

    fn seek(&mut self, position: Duration) -> Result<(), BackendError> {
        self.shared
            .position_ms
            .store(position.as_millis() as u64, Ordering::Relaxed);
        self.send(&json!({
            "command": ["seek", position.as_secs_f64(), "absolute+exact"]
        }))
    }

    fn set_volume(&mut self, volume: u8) -> Result<(), BackendError> {
        self.send(&json!({ "command": ["set_property", "volume", volume.min(100)] }))
    }

    fn poll(&mut self) -> Vec<BackendEvent> {
        self.events.try_iter().collect()
    }

    fn position(&self) -> Duration {
        Duration::from_millis(self.shared.position_ms.load(Ordering::Relaxed))
    }

    fn duration(&self) -> Option<Duration> {
        let ms = self.shared.duration_ms.load(Ordering::Relaxed);
        (ms > 0).then(|| Duration::from_millis(ms))
    }

    fn name(&self) -> &str {
        "mpv"
    }

    fn prefetch(&mut self, upcoming: &[TrackSource]) {
        let ids: Vec<&str> = upcoming.iter().map(TrackSource::video_id).collect();
        let cookies = self.cookies.clone();
        let native = self.native.clone();
        self.prefetcher
            .get_or_insert_with(|| {
                let ytdlp = YtDlpResolver::new(cookies);
                Prefetcher::spawn(FallbackResolver { native, ytdlp }, DEFAULT_TTL)
            })
            .want(&ids);
    }

    fn used_prefetched_source(&self) -> bool {
        self.used_prefetched
    }

    fn forget(&mut self, source: &TrackSource) {
        if let Some(prefetcher) = &self.prefetcher {
            prefetcher.forget(source.video_id());
        }
        self.used_prefetched = false;
        self.skip_native = true;
    }
}

impl Drop for MpvBackend {
    fn drop(&mut self) {
        let _ = self.send(&json!({ "command": ["quit"] }));
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        let _ = fs::remove_file(&self.socket_path);
    }
}

fn read_loop(stream: UnixStream, tx: Sender<BackendEvent>, shared: Arc<Shared>) {
    let reader = BufReader::new(stream);
    for line in reader.lines() {
        let Ok(line) = line else { break };
        let Ok(value) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let Some(event_name) = value.get("event").and_then(Value::as_str) else {
            // Command replies and other non-event messages are not needed here.
            continue;
        };
        let token = shared.token.load(Ordering::SeqCst);
        let event = match event_name {
            "start-file" => {
                // From here on, end-file events belong to the new load.
                shared.loading.store(false, Ordering::SeqCst);
                continue;
            }
            "file-loaded" => {
                shared.loading.store(false, Ordering::SeqCst);
                let ms = shared.duration_ms.load(Ordering::Relaxed);
                BackendEvent::Loaded {
                    token,
                    duration: (ms > 0).then(|| Duration::from_millis(ms)),
                }
            }
            "playback-restart" => BackendEvent::Started { token },
            "end-file" => {
                if shared.loading.load(Ordering::SeqCst) {
                    // Late end of the track that was just replaced.
                    continue;
                }
                match value.get("reason").and_then(Value::as_str) {
                    Some("eof") => BackendEvent::Ended { token },
                    Some("error") => {
                        let message = value
                            .get("file_error")
                            .and_then(Value::as_str)
                            .unwrap_or("mpv could not open this track")
                            .to_string();
                        BackendEvent::Error { token, message }
                    }
                    // `stop`, `quit` and `redirect` are user/load-driven.
                    _ => continue,
                }
            }
            "property-change" => match value.get("name").and_then(Value::as_str) {
                Some("duration") => match value.get("data").and_then(Value::as_f64) {
                    Some(secs) if secs > 0.0 => {
                        let ms = secs_to_ms(secs);
                        shared.duration_ms.store(ms, Ordering::Relaxed);
                        BackendEvent::Loaded {
                            token,
                            duration: Some(Duration::from_millis(ms)),
                        }
                    }
                    _ => continue,
                },
                Some("time-pos") => {
                    if let Some(secs) = value.get("data").and_then(Value::as_f64) {
                        if secs.is_finite() && secs >= 0.0 {
                            shared
                                .position_ms
                                .store(secs_to_ms(secs), Ordering::Relaxed);
                        }
                    }
                    continue;
                }
                Some("paused-for-cache") => match value.get("data").and_then(Value::as_bool) {
                    Some(active) => BackendEvent::Buffering { token, active },
                    None => continue,
                },
                _ => continue,
            },
            _ => continue,
        };
        if tx.send(event).is_err() {
            break;
        }
    }
}

fn secs_to_ms(secs: f64) -> u64 {
    (secs.max(0.0) * 1000.0).round().min(u64::MAX as f64) as u64
}

fn socket_path() -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let dir = if cfg!(target_os = "macos") {
        PathBuf::from("/tmp")
    } else {
        std::env::temp_dir()
    };
    dir.join(format!(
        "ytm-tui-{}-{}.sock",
        std::process::id(),
        nanos % 1_000_000_000
    ))
}
