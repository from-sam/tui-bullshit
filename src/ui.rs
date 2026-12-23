//! Terminal rendering. Nothing here mutates playback state.
//!
//! The look follows rmpc: a tab bar, a status line, cover-art pane beside a
//! right-aligned queue list, and a thin progress line at the bottom. There are
//! no borders and no background colour, so the terminal's own background shows
//! through everywhere. Two inset hairlines separate the header from the body and
//! the cover pane from the queue; neither touches the screen edge or the other.

use ratatui::layout::{Alignment, Constraint, Layout, Margin, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, List, ListItem, ListState, Paragraph, Wrap};
use ratatui::Frame;

use crate::app::{
    App, LyricsStatus, Mode, Pane, ResultsView, SearchStatus, HELP_LINES, SEARCH_INPUT_HINTS,
    SEARCH_RESULT_HINTS,
};
use crate::backend::PlaybackBackend;
use crate::lyrics::{Lyrics, Timing};
use crate::art::{self, Slot};
use crate::player::{PlaybackState, Repeat};
use crate::track::{format_optional_time, format_time, Collection, Track};
use crate::ytm::SearchFilter;

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

// Palette. No background colour is ever set except on the selection bar and
// error line, so the terminal background shows through.
const PEACH: Color = Color::Rgb(0xf7, 0xdb, 0xb2); // accent: playing, progress, selection
const BLACK: Color = Color::Rgb(0x00, 0x00, 0x00); // text on the selection bar
const CREAM: Color = Color::Rgb(0xfe, 0xff, 0xbe); // primary text
const OLIVE: Color = Color::Rgb(0x62, 0x6d, 0x58); // secondary / dim text
const MAROON: Color = Color::Rgb(0x8c, 0x2f, 0x39); // errors

fn base() -> Style {
    Style::default().fg(CREAM)
}

fn dim() -> Style {
    Style::default().fg(OLIVE)
}

fn bold() -> Style {
    base().add_modifier(Modifier::BOLD)
}

fn accent() -> Style {
    Style::default().fg(PEACH)
}

fn error() -> Style {
    Style::default().fg(CREAM).bg(MAROON)
}

/// Peach bar with black text: the cursor row and the active tab.
fn selected() -> Style {
    Style::default().fg(BLACK).bg(PEACH)
}

/// Cover-art placeholder, shown while there is no artwork.
const NOTE: [&str; 8] = [
    "    ▄▄▄▄▄▄▄▄▄▄▄▄▄",
    "    ███▀▀▀▀▀▀▀███",
    "    ███       ███",
    "    ███       ███",
    "    ███       ███",
    "▄▄▄ ███   ▄▄▄ ███",
    "█████▀▀  █████▀▀ ",
    "▀███▀    ▀███▀   ",
];

