//! Stream-URL prefetching.
//!
//! Opening a YouTube track means asking yt-dlp for its audio stream URL, which
//! takes a second or two. To make skipping and auto-advance feel instant, the
//! URLs of the next few queue entries are resolved in the background while the
//! current track plays, and the playback backend hands mpv the ready URL instead
//! of the watch page.
//!
//! The design follows ytm-player: URLs (not audio) are resolved one at a time in
//! queue order, `N` tracks ahead. Stream URLs expire, so every entry has a
//! lifetime and a failed or stale URL is dropped by the caller (see
//! [`Prefetcher::forget`]), which then falls back to a normal load.

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::track::watch_url;

/// How long a resolved URL is trusted. YouTube's last for hours; this stays
/// well inside that.
pub const DEFAULT_TTL: Duration = Duration::from_secs(4 * 60 * 60);

/// A hung yt-dlp must not block the queue behind it forever.
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(30);

/// Upper bound on remembered URLs; the oldest go first.
const MAX_CACHED: usize = 32;

/// Turns a video id into a directly playable stream URL.
pub trait StreamResolver: Send + Sync + 'static {
    fn resolve(&self, video_id: &str) -> Result<String, String>;
}

/// Resolves with `yt-dlp -g`, asking for audio only.
pub struct YtDlpResolver {
    program: String,
    cookies: Option<PathBuf>,
}

impl YtDlpResolver {
    /// `cookies` is a Netscape cookie file, as for mpv's own yt-dlp hook.
    pub fn new(cookies: Option<PathBuf>) -> Self {
        Self {
            program: std::env::var("YTM_TUI_YTDLP").unwrap_or_else(|_| "yt-dlp".to_string()),
            cookies,
        }
    }
}

impl StreamResolver for YtDlpResolver {
    fn resolve(&self, video_id: &str) -> Result<String, String> {
        let mut command = Command::new(&self.program);
        command.args(["-g", "-f", "bestaudio/best", "--no-playlist", "--no-warnings"]);
        if let Some(cookies) = &self.cookies {
            command.arg("--cookies").arg(cookies);
        }
        command.arg(watch_url(video_id));

        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| format!("failed to start `{}`: {error}", self.program))?;

        let deadline = Instant::now() + RESOLVE_TIMEOUT;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if Instant::now() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("yt-dlp timed out".to_string());
                }
                Ok(None) => thread::sleep(Duration::from_millis(50)),
                Err(error) => return Err(format!("yt-dlp failed: {error}")),
            }
        };
        if !status.success() {
            return Err(format!("yt-dlp exited with {status}"));
        }

        // A single URL fits comfortably in the pipe, so reading after exit is safe.
        let mut output = String::new();
        if let Some(mut stdout) = child.stdout.take() {
            let _ = stdout.read_to_string(&mut output);
        }
        parse_stream_url(&output).ok_or_else(|| "yt-dlp printed no stream URL".to_string())
    }
}

/// The first URL in yt-dlp's `-g` output.
pub fn parse_stream_url(output: &str) -> Option<String> {
    output
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("https://") || line.starts_with("http://"))
        .map(str::to_string)
}

/// Directory for on-disk stream-URL cache, keyed by video id.
fn disk_cache_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join(".cache/ytm-tui/streams"))
}

/// Reads a fresh stream URL from the on-disk cache, if present and within TTL.
fn disk_cache_get(dir: Option<&Path>, video_id: &str, ttl: Duration) -> Option<String> {
    let path = dir?.join(video_id);
    let data = fs::read_to_string(&path).ok()?;
    let mut lines = data.lines();
    let timestamp_millis = lines.next()?.parse::<u64>().ok()?;
    let url = lines.next()?.to_string();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let elapsed = Duration::from_millis(now.saturating_sub(timestamp_millis));
    if elapsed < ttl {
        Some(url)
    } else {
        None
    }
}

/// Writes a resolved stream URL to the on-disk cache.
fn disk_cache_put(dir: Option<&Path>, video_id: &str, url: &str) {
    let Some(dir) = dir else {
        return;
    };
    let _ = fs::create_dir_all(dir);
    let path = dir.join(video_id);
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let content = format!("{timestamp}\n{url}\n");
    let _ = fs::write(&path, content);
}

/// Removes a stream URL from the on-disk cache.
fn disk_cache_delete(dir: Option<&Path>, video_id: &str) {
    let Some(dir) = dir else {
        return;
    };
    let _ = fs::remove_file(dir.join(video_id));
}

struct Resolved {
    url: String,
    at: Instant,
}

