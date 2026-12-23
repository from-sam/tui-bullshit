//! Turns InnerTube search JSON into [`Track`]s.
//!
//! YouTube Music responses are deeply nested and change shape from time to
//! time, so instead of following a fixed path this walks the whole document for
//! `musicResponsiveListItemRenderer` nodes and reads what it needs from each.
//! Anything that is not a playable track (albums, artists, playlists) has no
//! video id and is skipped.

use std::time::Duration;

use serde_json::Value;

use crate::track::{Collection, CollectionKind, Track, TrackInfo, TrackSource, UNKNOWN_ARTIST};

pub fn search_results(response: &Value) -> Vec<Track> {
    let mut items = Vec::new();
    collect_items(response, &mut items);

    let mut seen = std::collections::HashSet::new();
    items
        .into_iter()
        .filter_map(track_from_item)
        .filter(|(id, _)| seen.insert(id.clone()))
        .map(|(_, track)| track)
        .collect()
}

fn collect_items<'a>(value: &'a Value, out: &mut Vec<&'a Value>) {
    match value {
        Value::Object(map) => {
            if let Some(item) = map.get("musicResponsiveListItemRenderer") {
                out.push(item);
                // Items do not nest inside each other.
                return;
            }
            for child in map.values() {
                collect_items(child, out);
            }
        }
        Value::Array(list) => {
            for child in list {
                collect_items(child, out);
            }
        }
        _ => {}
    }
}

fn item_video_id(item: &Value) -> Option<&str> {
    item.pointer("/playlistItemData/videoId")
        .and_then(Value::as_str)
        .or_else(|| find_video_id(item))
}

fn track_from_item(item: &Value) -> Option<(String, Track)> {
    let video_id = item_video_id(item)?.to_string();

    let title = column_runs(item, 0)?.first()?.clone();
    let detail = column_runs(item, 1).unwrap_or_default();
    let (artist, album, duration) = split_detail(&detail);

    let mut track = Track::new(
        title,
        artist.unwrap_or_else(|| UNKNOWN_ARTIST.to_string()),
        TrackSource::youtube_music(video_id.clone()),
    );
    track.album = album;
    track.duration = duration;
    track.art = cover_url(item.pointer("/thumbnail/musicThumbnailRenderer/thumbnail/thumbnails"));
    Some((video_id, track))
}

/// Albums or artists from a search response made with the matching filter.
///
/// The browse id decides what an item is (`MPRE…` album, `UC…` artist), so
/// stray results of another type are dropped.
pub fn collection_results(response: &Value, kind: CollectionKind) -> Vec<Collection> {
    let mut items = Vec::new();
    collect_items(response, &mut items);

    let mut seen = std::collections::HashSet::new();
    items
        .into_iter()
        .filter_map(|item| collection_from_item(item, kind))
        .filter(|collection| seen.insert(collection.browse_id.clone()))
        .collect()
}

fn collection_from_item(item: &Value, kind: CollectionKind) -> Option<Collection> {
    let browse_id = item
        .pointer("/navigationEndpoint/browseEndpoint/browseId")
        .and_then(Value::as_str)?;
    let prefix = match kind {
        CollectionKind::Album => "MPRE",
        CollectionKind::Artist => "UC",
    };
    if !browse_id.starts_with(prefix) {
        return None;
    }

    let name = column_runs(item, 0)?.first()?.clone();
    let mut parts = segments(&column_runs(item, 1).unwrap_or_default());
    // Drop the leading type label: `Album • Artist • 2020`, `Artist • 12M subscribers`.
    if matches!(
        parts.first().map(String::as_str),
        Some("Album" | "Single" | "EP" | "Artist")
    ) {
        parts.remove(0);
    }
    let year = parts.iter().find(|part| is_year(part)).cloned();
    let artist = match kind {
        CollectionKind::Album => parts.iter().find(|part| !is_year(part)).cloned(),
        CollectionKind::Artist => Some(name.clone()),
    };
    Some(Collection {
        kind,
        name,
        subtitle: parts.join(" · "),
        browse_id: browse_id.to_string(),
        artist,
        year,
    })
}

