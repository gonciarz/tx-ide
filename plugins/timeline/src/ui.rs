//! Drawing the timeline: axis with activity legend, group bands, adaptive name-first
//! single-row swimlanes (`─` dimmed active, `━` highlighted cursor row, `·` idle), message
//! arrows, and the footer. The axis is anchored at now: the thin red `│` carries the clock time,
//! ticks to its left read as offsets from it (`-5m`, `-1h`, `-2d`). Active bars are colored by
//! priority (`needs you` amber > `working` green > `subagent` magenta > `shell` cyan); idle draws
//! dim `·`, ended draws `×`; a working or waiting session always shows its live state marker
//! (`●`/`▲`/`◷`) in a one-column gutter beyond the time axis, while the left-side state icon is
//! configurable. A message is a `•` on the sender's row, `┆` down/up, `▾`/`▴` on the receiver's
//! row.

use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use tx_client::theme::{Polarity, Role, Theme, active};
use tx_core::host::user_config::GlyphTier;
use unicode_width::UnicodeWidthStr;

use super::app::{App, Cursor, Geometry, LaneRow, RowItem};
use super::clock;
use super::identity::{MAX_LEVEL, MIN_LEVEL};
use super::turns::{ActivityKind, ActivitySpan};

const AXIS_ROWS: u16 = 3;
const FOOTER_ROWS: u16 = 2;
const MIN_LABEL_WIDTH: u16 = 14;
const MIN_CANVAS_WIDTH: u16 = 20;
const MAX_LABEL_PERCENT: u16 = 65;
const NARROW_LABEL_PERCENT: u16 = 55;
const LABEL_GAP: usize = 2;
const MIN_HOST_COLUMN_WIDTH: u16 = 5;
const MAX_HOST_COLUMN_WIDTH: u16 = 14;
/// The cursor lane's fill where the theme has no quiet selection colour.
const CURSOR_FALLBACK: Color = Color::Indexed(236);

struct LabelLayout {
    label_width: u16,
    number_width: u16,
    name_offset: u16,
    name_room: usize,
    show_engine: bool,
    show_attached: bool,
    host_width: u16,
}

fn trailing_columns(show_engine: bool, show_attached: bool) -> usize {
    match (show_engine, show_attached) {
        (true, true) => 4,
        (true, false) | (false, true) => 2,
        (false, false) => 0,
    }
}

/// Width reserved for the optional plain `HOST` column (including a leading gap space), or `0`
/// when `host_column` is off or no remote lanes exist.
fn host_column_width(app: &App) -> u16 {
    if !app.settings.host_column {
        return 0;
    }
    let has_remote = app.payload.lanes.iter().any(|lane| lane.host.is_some());
    if !has_remote {
        return 0;
    }
    let longest = app
        .payload
        .lanes
        .iter()
        .map(|lane| lane.host_label().chars().count() as u16)
        .max()
        .unwrap_or(MIN_HOST_COLUMN_WIDTH);
    longest.clamp(MIN_HOST_COLUMN_WIDTH, MAX_HOST_COLUMN_WIDTH) + 1
}

/// Trailing indicator placed after the lane name when deeper sessions sit beneath it:
/// ` ▸ N` when folded (at any level), ` ▾` when open on an indented level (never on top level).
fn nested_suffix(row: LaneRow, ascii: bool) -> String {
    if row.hidden_children > 0 {
        format!(" {} {}", if ascii { ">" } else { "▸" }, row.hidden_children)
    } else if row.has_nested && row.level > MIN_LEVEL {
        format!(" {}", if ascii { "v" } else { "▾" })
    } else {
        String::new()
    }
}

fn compute_label_layout(app: &App, rows: &[RowItem], total_width: u16) -> LabelLayout {
    let any_attached = app.settings.attached_marker
        && rows.iter().any(|item| match item {
            RowItem::Lane(row) => {
                let lane = &app.payload.lanes[row.index];
                lane.live && lane.state != "ended" && lane.attached
            }
            RowItem::Group { .. } => false,
        });
    let ascii = active().glyph_tier == GlyphTier::Ascii;
    // Room for the farthest row's number, so the column stays put while the cursor moves.
    let number_width = rows.len().saturating_sub(1).to_string().len() + 1;
    let left_offset = number_width + if app.settings.state_marker { 2 } else { 0 };
    let want_engine = app.settings.engine_icons;
    let want_attached = any_attached;
    let desired_trailing = trailing_columns(want_engine, want_attached);
    let desired_host = usize::from(host_column_width(app));
    let max_text_width = rows
        .iter()
        .filter_map(|item| match item {
            RowItem::Lane(row) => Some(
                usize::from(row.level - MIN_LEVEL) * 2
                    + app.payload.lanes[row.index].name.width()
                    + nested_suffix(*row, ascii).width(),
            ),
            RowItem::Group { .. } => None,
        })
        .max()
        .unwrap_or(0);
    let natural_width =
        (left_offset + max_text_width + desired_trailing + desired_host + LABEL_GAP)
            .min(usize::from(u16::MAX)) as u16;
    let max_label_width = if total_width > MIN_CANVAS_WIDTH + 16 {
        (total_width * MAX_LABEL_PERCENT / 100)
            .min(total_width.saturating_sub(MIN_CANVAS_WIDTH + 1))
    } else {
        total_width * NARROW_LABEL_PERCENT / 100
    };
    let min_label_width = MIN_LABEL_WIDTH.min(max_label_width);
    let label_width = natural_width.clamp(min_label_width, max_label_width);
    let gap = if usize::from(label_width) > left_offset + 6 {
        LABEL_GAP
    } else {
        1
    };
    let used_host =
        if usize::from(label_width) >= left_offset + 6 + desired_trailing + desired_host + gap {
            desired_host
        } else {
            0
        };
    let (show_engine, show_attached) =
        if usize::from(label_width) >= left_offset + 6 + desired_trailing + used_host + gap {
            (want_engine, want_attached)
        } else {
            (false, false)
        };
    let used_trailing = trailing_columns(show_engine, show_attached);
    let name_room =
        usize::from(label_width).saturating_sub(left_offset + used_trailing + used_host + gap);
    LabelLayout {
        label_width,
        number_width: number_width as u16,
        name_offset: left_offset as u16,
        name_room,
        show_engine,
        show_attached,
        host_width: used_host as u16,
    }
}

fn put(buffer: &mut Buffer, x: u16, y: u16, symbol: &str, style: Style) {
    if let Some(cell) = buffer.cell_mut((x, y)) {
        cell.set_symbol(symbol);
        cell.set_style(style);
    }
}

fn symbol_at(buffer: &Buffer, x: u16, y: u16) -> &str {
    buffer.cell((x, y)).map_or(" ", |cell| cell.symbol())
}