#[derive(Default)]
struct Inner {
    /// Wanted ids, in the order they will be resolved.
    queue: VecDeque<String>,
    in_flight: Option<String>,
    cache: HashMap<String, Resolved>,
    closed: bool,
}

struct Shared {
    inner: Mutex<Inner>,
    wake: Condvar,
    ttl: Duration,
    /// None disables persistence (used by tests to stay off the real cache).
    disk_dir: Option<PathBuf>,
}

fn lock(shared: &Shared) -> MutexGuard<'_, Inner> {
    shared.inner.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Resolves stream URLs on a background thread and remembers them for a while.
pub struct Prefetcher {
    shared: Arc<Shared>,
}

impl Prefetcher {
    pub fn spawn(resolver: impl StreamResolver, ttl: Duration) -> Self {
        Self::spawn_with_cache(resolver, ttl, disk_cache_dir())
    }

    fn spawn_with_cache(
        resolver: impl StreamResolver,
        ttl: Duration,
        disk_dir: Option<PathBuf>,
    ) -> Self {
        let shared = Arc::new(Shared {
            inner: Mutex::new(Inner::default()),
            wake: Condvar::new(),
            ttl,
            disk_dir,
        });
        let resolver = Arc::new(resolver);
        // Resolve several upcoming tracks in parallel so skipping feels instant.
        let num_workers = 3usize;
        for _ in 0..num_workers {
            let worker = Arc::clone(&shared);
            let resolver = Arc::clone(&resolver);
            thread::spawn(move || run(&worker, resolver.as_ref()));
        }
        Self { shared }
    }

    /// Replaces the list of ids to resolve. Ids that are already cached or being
    /// resolved are left alone, and anything previously queued but not wanted any
    /// more is dropped, so skipping around never builds a backlog.
    pub fn want(&self, video_ids: &[&str]) {
        let ttl = self.shared.ttl;
        let mut inner = lock(&self.shared);
        inner.queue.clear();
        for id in video_ids {
            let fresh = inner
                .cache
                .get(*id)
                .is_some_and(|resolved| resolved.at.elapsed() < ttl);
            let busy = inner.in_flight.as_deref() == Some(*id);
            let queued = inner.queue.iter().any(|queued| queued.as_str() == *id);
            if !fresh && !busy && !queued {
                inner.queue.push_back((*id).to_string());
            }
        }
        drop(inner);
        self.shared.wake.notify_all();
    }

    /// The ready stream URL for `video_id`, if one was resolved and is still fresh.
    pub fn get(&self, video_id: &str) -> Option<String> {
        let ttl = self.shared.ttl;
        lock(&self.shared)
            .cache
            .get(video_id)
            .filter(|resolved| resolved.at.elapsed() < ttl)
            .map(|resolved| resolved.url.clone())
            .or_else(|| disk_cache_get(self.shared.disk_dir.as_deref(), video_id, ttl))
    }

    /// Drops a URL that turned out not to work.
    pub fn forget(&self, video_id: &str) {
        lock(&self.shared).cache.remove(video_id);
        disk_cache_delete(self.shared.disk_dir.as_deref(), video_id);
    }
}

impl Drop for Prefetcher {
    fn drop(&mut self) {
        // The thread is detached rather than joined so quitting never waits on
        // a slow yt-dlp; it exits as soon as its current call returns.
        lock(&self.shared).closed = true;
        self.shared.wake.notify_all();
    }
}

fn run(shared: &Shared, resolver: &impl StreamResolver) {
    loop {
        let id = {
            let mut inner = lock(shared);
            loop {
                if inner.closed {
                    return;
                }
                if let Some(id) = inner.queue.pop_front() {
                    inner.in_flight = Some(id.clone());
                    break id;
                }
                inner = shared
                    .wake
                    .wait(inner)
                    .unwrap_or_else(PoisonError::into_inner);
            }
        };

        // A failure is simply not cached; the track loads the normal way.
        let result = resolver.resolve(&id);

        let mut inner = lock(shared);
        inner.in_flight = None;
        if let Ok(url) = result {
            let id_for_disk = id.clone();
            inner.cache.insert(
                id,
                Resolved {
                    url: url.clone(),
                    at: Instant::now(),
                },
            );
            prune(&mut inner, shared.ttl);
            // Persist to disk so cold starts skip re-resolution on restart.
            disk_cache_put(shared.disk_dir.as_deref(), &id_for_disk, &url);
        }
    }
}

