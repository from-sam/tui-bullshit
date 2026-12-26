//! Cover art: fetched from YouTube's thumbnail host on a background thread and
//! drawn with the kitty graphics protocol, or with half-block cells elsewhere.

use std::collections::{HashMap, HashSet};
use std::io::{self, Read, Write};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use image::imageops::{self, FilterType};
use image::RgbImage;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Color;

use crate::track::Track;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArtMode {
    Kitty,
    Blocks,
    Off,
}

/// `YTM_TUI_ART` wins; otherwise kitty graphics for terminals known to have it.
pub fn detect_mode() -> ArtMode {
    let var = |name: &str| std::env::var(name).unwrap_or_default();
    match var("YTM_TUI_ART").as_str() {
        "kitty" => return ArtMode::Kitty,
        "blocks" => return ArtMode::Blocks,
        "off" => return ArtMode::Off,
        _ => {}
    }
    let term = var("TERM");
    let kitty = !var("KITTY_WINDOW_ID").is_empty()
        || term.contains("kitty")
        || term.contains("ghostty")
        || var("TERM_PROGRAM") == "ghostty";
    // tmux swallows the escape sequences unless specially configured.
    if kitty && var("TMUX").is_empty() {
        ArtMode::Kitty
    } else {
        ArtMode::Blocks
    }
}

/// Fallback cover for a video that has no cover art URL yet.
pub fn thumbnail_url(video_id: &str) -> String {
    format!("https://i.ytimg.com/vi/{video_id}/hqdefault.jpg")
}

/// What a track's artwork is cached under: the picture's URL, else its album
/// (so every song on it shares one), else the video itself.
pub fn cover_key(track: &Track) -> String {
    // By picture when known, so a corrected cover is fetched afresh.
    if let Some(url) = &track.art {
        return url.clone();
    }
    match &track.album {
        Some(album) if !album.is_empty() => {
            // Only the first artist: guests differ from song to song.
            let artist = track.artist.split([',', '&']).next().unwrap_or_default();
            format!("album:{}\u{1f}{album}", artist.trim())
        }
        _ => format!("video:{}", track.source.video_id()),
    }
}

/// Checks whether `key` is the cover key for `track` without building a new
/// string, for hot rendering and notification paths.
pub fn cover_key_matches(track: &Track, key: &str) -> bool {
    if let Some(url) = track.art.as_deref() {
        return url == key;
    }
    match &track.album {
        Some(album) if !album.is_empty() => {
            let artist = track.artist.split([',', '&']).next().unwrap_or_default();
            key.strip_prefix("album:")
                .and_then(|rest| rest.split_once('\u{1f}'))
                == Some((artist.trim(), album.as_str()))
        }
        _ => key.strip_prefix("video:") == Some(track.source.video_id()),
    }
}

/// Square artwork and the key it belongs to.
#[derive(Clone)]
pub struct Cover {
    pub key: String,
    pub image: Arc<RgbImage>,
}

pub struct ArtFetcher {
    /// `(key, image URL)`.
    requests: Sender<(String, String)>,
    replies: Receiver<(String, String, Option<RgbImage>)>,
    /// By cover key; `None` while loading.
    cache: HashMap<String, Option<Arc<RgbImage>>>,
    /// Image URLs that failed. Another song of the album may still work.
    failed: HashSet<String>,
}

impl ArtFetcher {
    pub fn spawn() -> Self {
        let (requests, request_rx) = mpsc::channel::<(String, String)>();
        let (reply_tx, replies) = mpsc::channel();
        thread::spawn(move || {
            while let Ok((key, url)) = request_rx.recv() {
                let image = fetch(&url);
                if reply_tx.send((key, url, image)).is_err() {
                    break;
                }
            }
        });
        Self {
            requests,
            replies,
            cache: HashMap::new(),
            failed: HashSet::new(),
        }
    }