/// Lay the frame out, remember the geometry for mouse hits, then draw every panel.
pub fn render(app: &mut App, frame: &mut Frame) {
    let screen = frame.area();
    // the `C` panel or `m` message box takes the bottom of the screen (at most half)
    let (area, drawer) = if let Some(panel) = &app.panel {
        let height = panel
            .height(&app.declarations(), &app.saved, &app.run_notes())
            .min(screen.height / 2);
        let body = Rect::new(screen.x, screen.y, screen.width, screen.height - height);
        (
            body,
            Rect::new(screen.x, body.y + body.height, screen.width, height),
        )
    } else if let Some((_, message_box)) = &app.message_box {
        message_box.split(screen)
    } else {
        (screen, Rect::default())
    };
    // with a drawer open, its own footer replaces the timeline's footer
    let footer_rows = if drawer.height > 0 { 0 } else { FOOTER_ROWS };
    let footer = Rect::new(
        area.x,
        area.y + area.height.saturating_sub(footer_rows),
        area.width,
        footer_rows.min(area.height),
    );
    let body_height = area.height.saturating_sub(footer_rows);
    let axis = Rect::new(area.x, area.y, area.width, AXIS_ROWS.min(body_height));
    let lanes = Rect::new(
        area.x,
        area.y + axis.height,
        area.width,
        body_height.saturating_sub(axis.height),
    );
    let mut rows = app.rows();
    let layout = compute_label_layout(app, &rows, area.width);
    let label_width = layout.label_width;
    let canvas = Rect::new(
        area.x + label_width,
        lanes.y,
        area.width.saturating_sub(label_width + 1),
        lanes.height,
    );
    let previous_canvas_width = app.geometry.canvas.width;
    app.geometry = Geometry {
        label_width,
        axis,
        lanes,
        canvas,
        footer,
    };
    if app.geometry.canvas.width == 0 {
        return;
    }
    if previous_canvas_width > 0 && previous_canvas_width != app.geometry.canvas.width {
        app.resized();
        if app.hide_idle {
            rows = app.rows();
        }
    }
    let buffer = frame.buffer_mut();
    draw_axis(app, buffer);
    draw_rows(app, &rows, buffer, &layout);
    draw_footer(app, buffer, footer);
    if let Some(panel) = &app.panel {
        panel.render(
            buffer,
            drawer,
            "Settings",
            &app.declarations(),
            &app.saved,
            &app.run_notes(),
        );
    } else if let Some((_, message_box)) = &mut app.message_box {
        message_box.render_drawer(buffer, drawer);
    }
}

fn canvas_columns(app: &App) -> impl Iterator<Item = (u16, f64)> + '_ {
    let canvas = app.geometry.canvas;
    (0..canvas.width).map(move |offset| (canvas.x + offset, app.minute_at(i64::from(offset))))
}

/// Tick spacing: the smallest step that leaves room for an offset label.
fn tick_step_minutes(minutes_per_column: f64) -> f64 {
    [
        1.0, 2.0, 5.0, 10.0, 15.0, 30.0, 60.0, 120.0, 180.0, 360.0, 720.0, 1440.0,
    ]
    .into_iter()
    .find(|step| step / minutes_per_column >= 7.0)
    .unwrap_or(1440.0)
}

fn draw_axis(app: &App, buffer: &mut Buffer) {
    let axis = app.geometry.axis;
    let canvas = app.geometry.canvas;
    if axis.height < AXIS_ROWS {
        return;
    }
    let (day_row, tick_row, rule_row) = (axis.y, axis.y + 1, axis.y + 2);
    let theme = active();
    let header = theme.style(Role::Rule);
    let tick_style = theme.style(Role::Muted);
    for x in canvas.x..canvas.x + canvas.width {
        put(buffer, x, rule_row, "─", header);
    }
    // ticks every `step` minutes back from now; the now column itself carries the clock
    let step = tick_step_minutes(app.minutes_per_column());
    let mut last_label_end: i64 = -1;
    for (x, minute) in canvas_columns(app) {
        let next = app.minute_at(i64::from(x - canvas.x) + 1);
        let age = app.now - minute;
        let steps_back = (age / step).floor();
        let tick = app.now - steps_back * step;
        if steps_back >= 1.0 && tick >= minute && tick < next {
            put(buffer, x, rule_row, "┬", header);
            let label = age_label(steps_back * step);
            let width = label.len() as u16;
            if i64::from(x) > last_label_end && x + width <= canvas.x + canvas.width {
                buffer.set_stringn(x, tick_row, &label, usize::from(width), tick_style);
                last_label_end = i64::from(x + width);
            }
        }
    }
    // day boundaries: a heavy tick on the rule, no label — the offsets carry the distance
    for day in &app.payload.days {
        let column = app.column_of(day.offset);
        if app.on_canvas(column) {
            put(
                buffer,
                canvas.x + column as u16,
                rule_row,
                "┳",
                header.add_modifier(Modifier::BOLD),
            );
        }
    }
    draw_now_column(app, buffer, day_row, rule_row + 1, true);
    draw_legend(app, buffer, day_row);
}

fn draw_legend(app: &App, buffer: &mut Buffer, y: u16) {
    let theme = active();
    let now_column = app.column_of(app.now);
    let now_label = format!("now {}", clock::clock_label(app.payload.timestamp(app.now)));
    let limit = if app.on_canvas(now_column) {
        let now_x = app.geometry.canvas.x + now_column as u16;
        now_x
            .saturating_sub(now_label.len() as u16 + 2)
            .max(app.geometry.axis.x)
    } else {
        app.geometry.axis.x + app.geometry.axis.width
    };
    let ascii = theme.glyph_tier == GlyphTier::Ascii;
    let glyphs = theme.glyphs;
    let mut items = if ascii {
        vec![
            ("-", bar_style(theme, BarState::Working, Modifier::DIM), "work"),
            ("-", bar_style(theme, BarState::Shell, Modifier::DIM), "shell"),
            ("-", bar_style(theme, BarState::Subagent, Modifier::DIM), "subagent"),
            ("-", bar_style(theme, BarState::Operator, Modifier::empty()), "needs you"),
            (".", theme.style(Role::Muted), "idle"),
        ]
    } else {
        vec![
            ("─", bar_style(theme, BarState::Working, Modifier::DIM), "work"),
            ("─", bar_style(theme, BarState::Shell, Modifier::DIM), "shell"),
            ("─", bar_style(theme, BarState::Subagent, Modifier::DIM), "subagent"),
            ("─", bar_style(theme, BarState::Operator, Modifier::empty()), "needs you"),
            ("·", theme.style(Role::Muted), "idle"),
        ]
    };
    if app.settings.attached_marker {
        items.push((
            glyphs.attached,
            theme.style(Role::Info).add_modifier(Modifier::DIM),
            "attached",
        ));
    }
    let mut x = app.geometry.axis.x;
    let label_style = theme.style(Role::Muted);
    for (index, (glyph, style, label)) in items.iter().enumerate() {
        let gap = if index == 0 { 0u16 } else { 2u16 };
        let label_width = label.chars().count() as u16;
        let entry_width = gap + 2 + label_width;
        if x + entry_width > limit {
            break;
        }
        x += gap;
        put(buffer, x, y, glyph, *style);
        buffer.set_stringn(x + 2, y, label, usize::from(label_width), label_style);
        x += 2 + label_width;
    }
}

/// On the present column, a thin `│` carries the clock time; arrows draw after it, so a fresh
/// message or spawn at now stays visible.
fn draw_now_column(app: &App, buffer: &mut Buffer, top: u16, bottom: u16, label: bool) {
    let column = app.column_of(app.now);
    if !app.on_canvas(column) {
        return;
    }
    let theme = active();
    let now_style = theme.style(Role::Failed);
    let line_style = now_style.add_modifier(Modifier::DIM);
    let glyph = if theme.glyph_tier == GlyphTier::Ascii {
        "|"
    } else {
        "│"
    };
    let x = app.geometry.canvas.x + column as u16;
    for y in top..bottom {
        put(buffer, x, y, glyph, line_style);
    }
    if label {
        // "now HH:MM", right-aligned against the now column
        let text = format!("now {}", clock::clock_label(app.payload.timestamp(app.now)));
        let width = text.len() as u16;
        let label_x = x.saturating_sub(width).max(app.geometry.canvas.x);
        buffer.set_stringn(label_x, top, &text, usize::from(width), now_style);
    }
}