pub fn draw<B: PlaybackBackend>(frame: &mut Frame, app: &App<B>) {
    app.art_slot.set(None);
    let area = frame.area();
    let inner = area.inner(Margin {
        horizontal: 1,
        vertical: 0,
    });

    // The bottom row only exists while there is an error or notice to show.
    let bottom = bottom_line(app);
    let rows = Layout::vertical([
        Constraint::Length(1), // tabs
        Constraint::Length(1),
        Constraint::Length(1), // status
        Constraint::Length(1),
        Constraint::Min(3), // body
        Constraint::Length(1), // progress
        Constraint::Length(bottom.is_some() as u16), // error / notice
    ])
    .split(inner);

    draw_tabs(frame, app, rows[0]);
    draw_status(frame, app, rows[2]);
    draw_rule(frame, rows[3]);
    draw_body(frame, app, rows[4]);
    draw_progress(frame, app, rows[5]);
    if let Some(line) = bottom {
        frame.render_widget(Paragraph::new(line), rows[6]);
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

/// Shuffle, repeat and radio indicators at the right end of the tab bar.
fn draw_modes<B: PlaybackBackend>(frame: &mut Frame, app: &App<B>, area: Rect) {
    let style = |on: bool| {
        if on {
            accent().add_modifier(Modifier::BOLD)
        } else {
            dim()
        }
    };
    let repeat = app.player.repeat();
    let line = Line::from(vec![
        Span::styled("⇄", style(app.player.queue().shuffled())),
        Span::raw("  "),
        Span::styled(
            if repeat == Repeat::One { "↻1" } else { "↻" },
            style(repeat != Repeat::Off),
        ),
        Span::raw("  "),
        Span::styled("∞", style(app.radio)),
    ]);
    frame.render_widget(Paragraph::new(line).alignment(Alignment::Right), area);
}

fn draw_tabs<B: PlaybackBackend>(frame: &mut Frame, app: &App<B>, area: Rect) {
    let tab = |label: &'static str, active: bool| {
        Span::styled(label, if active { selected() } else { dim() })
    };
    let mut spans = vec![tab(" Queue ", app.pane == Pane::Queue)];
    if app.lyrics_enabled() {
        spans.push(Span::raw(" "));
        spans.push(tab(" Lyrics ", app.pane == Pane::Lyrics));
    }
    frame.render_widget(
        Paragraph::new(Line::from(spans)).alignment(Alignment::Center),
        area,
    );
    draw_modes(frame, app, area);
}

fn state_icon(state: &PlaybackState, frame: u64) -> String {
    match state {
        PlaybackState::Playing => "▶".to_string(),
        PlaybackState::Paused => "‖".to_string(),
        PlaybackState::Loading | PlaybackState::Buffering => {
            SPINNER[(frame as usize / 2) % SPINNER.len()].to_string()
        }
        PlaybackState::Error(_) => "!".to_string(),
        _ => "■".to_string(),
    }
}

fn draw_status<B: PlaybackBackend>(frame: &mut Frame, app: &App<B>, area: Rect) {
    let queue = app.player.queue();
    let position = queue
        .current_index()
        .map(|index| (index + 1).to_string())
        .unwrap_or_else(|| "-".to_string());
    let (total, unknown) = queue.total_duration();
    let plus = if unknown > 0 { "+" } else { "" };

    let left = Line::from(vec![
        Span::styled(
            format!("{} ", state_icon(app.player.state(), app.frame)),
            accent().add_modifier(Modifier::BOLD),
        ),
        // Padded to the longest label ("Buffering") so the rest of the line
        // never shifts when the state changes.
        Span::styled(format!("{:<9}", app.player.state().label()), bold()),
        Span::styled(
            format!(
                "   ≡: {position} / {}  ·  {}{plus}",
                queue.len(),
                format_time(total)
            ),
            base(),
        ),
    ]);
    frame.render_widget(Paragraph::new(left), area);

    let volume = if app.player.muted() {
        "vol muted".to_string()
    } else {
        format!("vol {}%", app.player.volume())
    };
    frame.render_widget(
        Paragraph::new(Span::styled(volume, dim())).alignment(Alignment::Right),
        area,
    );
}

/// Columns left clear at each end of the horizontal rule.
const RULE_INSET: u16 = 2;

/// Horizontal hairline under the header, short of both screen edges.
fn draw_rule(frame: &mut Frame, area: Rect) {
    let width = area.width.saturating_sub(RULE_INSET * 2);
    if width == 0 || area.height == 0 {
        return;
    }
    let line = Rect {
        x: area.x + RULE_INSET,
        width,
        height: 1,
        ..area
    };
    frame.render_widget(
        Paragraph::new(Span::styled("─".repeat(width as usize), dim())),
        line,
    );
}

/// The rows the divider and the queue share: one row clear of the horizontal
/// rule above and of the progress line below. Both use this one rectangle so the
/// queue is exactly as tall as the vertical line.
fn pane_span(body: Rect) -> Rect {
    if body.height < 3 {
        return body;
    }
    Rect {
        y: body.y + 1,
        height: body.height - 2,
        ..body
    }
}

/// Vertical hairline between the cover pane and the queue.
fn draw_divider(frame: &mut Frame, line: Rect) {
    let rows: Vec<Line> = (0..line.height)
        .map(|_| Line::from(Span::styled("│", dim())))
        .collect();
    frame.render_widget(Paragraph::new(rows), line);
}

fn draw_body<B: PlaybackBackend>(frame: &mut Frame, app: &App<B>, area: Rect) {
    if area.width >= 70 {
        let columns = Layout::horizontal([
            Constraint::Percentage(40),
            Constraint::Length(3), // gap, divider, gap
            Constraint::Min(20),
        ])
        .split(area);
        let span = pane_span(area);
        draw_cover(frame, app, columns[0]);
        draw_divider(
            frame,
            Rect {
                x: columns[1].x + 1,
                width: 1,
                ..span
            },
        );
        draw_pane(
            frame,
            app,
            Rect {
                x: columns[2].x,
                width: columns[2].width,
                ..span
            },
        );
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

fn draw_lyrics<B: PlaybackBackend>(frame: &mut Frame, app: &App<B>, area: Rect) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let Some(lyrics) = &app.lyrics.lyrics else {
        let (text, style) = match (&app.lyrics.status, app.player.current()) {
            (_, None) => ("Nothing playing".to_string(), dim()),
            (LyricsStatus::Loading, _) => (
                format!("{} Searching for lyrics", SPINNER[(app.frame as usize / 2) % SPINNER.len()]),
                dim(),
            ),
            (LyricsStatus::NotFound, _) => ("No lyrics found".to_string(), dim()),
            (LyricsStatus::Failed(error), _) => {
                (format!("Lyrics unavailable: {error}"), dim())
            }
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
            Paragraph::new(Span::styled(truncate(&note, footer.width as usize), dim()))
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
    let text = if entry.text.is_empty() { "♪" } else { entry.text.as_str() };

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
    let past = current.map_or(false, |line| index < line);
    let mut style = if past { dim() } else { base() };
    if focus == Some(index as isize) {
        style = style.add_modifier(Modifier::BOLD | Modifier::UNDERLINED);
    }
    Line::from(Span::styled(truncate(text, width), style))
}

/// Cover-art placeholder with the current track's details underneath.
/// Placeholder art with the current track's details underneath.
fn draw_cover<B: PlaybackBackend>(frame: &mut Frame, app: &App<B>, area: Rect) {
    let mut info: Vec<Line> = Vec::new();
    match app.player.current() {
        Some(track) => {
            info.push(Line::from(Span::styled(track.title.clone(), bold())));
            info.push(Line::from(Span::styled(track.artist.clone(), accent())));
            if let Some(album) = track.album_line() {
                info.push(Line::from(Span::styled(album, dim())));
            }
        }
        None => {}
    }

    // Cells are about twice as tall as wide, so a square is 2 columns per row.
    let room = area.height.saturating_sub(info.len() as u16 + 2);
    let rows = room.min(area.width / 2);
    let cover = app
        .cover
        .as_ref()
        .filter(|cover| app.player.current().map(art::cover_key).as_ref() == Some(&cover.key));
    if let Some(cover) = cover.filter(|_| rows >= 4) {
        let used = rows + 1 + info.len() as u16;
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
            art::draw_blocks(frame.buffer_mut(), picture, &cover.image);
        }
        let below = Rect {
            y: top + rows + 1,
            height: (area.y + area.height).saturating_sub(top + rows + 1),
            ..area
        };
        frame.render_widget(
            Paragraph::new(info)
                .alignment(Alignment::Center)
                .wrap(Wrap { trim: true }),
            below,
        );
        return;
    }

    let height = area.height as usize;
    let show_art = height >= NOTE.len() + info.len() + 2;
    let mut lines: Vec<Line> = Vec::new();
    if show_art {
        lines.extend(NOTE.iter().map(|row| Line::from(Span::styled(*row, accent()))));
        lines.push(Line::from(""));
    }
    lines.extend(info);

    let top = height.saturating_sub(lines.len()) / 2;
    let target = Rect {
        x: area.x,
        y: area.y + top as u16,
        width: area.width,
        height: area.height.saturating_sub(top as u16),
    };
    frame.render_widget(
        Paragraph::new(lines)
            .alignment(Alignment::Center)
            .wrap(Wrap { trim: true }),
        target,
    );
}

fn draw_queue<B: PlaybackBackend>(frame: &mut Frame, app: &App<B>, inner: Rect) {
    let queue = app.player.queue();
    if queue.is_empty() {
        frame.render_widget(Paragraph::new(Span::styled("Queue is empty", dim())), inner);
        return;
    }

    let width = inner.width as usize;
    let current = queue.current_index();
    let items: Vec<ListItem> = queue
        .tracks()
        .iter()
        .enumerate()
        .map(|(index, track)| ListItem::new(queue_row(track, width, current == Some(index))))
        .collect();
    let list = List::new(items).highlight_style(selected());
    let mut state = ListState::default().with_selected(Some(app.selected.min(queue.len() - 1)));
    frame.render_stateful_widget(list, inner, &mut state);
}

/// `Title  Artist ........ 3:33`, with the length flush right.
fn queue_row(track: &Track, width: usize, playing: bool) -> Line<'static> {
    let length = format_optional_time(track.duration);
    let length_width = text_width(&length);
    let room = width.saturating_sub(length_width + 1);

    let title = truncate(&track.title, room);
    let mut used = text_width(&title);
    let title_style = if playing { accent().add_modifier(Modifier::BOLD) } else { base() };
    let mut spans = vec![Span::styled(title, title_style)];

    let artist_room = room.saturating_sub(used + 2);
    if artist_room >= 6 {
        let artist = truncate(&track.artist, artist_room);
        used += 2 + text_width(&artist);
        spans.push(Span::styled(format!("  {artist}"), dim()));
    }
    let padding = width.saturating_sub(used + length_width);
    spans.push(Span::raw(" ".repeat(padding)));
    spans.push(Span::styled(length, if playing { accent() } else { base() }));
    Line::from(spans)
}

/// ` ───────────│ 1:05 / 3:33 │─────── `: elapsed part drawn bright.
fn draw_progress<B: PlaybackBackend>(frame: &mut Frame, app: &App<B>, area: Rect) {
    let width = area.width as usize;
    let label = format!(
        "│ {} / {} │",
        format_time(app.player.position()),
        format_optional_time(app.player.duration().or(app.player.current().and_then(|t| t.duration)))
    );
    let label_width = text_width(&label);
    if width <= label_width {
        return;
    }
    let start = (width - label_width) / 2;
    let filled = (app.player.progress_ratio() * width as f64).round() as usize;

    let mut spans = Vec::new();
    let mut label_chars = label.chars();
    for column in 0..width {
        if column >= start && column < start + label_width {
            if let Some(c) = label_chars.next() {
                spans.push(Span::styled(c.to_string(), base()));
            }
            continue;
        }
        let style = if column < filled { accent() } else { dim() };
        spans.push(Span::styled("─", style));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// Error or notice for the bottom row; `None` leaves the row out entirely.
fn bottom_line<B: PlaybackBackend>(app: &App<B>) -> Option<Line<'static>> {
    if let PlaybackState::Error(message) = app.player.state() {
        Some(Line::from(Span::styled(
            format!(" {message} — press r to retry "),
            error(),
        )))
    } else {
        app.notice
            .as_ref()
            .map(|notice| Line::from(Span::styled(notice.clone(), accent())))
    }
}

fn hint_spans(hints: &[(&'static str, &'static str)]) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    for (index, (key, label)) in hints.iter().enumerate() {
        if index > 0 {
            spans.push(Span::styled("  ", base()));
        }
        spans.push(Span::styled(*key, bold()));
        spans.push(Span::styled(format!(" {label}"), dim()));
    }
    spans
}

fn draw_search<B: PlaybackBackend>(frame: &mut Frame, app: &App<B>, area: Rect) {
    let popup = centered_rect(84, 80, area);
    frame.render_widget(Clear, popup);

    let inner = popup.inner(Margin {
        horizontal: 1,
        vertical: 0,
    });

    let rows = Layout::vertical([
        Constraint::Length(1), // title
        Constraint::Length(1), // filter
        Constraint::Length(1), // query
        Constraint::Length(1), // status
        Constraint::Min(1),    // results
        Constraint::Length(1), // hints
    ])
    .split(inner);
    frame.render_widget(
        Paragraph::new(Span::styled("Search YouTube Music", accent().add_modifier(Modifier::BOLD))),
        rows[0],
    );
    frame.render_widget(Paragraph::new(filter_line(app.search.filter)), rows[1]);

    let typing = app.mode == Mode::SearchInput;
    let cursor = if typing { "▏" } else { "" };
    frame.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled("/ ", dim()),
            Span::styled(format!("{}{cursor}", app.search.query), base()),
        ])),
        rows[2],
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
            (if collections { "No results" } else { "No playable results" }).to_string(),
            accent(),
        ),
        SearchStatus::Done => match &app.search.heading {
            Some(name) => (format!("{name} · {count} tracks"), dim()),
            None => (format!("{count} results"), dim()),
        },
    };
    frame.render_widget(Paragraph::new(Span::styled(status, style)), rows[3]);

    let width = rows[4].width as usize;
    let items: Vec<ListItem> = if collections {
        app.search
            .collections
            .iter()
            .map(|collection| ListItem::new(collection_row(collection, width)))
            .collect()
    } else {
        app.search
            .results
            .iter()
            .map(|track| ListItem::new(queue_row(track, width, false)))
            .collect()
    };
    let list = List::new(items).highlight_style(selected());
    let mut state = ListState::default();
    if count > 0 {
        state.select(Some(app.search.selected.min(count - 1)));
    }
    frame.render_stateful_widget(list, rows[4], &mut state);

    let hints = if typing {
        SEARCH_INPUT_HINTS
    } else {
        SEARCH_RESULT_HINTS
    };
    frame.render_widget(Paragraph::new(Line::from(hint_spans(hints))), rows[5]);
}