    /// The cover for `track` if it has arrived, requesting it the first time.
    /// `looked_up` says the details lookup is over, so a track that still has
    /// no cover never will and gets its video thumbnail.
    pub fn get(&mut self, track: &Track, looked_up: bool) -> Option<Cover> {
        while let Ok((key, url, image)) = self.replies.try_recv() {
            match image {
                Some(image) => {
                    self.cache.insert(key, Some(Arc::new(image)));
                }
                None => {
                    self.cache.remove(&key);
                    self.failed.insert(url);
                }
            }
        }
        let key = cover_key(track);
        let url = track.art.clone().or_else(|| {
            let id = track.source.video_id();
            looked_up.then(|| format!("https://i.ytimg.com/vi/{id}/hqdefault.jpg"))
        });
        if let Some(url) = url {
            if !self.cache.contains_key(&key) && !self.failed.contains(&url) {
                // Keep memory bounded over a long session.
                if self.cache.len() >= 64 {
                    self.cache.clear();
                }
                self.cache.insert(key.clone(), None);
                let _ = self.requests.send((key.clone(), url));
            }
        }
        let image = self.cache.get(&key)?.clone()?;
        Some(Cover { key, image })
    }

    /// True once the cover request for `track` has failed, so callers know no
    /// image will arrive until its artwork URL changes.
    pub fn cover_failed(&self, track: &Track, looked_up: bool) -> bool {
        if let Some(art) = track.art.as_deref() {
            return self.failed.contains(art);
        }
        looked_up && self.failed.contains(&thumbnail_url(track.source.video_id()))
    }
}

fn fetch(url: &str) -> Option<RgbImage> {
    let mut bytes = Vec::new();
    ureq::get(url)
        .timeout(Duration::from_secs(10))
        .call()
        .ok()?
        .into_reader()
        .take(2 * 1024 * 1024)
        .read_to_end(&mut bytes)
        .ok()?;
    let image = image::load_from_memory(&bytes).ok()?.to_rgb8();
    // Covers are already square. Video thumbnails are cropped to one, and the
    // 4:3 ones have black bars above and below a 16:9 frame.
    let (width, height) = image.dimensions();
    let side = if width * 3 == height * 4 {
        width * 9 / 16
    } else {
        width.min(height)
    };
    let square = imageops::crop_imm(&image, (width - side) / 2, (height - side) / 2, side, side);
    Some(square.to_image())
}

/// Two pixels per cell: `▀` takes the top one as foreground, the bottom one as
/// background.
pub fn draw_blocks(buffer: &mut Buffer, area: Rect, image: &RgbImage) {
    let area = area.intersection(buffer.area);
    if area.width == 0 || area.height == 0 {
        return;
    }
    let small = imageops::resize(
        image,
        area.width.into(),
        u32::from(area.height) * 2,
        FilterType::Triangle,
    );
    let color = |x: u16, y: u32| {
        let [r, g, b] = small.get_pixel(x.into(), y).0;
        Color::Rgb(r, g, b)
    };
    for row in 0..area.height {
        for column in 0..area.width {
            let y = u32::from(row) * 2;
            buffer[(area.x + column, area.y + row)]
                .set_symbol("▀")
                .set_fg(color(column, y))
                .set_bg(color(column, y + 1));
        }
    }
}

/// Cached resized half-block artwork so a redraw only paints cells instead of
/// resizing the whole cover again.
#[derive(Default)]
pub struct BlockArtCache {
    cached: Option<BlockArt>,
}

struct BlockArt {
    source: Arc<RgbImage>,
    width: u16,
    pixel_height: u32,
    resized: RgbImage,
}

impl BlockArtCache {
    fn get(&mut self, area: Rect, cover: &Cover) -> &RgbImage {
        let pixel_height = u32::from(area.height) * 2;
        let fresh = self.cached.as_ref().is_some_and(|cached| {
            Arc::ptr_eq(&cached.source, &cover.image)
                && cached.width == area.width
                && cached.pixel_height == pixel_height
        });
        if !fresh {
            let resized = imageops::resize(
                cover.image.as_ref(),
                area.width.into(),
                pixel_height,
                FilterType::Triangle,
            );
            self.cached = Some(BlockArt {
                source: Arc::clone(&cover.image),
                width: area.width,
                pixel_height,
                resized,
            });
        }
        &self.cached.as_ref().expect("cached above").resized
    }
}