/// An offset back from now as a tick label: `-5m`, `-1h`, `-1h30`, `-2d`, `-1d6h`.
fn age_label(minutes: f64) -> String {
    let minutes = minutes.round() as i64;
    let (days, rest) = (minutes / 1440, minutes % 1440);
    let (hours, rest) = (rest / 60, rest % 60);
    match (days, hours, rest) {
        (0, 0, minutes) => format!("-{minutes}m"),
        (0, hours, 0) => format!("-{hours}h"),
        (0, hours, minutes) => format!("-{hours}h{minutes:02}"),
        (days, 0, _) => format!("-{days}d"),
        (days, hours, _) => format!("-{days}d{hours}h"),
    }
}

fn draw_rows(app: &App, rows: &[RowItem], buffer: &mut Buffer, layout: &LabelLayout) {
    let lanes_rect = app.geometry.lanes;
    let canvas = app.geometry.canvas;
    let height = usize::from(lanes_rect.height);
    let visible: Vec<(u16, RowItem)> = rows
        .iter()
        .skip(app.row_scroll)
        .take(height)
        .enumerate()
        .map(|(offset, row)| (lanes_rect.y + offset as u16, *row))
        .collect();

    // Scroll overflow indicator in the empty label margin on the axis rule row so clipped groups
    // never look like mismatched counts.
    let hidden_above = app.row_scroll;
    let hidden_below = rows.len().saturating_sub(app.row_scroll + visible.len());
    if (hidden_above > 0 || hidden_below > 0) && app.geometry.axis.height >= AXIS_ROWS {
        let mut cue_parts = Vec::new();
        if hidden_above > 0 {
            cue_parts.push(format!("↑{hidden_above}"));
        }
        if hidden_below > 0 {
            cue_parts.push(format!("↓{hidden_below}"));
        }
        let cue = cue_parts.join(" ");
        let cue_width = cue.chars().count() as u16;
        let label_limit = app.geometry.label_width.saturating_sub(1);
        if cue_width <= label_limit {
            let x = app.geometry.lanes.x + label_limit - cue_width;
            let y = app.geometry.axis.y + AXIS_ROWS - 1;
            buffer.set_stringn(
                x,
                y,
                &cue,
                usize::from(cue_width),
                active().style(Role::Muted),
            );
        }
    }

    // Count currently-visible lanes per group so folded or scrolled groups show `(shown/total)`.
    let mut group_shown: Vec<usize> = vec![0; app.payload.groups.len()];
    let mut visible_group: Option<usize> = rows
        .iter()
        .take(app.row_scroll)
        .rev()
        .find_map(|row| match row {
            RowItem::Group { index, .. } => Some(*index),
            RowItem::Lane(_) => None,
        });
    for (_, row) in &visible {
        match row {
            RowItem::Group { index, .. } => visible_group = Some(*index),
            RowItem::Lane(_) => {
                if let Some(group_index) = visible_group {
                    group_shown[group_index] += 1;
                }
            }
        }
    }

    // grid: day boundaries
    let grid_style = active().style(Role::Rule);
    for (y, _) in &visible {
        for day in &app.payload.days {
            let column = app.column_of(day.offset);
            if app.on_canvas(column) {
                put(buffer, canvas.x + column as u16, *y, "┊", grid_style);
            }
        }
    }

    let cursor_position = app.cursor_position(rows);
    let mut lane_row: Vec<Option<u16>> = vec![None; app.payload.lanes.len()];
    for (position, (y, row)) in (app.row_scroll..).zip(&visible) {
        if let Some(cursor) = cursor_position {
            draw_row_number(app, buffer, *y, position.abs_diff(cursor), layout);
        }
        match row {
            RowItem::Group { index, total } => {
                draw_group_header(app, buffer, *y, *index, *total, group_shown[*index], layout)
            }
            RowItem::Lane(lane_entry) => {
                lane_row[lane_entry.index] = Some(*y);
                draw_lane(app, buffer, *y, *lane_entry, layout);
            }
        }
    }
    draw_now_column(
        app,
        buffer,
        lanes_rect.y,
        lanes_rect.y + lanes_rect.height,
        false,
    );
    draw_message_arrows(app, buffer, &lane_row);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BarState {
    Working,
    Shell,
    Subagent,
    Operator,
}

/// High-contrast semantic palette for the four active timeline states, separated around the
/// colour wheel and adapted for dark vs light terminal polarity (cleanly degraded via
/// [`Theme::map_color`] to 256 / 16 / `NO_COLOR`, never using reverse video on bars).
fn bar_style(theme: &Theme, state: BarState, extra: Modifier) -> Style {
    let light = theme.polarity == Polarity::Light;
    let rgb = match (state, light) {
        (BarState::Working, false) => Color::Rgb(80, 220, 120),
        (BarState::Working, true) => Color::Rgb(20, 145, 65),
        (BarState::Shell, false) => Color::Rgb(56, 189, 248),
        (BarState::Shell, true) => Color::Rgb(2, 132, 199),
        (BarState::Subagent, false) => Color::Rgb(217, 70, 239),
        (BarState::Subagent, true) => Color::Rgb(162, 28, 175),
        (BarState::Operator, false) => Color::Rgb(251, 146, 60),
        (BarState::Operator, true) => Color::Rgb(217, 119, 6),
    };
    let mut style = match theme.map_color(rgb) {
        Some(color) => Style::new().fg(color),
        None => Style::new(),
    };
    if state == BarState::Operator {
        style = style.add_modifier(Modifier::BOLD);
    }
    style.add_modifier(extra)
}

fn engine_icon(theme: &Theme, engine: &str) -> (&'static str, Style) {
    let primary = engine.split('/').next().unwrap_or("");
    let ascii = theme.glyph_tier == GlyphTier::Ascii;
    match primary {
        "claude" => {
            let style = theme
                .map_color(Color::Indexed(209))
                .map_or_else(|| theme.style(Role::Signal), |color| Style::new().fg(color));
            (if ascii { "C" } else { "✳" }, style)
        }
        "antigravity" | "agy" => (if ascii { "A" } else { "✦" }, theme.style(Role::Accent)),
        "codex" => (if ascii { "X" } else { "⬡" }, theme.style(Role::Text)),
        "cursor" => (if ascii { "U" } else { "▷" }, theme.style(Role::Muted)),
        _ => (if ascii { "?" } else { "·" }, theme.style(Role::Muted)),
    }
}

fn is_name_separator(character: char) -> bool {
    matches!(character, '-' | '_' | '/' | ':')
}

/// Truncates `text` to at most `width` characters by eliding the middle rather than the tail,
/// snapping the preserved suffix to a nearby word separator (`-`, `_`, `/`, `:`) so both the
/// opening context and the distinguishing suffix stay readable.
fn truncate_middle(text: &str, width: usize, ellipsis: &str) -> String {
    let count = text.chars().count();
    if count <= width {
        return text.to_owned();
    }
    let ellipsis_width = ellipsis.chars().count();
    if width <= ellipsis_width {
        return text.chars().take(width).collect();
    }
    if let Some((host, agent)) = tx_client::remote::split_target(text) {
        let host_prefix = format!("{host}:");
        let host_width = host_prefix.chars().count();
        if host_width + ellipsis_width + 4 <= width {
            return format!(
                "{host_prefix}{}",
                truncate_middle_plain(agent, width - host_width, ellipsis)
            );
        }
    }
    truncate_middle_plain(text, width, ellipsis)
}

fn truncate_middle_plain(text: &str, width: usize, ellipsis: &str) -> String {
    let characters: Vec<char> = text.chars().collect();
    if characters.len() <= width {
        return text.to_owned();
    }
    let ellipsis_width = ellipsis.chars().count();
    if width <= ellipsis_width {
        return characters.into_iter().take(width).collect();
    }
    let budget = width - ellipsis_width;
    if budget <= 4 {
        let head_length = budget.div_ceil(2);
        let tail_length = budget - head_length;
        let mut out: String = characters[..head_length].iter().collect();
        out.push_str(ellipsis);
        out.extend(&characters[characters.len() - tail_length..]);
        return out;
    }

    let ideal_tail = (budget * 2) / 5;
    let ideal_tail_start = characters.len() - ideal_tail;
    let search_low = ideal_tail_start.saturating_sub(3);
    let search_high = (ideal_tail_start + 3).min(characters.len().saturating_sub(2));
    let tail_start = (search_low..=search_high)
        .filter(|&position| {
            let tail_length = characters.len() - position;
            is_name_separator(characters[position])
                && tail_length >= 2
                && tail_length <= budget.saturating_sub(3)
        })
        .min_by_key(|&position| position.abs_diff(ideal_tail_start))
        .unwrap_or(ideal_tail_start);

    let tail_length = characters.len() - tail_start;
    let mut head_length = budget - tail_length;
    if head_length > 1 && is_name_separator(characters[head_length - 1]) {
        head_length -= 1;
    }

    let mut out: String = characters[..head_length].iter().collect();
    out.push_str(ellipsis);
    out.extend(&characters[tail_start..]);
    out
}

fn apply_selection_fill(app: &App, buffer: &mut Buffer, y: u16) {
    let theme = active();
    let highlight = theme.selection_style();
    let fill = highlight.bg.or_else(|| theme.map_color(CURSOR_FALLBACK));
    for x in app.geometry.lanes.x..app.geometry.lanes.x + app.geometry.lanes.width {
        if let Some(cell) = buffer.cell_mut((x, y)) {
            match fill {
                Some(bg) => {
                    cell.set_bg(bg);
                }
                None => {
                    cell.set_style(Style::new().add_modifier(highlight.add_modifier));
                }
            }
        }
    }
}

/// How many presses of `j` or `k` away a row is: 0 on the cursor's own, as in Vim.
fn draw_row_number(app: &App, buffer: &mut Buffer, y: u16, number: usize, layout: &LabelLayout) {
    let style = if number == 0 {
        active().bold(Role::Text)
    } else {
        active().style(Role::Muted)
    };
    let digits = usize::from(layout.number_width - 1);
    buffer.set_stringn(
        app.geometry.lanes.x,
        y,
        format!("{number:>digits$}"),
        usize::from(app.geometry.lanes.width),
        style,
    );
}

fn draw_group_header(
    app: &App,
    buffer: &mut Buffer,
    y: u16,
    index: usize,
    total_count: usize,
    shown_count: usize,
    layout: &LabelLayout,
) {
    let group = &app.payload.groups[index];
    let theme = active();
    let style = theme.bold(Role::Text);
    let text = if shown_count < total_count {
        format!("{} ({shown_count}/{total_count})", group.key.to_uppercase())
    } else {
        format!("{} ({total_count})", group.key.to_uppercase())
    };
    buffer.set_stringn(
        app.geometry.lanes.x + layout.number_width,
        y,
        &text,
        usize::from(app.geometry.lanes.width.saturating_sub(layout.number_width)),
        style,
    );
    if app.cursor == Some(Cursor::Group(index)) {
        apply_selection_fill(app, buffer, y);
    }
}

fn span_overlaps(span: &ActivitySpan, minute: f64, next: f64) -> bool {
    span.end > minute && span.start < next
}

fn crossing_glyph(symbol: &str) -> &'static str {
    match symbol {
        "━" | "┣" => "┿",
        "─" | "├" | "-" | "|" => "┼",
        _ => "┆",
    }
}