/// Tracks from a `browse` response for an album or artist page.
///
/// Album pages list tracks without repeating the artist, and artist pages list
/// only the top songs, so missing fields fall back to the collection's own.
pub fn collection_tracks(response: &Value, collection: &Collection) -> Vec<Track> {
    let mut items = Vec::new();
    collect_items(response, &mut items);

    // Album rows have no picture of their own, and their video ids can point at
    // music videos, so every song takes the album page's cover.
    let album_cover = match collection.kind {
        CollectionKind::Album => header_cover(response),
        CollectionKind::Artist => None,
    };

    let mut seen = std::collections::HashSet::new();
    items
        .into_iter()
        .filter_map(|item| collection_track(item, collection))
        .filter(|(id, _)| seen.insert(id.clone()))
        .map(|(_, mut track)| {
            track.art = album_cover.clone().or(track.art);
            track
        })
        .collect()
}

fn collection_track(item: &Value, collection: &Collection) -> Option<(String, Track)> {
    let video_id = item_video_id(item)?.to_string();
    let title = column_runs(item, 0)?.first()?.clone();

    // First `•`-separated piece of a column, unless it is a play count.
    let column = |index: usize| -> Option<String> {
        column_runs(item, index)
            .and_then(|runs| segments(&runs).into_iter().next())
            .filter(|text| !looks_like_count(text))
    };
    let artist = column(1)
        .or_else(|| collection.artist.clone())
        .unwrap_or_else(|| UNKNOWN_ARTIST.to_string());

    let mut track = Track::new(title, artist, TrackSource::youtube_music(video_id.clone()));
    match collection.kind {
        CollectionKind::Album => {
            track.album = Some(collection.name.clone());
            track.year = collection.year.clone();
        }
        CollectionKind::Artist => track.album = column(2),
    }
    track.duration = fixed_column_duration(item);
    track.art = cover_url(item.pointer("/thumbnail/musicThumbnailRenderer/thumbnail/thumbnails"));
    Some((video_id, track))
}

/// The length shown in the right-hand column of album and playlist rows.
fn fixed_column_duration(item: &Value) -> Option<Duration> {
    let text = item.pointer("/fixedColumns/0/musicResponsiveListItemFixedColumnRenderer/text")?;
    let text = text
        .pointer("/runs/0/text")
        .or_else(|| text.get("simpleText"))
        .and_then(Value::as_str)?;
    parse_duration(text.trim())
}

/// Splits runs on their `•` separators and joins the runs between them, so
/// `A`, ` & `, `B`, ` • `, `2020` becomes `A & B` and `2020`.
fn segments(runs: &[String]) -> Vec<String> {
    let mut out = vec![String::new()];
    for run in runs {
        if run.trim() == "•" {
            out.push(String::new());
        } else {
            out.last_mut().unwrap().push_str(run);
        }
    }
    out.into_iter()
        .map(|segment| segment.trim().to_string())
        .filter(|segment| !segment.is_empty())
        .collect()
}

fn is_year(text: &str) -> bool {
    text.len() == 4 && text.bytes().all(|byte| byte.is_ascii_digit())
}

/// `1.2M`, `1,234,567`, `3 plays`: a play count, not an artist or album.
fn looks_like_count(text: &str) -> bool {
    let text = text.trim();
    if text.ends_with(" plays") || text.ends_with(" views") {
        return true;
    }
    let digits = text.trim_end_matches(['K', 'M', 'B']);
    !digits.is_empty()
        && digits
            .chars()
            .all(|c| c.is_ascii_digit() || c == ',' || c == '.')
}

/// Reads a `next` (watch queue) response for the details of `video_id`.
///
/// The panel entry's byline looks like `Artist • Album • 1987`, with `•` as its
/// own run; artists can span several runs (`A`, ` & `, `B`).
pub fn track_details(response: &Value, video_id: &str) -> Option<TrackInfo> {
    let mut panels = Vec::new();
    collect_named(response, "playlistPanelVideoRenderer", &mut panels);
    let panel = panels
        .into_iter()
        .find(|panel| panel.get("videoId").and_then(Value::as_str) == Some(video_id))?;
    Some(panel_info(panel))
}

