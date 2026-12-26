//! Terminal rendering. Nothing here mutates playback state.
//!
//! The look is deliberately minimal: no borders, no boxes and no background
//! colour outside overlays and the selected row, so the terminal's own
//! background shows through. A slim header carries the pane tabs and mode
//! indicators, the body holds a now-playing column beside the queue (or
//! lyrics), and the footer carries progress and transport information.

use ratatui::layout::{Alignment, Constraint, Layout, Margin, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, List, ListItem, ListState, Paragraph};
use ratatui::Frame;

use crate::app::{
    App, LyricsStatus, Mode, Pane, ResultsView, SearchStatus, HELP_LINES, SEARCH_INPUT_HINTS,
    SEARCH_RESULT_HINTS,
};
use crate::art::{self, Slot};
use crate::backend::PlaybackBackend;
use crate::lyrics::{Lyrics, Timing};
use crate::player::{PlaybackState, Repeat};
use crate::track::{format_optional_time, format_time, Collection, Track};
use crate::ytm::SearchFilter;

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

// Palette. FG/DIM/ACCENT and the selection colours come from the kitty theme;
// SURFACE/FAINT/ALERT and FG also match the polybar config.
const BLACK: Color = Color::Rgb(0x00, 0x00, 0x00); // kitty background
const SURFACE: Color = Color::Rgb(0x12, 0x12, 0x12); // polybar box
const FG: Color = Color::Rgb(0xd5, 0xc0, 0xa4); // kitty foreground / polybar fg
const DIM: Color = Color::Rgb(0x95, 0x86, 0x72); // kitty color8 / inactive tab
const FAINT: Color = Color::Rgb(0x66, 0x66, 0x66); // polybar dim
const ACCENT: Color = Color::Rgb(0xa6, 0x65, 0x32); // kitty color5 / url_color
const ALERT: Color = Color::Rgb(0xcc, 0x44, 0x44); // polybar alert

fn base() -> Style {
    Style::default().fg(FG)
}

fn dim() -> Style {
    Style::default().fg(DIM)
}

fn faint() -> Style {
    Style::default().fg(FAINT)
}

fn bold() -> Style {
    base().add_modifier(Modifier::BOLD)
}

fn accent() -> Style {
    Style::default().fg(ACCENT)
}

fn error() -> Style {
    Style::default().fg(ALERT).add_modifier(Modifier::BOLD)
}

/// Warm bar with black text: the selected row in lists.
fn selected() -> Style {
    Style::default().fg(BLACK).bg(DIM)
}

/// Dark box background for overlays, matching polybar's boxed modules.
fn panel() -> Style {
    Style::default().fg(FG).bg(SURFACE)
}

/// Active tabs are accent and underlined; inactive ones recede.
fn tab_style(active: bool) -> Style {
    if active {
        accent().add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
    } else {
        dim()
    }
}

pub fn draw<B: PlaybackBackend>(frame: &mut Frame, app: &App<B>) {
    app.art_slot.set(None);
    let area = frame.area();
    let inset = if area.width >= 20 { 2 } else { 0 };
    let inner = area.inner(Margin {
        horizontal: inset,
        vertical: 0,
    });

    let message = bottom_line(app);
    let rows = Layout::vertical([
        Constraint::Length(1),                        // header
        Constraint::Length(1),                        // breathing room
        Constraint::Min(3),                           // body
        Constraint::Length(1),                        // progress
        Constraint::Length(1),                        // status
        Constraint::Length(message.is_some() as u16), // error / notice
    ])
    .split(inner);

    draw_header(frame, app, rows[0]);
    draw_body(frame, app, rows[2]);
    draw_progress(frame, app, rows[3]);
    draw_status(frame, app, rows[4]);
    if let Some(line) = message {
        frame.render_widget(Paragraph::new(line), rows[5]);
    }

    if app.mode != Mode::Queue {
        draw_search(frame, app, area);
    }
    if app.show_help {
        draw_help(frame, area);
    }
    // A kitty image sits above the text, so hide it under any overlay.
    if app.mode != Mode::Queue || app.show_help {
        app.art_slot.set(None);
    }
}

/// Splits a row between left-aligned content and right-aligned content,
/// leaving a clear gap so the two never run into each other.
fn draw_sides(frame: &mut Frame, area: Rect, left: Line<'static>, right: Line<'static>) {
    let right_width = line_width(&right) as u16;
    if right_width >= area.width {
        frame.render_widget(Paragraph::new(right), area);
        return;
    }
    let gap = if area.width - right_width >= 2 { 2 } else { 0 };
    let left_area = Rect {
        width: area.width.saturating_sub(right_width + gap),
        ..area
    };
    let right_area = Rect {
        x: area.x + area.width - right_width,
        width: right_width,
        ..area
    };
    frame.render_widget(Paragraph::new(left), left_area);
    frame.render_widget(Paragraph::new(right), right_area);
}