/// ` Songs  Albums  Artists `, the active filter drawn as a bar.
fn filter_line(current: SearchFilter) -> Line<'static> {
    let mut spans = Vec::new();
    for filter in SearchFilter::ALL {
        if !spans.is_empty() {
            spans.push(Span::raw(" "));
        }
        let style = if filter == current { selected() } else { dim() };
        spans.push(Span::styled(format!(" {} ", filter.label()), style));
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
    let popup = centered_rect(78, 86, area);
    frame.render_widget(Clear, popup);

    let mut lines: Vec<Line> = vec![
        Line::from(Span::styled(" Key bindings", accent().add_modifier(Modifier::BOLD))),
        Line::from(""),
    ];
    for (keys, description) in HELP_LINES {
        lines.push(Line::from(vec![
            Span::styled(format!(" {keys:<8}"), bold()),
            Span::styled("  ", base()),
            Span::styled(*description, dim()),
        ]));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        " Press ? or Esc to close this help.",
        dim(),
    )));

    let help = Paragraph::new(lines)
        .style(base())
        .wrap(Wrap { trim: false });
    frame.render_widget(help, popup);
}

fn centered_rect(percent_x: u16, percent_y: u16, area: Rect) -> Rect {
    let side_y = (100 - percent_y) / 2;
    let vertical = Layout::vertical([
        Constraint::Percentage(side_y),
        Constraint::Percentage(percent_y),
        Constraint::Percentage(100 - side_y - percent_y),
    ])
    .split(area);
    let side_x = (100 - percent_x) / 2;
    let horizontal = Layout::horizontal([
        Constraint::Percentage(side_x),
        Constraint::Percentage(percent_x),
        Constraint::Percentage(100 - side_x - percent_x),
    ])
    .split(vertical[1]);
    horizontal[1]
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
        use crate::ytm::{MusicService, ServiceError};
        use crate::track::{Collection, CollectionKind};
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
        assert!(screen.contains("Songs") && screen.contains("Albums") && screen.contains("Artists"));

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
    fn main_view_has_tabs_status_cover_queue_and_progress() {
        let mut playing = track("Song", 213)
            .with_album("Whenever You Need Somebody");
        playing.artist = "Rick Astley".into();
        playing.year = Some("1987".into());
        let mut app = App::new(Player::new(
            FakeBackend::new(),
            vec![playing, track("Second", 60)],
            70,
        ));
        press(&mut app, KeyCode::Char(' '));
        let screen = render(&app);

        assert!(screen.contains(" Queue "), "{screen}");
        assert!(screen.contains("≡: 1 / 2"));
        assert!(screen.contains("4:33"), "queue total: {screen}");
        assert!(screen.contains("vol 70%"));
        assert!(screen.contains("Rick Astley"));
        assert!(screen.contains("Whenever You Need Somebody · 1987"));
        assert!(screen.contains("0:00 / 3:33"));
        assert!(screen.contains("▄▄▄"), "cover placeholder: {screen}");
        // Durations are listed per row, flush right.
        assert!(screen.contains("3:33") && screen.contains("1:00"));
    }

    #[test]
    fn separators_are_inset_and_touch_neither_the_edges_nor_each_other() {
        let app = App::new(Player::new(
            FakeBackend::new(),
            vec![track("Song", 213), track("Second", 60)],
            70,
        ));
        let screen = render(&app); // 100 x 30
        let rows: Vec<&str> = screen.lines().collect();

        // Horizontal rule: row 3, indented from both edges.
        assert!(rows[3].starts_with("   ─"), "{:?}", rows[3]);
        assert!(rows[3].ends_with("─   "), "{:?}", rows[3]);

        // Vertical line: one row clear below the rule and above the progress
        // line, and never in the first or last column.
        assert!(!rows[4].contains('│'), "gap under the rule: {:?}", rows[4]);
        assert!(rows[5].contains('│'), "divider starts: {:?}", rows[5]);
        assert!(rows[27].contains('│'), "divider ends: {:?}", rows[27]);
        assert!(!rows[28].contains('│'), "gap above progress: {:?}", rows[28]);

        // The queue spans exactly the same rows as the vertical line.
        assert!(!rows[4].contains("Song"), "queue starts below the gap: {:?}", rows[4]);
        assert!(rows[5].contains("Song"), "first queue row: {:?}", rows[5]);
        assert!(rows[6].contains("Second"), "second queue row: {:?}", rows[6]);
        for row in &rows[5..=27] {
            assert!(!row.starts_with('│') && !row.ends_with('│'), "{row:?}");
        }
    }

    #[test]
    fn narrow_terminals_drop_the_cover_pane_but_keep_the_queue() {
        let app = App::new(Player::new(
            FakeBackend::new(),
            vec![track("Only Song", 90)],
            70,
        ));
        let screen = render_sized(&app, 50, 20);
        assert!(screen.contains("Only Song"));
        assert!(!screen.contains("▄▄▄"));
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
        app.player.backend_mut().emit_error(token, "stream unavailable");
        app.tick();
        let screen = render(&app);
        assert!(screen.contains("stream unavailable — press r to retry"), "{screen}");
    }

    #[test]
    fn truncate_respects_width() {
        assert_eq!(truncate("short", 10), "short");
        assert_eq!(truncate("abcdefghij", 5), "abcd…");
        assert_eq!(truncate("abc", 0), "");
    }
}