fn draw_lane(
    app: &App,
    buffer: &mut Buffer,
    y: u16,
    row: LaneRow,
    layout: &LabelLayout,
) {
    let index = row.index;
    let theme = active();
    let glyphs = theme.glyphs;
    let ascii = theme.glyph_tier == GlyphTier::Ascii;
    let lane = &app.payload.lanes[index];
    let canvas = app.geometry.canvas;
    let selected = app.cursor == Some(Cursor::Lane(index));
    let live_active = lane.live
        && lane.state != "ended"
        && (lane.waiting || matches!(lane.state.as_str(), "working" | "waiting"));

    if app.settings.state_marker {
        let (indicator, indicator_style) = if !lane.live || lane.state == "ended" {
            // An agent that reported its end reads as gone before refresh marks the process.
            (glyphs.ended, theme.style(Role::Muted))
        } else if lane.waiting {
            (
                glyphs.needs_you,
                bar_style(theme, BarState::Operator, Modifier::empty()),
            )
        } else {
            match lane.state.as_str() {
                "working" => (
                    glyphs.working,
                    bar_style(theme, BarState::Working, Modifier::empty()),
                ),
                "waiting" => {
                    let state = match lane.waiting_on {
                        Some(waiting_on)
                            if waiting_on.shells == 0 && waiting_on.subagents > 0 =>
                        {
                            BarState::Subagent
                        }
                        _ => BarState::Shell,
                    };
                    (glyphs.waiting, bar_style(theme, state, Modifier::empty()))
                }
                "starting" => (glyphs.starting, theme.style(Role::Muted)),
                "idle" => (glyphs.idle, theme.style(Role::Muted)),
                _ => ("·", theme.style(Role::Muted)),
            }
        };
        let indicator_weight = if live_active || selected {
            Modifier::BOLD
        } else {
            Modifier::empty()
        };
        put(
            buffer,
            app.geometry.lanes.x + layout.number_width,
            y,
            indicator,
            indicator_style.add_modifier(indicator_weight),
        );
    }

    let ended = !lane.live || lane.state == "ended";
    let name_style = if ended || (row.level == MAX_LEVEL && !selected) {
        theme.style(Role::Muted)
    } else if live_active || selected {
        theme.bold(Role::Text)
    } else {
        theme.style(Role::Text)
    };

    if layout.name_room > 0 {
        let indent_width = (usize::from(row.level - MIN_LEVEL) * 2).min(layout.name_room);
        let cursor_x = app.geometry.lanes.x + layout.name_offset + indent_width as u16;
        let remaining = layout.name_room - indent_width;
        if remaining > 0 {
            let suffix = nested_suffix(row, ascii);
            let suffix_width = suffix.width();
            let show_suffix = suffix_width > 0 && remaining > suffix_width + 3;
            let name_budget = remaining - if show_suffix { suffix_width } else { 0 };
            let name = truncate_middle(&lane.name, name_budget, glyphs.ellipsis);
            let drawn_name = name.width().min(name_budget);
            buffer.set_stringn(cursor_x, y, &name, drawn_name, name_style);
            if show_suffix {
                let suffix_style = if row.hidden_children > 0 {
                    theme.style(Role::Info)
                } else {
                    theme.style(Role::Info).add_modifier(Modifier::DIM)
                };
                buffer.set_stringn(
                    cursor_x + drawn_name as u16,
                    y,
                    &suffix,
                    suffix_width,
                    suffix_style,
                );
            }
        }
    }

    // Secondary metadata (engine, attached, optional host) sits dimmed at the trailing edge of
    // the label column so session names align cleanly on the left and stay visually dominant.
    let mut trailing_x = app.geometry.lanes.x + layout.name_offset + layout.name_room as u16 + 1;
    if layout.show_engine {
        let engine = lane.meta.split(" · ").next().unwrap_or("");
        let (icon, icon_style) = engine_icon(theme, engine);
        put(
            buffer,
            trailing_x,
            y,
            icon,
            icon_style.add_modifier(Modifier::DIM),
        );
        trailing_x += 2;
    }
    if layout.show_attached {
        if lane.live && lane.state != "ended" && lane.attached {
            put(
                buffer,
                trailing_x,
                y,
                glyphs.attached,
                theme.style(Role::Info).add_modifier(Modifier::DIM),
            );
        }
        trailing_x += 2;
    }
    if layout.host_width > 1 {
        let host_text_room = usize::from(layout.host_width - 1);
        let host_text = truncate_middle(lane.host_label(), host_text_room, glyphs.ellipsis);
        let host_style = if lane.host.is_some() {
            theme.style(Role::Info).add_modifier(Modifier::DIM)
        } else {
            theme.style(Role::Muted)
        };
        buffer.set_stringn(trailing_x, y, &host_text, host_text_room, host_style);
    }

    // Single-row semantic bar by priority: needs you > working > subagent > shell > dotted idle.
    // Unselected rows use quiet thin dimmed lines (`─`, `·`) so names dominate; the cursor row
    // elevates to crisp `━` bars, and `needs you` amber stays vivid everywhere.
    let segments = app.segments(lane);
    let bar_glyph = if ascii {
        "-"
    } else if selected {
        "━"
    } else {
        "─"
    };
    let transition_glyph = if ascii {
        "|"
    } else if selected {
        "┣"
    } else {
        "├"
    };
    let idle_glyph = if ascii { "." } else { "·" };
    let idle_style = theme.style(Role::Muted).add_modifier(Modifier::DIM);
    let tail = lane.kill.unwrap_or(app.now);
    let first_segment = segments.first().map_or(lane.a, |segment| segment.0);
    let first = lane
        .activities
        .iter()
        .map(|span| span.start)
        .fold(first_segment, f64::min);
    let mut previous_state: Option<BarState> = None;
    for (x, minute) in canvas_columns(app) {
        let next = app.minute_at(i64::from(x - canvas.x) + 1).min(app.now);
        let minute = minute.max(app.observation_start());
        if next <= minute || next <= first || minute >= tail {
            previous_state = None;
            continue;
        }
        let operator_wait = lane
            .activities
            .iter()
            .any(|span| span.kind == ActivityKind::Operator && span_overlaps(span, minute, next));
        let working = segments
            .iter()
            .any(|(begin, end)| *end > minute && *begin < next);
        let subagent_wait = lane
            .activities
            .iter()
            .any(|span| span.kind == ActivityKind::Subagent && span_overlaps(span, minute, next));
        let shell_wait = lane
            .activities
            .iter()
            .any(|span| span.kind == ActivityKind::Shell && span_overlaps(span, minute, next));
        let current_state = if operator_wait {
            Some(BarState::Operator)
        } else if working {
            Some(BarState::Working)
        } else if subagent_wait {
            Some(BarState::Subagent)
        } else if shell_wait {
            Some(BarState::Shell)
        } else {
            None
        };
        match current_state {
            Some(state) => {
                let glyph = if previous_state.is_some_and(|previous| previous != state) {
                    transition_glyph
                } else {
                    bar_glyph
                };
                let bar_modifier = if selected || state == BarState::Operator {
                    Modifier::empty()
                } else {
                    Modifier::DIM
                };
                put(buffer, x, y, glyph, bar_style(theme, state, bar_modifier));
            }
            None => put(buffer, x, y, idle_glyph, idle_style),
        }
        previous_state = current_state;
    }
    if let Some(kill) = lane.kill {
        let column = app.column_of(kill);
        if app.observes(kill) && app.on_canvas(column) {
            put(
                buffer,
                canvas.x + column as u16,
                y,
                glyphs.ended,
                theme.style(Role::Muted).add_modifier(Modifier::BOLD),
            );
        }
    }
    // Live working / waiting marker past the now column (always on, independent of state_marker).
    let now_column = app.column_of(app.now);
    if lane.live && app.on_canvas(now_column) {
        if lane.state == "working" {
            put(
                buffer,
                canvas.x + now_column as u16 + 1,
                y,
                glyphs.working,
                bar_style(theme, BarState::Working, Modifier::BOLD),
            );
        } else if lane.waiting {
            put(
                buffer,
                canvas.x + now_column as u16 + 1,
                y,
                glyphs.needs_you,
                bar_style(theme, BarState::Operator, Modifier::BOLD),
            );
        } else if lane.state == "waiting"
            && lane
                .waiting_on
                .map_or(!lane.waiting, |waiting_on| waiting_on.task_summary().is_some())
        {
            let state = match lane.waiting_on {
                Some(waiting_on) if waiting_on.shells == 0 && waiting_on.subagents > 0 => {
                    BarState::Subagent
                }
                _ => BarState::Shell,
            };
            put(
                buffer,
                canvas.x + now_column as u16 + 1,
                y,
                glyphs.waiting,
                bar_style(theme, state, Modifier::BOLD),
            );
        }
    }
    if selected {
        apply_selection_fill(app, buffer, y);
    }
}