fn line_width(line: &Line<'_>) -> usize {
    line.spans.iter().map(Span::width).sum()
}

/// Pane tabs on the left, shuffle / repeat / radio indicators on the right.
fn draw_header<B: PlaybackBackend>(frame: &mut Frame, app: &App<B>, area: Rect) {
    let mut tabs = vec![Span::styled("Queue", tab_style(app.pane == Pane::Queue))];
    if app.lyrics_enabled() {
        tabs.push(Span::raw("   "));
        tabs.push(Span::styled("Lyrics", tab_style(app.pane == Pane::Lyrics)));
    }

    let mode = |on: bool| {
        if on {
            accent().add_modifier(Modifier::BOLD)
        } else {
            faint()
        }
    };
    let repeat = app.player.repeat();
    let modes = Line::from(vec![
        Span::styled("⇄", mode(app.player.queue().shuffled())),
        Span::raw("  "),
        Span::styled(
            if repeat == Repeat::One { "↻1" } else { "↻" },
            mode(repeat != Repeat::Off),
        ),
        Span::raw("  "),
        Span::styled("∞", mode(app.radio)),
    ]);

    draw_sides(frame, area, Line::from(tabs), modes);
}

/// Width at which the now-playing column fits beside the list.
const WIDE_LAYOUT: u16 = 72;

fn draw_body<B: PlaybackBackend>(frame: &mut Frame, app: &App<B>, area: Rect) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    if area.width >= WIDE_LAYOUT {
        let side_width = ((u32::from(area.width) * 36 / 100) as u16).clamp(26, 40);
        let columns = Layout::horizontal([
            Constraint::Length(side_width),
            Constraint::Length(3), // gap, no divider
            Constraint::Min(24),
        ])
        .split(area);
        draw_now_playing(frame, app, columns[0]);
        draw_pane(frame, app, columns[2]);
    } else if app.player.current().is_some() && area.height >= 5 {
        // Narrow terminals trade the sidebar for a one-line now-playing strip.
        let rows = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(3),
        ])
        .split(area);
        draw_compact_now_playing(frame, app, rows[0]);
        draw_pane(frame, app, rows[2]);
    } else {
        draw_pane(frame, app, area);
    }
}

fn draw_pane<B: PlaybackBackend>(frame: &mut Frame, app: &App<B>, area: Rect) {
    match app.pane {
        Pane::Queue => draw_queue(frame, app, area),
        Pane::Lyrics => draw_lyrics(frame, app, area),
    }
}

/// A one-row slice of `area`.
fn row_rect(area: Rect, row: u16) -> Rect {
    Rect {
        y: area.y + row,
        height: 1,
        ..area
    }
}

fn compact_now_playing(track: &Track, width: usize) -> Line<'static> {
    let title = truncate(&track.title, width);
    let used = text_width(&title);
    let mut spans = vec![Span::styled(title, bold())];
    let separator = "  ·  ";
    let gap = text_width(separator);
    if used + gap + 4 <= width {
        spans.push(Span::styled(separator, faint()));
        spans.push(Span::styled(
            truncate(&track.artist, width - used - gap),
            accent(),
        ));
    }
    Line::from(spans)
}

fn draw_compact_now_playing<B: PlaybackBackend>(frame: &mut Frame, app: &App<B>, area: Rect) {
    let Some(track) = app.player.current() else {
        return;
    };
    frame.render_widget(
        Paragraph::new(compact_now_playing(track, area.width as usize)),
        area,
    );
}