/// The other entries of a watch queue response, in order.
pub fn radio_tracks(response: &Value, seed: &str) -> Vec<Track> {
    let mut panels = Vec::new();
    collect_radio(response, &mut panels);
    let mut seen = std::collections::HashSet::from([seed.to_string()]);
    panels
        .into_iter()
        .filter_map(|panel| {
            let id = panel.get("videoId")?.as_str()?;
            if !seen.insert(id.to_string()) {
                return None;
            }
            let info = panel_info(panel);
            let mut track = Track::new(
                info.title.clone()?,
                UNKNOWN_ARTIST,
                TrackSource::youtube_music(id),
            );
            track.apply(&info);
            Some(track)
        })
        .collect()
}

/// Like [`collect_named`], but skips the `counterpart` (the video version of a
/// song) that sits beside `primaryRenderer`, so songs are not listed twice.
fn collect_radio<'a>(value: &'a Value, out: &mut Vec<&'a Value>) {
    match value {
        Value::Object(map) => {
            if let Some(panel) = map.get("playlistPanelVideoRenderer") {
                out.push(panel);
            }
            for (name, child) in map {
                if name != "counterpart" {
                    collect_radio(child, out);
                }
            }
        }
        Value::Array(list) => {
            for child in list {
                collect_radio(child, out);
            }
        }
        _ => {}
    }
}