/// Peer messages and spawns, lane to lane: `•` where it left, a dotted line, `▾`/`▴` where it
/// arrived —
/// small glyphs, plain weight, so the arrows sit under the bars rather than over them. The
/// selected message is amber and bold; a bar the line crosses keeps its heavy horizontal (`┿`).
/// Quiet mid-grey for unselected message/spawn arrows so semantic bar colours lead the eye.
fn arrow_style(theme: &Theme) -> Style {
    let rgb = if theme.polarity == Polarity::Light {
        Color::Rgb(110, 116, 130)
    } else {
        Color::Rgb(148, 154, 168)
    };
    match theme.map_color(rgb) {
        Some(color) => Style::new().fg(color),
        None => theme.style(Role::Muted),
    }
}

fn draw_message_arrows(app: &App, buffer: &mut Buffer, lane_row: &[Option<u16>]) {
    let theme = active();
    let canvas = app.geometry.canvas;
    let mut ordered = app.messages();
    if !app.settings.arrows {
        ordered.retain(|index| app.message == Some(*index));
    }
    // the selected message draws last so nothing covers it
    ordered.sort_by_key(|index| app.message == Some(*index));
    for index in ordered {
        let edge = &app.payload.edges[index];
        let Some(to_row) = lane_row[edge.to] else {
            continue;
        };
        let column = app.column_of(edge.at);
        if !app.on_canvas(column) {
            continue;
        }
        let x = canvas.x + column as u16;
        let selected = app.message == Some(index);
        let style = if selected {
            bar_style(theme, BarState::Operator, Modifier::BOLD)
        } else {
            arrow_style(theme).add_modifier(Modifier::DIM)
        };
        match edge.from.and_then(|from| lane_row[from]) {
            Some(from_row) if from_row != to_row => {
                let (top, bottom) = (from_row.min(to_row), from_row.max(to_row));
                for y in top + 1..bottom {
                    let glyph = crossing_glyph(symbol_at(buffer, x, y));
                    put(buffer, x, y, glyph, style);
                }
                put(buffer, x, from_row, "•", style);
                let head = if from_row < to_row { "▾" } else { "▴" };
                put(buffer, x, to_row, head, style);
            }
            // a self-message, or a sender without a row: mark the arrival only
            _ => put(buffer, x, to_row, "▾", style),
        }
    }
}