/// Cover art above the current track's title, artist and album. Without
/// artwork a small accent note stands in; without a track the column says so.
fn draw_now_playing<B: PlaybackBackend>(frame: &mut Frame, app: &App<B>, area: Rect) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let Some(track) = app.player.current() else {
        let row = row_rect(area, area.height / 2);
        frame.render_widget(
            Paragraph::new(Span::styled("Nothing playing", dim())).alignment(Alignment::Center),
            row,
        );
        return;
    };

    let width = area.width as usize;
    let mut info: Vec<Line<'static>> = vec![
        Line::from(Span::styled(truncate(&track.title, width), bold())),
        Line::from(Span::styled(truncate(&track.artist, width), accent())),
    ];
    if let Some(album) = track.album_line() {
        info.push(Line::from(Span::styled(truncate(&album, width), dim())));
    }
    let info_height = info.len() as u16;

    let cover = app.cover.as_ref().filter(|cover| {
        app.player
            .current()
            .is_some_and(|track| art::cover_key_matches(track, &cover.key))
    });

    // Cells are about twice as tall as wide, so a square is 2 columns per row.
    let room = area.height.saturating_sub(info_height + 2);
    let rows = room.min(area.width / 2);
    if let Some(cover) = cover.filter(|_| rows >= 4) {
        let used = rows + 1 + info_height;
        let top = area.y + area.height.saturating_sub(used) / 2;
        let picture = Rect {
            x: area.x + (area.width - rows * 2) / 2,
            y: top,
            width: rows * 2,
            height: rows,
        };
        if app.kitty {
            app.art_slot.set(Some(Slot {
                x: picture.x,
                y: picture.y,
                cols: picture.width,
                rows: picture.height,
            }));
        } else {
            art::draw_cover_blocks(
                frame.buffer_mut(),
                picture,
                cover,
                &mut app.block_art.borrow_mut(),
            );
        }
        let below_y = top + rows + 1;
        let below = Rect {
            y: below_y,
            height: info_height.min((area.y + area.height).saturating_sub(below_y)),
            ..area
        };
        frame.render_widget(Paragraph::new(info).alignment(Alignment::Center), below);
        return;
    }

    let mut lines: Vec<Line<'static>> = Vec::new();
    if area.height >= info_height + 4 {
        lines.push(Line::from(Span::styled("♪", accent())));
        lines.push(Line::from(""));
    }
    lines.extend(info);
    let total = lines.len() as u16;
    let top = area.y + area.height.saturating_sub(total) / 2;
    let target = Rect {
        y: top,
        height: total.min((area.y + area.height).saturating_sub(top)),
        ..area
    };
    frame.render_widget(Paragraph::new(lines).alignment(Alignment::Center), target);
}

fn draw_lyrics<B: PlaybackBackend>(frame: &mut Frame, app: &App<B>, area: Rect) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let Some(lyrics) = &app.lyrics.lyrics else {
        let (text, style) = match (&app.lyrics.status, app.player.current()) {
            (_, None) => ("Nothing playing".to_string(), dim()),
            (LyricsStatus::Loading, _) => (
                format!(
                    "{} Searching for lyrics",
                    SPINNER[(app.frame as usize / 2) % SPINNER.len()]
                ),
                dim(),
            ),
            (LyricsStatus::NotFound, _) => ("No lyrics found".to_string(), dim()),
            (LyricsStatus::Failed(error), _) => (format!("Lyrics unavailable: {error}"), dim()),
            (LyricsStatus::Idle, _) => ("Looking up lyrics".to_string(), dim()),
        };
        let text = truncate(&text, area.width as usize);
        frame.render_widget(
            Paragraph::new(Span::styled(text, style)).alignment(Alignment::Center),
            row_rect(area, area.height / 2),
        );
        return;
    };

    // The last row names the source; the rest is the text.
    let (body, footer) = if area.height >= 4 {
        (
            Rect {
                height: area.height - 1,
                ..area
            },
            Some(row_rect(area, area.height - 1)),
        )
    } else {
        (area, None)
    };
    if let Some(footer) = footer {
        let note = format!("{} · {}", lyrics.source, lyrics.timing.label());
        frame.render_widget(
            Paragraph::new(Span::styled(
                truncate(&note, footer.width as usize),
                faint(),
            ))
            .alignment(Alignment::Right),
            footer,
        );
    }

    let height = body.height as usize;
    let count = lyrics.lines.len();
    if count == 0 {
        return;
    }
    let current = app.lyrics_line();
    let (first, focus) = match lyrics.timing {
        Timing::Plain => {
            let top = app.lyrics.scroll.clamp(0, count as isize - 1);
            (top, None)
        }
        _ => {
            let base = current.map_or(0, |line| line as isize);
            let focus = (base + app.lyrics.scroll).clamp(0, count as isize - 1);
            (focus - (height / 2) as isize, Some(focus))
        }
    };

    for row in 0..height {
        let index = first + row as isize;
        if index < 0 || index >= count as isize {
            continue;
        }
        let index = index as usize;
        let line = lyrics_row(lyrics, index, current, focus, app, body.width as usize);
        frame.render_widget(
            Paragraph::new(line).alignment(Alignment::Center),
            row_rect(body, row as u16),
        );
    }
}