fn paint_blocks(buffer: &mut Buffer, area: Rect, small: &RgbImage) {
    let color = |x: u16, y: u32| {
        let [r, g, b] = small.get_pixel(x.into(), y).0;
        Color::Rgb(r, g, b)
    };
    for row in 0..area.height {
        for column in 0..area.width {
            let y = u32::from(row) * 2;
            buffer[(area.x + column, area.y + row)]
                .set_symbol("▀")
                .set_fg(color(column, y))
                .set_bg(color(column, y + 1));
        }
    }
}

/// [`draw_blocks`] with the resized image cached across frames.
pub fn draw_cover_blocks(
    buffer: &mut Buffer,
    area: Rect,
    cover: &Cover,
    cache: &mut BlockArtCache,
) {
    let area = area.intersection(buffer.area);
    if area.width == 0 || area.height == 0 {
        return;
    }
    let small = cache.get(area, cover);
    paint_blocks(buffer, area, small);
}

/// Cells reserved for a kitty image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Slot {
    pub x: u16,
    pub y: u16,
    pub cols: u16,
    pub rows: u16,
}

/// Sends the image only when it or its place changes.
#[derive(Default)]
pub struct KittyPainter {
    shown: Option<(String, Slot)>,
}

impl KittyPainter {
    pub fn sync(
        &mut self,
        out: &mut impl Write,
        slot: Option<Slot>,
        cover: Option<&Cover>,
    ) -> io::Result<()> {
        let wanted = slot.zip(cover);
        let same = match (&self.shown, wanted) {
            (Some((key, shown)), Some((slot, cover))) => *key == cover.key && *shown == slot,
            (None, None) => true,
            _ => false,
        };
        if same {
            return Ok(());
        }
        self.reset(out)?;
        let Some((slot, cover)) = wanted else {
            return Ok(());
        };
        // Save the cursor, move to the slot, send raw RGB in chunks, restore.
        write!(out, "\x1b7\x1b[{};{}H", slot.y + 1, slot.x + 1)?;
        let (width, height) = cover.image.dimensions();
        let data = base64(cover.image.as_raw());
        let chunks: Vec<&[u8]> = data.as_bytes().chunks(4096).collect();
        for (index, chunk) in chunks.iter().enumerate() {
            let more = u8::from(index + 1 < chunks.len());
            if index == 0 {
                write!(
                    out,
                    "\x1b_Ga=T,f=24,s={width},v={height},c={},r={},i=7771,q=2,C=1,m={more};",
                    slot.cols, slot.rows
                )?;
            } else {
                write!(out, "\x1b_Gm={more};")?;
            }
            out.write_all(chunk)?;
            out.write_all(b"\x1b\\")?;
        }
        write!(out, "\x1b8")?;
        out.flush()?;
        self.shown = Some((cover.key.clone(), slot));
        Ok(())
    }

    /// Removes our image, if one is up.
    pub fn reset(&mut self, out: &mut impl Write) -> io::Result<()> {
        if self.shown.take().is_some() {
            write!(out, "\x1b_Ga=d,d=I,i=7771,q=2\x1b\\")?;
            out.flush()?;
        }
        Ok(())
    }
}

fn base64(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let mut bytes = [0u8; 3];
        bytes[..chunk.len()].copy_from_slice(chunk);
        let value = u32::from_be_bytes([0, bytes[0], bytes[1], bytes[2]]);
        for index in 0..4 {
            if index <= chunk.len() {
                out.push(TABLE[(value >> (18 - 6 * index) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn songs_of_one_album_share_a_cover() {
        let song = |id: &str, artist: &str| {
            Track::new("Song", artist, crate::track::TrackSource::youtube_music(id))
                .with_album("Album")
        };
        assert_eq!(
            cover_key(&song("aaaaaaaaaaa", "Band")),
            cover_key(&song("bbbbbbbbbbb", "Band & Guest"))
        );
        assert_ne!(
            cover_key(&song("aaaaaaaaaaa", "Band")),
            cover_key(&song("aaaaaaaaaaa", "Other"))
        );
    }

    #[test]
    fn base64_pads_short_chunks() {
        assert_eq!(base64(b"Man"), "TWFu");
        assert_eq!(base64(b"Ma"), "TWE=");
        assert_eq!(base64(b"M"), "TQ==");
    }
}