fn panel_info(panel: &Value) -> TrackInfo {

    let runs_text = |path: &str| -> Vec<String> {
        panel
            .pointer(path)
            .and_then(Value::as_array)
            .map(|runs| {
                runs.iter()
                    .filter_map(|run| run.get("text").and_then(Value::as_str))
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    };

    let title = runs_text("/title/runs").into_iter().next();
    let byline = runs_text("/longBylineText/runs");
    let mut segments: Vec<String> = vec![String::new()];
    for run in &byline {
        if run.trim() == "•" {
            segments.push(String::new());
        } else {
            segments.last_mut().unwrap().push_str(run);
        }
    }
    let mut segments = segments.into_iter().map(|segment| segment.trim().to_string());
    let artist = segments.next().filter(|text| !text.is_empty());
    // Videos list view and like counts where songs have an album.
    let album = segments.next().filter(|text| {
        !text.is_empty() && !text.ends_with(" views") && !text.ends_with(" likes")
    });
    let year = segments
        .next()
        .filter(|text| text.len() == 4 && text.bytes().all(|byte| byte.is_ascii_digit()));
    let duration = runs_text("/lengthText/runs")
        .first()
        .and_then(|text| parse_duration(text));

    TrackInfo {
        art: cover_url(panel.pointer("/thumbnail/thumbnails")),
        title,
        artist,
        album,
        year,
        duration,
    }
}

/// True for a picture of a video rather than a release's cover.
pub fn is_video_thumbnail(url: &str) -> bool {
    url.contains("i.ytimg.com")
}

/// Lower-case letters and digits, without `(Official Video)` style asides.
fn plain(text: &str) -> String {
    let mut depth = 0u32;
    let mut out = String::new();
    for c in text.chars().flat_map(char::to_lowercase) {
        match c {
            '(' | '[' => depth += 1,
            ')' | ']' => depth = depth.saturating_sub(1),
            c if depth == 0 && c.is_alphanumeric() => out.push(c),
            _ => {}
        }
    }
    out
}

/// The cover of the result that is the same song. Both title and artist must
/// agree: no picture change is better than another song's cover.
pub fn matching_cover(results: &[Track], title: &str, artist: &str) -> Option<String> {
    let title = plain(title);
    // Video uploads are often titled `Artist - Song`, under a channel's name.
    let artist = plain(artist.split([',', '&']).next().unwrap_or_default());
    results.iter().find_map(|track| {
        let song = plain(&track.title);
        let by = plain(track.artist.split([',', '&']).next().unwrap_or_default());
        if song.is_empty() || by.is_empty() {
            return None;
        }
        let same_artist = title == song && artist.contains(&by);
        let named_in_title = title == format!("{by}{song}");
        let art = track.art.as_ref()?;
        ((same_artist || named_in_title) && !is_video_thumbnail(art)).then(|| art.clone())
    })
}

/// The cover shown at the top of an album page.
fn header_cover(response: &Value) -> Option<String> {
    ["musicResponsiveHeaderRenderer", "musicDetailHeaderRenderer"]
        .iter()
        .find_map(|name| {
            let mut headers = Vec::new();
            collect_named(response, name, &mut headers);
            let mut lists = Vec::new();
            // Only `thumbnail`: the header also carries the artist's avatar.
            collect_named(headers.first()?.get("thumbnail")?, "thumbnails", &mut lists);
            cover_url(lists.first().copied())
        })
}

/// The largest listed thumbnail. Album art hosts take the size in the URL, so
/// ask them for a sharp square instead of the small one listed.
fn cover_url(thumbnails: Option<&Value>) -> Option<String> {
    let url = thumbnails?.as_array()?.last()?.get("url")?.as_str()?;
    let sized = url.contains("googleusercontent.com") || url.contains("ggpht.com");
    match url.rsplit_once('=') {
        Some((base, _)) if sized => Some(format!("{base}=w544-h544-l90-rj")),
        _ => Some(url.to_string()),
    }
}

fn collect_named<'a>(value: &'a Value, name: &str, out: &mut Vec<&'a Value>) {
    match value {
        Value::Object(map) => {
            if let Some(found) = map.get(name) {
                out.push(found);
            }
            for child in map.values() {
                collect_named(child, name, out);
            }
        }
        Value::Array(list) => {
            for child in list {
                collect_named(child, name, out);
            }
        }
        _ => {}
    }
}

/// The text of each run in flex column `index`.
fn column_runs(item: &Value, index: usize) -> Option<Vec<String>> {
    let runs = item
        .pointer(&format!(
            "/flexColumns/{index}/musicResponsiveListItemFlexColumnRenderer/text/runs"
        ))?
        .as_array()?;
    let texts: Vec<String> = runs
        .iter()
        .filter_map(|run| run.get("text").and_then(Value::as_str))
        .map(str::to_string)
        .collect();
    (!texts.is_empty()).then_some(texts)
}

fn find_video_id(value: &Value) -> Option<&str> {
    match value {
        Value::Object(map) => {
            if let Some(id) = map
                .get("watchEndpoint")
                .and_then(|endpoint| endpoint.get("videoId"))
                .and_then(Value::as_str)
            {
                return Some(id);
            }
            map.values().find_map(find_video_id)
        }
        Value::Array(list) => list.iter().find_map(find_video_id),
        _ => None,
    }
}

/// Splits the second line of a result into artist, album and duration.
///
/// The runs look like `Song • Artist • Album • 3:45`, with `•` as its own run.
/// Filtered searches omit the leading type, and videos have a view count
/// instead of an album, so each piece is classified rather than indexed.
fn split_detail(runs: &[String]) -> (Option<String>, Option<String>, Option<Duration>) {
    let mut parts: Vec<&str> = runs
        .iter()
        .map(|run| run.trim())
        .filter(|run| !run.is_empty() && *run != "•")
        .collect();

    if matches!(parts.first(), Some(&"Song" | &"Video")) {
        parts.remove(0);
    }

    let duration = parts.last().and_then(|part| parse_duration(part));
    if duration.is_some() {
        parts.pop();
    }
    // Drop "1.2M views" style entries, which are not an artist or album.
    parts.retain(|part| !part.ends_with(" views") && !part.ends_with(" plays"));

    let artist = parts.first().map(|part| part.to_string());
    let album = parts.get(1).map(|part| part.to_string());
    (artist, album, duration)
}

/// Parses `m:ss` or `h:mm:ss`.
pub fn parse_duration(text: &str) -> Option<Duration> {
    let mut seconds = 0u64;
    let mut count = 0;
    for piece in text.split(':') {
        if piece.is_empty() {
            return None;
        }
        let value: u64 = piece.parse().ok()?;
        seconds = seconds * 60 + value;
        count += 1;
    }
    (2..=3).contains(&count).then(|| Duration::from_secs(seconds))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn column(texts: &[&str]) -> Value {
        let runs: Vec<Value> = texts.iter().map(|text| json!({ "text": text })).collect();
        json!({ "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": runs } } })
    }

    fn song(id: &str, title: &str, detail: &[&str]) -> Value {
        json!({ "musicResponsiveListItemRenderer": {
            "playlistItemData": { "videoId": id },
            "flexColumns": [column(&[title]), column(detail)]
        }})
    }

    fn wrap(items: Vec<Value>) -> Value {
        json!({ "contents": { "tabbedSearchResultsRenderer": { "tabs": [
            { "tabRenderer": { "content": { "sectionListRenderer": { "contents": [
                { "musicShelfRenderer": { "contents": items } }
            ]}}}}
        ]}}})
    }

    #[test]
    fn parses_song_artist_album_and_duration() {
        let response = wrap(vec![song(
            "dQw4w9WgXcQ",
            "Never Gonna Give You Up",
            &["Song", " • ", "Rick Astley", " • ", "Whenever You Need Somebody", " • ", "3:33"],
        )]);
        let tracks = search_results(&response);
        assert_eq!(tracks.len(), 1);
        let track = &tracks[0];
        assert_eq!(track.title, "Never Gonna Give You Up");
        assert_eq!(track.artist, "Rick Astley");
        assert_eq!(track.album.as_deref(), Some("Whenever You Need Somebody"));
        assert_eq!(track.duration, Some(Duration::from_secs(213)));
        assert_eq!(track.source, TrackSource::youtube_music("dQw4w9WgXcQ"));
    }

    #[test]
    fn videos_use_views_instead_of_an_album() {
        let response = wrap(vec![song(
            "aaaaaaaaaaa",
            "Live Session",
            &["Video", " • ", "Some Band", " • ", "1.2M views", " • ", "1:02:03"],
        )]);
        let track = &search_results(&response)[0];
        assert_eq!(track.artist, "Some Band");
        assert_eq!(track.album, None);
        assert_eq!(track.duration, Some(Duration::from_secs(3723)));
    }

    #[test]
    fn skips_items_without_a_video_id_and_deduplicates() {
        let album = json!({ "musicResponsiveListItemRenderer": {
            "navigationEndpoint": { "browseEndpoint": { "browseId": "MPREb_x" } },
            "flexColumns": [column(&["An Album"]), column(&["Album", " • ", "Artist"])]
        }});
        let response = wrap(vec![
            album,
            song("bbbbbbbbbbb", "Dup", &["Song", " • ", "A", " • ", "1:00"]),
            song("bbbbbbbbbbb", "Dup", &["Song", " • ", "A", " • ", "1:00"]),
        ]);
        assert_eq!(search_results(&response).len(), 1);
    }

    #[test]
    fn falls_back_to_a_nested_watch_endpoint() {
        let item = json!({ "musicResponsiveListItemRenderer": {
            "overlay": { "x": { "navigationEndpoint": { "watchEndpoint": { "videoId": "ccccccccccc" } } } },
            "flexColumns": [column(&["Title"]), column(&["Artist", " • ", "2:00"])]
        }});
        let tracks = search_results(&wrap(vec![item]));
        assert_eq!(tracks[0].source, TrackSource::youtube_music("ccccccccccc"));
        assert_eq!(tracks[0].artist, "Artist");
    }

    #[test]
    fn unrecognised_responses_yield_no_tracks() {
        assert!(search_results(&json!({ "error": "nope" })).is_empty());
    }

    fn panel(id: &str, byline: &[&str], length: &str) -> Value {
        let runs = |texts: &[&str]| -> Vec<Value> {
            texts.iter().map(|text| json!({ "text": text })).collect()
        };
        json!({ "playlistPanelVideoRenderer": {
            "videoId": id,
            "title": { "runs": runs(&["Never Gonna Give You Up"]) },
            "longBylineText": { "runs": runs(byline) },
            "lengthText": { "runs": runs(&[length]) }
        }})
    }

    #[test]
    fn album_tracks_take_the_cover_from_the_album_header() {
        let thumbs = |url: &str| json!({ "thumbnail": { "thumbnails": [{ "url": url }] } });
        let response = json!({
            "header": { "musicResponsiveHeaderRenderer": {
                "straplineThumbnail": { "musicThumbnailRenderer": thumbs("https://x/avatar") },
                "thumbnail": { "musicThumbnailRenderer": thumbs("https://x/cover") }
            }},
            "contents": [album_row("aaaaaaaaaaa", "Song", None, "3:00")]
        });
        let tracks = collection_tracks(&response, &collection(CollectionKind::Album));
        assert_eq!(tracks[0].art.as_deref(), Some("https://x/cover"));
    }

    #[test]
    fn a_video_takes_the_cover_of_the_same_song_only() {
        let mut song = Track::new("Soon", "Band", TrackSource::youtube_music("aaaaaaaaaaa"));
        song.art = Some("https://lh3.googleusercontent.com/soon".into());
        let results = [song.clone()];
        assert_eq!(matching_cover(&results, "Soon (Official Video)", "Band"), song.art);
        assert_eq!(matching_cover(&results, "Band - Soon", "Some Channel"), song.art);
        assert_eq!(matching_cover(&results, "Soon", "Other"), None);
        assert_eq!(matching_cover(&results, "Later", "Band"), None);
    }

    #[test]
    fn cover_urls_are_resized_only_on_album_art_hosts() {
        let art = |url: &str| cover_url(Some(&json!([{ "url": url }])));
        assert_eq!(
            art("https://lh3.googleusercontent.com/abc=w60-h60-l90-rj").as_deref(),
            Some("https://lh3.googleusercontent.com/abc=w544-h544-l90-rj")
        );
        let video = "https://i.ytimg.com/vi/x/hqdefault.jpg?sqp=a";
        assert_eq!(art(video).as_deref(), Some(video));
    }

    #[test]
    fn radio_skips_the_seed_and_video_counterparts() {
        let response = json!({ "contents": [
            panel("seed0000000", &["A"], "1:00"),
            { "playlistPanelVideoWrapperRenderer": {
                "primaryRenderer": panel("song0000000", &["B"], "2:00"),
                "counterpart": [{ "counterpartRenderer": panel("video000000", &["B"], "2:10") }]
            }}
        ]});
        let tracks = radio_tracks(&response, "seed0000000");
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].source.video_id(), "song0000000");
    }

    #[test]
    fn track_details_reads_artist_album_year_and_length() {
        let response = json!({ "contents": [
            panel("zzzzzzzzzzz", &["Other"], "1:00"),
            panel("dQw4w9WgXcQ",
                &["Rick Astley", " & ", "Friend", " • ", "Whenever You Need Somebody", " • ", "1987"],
                "3:33"),
        ]});
        let info = track_details(&response, "dQw4w9WgXcQ").unwrap();
        assert_eq!(info.title.as_deref(), Some("Never Gonna Give You Up"));
        assert_eq!(info.artist.as_deref(), Some("Rick Astley & Friend"));
        assert_eq!(info.album.as_deref(), Some("Whenever You Need Somebody"));
        assert_eq!(info.year.as_deref(), Some("1987"));
        assert_eq!(info.duration, Some(Duration::from_secs(213)));
    }

    #[test]
    fn track_details_tolerates_missing_album_and_unknown_ids() {
        let response = json!({ "x": panel("dQw4w9WgXcQ", &["Solo Artist"], "2:00") });
        let info = track_details(&response, "dQw4w9WgXcQ").unwrap();
        assert_eq!(info.artist.as_deref(), Some("Solo Artist"));
        assert_eq!(info.album, None);
        assert_eq!(info.year, None);
        assert!(track_details(&response, "nnnnnnnnnnn").is_none());
    }

    fn browse_item(browse_id: &str, name: &str, detail: &[&str]) -> Value {
        json!({ "musicResponsiveListItemRenderer": {
            "navigationEndpoint": { "browseEndpoint": { "browseId": browse_id } },
            "flexColumns": [column(&[name]), column(detail)]
        }})
    }

    #[test]
    fn parses_album_results_with_artist_and_year() {
        let response = wrap(vec![
            browse_item("MPREb_abc", "Abbey Road", &["Album", " • ", "The Beatles", " • ", "1969"]),
            browse_item("MPREb_abc", "Abbey Road", &["Album", " • ", "The Beatles", " • ", "1969"]),
            browse_item("UCartist", "Not An Album", &["Artist"]),
        ]);
        let albums = collection_results(&response, CollectionKind::Album);
        assert_eq!(albums.len(), 1, "duplicates and other types are dropped");
        let album = &albums[0];
        assert_eq!(album.name, "Abbey Road");
        assert_eq!(album.browse_id, "MPREb_abc");
        assert_eq!(album.artist.as_deref(), Some("The Beatles"));
        assert_eq!(album.year.as_deref(), Some("1969"));
        assert_eq!(album.subtitle, "The Beatles · 1969");
    }

    #[test]
    fn parses_artist_results() {
        let response = wrap(vec![
            browse_item("UCxyz", "Daft Punk", &["Artist", " • ", "12M subscribers"]),
            browse_item("UCplain", "No Detail", &["Artist"]),
        ]);
        let artists = collection_results(&response, CollectionKind::Artist);
        assert_eq!(artists.len(), 2);
        assert_eq!(artists[0].name, "Daft Punk");
        assert_eq!(artists[0].artist.as_deref(), Some("Daft Punk"));
        assert_eq!(artists[0].subtitle, "12M subscribers");
        assert_eq!(artists[1].subtitle, "");
    }

    fn album_row(id: &str, title: &str, col1: Option<&[&str]>, length: &str) -> Value {
        let mut columns = vec![column(&[title])];
        if let Some(texts) = col1 {
            columns.push(column(texts));
        }
        json!({ "musicResponsiveListItemRenderer": {
            "playlistItemData": { "videoId": id },
            "flexColumns": columns,
            "fixedColumns": [{ "musicResponsiveListItemFixedColumnRenderer":
                { "text": { "runs": [{ "text": length }] } } }]
        }})
    }

    fn collection(kind: CollectionKind) -> Collection {
        Collection {
            kind,
            name: "Abbey Road".into(),
            subtitle: String::new(),
            browse_id: "MPREb_abc".into(),
            artist: Some("The Beatles".into()),
            year: Some("1969".into()),
        }
    }

    #[test]
    fn album_tracks_inherit_album_artist_and_year_and_skip_play_counts() {
        let response = wrap(vec![
            album_row("aaaaaaaaaaa", "Come Together", Some(&["1.2M"]), "4:19"),
            album_row("bbbbbbbbbbb", "Something", None, "3:03"),
            album_row("ccccccccccc", "Octopus", Some(&["Ringo"]), "2:51"),
        ]);
        let tracks = collection_tracks(&response, &collection(CollectionKind::Album));
        assert_eq!(tracks.len(), 3);
        assert_eq!(tracks[0].artist, "The Beatles");
        assert_eq!(tracks[0].album.as_deref(), Some("Abbey Road"));
        assert_eq!(tracks[0].year.as_deref(), Some("1969"));
        assert_eq!(tracks[0].duration, Some(Duration::from_secs(259)));
        assert_eq!(tracks[1].artist, "The Beatles");
        assert_eq!(tracks[2].artist, "Ringo");
    }

    #[test]
    fn artist_top_songs_read_artist_and_album_columns() {
        let item = json!({ "musicResponsiveListItemRenderer": {
            "playlistItemData": { "videoId": "ddddddddddd" },
            "flexColumns": [
                column(&["One More Time"]),
                column(&["Daft Punk"]),
                column(&["Discovery"]),
            ]
        }});
        let mut artist = collection(CollectionKind::Artist);
        artist.name = "Daft Punk".into();
        artist.artist = Some("Daft Punk".into());
        let tracks = collection_tracks(&wrap(vec![item]), &artist);
        assert_eq!(tracks[0].artist, "Daft Punk");
        assert_eq!(tracks[0].album.as_deref(), Some("Discovery"));
        assert_eq!(tracks[0].duration, None);
    }

    #[test]
    fn counts_are_recognised() {
        assert!(looks_like_count("1.2M"));
        assert!(looks_like_count("1,234,567"));
        assert!(looks_like_count("30 plays"));
        assert!(!looks_like_count("Ringo"));
        assert!(!looks_like_count("3Oh!3"));
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("3:05"), Some(Duration::from_secs(185)));
        assert_eq!(parse_duration("1:00:00"), Some(Duration::from_secs(3600)));
        assert_eq!(parse_duration("Artist"), None);
        assert_eq!(parse_duration("2024"), None);
    }
}