/// One lyric line, styled by where it sits relative to the playing line.
fn lyrics_row<B: PlaybackBackend>(
    lyrics: &Lyrics,
    index: usize,
    current: Option<usize>,
    focus: Option<isize>,
    app: &App<B>,
    width: usize,
) -> Line<'static> {
    let entry = &lyrics.lines[index];
    let text = if entry.text.is_empty() {
        "♪"
    } else {
        entry.text.as_str()
    };

    if !lyrics.is_synced() {
        return Line::from(Span::styled(truncate(text, width), base()));
    }
    if current == Some(index) {
        let fits = text_width(text) <= width;
        if fits && !entry.words.is_empty() {
            let position = app.player.position();
            let mut spans: Vec<Span<'static>> = Vec::new();
            for word in &entry.words {
                let style = if word.start <= position {
                    accent().add_modifier(Modifier::BOLD)
                } else {
                    base()
                };
                spans.push(Span::styled(word.text.clone(), style));
            }
            return Line::from(spans);
        }
        return Line::from(Span::styled(
            truncate(text, width),
            accent().add_modifier(Modifier::BOLD),
        ));
    }
    let past = current.is_some_and(|line| index < line);
    let mut style = if past { faint() } else { base() };
    if focus == Some(index as isize) {
        style = style.add_modifier(Modifier::BOLD | Modifier::UNDERLINED);
    }
    Line::from(Span::styled(truncate(text, width), style))
}

/// Visible `[start, end)` slice and selected index relative to it, matching
/// the scrolling behaviour of a plain `List` with one-line items.
fn visible_range(len: usize, selected: usize, height: u16) -> (usize, usize, usize) {
    if len == 0 || height == 0 {
        return (0, 0, 0);
    }
    let height = height as usize;
    let selected = selected.min(len - 1);
    let start = (selected + 1).saturating_sub(height);
    let end = (start + height).min(len);
    (start, end, selected - start)
}

fn draw_queue<B: PlaybackBackend>(frame: &mut Frame, app: &App<B>, inner: Rect) {
    let queue = app.player.queue();
    if queue.is_empty() {
        frame.render_widget(
            Paragraph::new(Span::styled("Queue is empty", dim())).alignment(Alignment::Center),
            row_rect(inner, inner.height / 2),
        );
        return;
    }

    let width = inner.width as usize;
    let current = queue.current_index();
    let (start, end, selected_row) = visible_range(queue.len(), app.selected, inner.height);
    if start == end {
        return;
    }
    let items: Vec<ListItem> = queue.tracks()[start..end]
        .iter()
        .enumerate()
        .map(|(offset, track)| {
            let index = start + offset;
            ListItem::new(queue_row(track, width, current == Some(index)))
        })
        .collect();
    let list = List::new(items).highlight_style(selected());
    let mut state = ListState::default().with_selected(Some(selected_row));
    frame.render_stateful_widget(list, inner, &mut state);
}

/// `▶ Title  Artist ............ 3:33`, with a two-column playing gutter and
/// the length flush right. Non-playing rows leave the gutter blank.
fn queue_row(track: &Track, width: usize, playing: bool) -> Line<'static> {
    let length = format_optional_time(track.duration);
    let length_width = text_width(&length);
    let marker = if playing { "▶ " } else { "  " };
    let marker_style = if playing {
        accent().add_modifier(Modifier::BOLD)
    } else {
        faint()
    };

    let room = width.saturating_sub(2 + length_width + 1);
    let title = truncate(&track.title, room);
    let mut used = text_width(&title);
    let title_style = if playing {
        accent().add_modifier(Modifier::BOLD)
    } else {
        base()
    };
    let mut spans = vec![
        Span::styled(marker, marker_style),
        Span::styled(title, title_style),
    ];

    let artist_room = room.saturating_sub(used + 2);
    if artist_room >= 6 {
        let artist = truncate(&track.artist, artist_room);
        used += 2 + text_width(&artist);
        spans.push(Span::raw("  "));
        spans.push(Span::styled(artist, dim()));
    }
    let padding = width.saturating_sub(2 + used + length_width);
    spans.push(Span::raw(" ".repeat(padding)));
    spans.push(Span::styled(length, if playing { accent() } else { dim() }));
    Line::from(spans)
}