fn draw_footer(app: &App, buffer: &mut Buffer, rect: Rect) {
    if rect.height == 0 {
        return;
    }
    let theme = active();
    let status_style = if app.confirm_stop.is_some() {
        theme.bold(Role::Signal)
    } else if app.notice.is_some() {
        theme.style(Role::Failed)
    } else if app.status.is_some() {
        theme.style(Role::Working)
    } else if app.message.is_some() {
        theme.style(Role::Signal)
    } else {
        theme.style(Role::Text)
    };
    buffer.set_stringn(
        rect.x,
        rect.y,
        app.status_line(),
        usize::from(rect.width),
        status_style,
    );
    if rect.height > 1 {
        let hint_style = if app.searching {
            theme.style(Role::Signal)
        } else {
            theme.style(Role::Muted)
        };
        buffer.set_stringn(
            rect.x,
            rect.y + 1,
            app.hint_line(),
            usize::from(rect.width),
            hint_style,
        );
    }
}

/// The frame as plain text, one line per terminal row (snapshots, tests).
pub fn buffer_text(buffer: &Buffer) -> String {
    let area = buffer.area;
    let mut lines = Vec::with_capacity(usize::from(area.height));
    for y in 0..area.height {
        let mut line = String::new();
        for x in 0..area.width {
            line.push_str(buffer[(x, y)].symbol());
        }
        lines.push(line.trim_end().to_owned());
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn age_labels() {
        assert_eq!(age_label(5.0), "-5m");
        assert_eq!(age_label(60.0), "-1h");
        assert_eq!(age_label(90.0), "-1h30");
        assert_eq!(age_label(1440.0), "-1d");
        assert_eq!(age_label(1440.0 + 360.0), "-1d6h");
    }

    #[test]
    fn renders_legend_engine_icons_semantic_colors_and_single_row_lanes() {
        use crate::model::{Day, Group, Lane, Payload};
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        use tx_client::settings::Values;

        let make_lane = |name: &str,
                         engine: &str,
                         attached: bool,
                         work: Vec<(f64, f64)>,
                         activities: Vec<ActivitySpan>| Lane {
            sid: format!("sid-{name}"),
            name: name.into(),
            host: None,
            group: "work".into(),
            tags: vec!["work".into()],
            parent_sid: None,
            meta: format!("{engine} · working · 2 msgs"),
            metadata: Default::default(),
            blurb: String::new(),
            state: "working".into(),
            waiting: false,
            waiting_on: None,
            sys: false,
            guarded: false,
            live: true,
            attached,
            kill: None,
            a: 0.0,
            b: 30.0,
            segs: vec![(0.0, 30.0)],
            fsegs: vec![(0.0, 30.0)],
            work,
            activities,
            events: Vec::new(),
            rows: Vec::new(),
        };

        let payload = Payload {
            epoch: 0.0,
            t1: 30.0,
            days: vec![Day {
                offset: 0.0,
                label: "Mon Dec 21".into(),
                weekend: false,
            }],
            groups: vec![Group {
                key: "work".into(),
                cube: 210,
            }],
            lanes: vec![
                make_lane(
                    "agy-dev",
                    "antigravity",
                    true,
                    vec![(5.0, 20.0)],
                    vec![
                        ActivitySpan {
                            kind: ActivityKind::Shell,
                            start: 10.0,
                            end: 18.0,
                        },
                        ActivitySpan {
                            kind: ActivityKind::Subagent,
                            start: 14.0,
                            end: 26.0,
                        },
                    ],
                ),
                make_lane(
                    "claude-lead",
                    "claude",
                    false,
                    vec![(5.0, 10.0), (20.0, 25.0)],
                    vec![ActivitySpan {
                        kind: ActivityKind::Shell,
                        start: 9.95,
                        end: 20.0,
                    }],
                ),
                make_lane("codex-qa", "codex", false, vec![(10.0, 20.0)], Vec::new()),
            ],
            edges: Vec::new(),
        };

        let mut app = App::new(payload, 30.0 * 60.0, Values::new(), Values::new());
        let mut terminal = Terminal::new(TestBackend::new(100, 16)).unwrap();
        terminal.draw(|frame| render(&mut app, frame)).unwrap();
        app.fit_initial();
        terminal.draw(|frame| render(&mut app, frame)).unwrap();
        let buffer = terminal.backend().buffer();
        let text = buffer_text(buffer);

        assert!(
            text.contains("─ work  ─ shell  ─ subagent  ─ needs you  · idle  ◫ attached"),
            "{text}"
        );
        assert!(text.contains("WORK (3)"), "{text}");
        let group_row = text
            .lines()
            .position(|line| line.contains("WORK (3)"))
            .unwrap() as u16;
        assert!(buffer[(2, group_row)].modifier.contains(Modifier::BOLD));
        assert!(text.contains("● agy-dev     ✦ ◫"), "{text}");
        assert!(text.contains("● claude-lead ✳"), "{text}");
        assert!(text.contains("● codex-qa    ⬡"), "{text}");
        assert!(!text.contains("↳"), "each lane stays one row tall:\n{text}");
        // Live working gutter marker past `│` is a circle (`●`), not a triangle (`▸`).
        assert!(text.contains("│●"), "{text}");
        assert!(!text.contains("│▸"), "{text}");

        let theme = active();
        // agy-dev is the cursor row (index 0): elevates to heavy `━`/`┣` without DIM.
        let agy_row = text
            .lines()
            .position(|line| line.contains("● agy-dev     ✦ ◫"))
            .unwrap() as u16;
        let work_shell_col = app.geometry.canvas.x + app.column_of(12.0) as u16;
        assert_eq!(buffer[(work_shell_col, agy_row)].symbol(), "━");
        assert!(!buffer[(work_shell_col, agy_row)].modifier.contains(Modifier::DIM));
        assert_eq!(
            buffer[(work_shell_col, agy_row)].fg,
            bar_style(theme, BarState::Working, Modifier::empty())
                .fg
                .unwrap_or(Color::Reset)
        );
        // Transition from working (ends at t=20) into subagent places a `┣` marker on cursor row.
        assert!(
            text.lines().nth(usize::from(agy_row)).unwrap().contains('┣'),
            "expected state-change transition marker `┣` on selected agy-dev:\n{text}"
        );
        let sub_only_col = app.geometry.canvas.x + app.column_of(23.0) as u16;
        assert_eq!(buffer[(sub_only_col, agy_row)].symbol(), "━");
        assert_eq!(
            buffer[(sub_only_col, agy_row)].fg,
            bar_style(theme, BarState::Subagent, Modifier::empty())
                .fg
                .unwrap_or(Color::Reset)
        );

        // Unselected rows use calm thin dimmed `─`/`├` bars so session names lead visually.
        let claude_row = text
            .lines()
            .position(|line| line.contains("● claude-lead ✳"))
            .unwrap() as u16;
        let shell_column = app.geometry.canvas.x + app.column_of(15.0) as u16;
        assert_eq!(buffer[(shell_column, claude_row)].symbol(), "─");
        assert!(buffer[(shell_column, claude_row)].modifier.contains(Modifier::DIM));
        assert_eq!(
            buffer[(shell_column, claude_row)].fg,
            bar_style(theme, BarState::Shell, Modifier::empty())
                .fg
                .unwrap_or(Color::Reset)
        );
        assert!(
            text.lines().nth(usize::from(claude_row)).unwrap().contains('├'),
            "expected light transition marker `├` on unselected claude-lead:\n{text}"
        );

        let codex_row = text
            .lines()
            .position(|line| line.contains("● codex-qa    ⬡"))
            .unwrap() as u16;
        let work_column = app.geometry.canvas.x + app.column_of(15.0) as u16;
        assert_eq!(buffer[(work_column, codex_row)].symbol(), "─");
        assert!(buffer[(work_column, codex_row)].modifier.contains(Modifier::DIM));
        assert_eq!(
            buffer[(work_column, codex_row)].fg,
            bar_style(theme, BarState::Working, Modifier::empty())
                .fg
                .unwrap_or(Color::Reset)
        );

        // Disabling `engine_icons` omits trailing engine icons while keeping attached marker.
        app.set_for_run("engine_icons", false.into());
        terminal.draw(|frame| render(&mut app, frame)).unwrap();
        let without_icons = buffer_text(terminal.backend().buffer());
        assert!(without_icons.contains("● agy-dev     ◫"), "{without_icons}");
        assert!(without_icons.contains("● claude-lead"), "{without_icons}");
        assert!(without_icons.contains("● codex-qa"), "{without_icons}");
        assert!(!without_icons.contains('✦'), "{without_icons}");
        assert!(!without_icons.contains('✳'), "{without_icons}");
        assert!(!without_icons.contains('⬡'), "{without_icons}");

        // Disabling `attached_marker` omits `◫` from both lanes and legend.
        app.set_for_run("attached_marker", false.into());
        terminal.draw(|frame| render(&mut app, frame)).unwrap();
        let without_both = buffer_text(terminal.backend().buffer());
        assert!(without_both.contains("● agy-dev"), "{without_both}");
        assert!(without_both.contains("● claude-lead"), "{without_both}");
        assert!(without_both.contains("● codex-qa"), "{without_both}");
        assert!(!without_both.contains('◫'), "{without_both}");
        assert!(!without_both.contains("attached"), "{without_both}");

        // Disabling `state_marker` removes only the left-side state icon; right-side `│●` stays on.
        app.set_for_run("state_marker", false.into());
        terminal.draw(|frame| render(&mut app, frame)).unwrap();
        let without_left_state = buffer_text(terminal.backend().buffer());
        let agy_line = without_left_state
            .lines()
            .find(|line| line.starts_with("0 agy-dev"))
            .unwrap_or_else(|| panic!("expected agy-dev right after its number:\n{without_left_state}"));
        assert!(agy_line.ends_with("│●"), "{agy_line}");
        assert!(
            without_left_state
                .lines()
                .any(|line| line.starts_with("1 claude-lead") && line.ends_with("│●")),
            "{without_left_state}"
        );
        assert!(
            without_left_state
                .lines()
                .any(|line| line.starts_with("2 codex-qa") && line.ends_with("│●")),
            "{without_left_state}"
        );
    }

    #[test]
    fn middle_truncation_keeps_both_ends_at_word_boundaries() {
        assert_eq!(truncate_middle("short-name", 20, "…"), "short-name");
        assert_eq!(
            truncate_middle("restore-last-approved-plan", 18, "…"),
            "restore-last…-plan"
        );
        assert_eq!(
            truncate_middle("sen-4648-chrome-qa-frontend", 18, "…"),
            "sen-4648…-frontend"
        );
        assert_eq!(
            truncate_middle("abcdefghij1234567890", 12, "…"),
            "abcdefg…7890"
        );
        assert_eq!(
            truncate_middle("vps-a:restore-last-approved-plan", 20, "…"),
            "vps-a:restore…-plan"
        );
    }

    #[test]
    fn adaptive_names_support_optional_host_column_and_keep_live_idle_undimmed() {
        use crate::model::{Day, Group, Lane, Payload};
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        use tx_client::settings::Values;

        let make_lane = |name: &str,
                         host: Option<&str>,
                         group: &str,
                         state: &str,
                         live: bool,
                         work: Vec<(f64, f64)>| Lane {
            sid: format!("sid-{name}"),
            name: name.into(),
            host: host.map(str::to_owned),
            group: group.into(),
            tags: vec![group.into()],
            parent_sid: None,
            meta: format!("antigravity · {state} · 1 msgs"),
            metadata: Default::default(),
            blurb: String::new(),
            state: state.into(),
            waiting: false,
            waiting_on: None,
            sys: false,
            guarded: false,
            live,
            attached: false,
            kill: (!live).then_some(5.0),
            a: 0.0,
            b: 30.0,
            segs: vec![(0.0, 30.0)],
            fsegs: vec![(0.0, 30.0)],
            work,
            activities: Vec::new(),
            events: Vec::new(),
            rows: Vec::new(),
        };

        let payload = Payload {
            epoch: 0.0,
            t1: 30.0,
            days: vec![Day {
                offset: 0.0,
                label: "Mon Dec 21".into(),
                weekend: false,
            }],
            groups: vec![Group {
                key: "tx-ide".into(),
                cube: 210,
            }],
            lanes: vec![
                make_lane(
                    "restore-last-approved-plan",
                    None,
                    "tx-ide",
                    "working",
                    true,
                    vec![(10.0, 30.0)],
                ),
                make_lane("idle-live-agent", None, "tx-ide", "idle", true, Vec::new()),
                make_lane("ended-agent", None, "tx-ide", "ended", false, Vec::new()),
                make_lane(
                    "model-backtest-scout",
                    Some("vps-wiktor"),
                    "tx-ide",
                    "working",
                    true,
                    vec![(15.0, 30.0)],
                ),
            ],
            edges: Vec::new(),
        };

        let mut app = App::new(payload, 30.0 * 60.0, Values::new(), Values::new());
        let mut terminal = Terminal::new(TestBackend::new(80, 14)).unwrap();
        terminal.draw(|frame| render(&mut app, frame)).unwrap();
        app.fit_initial();
        terminal.draw(|frame| render(&mut app, frame)).unwrap();
        let buffer = terminal.backend().buffer();
        let text = buffer_text(buffer);

        // Long local and remote names both fit completely untruncated at 80 cols.
        assert!(text.contains("restore-last-approved-plan"), "{text}");
        assert!(text.contains("model-backtest-scout"), "{text}");
        assert!(!text.contains("vps-wiktor"), "host column off by default:\n{text}");

        // Live idle agent name is NOT dimmed even with no work in viewport; ended agent IS dimmed.
        let idle_row = text
            .lines()
            .position(|line| line.contains("idle-live-agent"))
            .unwrap() as u16;
        assert!(!buffer[(4, idle_row)].modifier.contains(Modifier::DIM));
        let ended_row = text
            .lines()
            .position(|line| line.contains("ended-agent"))
            .unwrap() as u16;
        assert!(buffer[(4, ended_row)].modifier.contains(Modifier::DIM));

        // Enabling `host_column` shows the dimmed trailing host column without truncating names.
        app.set_for_run("host_column", true.into());
        terminal.draw(|frame| render(&mut app, frame)).unwrap();
        let with_host = buffer_text(terminal.backend().buffer());
        assert!(with_host.contains("restore-last-approved-plan"), "{with_host}");
        assert!(with_host.contains("model-backtest-scout"), "{with_host}");
        assert!(with_host.contains("vps-wiktor"), "{with_host}");
        assert!(with_host.contains("local"), "{with_host}");
    }

    #[test]
    fn operator_bar_never_uses_reverse_video_on_unknown_or_light_polarity() {
        use tx_client::theme::ColorDepth;
        for polarity in [Polarity::Unknown, Polarity::Light, Polarity::Dark] {
            let theme = Theme::terminal(polarity, ColorDepth::Truecolor);
            for state in [
                BarState::Working,
                BarState::Shell,
                BarState::Subagent,
                BarState::Operator,
            ] {
                let style = bar_style(&theme, state, Modifier::empty());
                assert!(
                    !style.add_modifier.contains(Modifier::REVERSED),
                    "polarity {polarity:?} state {state:?} should not invert bar cells: {style:?}"
                );
                assert!(style.fg.is_some());
            }
        }
    }

    #[test]
    fn renders_level_indentation_without_top_level_toggle_icon_and_per_session_hl_fold() {
        use crate::model::{Day, Group, Lane, Payload};
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        use ratatui::crossterm::event::{KeyCode, KeyEvent};
        use tx_client::settings::Values;

        let make_lane = |name: &str, group: &str, parent_sid: Option<&str>| Lane {
            sid: format!("sid-{name}"),
            name: name.into(),
            host: None,
            group: group.into(),
            tags: vec![group.into()],
            parent_sid: parent_sid.map(str::to_owned),
            meta: "claude · working · 2 msgs".into(),
            metadata: Default::default(),
            blurb: String::new(),
            state: "working".into(),
            waiting: false,
            waiting_on: None,
            sys: false,
            guarded: false,
            live: true,
            attached: false,
            kill: None,
            a: 0.0,
            b: 30.0,
            segs: vec![(0.0, 30.0)],
            fsegs: vec![(0.0, 30.0)],
            work: vec![(5.0, 25.0)],
            activities: Vec::new(),
            events: Vec::new(),
            rows: Vec::new(),
        };

        let payload = Payload {
            epoch: 0.0,
            t1: 30.0,
            days: vec![Day {
                offset: 0.0,
                label: "Mon Dec 21".into(),
                weekend: false,
            }],
            groups: vec![
                Group { key: "tx-ide".into(), cube: 210 },
                Group { key: "ops".into(), cube: 167 },
            ],
            lanes: vec![
                make_lane("lead-session", "tx-ide", None),
                make_lane("mid-worker", "tx-ide", Some("sid-lead-session")),
                make_lane("deep-worker", "tx-ide", Some("sid-mid-worker")),
                make_lane("deploy-lead", "ops", None),
                make_lane("canary", "ops", Some("sid-deploy-lead")),
            ],
            edges: Vec::new(),
        };

        let mut app = App::new(payload, 30.0 * 60.0, Values::new(), Values::new());
        let mut terminal = Terminal::new(TestBackend::new(130, 16)).unwrap();
        terminal.draw(|frame| render(&mut app, frame)).unwrap();
        app.fit_initial();
        terminal.draw(|frame| render(&mut app, frame)).unwrap();

        // Pure left indentation (0 / 2 / 4 spaces); trailing `▾` / `▸ N` indicator on the right.
        let all_open = buffer_text(terminal.backend().buffer());
        assert!(all_open.contains("TX-IDE (3)"), "{all_open}");
        assert!(all_open.contains("● lead-session"), "{all_open}");
        assert!(!all_open.contains("lead-session ▾"), "{all_open}");
        assert!(all_open.contains("●   mid-worker ▾"), "{all_open}");
        assert!(all_open.contains("●     deep-worker"), "{all_open}");
        assert!(!all_open.contains("deep-worker ▾"), "{all_open}");
        assert!(all_open.contains("●   canary"), "{all_open}");
        assert!(!all_open.contains("canary ▾"), "{all_open}");

        // A selected header is filled across the row, like a selected lane.
        let header_background = |app: &mut App, terminal: &mut Terminal<TestBackend>| {
            terminal.draw(|frame| render(app, frame)).unwrap();
            let lanes = app.geometry.lanes;
            terminal.backend().buffer()[(lanes.x + lanes.width - 1, lanes.y)].bg
        };
        let unselected = header_background(&mut app, &mut terminal);
        app.cursor = Some(Cursor::Group(0));
        assert_ne!(header_background(&mut app, &mut terminal), unselected);

        // `h` on `mid-worker` folds `deep-worker` (`▾` -> `▸ 1`).
        app.cursor = Some(Cursor::Lane(1));
        app.handle_key(KeyEvent::from(KeyCode::Char('h')));
        terminal.draw(|frame| render(&mut app, frame)).unwrap();
        let folded_mid = buffer_text(terminal.backend().buffer());
        assert!(folded_mid.contains("TX-IDE (2/3)"), "{folded_mid}");
        assert!(folded_mid.contains("●   mid-worker ▸ 1"), "{folded_mid}");
        assert!(!folded_mid.contains("deep-worker"), "{folded_mid}");
        app.handle_key(KeyEvent::from(KeyCode::Char('l')));

        // `h` on `lead-session` folds ONLY TX-IDE; OPS stays open.
        app.cursor = Some(Cursor::Lane(0));
        app.handle_key(KeyEvent::from(KeyCode::Char('h')));
        terminal.draw(|frame| render(&mut app, frame)).unwrap();
        let folded_one = buffer_text(terminal.backend().buffer());
        assert!(folded_one.contains("TX-IDE (1/3)"), "{folded_one}");
        assert!(folded_one.contains("● lead-session ▸ 2"), "{folded_one}");
        assert!(!folded_one.contains("mid-worker"), "{folded_one}");
        assert!(folded_one.contains("OPS (2)"), "{folded_one}");
        assert!(folded_one.contains("●   canary"), "{folded_one}");

        // `l` unfolds `lead-session`.
        app.handle_key(KeyEvent::from(KeyCode::Char('l')));
        terminal.draw(|frame| render(&mut app, frame)).unwrap();
        let reopened = buffer_text(terminal.backend().buffer());
        assert!(reopened.contains("TX-IDE (3)"), "{reopened}");
        assert!(reopened.contains("●   mid-worker ▾"), "{reopened}");
    }
}