fn prune(inner: &mut Inner, ttl: Duration) {
    inner.cache.retain(|_, resolved| resolved.at.elapsed() < ttl);
    while inner.cache.len() > MAX_CACHED {
        let oldest = inner
            .cache
            .iter()
            .min_by_key(|(_, resolved)| resolved.at)
            .map(|(id, _)| id.clone());
        match oldest {
            Some(id) => inner.cache.remove(&id),
            None => break,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Recording {
        calls: Arc<Mutex<Vec<String>>>,
        fail: &'static str,
    }

    impl StreamResolver for Recording {
        fn resolve(&self, video_id: &str) -> Result<String, String> {
            self.calls.lock().unwrap().push(video_id.to_string());
            if video_id == self.fail {
                Err("unavailable".to_string())
            } else {
                Ok(format!("https://stream.test/{video_id}"))
            }
        }
    }

    fn prefetcher(ttl: Duration) -> (Prefetcher, Arc<Mutex<Vec<String>>>) {
        // Keep tests off the real on-disk cache so parallel runs stay isolated
        // and never touch the user's cache.
        let calls = Arc::new(Mutex::new(Vec::new()));
        let resolver = Recording {
            calls: Arc::clone(&calls),
            fail: "bad",
        };
        (Prefetcher::spawn_with_cache(resolver, ttl, None), calls)
    }

    fn wait_until(condition: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !condition() {
            assert!(Instant::now() < deadline, "timed out waiting");
            thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn resolves_wanted_ids_in_order_and_serves_their_urls() {
        let (prefetcher, calls) = prefetcher(DEFAULT_TTL);
        prefetcher.want(&["a", "b"]);
        wait_until(|| prefetcher.get("b").is_some());
        assert_eq!(prefetcher.get("a").as_deref(), Some("https://stream.test/a"));
        assert_eq!(*calls.lock().unwrap(), vec!["a", "b"]);
    }

    #[test]
    fn cached_ids_are_not_resolved_again() {
        let (prefetcher, calls) = prefetcher(DEFAULT_TTL);
        prefetcher.want(&["a"]);
        wait_until(|| prefetcher.get("a").is_some());
        prefetcher.want(&["a", "b"]);
        wait_until(|| prefetcher.get("b").is_some());
        assert_eq!(*calls.lock().unwrap(), vec!["a", "b"]);
    }

    #[test]
    fn failures_are_not_cached_and_do_not_block_later_ids() {
        let (prefetcher, _calls) = prefetcher(DEFAULT_TTL);
        prefetcher.want(&["bad", "good"]);
        wait_until(|| prefetcher.get("good").is_some());
        assert_eq!(prefetcher.get("bad"), None);
    }

    #[test]
    fn expired_urls_are_not_served() {
        let (prefetcher, calls) = prefetcher(Duration::from_millis(50));
        prefetcher.want(&["a"]);
        wait_until(|| !calls.lock().unwrap().is_empty());
        thread::sleep(Duration::from_millis(120));
        assert_eq!(prefetcher.get("a"), None);
    }

    #[test]
    fn forget_drops_a_url_and_it_can_be_wanted_again() {
        let (prefetcher, calls) = prefetcher(DEFAULT_TTL);
        prefetcher.want(&["a"]);
        wait_until(|| prefetcher.get("a").is_some());
        prefetcher.forget("a");
        assert_eq!(prefetcher.get("a"), None);
        prefetcher.want(&["a"]);
        wait_until(|| prefetcher.get("a").is_some());
        assert_eq!(calls.lock().unwrap().len(), 2);
    }

    #[test]
    fn disk_cache_round_trips_in_a_given_directory() {
        let dir =
            std::env::temp_dir().join(format!("ytm-tui-prefetch-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        disk_cache_put(Some(&dir), "abc", "https://example.test/abc");
        assert_eq!(
            disk_cache_get(Some(&dir), "abc", Duration::from_secs(60)).as_deref(),
            Some("https://example.test/abc")
        );
        disk_cache_delete(Some(&dir), "abc");
        assert_eq!(
            disk_cache_get(Some(&dir), "abc", Duration::from_secs(60)),
            None
        );
        assert_eq!(
            disk_cache_get(None, "abc", Duration::from_secs(60)),
            None,
            "disabled cache is a no-op"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn takes_the_first_url_from_ytdlp_output() {
        assert_eq!(
            parse_stream_url("WARNING: x\nhttps://rr1.googlevideo.com/a?b=c\nhttps://two\n"),
            Some("https://rr1.googlevideo.com/a?b=c".to_string())
        );
        assert_eq!(parse_stream_url("ERROR: nope\n"), None);
        assert_eq!(parse_stream_url(""), None);
    }
}