/// `0:42 ━━━━━━━━━━━━━━━━──────────────── 3:33`, a single slim progress line.
/// Hidden entirely when nothing is selected.
fn draw_progress<B: PlaybackBackend>(frame: &mut Frame, app: &App<B>, area: Rect) {
    if app.player.current().is_none() {
        return;
    }
    let width = area.width as usize;
    let elapsed = format_time(app.player.position());
    let duration = format_optional_time(
        app.player
            .duration()
            .or_else(|| app.player.current().and_then(|track| track.duration)),
    );
    let used = text_width(&elapsed) + text_width(&duration) + 4;
    if width <= used {
        let text = format!("{elapsed} / {duration}");
        frame.render_widget(
            Paragraph::new(Span::styled(truncate(&text, width), dim())),
            area,
        );
        return;
    }

    let bar_width = width - used;
    let ratio = app.player.progress_ratio().clamp(0.0, 1.0);
    let filled = ((ratio * bar_width as f64).round() as usize).min(bar_width);
    let spans = vec![
        Span::styled(elapsed, dim()),
        Span::raw("  "),
        Span::styled("━".repeat(filled), accent()),
        Span::styled("─".repeat(bar_width - filled), faint()),
        Span::raw("  "),
        Span::styled(duration, dim()),
    ];
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn state_icon(state: &PlaybackState, frame: u64) -> String {
    match state {
        PlaybackState::Playing => "▶".to_string(),
        PlaybackState::Paused => "‖".to_string(),
        PlaybackState::Loading | PlaybackState::Buffering => {
            SPINNER[(frame as usize / 2) % SPINNER.len()].to_string()
        }
        PlaybackState::Error(_) => "!".to_string(),
        PlaybackState::Stopped | PlaybackState::Ended => "■".to_string(),
        PlaybackState::Idle => "○".to_string(),
    }
}

/// Bottom status row: playback state and queue facts on the left, volume on
/// the right.
fn draw_status<B: PlaybackBackend>(frame: &mut Frame, app: &App<B>, area: Rect) {
    let queue = app.player.queue();
    let state = app.player.state();
    let state_style = if matches!(state, PlaybackState::Error(_)) {
        error()
    } else if matches!(state, PlaybackState::Playing) {
        accent().add_modifier(Modifier::BOLD)
    } else {
        bold()
    };

    let mut left = vec![
        Span::styled(format!("{} ", state_icon(state, app.frame)), state_style),
        Span::styled(state.label().to_string(), state_style),
    ];
    let separator = || Span::styled("  ·  ", faint());
    if queue.is_empty() {
        left.push(separator());
        left.push(Span::styled("queue empty", dim()));
    } else {
        let position = queue
            .current_index()
            .map(|index| (index + 1).to_string())
            .unwrap_or_else(|| "-".to_string());
        let (total, unknown) = queue.total_duration();
        let plus = if unknown > 0 { "+" } else { "" };
        left.push(separator());
        left.push(Span::styled(
            format!("track {position} / {}", queue.len()),
            dim(),
        ));
        left.push(separator());
        left.push(Span::styled(
            format!("{}{plus} total", format_time(total)),
            dim(),
        ));
    }

    let (volume, volume_style) = if app.player.muted() {
        ("vol muted".to_string(), accent())
    } else {
        (format!("vol {}%", app.player.volume()), dim())
    };
    let right = Line::from(Span::styled(volume, volume_style));
    draw_sides(frame, area, Line::from(left), right);
}

/// Error or notice for the bottom row; `None` leaves the row out entirely.
fn bottom_line<B: PlaybackBackend>(app: &App<B>) -> Option<Line<'static>> {
    if let PlaybackState::Error(message) = app.player.state() {
        return Some(Line::from(vec![
            Span::styled("! ", error()),
            Span::styled(format!("{message} — press r to retry"), error()),
        ]));
    }
    app.notice.as_ref().map(|notice| {
        Line::from(vec![
            Span::styled("· ", accent()),
            Span::styled(notice.clone(), base()),
        ])
    })
}

fn hint_spans(hints: &[(&'static str, &'static str)]) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    for (index, (key, label)) in hints.iter().enumerate() {
        if index > 0 {
            spans.push(Span::styled("  ", faint()));
        }
        spans.push(Span::styled(*key, bold()));
        spans.push(Span::styled(format!(" {label}"), dim()));
    }
    spans
}

fn centered_fixed(area: Rect, width: u16, height: u16) -> Rect {
    let width = width.min(area.width);
    let height = height.min(area.height);
    Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    }
}

fn draw_search<B: PlaybackBackend>(frame: &mut Frame, app: &App<B>, area: Rect) {
    let popup = centered_fixed(
        area,
        area.width.saturating_sub(4).min(86),
        area.height.saturating_sub(2).min(28),
    );
    frame.render_widget(Clear, popup);
    frame.render_widget(Block::default().style(panel()), popup);
    let inner = popup.inner(Margin {
        horizontal: 2,
        vertical: 1,
    });
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let rows = Layout::vertical([
        Constraint::Length(1), // title
        Constraint::Length(1), // breathing room
        Constraint::Length(1), // filter
        Constraint::Length(1), // query
        Constraint::Length(1), // status
        Constraint::Min(1),    // results
        Constraint::Length(1), // hints
    ])
    .split(inner);
    frame.render_widget(
        Paragraph::new(Span::styled(
            "Search YouTube Music",
            accent().add_modifier(Modifier::BOLD),
        )),
        rows[0],
    );
    frame.render_widget(Paragraph::new(filter_line(app.search.filter)), rows[2]);

    let typing = app.mode == Mode::SearchInput;
    let cursor = if typing { "▏" } else { "" };
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled("/ ", dim()),
            Span::styled(format!("{}{cursor}", app.search.query), base()),
        ])),
        rows[3],
    );

    let count = app.search.visible_len();
    let collections = app.search.view == ResultsView::Collections;
    let (status, style) = match &app.search.status {
        SearchStatus::Idle => ("Type a query and press enter".to_string(), dim()),
        SearchStatus::Searching => (
            format!(
                "{} Searching…",
                SPINNER[(app.frame as usize / 2) % SPINNER.len()]
            ),
            base(),
        ),
        SearchStatus::Failed(message) => (format!("Search failed: {message}"), error()),
        SearchStatus::Done if count == 0 => (
            (if collections {
                "No results"
            } else {
                "No playable results"
            })
            .to_string(),
            accent(),
        ),
        SearchStatus::Done => match &app.search.heading {
            Some(name) => (format!("{name} · {count} tracks"), dim()),
            None => (format!("{count} results"), dim()),
        },
    };
    frame.render_widget(Paragraph::new(Span::styled(status, style)), rows[4]);

    let width = rows[5].width as usize;
    let (start, end, selected_row) = visible_range(count, app.search.selected, rows[5].height);
    let items: Vec<ListItem> = if start == end {
        Vec::new()
    } else if collections {
        app.search.collections[start..end]
            .iter()
            .map(|collection| ListItem::new(collection_row(collection, width)))
            .collect()
    } else {
        app.search.results[start..end]
            .iter()
            .map(|track| ListItem::new(queue_row(track, width, false)))
            .collect()
    };
    let list = List::new(items).highlight_style(selected());
    let mut state = ListState::default();
    if start != end {
        state.select(Some(selected_row));
    }
    frame.render_stateful_widget(list, rows[5], &mut state);

    let hints = if typing {
        SEARCH_INPUT_HINTS
    } else {
        SEARCH_RESULT_HINTS
    };
    frame.render_widget(Paragraph::new(Line::from(hint_spans(hints))), rows[6]);
}

/// `Songs  Albums  Artists`, the active filter drawn as an accent underline.
fn filter_line(current: SearchFilter) -> Line<'static> {
    let mut spans = Vec::new();
    for filter in SearchFilter::ALL {
        if !spans.is_empty() {
            spans.push(Span::raw("   "));
        }
        spans.push(Span::styled(filter.label(), tab_style(filter == current)));
    }
    Line::from(spans)
}

/// `Name  Artist · 2020` for an album or artist result.
fn collection_row(collection: &Collection, width: usize) -> Line<'static> {
    let name = truncate(&collection.name, width);
    let room = width.saturating_sub(text_width(&name) + 2);
    let mut spans = vec![Span::styled(name, base())];
    if room >= 4 && !collection.subtitle.is_empty() {
        spans.push(Span::styled(
            format!("  {}", truncate(&collection.subtitle, room)),
            dim(),
        ));
    }
    Line::from(spans)
}

fn draw_help(frame: &mut Frame, area: Rect) {
    let popup = centered_fixed(
        area,
        area.width.saturating_sub(4).min(80),
        (HELP_LINES.len() as u16 + 4).min(area.height.saturating_sub(2)),
    );
    frame.render_widget(Clear, popup);
    frame.render_widget(Block::default().style(panel()), popup);
    let inner = popup.inner(Margin {
        horizontal: 2,
        vertical: 1,
    });
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let width = inner.width as usize;
    let mut lines: Vec<Line<'static>> = vec![Line::from(Span::styled(
        "Key bindings",
        accent().add_modifier(Modifier::BOLD),
    ))];
    for (keys, description) in HELP_LINES {
        let key = format!("{keys:<8}  ");
        let key_width = text_width(&key);
        let description = if width > key_width {
            truncate(description, width - key_width)
        } else {
            String::new()
        };
        lines.push(Line::from(vec![
            Span::styled(key, bold()),
            Span::styled(description, dim()),
        ]));
    }
    lines.push(Line::from(Span::styled("Press ? or Esc to close", faint())));

    frame.render_widget(Paragraph::new(lines), inner);
}

fn text_width(text: &str) -> usize {
    Span::raw(text).width()
}

/// Shortens `text` to at most `max` columns, ending in `…` when cut.
fn truncate(text: &str, max: usize) -> String {
    if text_width(text) <= max {
        return text.to_string();
    }
    if max == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0;
    for c in text.chars() {
        let char_width = text_width(c.encode_utf8(&mut [0; 4]));
        if used + char_width + 1 > max {
            break;
        }
        out.push(c);
        used += char_width;
    }
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{App, Mode};
    use crate::backend::fake::FakeBackend;
    use crate::player::Player;
    use crate::track::{Track, TrackSource};
    use crate::ytm::worker::ServiceWorker;
    use crate::ytm::{MusicService, ServiceError};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    use std::time::Duration;

    struct One;
    impl MusicService for One {
        fn search(&self, _: &str) -> Result<Vec<Track>, ServiceError> {
            Ok(vec![Track::new(
                "Never Gonna Give You Up",
                "Rick Astley",
                TrackSource::youtube_music("dQw4w9WgXcQ"),
            )])
        }
    }

    fn render_sized(app: &App<FakeBackend>, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| draw(frame, app)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        buffer
            .content
            .chunks(width as usize)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn render(app: &App<FakeBackend>) -> String {
        render_sized(app, 100, 30)
    }

    fn press(app: &mut App<FakeBackend>, code: KeyCode) {
        app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
    }

    fn track(title: &str, secs: u64) -> Track {
        Track::new(title, "Artist", TrackSource::youtube_music("aaaaaaaaaaa"))
            .with_duration(Duration::from_secs(secs))
    }

    #[test]
    fn search_overlay_shows_the_query_and_results() {
        let mut app = App::new(Player::new(FakeBackend::new(), Vec::new(), 70))
            .with_search(ServiceWorker::spawn(One));
        press(&mut app, KeyCode::Char('/'));
        for c in "rick".chars() {
            press(&mut app, KeyCode::Char(c));
        }
        assert!(render(&app).contains("/ rick"));

        press(&mut app, KeyCode::Enter);
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while app.search.results.is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
            app.tick();
        }
        assert_eq!(app.mode, Mode::SearchResults);
        let screen = render(&app);
        assert!(screen.contains("Search YouTube Music"));
        assert!(screen.contains("Never Gonna Give You Up"));
        assert!(screen.contains("Rick Astley"));
    }

    #[test]
    fn search_overlay_shows_the_filter_bar_and_collection_rows() {
        use crate::track::{Collection, CollectionKind};
        use crate::ytm::{MusicService, ServiceError};
        struct Albums;
        impl MusicService for Albums {
            fn search(&self, _: &str) -> Result<Vec<Track>, ServiceError> {
                Ok(Vec::new())
            }
            fn search_collections(
                &self,
                _: &str,
                _: SearchFilter,
            ) -> Result<Vec<Collection>, ServiceError> {
                Ok(vec![Collection {
                    kind: CollectionKind::Album,
                    name: "Abbey Road".into(),
                    subtitle: "The Beatles · 1969".into(),
                    browse_id: "MPREb_x".into(),
                    artist: Some("The Beatles".into()),
                    year: Some("1969".into()),
                }])
            }
        }

        let mut app = App::new(Player::new(FakeBackend::new(), Vec::new(), 70))
            .with_search(ServiceWorker::spawn(Albums))
            .start_in_search();
        let screen = render(&app);
        assert!(
            screen.contains("Songs") && screen.contains("Albums") && screen.contains("Artists")
        );

        press(&mut app, KeyCode::Tab);
        for c in "abbey".chars() {
            press(&mut app, KeyCode::Char(c));
        }
        press(&mut app, KeyCode::Enter);
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while app.search.collections.is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
            app.tick();
        }
        let screen = render(&app);
        assert!(screen.contains("Abbey Road"), "{screen}");
        assert!(screen.contains("The Beatles · 1969"), "{screen}");
    }

    #[test]
    fn empty_queue_starts_with_the_search_prompt_open() {
        let app = App::new(Player::new(FakeBackend::new(), Vec::new(), 70))
            .with_search(ServiceWorker::spawn(One))
            .start_in_search();
        assert_eq!(app.mode, Mode::SearchInput);
        let screen = render(&app);
        assert!(screen.contains("Search YouTube Music"));
        assert!(screen.contains("Type a query and press enter"));
    }

    #[test]
    fn main_view_has_tabs_now_playing_queue_and_footer() {
        let mut playing = track("Song", 213).with_album("Whenever You Need Somebody");
        playing.artist = "Rick Astley".into();
        playing.year = Some("1987".into());
        let mut app = App::new(Player::new(
            FakeBackend::new(),
            vec![playing, track("Second", 60)],
            70,
        ))
        .with_lyrics(crate::lyrics::LyricsFetcher::new(Vec::new()));
        press(&mut app, KeyCode::Char(' '));
        let screen = render(&app);

        assert!(screen.contains("Queue"), "{screen}");
        assert!(screen.contains("Lyrics"), "{screen}");
        assert!(screen.contains("⇄") && screen.contains("↻") && screen.contains("∞"));
        assert!(screen.contains("track 1 / 2"), "{screen}");
        assert!(screen.contains("4:33"), "queue total: {screen}");
        assert!(screen.contains("vol 70%"));
        assert!(screen.contains("Rick Astley"));
        assert!(
            screen.contains("Whenever You Need Somebody · 1987"),
            "{screen}"
        );
        assert!(
            screen.contains("0:00") && screen.contains("3:33"),
            "{screen}"
        );
        assert!(screen.contains("▶ Song"), "playing marker: {screen}");
        assert!(screen.contains("♪"), "art placeholder glyph: {screen}");
        // Durations are listed per row, flush right.
        assert!(screen.contains("3:33") && screen.contains("1:00"));
    }

    #[test]
    fn main_layout_is_a_clean_header_body_and_footer() {
        let mut playing = track("Song", 213).with_album("Album");
        playing.artist = "Rick Astley".into();
        let mut app = App::new(Player::new(
            FakeBackend::new(),
            vec![playing, track("Second", 60)],
            70,
        ))
        .with_lyrics(crate::lyrics::LyricsFetcher::new(Vec::new()));
        press(&mut app, KeyCode::Char(' '));
        let screen = render(&app); // 100 x 30
        let rows: Vec<&str> = screen.lines().collect();

        // Header: tabs left, mode indicators right-aligned.
        assert!(
            rows[0].contains("Queue") && rows[0].contains("Lyrics"),
            "{:?}",
            rows[0]
        );
        assert!(rows[0].trim_end().ends_with('∞'), "{:?}", rows[0]);
        assert!(rows[1].trim().is_empty(), "gap under header: {:?}", rows[1]);

        // No borders or full-width rules anywhere.
        assert!(!screen.contains('│') && !screen.contains('┌') && !screen.contains('└'));

        // Body holds both the now-playing metadata and the queue.
        let body = rows[2..28].join("\n");
        assert!(
            body.contains("Rick Astley") && body.contains("Album"),
            "{body}"
        );
        assert!(body.contains("Second"), "{body}");

        // Footer: progress on row 28, status on row 29.
        assert!(
            rows[28].contains("0:00") && rows[28].contains("3:33"),
            "progress: {:?}",
            rows[28]
        );
        assert!(rows[28].contains('─') || rows[28].contains('━'));
        assert!(
            rows[29].contains("track 1 / 2") && rows[29].contains("vol 70%"),
            "status: {:?}",
            rows[29]
        );
    }

    #[test]
    fn narrow_terminals_drop_the_sidebar_but_keep_now_playing_and_queue() {
        let mut app = App::new(Player::new(
            FakeBackend::new(),
            vec![track("Only Song", 90)],
            70,
        ));
        press(&mut app, KeyCode::Char(' '));
        let screen = render_sized(&app, 50, 20);
        assert!(screen.contains("Only Song"), "{screen}");
        assert!(screen.contains("Artist"), "compact now playing: {screen}");
        assert!(!screen.contains('♪'), "no sidebar placeholder: {screen}");
    }

    #[test]
    fn long_titles_are_truncated_not_wrapped() {
        let app = App::new(Player::new(
            FakeBackend::new(),
            vec![track(&"very long title ".repeat(10), 90)],
            70,
        ));
        let screen = render_sized(&app, 60, 20);
        assert!(screen.contains('…'));
        assert!(screen.contains("1:30"));
    }

    #[test]
    fn playback_errors_are_shown_with_a_retry_hint() {
        let mut app = App::new(Player::new(FakeBackend::new(), vec![track("Song", 90)], 70));
        press(&mut app, KeyCode::Char(' '));
        let token = app.player.token();
        app.player
            .backend_mut()
            .emit_error(token, "stream unavailable");
        app.tick();
        let screen = render(&app);
        assert!(
            screen.contains("stream unavailable — press r to retry"),
            "{screen}"
        );
        assert!(screen.contains("! stream unavailable"), "{screen}");
    }

    #[test]
    fn muted_volume_and_idle_state_are_informational() {
        let mut app = App::new(Player::new(FakeBackend::new(), vec![track("Song", 90)], 70));
        press(&mut app, KeyCode::Char('m'));
        let screen = render(&app);
        assert!(screen.contains("vol muted"), "{screen}");
        assert!(screen.contains("Nothing playing"), "{screen}");
        assert!(screen.contains("Idle"), "{screen}");
    }

    #[test]
    fn help_overlay_lists_the_key_bindings() {
        let mut app = App::new(Player::new(FakeBackend::new(), vec![track("Song", 90)], 70));
        press(&mut app, KeyCode::Char('?'));
        let screen = render(&app);
        assert!(screen.contains("Key bindings"), "{screen}");
        assert!(
            screen.contains("space") && screen.contains("Play, pause"),
            "{screen}"
        );
        assert!(screen.contains("Press ? or Esc to close"), "{screen}");
    }

    #[test]
    fn truncate_respects_width() {
        assert_eq!(truncate("short", 10), "short");
        assert_eq!(truncate("abcdefghij", 5), "abcd…");
        assert_eq!(truncate("abc", 0), "");
    }
}
