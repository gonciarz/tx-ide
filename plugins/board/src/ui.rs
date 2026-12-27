//! Drawing the board: a header, the columns, the detail drawer of the selected card and a footer
//! of keys (or the command being typed, with its completions above it, the notice, what is wrong
//! with the query); the label picker over it all, or the field list in place of the columns and the drawer.
//! Labels wear GitHub's own colours; everything else goes through the tx palette.

use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph, Wrap};
use tx_client::palette::indexed;
use tx_client::theme::{ColorDepth, Role, active};
use tx_core::LlmEngineState;

use super::app::{App, Picker};
use super::command::Prompt;
use super::fields::{COMBINING, Field};
use super::github::{Failure, INSTALL_GH, Issue, QUERY_LIMIT, age, rgb_of};
use super::model::{By, Card, CardAgent, Column};

/// Columns narrower than this scroll sideways instead.
const COLUMN_WIDTH: u16 = 28;
/// In a column narrower than this inside, a long title takes a second row.
const WRAP_WIDTH: usize = 34;
const KEYS: &str = "j/k h/l move  : command  / query  b columns by  F fields  L labels  s start agent  Enter show agent  ? keys  q quit";

fn accent() -> Style {
    active().style(Role::Accent)
}

fn dim() -> Style {
    active().style(Role::Muted)
}

fn text() -> Style {
    active().style(Role::Text)
}

fn info() -> Style {
    active().style(Role::Accent)
}

/// A label in its GitHub colour; the theme's signal colour when it has none.
pub fn label_style(color: &str) -> Style {
    let theme = active();
    let Some((red, green, blue)) = rgb_of(color) else {
        return theme.style(Role::Signal);
    };
    let rgb = Color::Rgb(red, green, blue);
    match theme.depth {
        ColorDepth::Truecolor => Style::new().fg(rgb),
        ColorDepth::Ansi256 => Style::new().fg(indexed(rgb)),
        ColorDepth::Ansi16 => theme.style(Role::Text),
        ColorDepth::None => Style::new(),
    }
}

pub fn state_style(state: LlmEngineState, waiting: bool) -> Style {
    let theme = active();
    if waiting {
        return theme.style(Role::Signal);
    }
    match state {
        LlmEngineState::Working => theme.style(Role::Working),
        LlmEngineState::Waiting => theme.style(Role::Info),
        LlmEngineState::Starting | LlmEngineState::Idle | LlmEngineState::Ended => {
            theme.style(Role::Muted)
        }
    }
}

fn state_mark(state: LlmEngineState, waiting: bool) -> &'static str {
    let glyphs = active().glyphs;
    if waiting {
        return glyphs.needs_you;
    }
    match state {
        LlmEngineState::Working => glyphs.working,
        LlmEngineState::Waiting => glyphs.waiting,
        LlmEngineState::Starting => glyphs.starting,
        LlmEngineState::Idle => glyphs.idle,
        LlmEngineState::Ended => glyphs.ended,
    }
}

/// `text` cut to `width` cells, with `…` when it was longer.
pub fn truncate(text: &str, width: usize) -> String {
    let count = text.chars().count();
    if count <= width {
        return text.to_owned();
    }
    if width == 0 {
        return String::new();
    }
    let mut cut: String = text.chars().take(width - 1).collect();
    cut.push('…');
    cut
}

pub fn render(app: &mut App, frame: &mut Frame) {
    let area = frame.area();
    if area.height < 6 || area.width < 20 {
        return;
    }
    let [header, body, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(4),
        Constraint::Length(1),
    ])
    .areas(area);
    let drawer_rows = (body.height * 45 / 100)
        .max(5)
        .min(body.height.saturating_sub(4));
    let [columns, drawer] =
        Layout::vertical([Constraint::Min(4), Constraint::Length(drawer_rows)]).areas(body);
    let shown = app
        .board
        .columns
        .len()
        .min(usize::from(columns.width / COLUMN_WIDTH).max(1));
    app.keep_column_visible(shown);

    frame.render_widget(header_line(app, shown, header.width), header);
    if app.listing_fields {
        draw_fields(app, body, frame);
    } else {
        if let Some(problem) = &app.problem {
            draw_problem(problem, columns, frame);
        } else if app.board.columns.is_empty() {
            draw_nothing(app, columns, frame);
        } else {
            let areas =
                Layout::horizontal(vec![Constraint::Ratio(1, shown as u32); shown]).split(columns);
            for (offset, area) in areas.iter().enumerate() {
                draw_column(app, app.first_column + offset, *area, frame);
            }
        }
        draw_drawer(app, drawer, frame);
    }
    frame.render_widget(footer_line(app, footer.width), footer);
    if let Some(prompt) = &app.prompt {
        draw_completions(prompt, body, frame);
    }
    if let Some(picker) = app.picker.as_mut() {
        draw_picker(picker, body, frame);
    }
}

fn header_line(app: &App, shown: usize, width: u16) -> Line<'static> {
    let fetched = match (app.refreshing, app.fetched_at) {
        (true, _) => "refreshing…".to_owned(),
        (false, Some(at)) => format!("refreshed {}", ago(app.now - at)),
        (false, None) => "not fetched".to_owned(),
    };
    let mut spans = vec![
        Span::styled(
            format!(" {} ", tx_client::theme::MARK),
            accent().add_modifier(Modifier::BOLD),
        ),
        Span::styled("board  ", text().add_modifier(Modifier::BOLD)),
        Span::styled(app.board.repository.slug(), text()),
        Span::styled(format!("   {fetched}"), dim()),
    ];
    let mut after = Vec::new();
    if app.view.by != By::Status {
        after.push(Span::styled("   by: ", dim()));
        after.push(Span::styled(app.view.by.name().to_owned(), info()));
    }
    if !app.view.query.is_empty() && app.fetched_at.is_some() {
        let count = match app.board.issues {
            1 => "1 issue".to_owned(),
            QUERY_LIMIT => format!("the first {QUERY_LIMIT} issues"),
            count => format!("{count} issues"),
        };
        after.push(Span::styled(format!("   {count}"), dim()));
    }
    let left = app.first_column;
    let right = app.board.columns.len() - shown - left;
    if left > 0 {
        after.push(Span::styled(
            format!("   ‹ {left} more"),
            active().style(Role::Signal),
        ));
    }
    if right > 0 {
        after.push(Span::styled(
            format!("   {right} more ›"),
            active().style(Role::Signal),
        ));
    }
    if !app.view.query.is_empty() {
        let label = "   query: ";
        let length = |spans: &[Span<'_>]| -> usize {
            spans.iter().map(|span| span.content.chars().count()).sum()
        };
        let query = app.view.query.chars().count();
        // How fresh it is goes first when they do not all fit.
        if length(&spans) + label.len() + query + length(&after) > usize::from(width)
            && !app.refreshing
        {
            spans.pop();
        }
        let room = usize::from(width)
            .saturating_sub(length(&spans) + label.len() + length(&after))
            .max(8);
        spans.push(Span::styled(label, dim()));
        spans.push(Span::styled(truncate(&app.view.query, room), info()));
    }
    spans.extend(after);
    Line::from(spans)
}

fn ago(seconds: f64) -> String {
    let seconds = seconds.max(0.0) as u64;
    if seconds < 60 {
        format!("{seconds}s ago")
    } else {
        format!("{}m ago", seconds / 60)
    }
}

/// The cards of a column that fit `room` rows, by their `heights`: from `scroll`, or as far past
/// it as shows the card at `cursor` whole. A row is kept for "… more" when some come after.
fn window(heights: &[usize], cursor: usize, scroll: usize, room: usize) -> std::ops::Range<usize> {
    let fits = |range: std::ops::Range<usize>| {
        let more = usize::from(range.end < heights.len());
        heights[range].iter().sum::<usize>() + more <= room
    };
    let mut first = scroll.min(cursor);
    while first < cursor && !fits(first..cursor + 1) {
        first += 1;
    }
    let end = (first + 1..=heights.len())
        .rev()
        .find(|end| fits(first..*end))
        .unwrap_or((first + 1).min(heights.len()));
    first..end
}

fn draw_column(app: &mut App, index: usize, area: Rect, frame: &mut Frame) {
    let theme = active();
    let column = &app.board.columns[index];
    let is_active = app.column == index;
    let border = if is_active {
        accent()
    } else {
        theme.style(Role::Rule)
    };
    let title = truncate(
        &format!("{} {}", column.title, column.cards.len()),
        usize::from(area.width.saturating_sub(4)),
    );
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Plain)
        .border_style(border)
        .title(Span::styled(
            tx_client::theme::titled(&title),
            if is_active {
                accent().add_modifier(Modifier::BOLD)
            } else {
                dim()
            },
        ));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width < 4 {
        return;
    }
    let width = usize::from(inner.width);
    let heights: Vec<usize> = column
        .cards
        .iter()
        .map(|card| title_rows(card, width).len() + 1)
        .collect();
    let drawn = window(
        &heights,
        app.cursor[index],
        app.scroll[index],
        usize::from(inner.height),
    );
    app.scroll[index] = drawn.start;
    let selection = theme.selection_style();
    let mut lines: Vec<Line<'static>> = Vec::new();
    for row in drawn.clone() {
        let mut card = card_lines(&column.cards[row], column, width);
        if is_active && row == app.cursor[index] {
            for line in &mut card {
                line.style = selection;
            }
        }
        lines.extend(card);
    }
    let more = column.cards.len() - drawn.end;
    if more > 0 {
        lines.truncate(usize::from(inner.height).saturating_sub(1));
        lines.push(Line::from(Span::styled(format!("  … {more} more"), dim())));
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

fn number_of(card: &Card) -> String {
    format!("#{} ", card.issue.number)
}

/// The title beside the number: one row, or in a narrow column up to two, broken at a space.
fn title_rows(card: &Card, width: usize) -> Vec<String> {
    let title = &card.issue.title;
    let room = width.saturating_sub(number_of(card).len() + 1);
    if width >= WRAP_WIDTH || title.chars().count() <= room {
        return vec![truncate(title, room)];
    }
    let fitting: String = title.chars().take(room + 1).collect();
    let Some(space) = fitting.rfind(' ') else {
        return vec![truncate(title, room)];
    };
    vec![
        title[..space].to_owned(),
        truncate(title[space..].trim_start(), room),
    ]
}

/// The number and title, then labels and agents.
fn card_lines(card: &Card, column: &Column, width: usize) -> Vec<Line<'static>> {
    let number = number_of(card);
    let indent = " ".repeat(number.len() + 1);
    let mut lines: Vec<Line<'static>> = title_rows(card, width)
        .into_iter()
        .enumerate()
        .map(|(row, title)| {
            let mut spans = if row == 0 {
                vec![
                    Span::styled(" ", text()),
                    Span::styled(number.clone(), text().add_modifier(Modifier::BOLD)),
                ]
            } else {
                vec![Span::styled(indent.clone(), text())]
            };
            spans.push(Span::styled(title, text()));
            Line::from(spans)
        })
        .collect();
    lines.push(card_tail(card, column, width));
    lines
}

fn card_tail(card: &Card, column: &Column, width: usize) -> Line<'static> {
    let mut spans = vec![Span::styled("   ", text())];
    let mut used = 3;
    let labels = card
        .issue
        .labels
        .iter()
        .filter(|label| column.label.as_ref() != Some(&label.name))
        .map(|label| (format!("{} ", label.name), label_style(&label.color)));
    let pull_request = card.issue.pull_request.iter().map(|pull_request| {
        (
            format!("PR {} ", pull_request.state()),
            active().style(Role::Working),
        )
    });
    for (word, style) in labels.chain(pull_request) {
        if used + word.chars().count() > width {
            break;
        }
        used += word.chars().count();
        spans.push(Span::styled(word, style));
    }
    if let Some(agent) = card.agents.first() {
        let word = format!("{} {}", state_mark(agent.state, agent.waiting), agent.name);
        let word = truncate(&word, width.saturating_sub(used));
        spans.push(Span::styled(word, state_style(agent.state, agent.waiting)));
    } else if let Some(assignee) = card.issue.assignees.first() {
        let word = truncate(&format!("@{}", assignee.login), width.saturating_sub(used));
        spans.push(Span::styled(word, dim()));
    }
    Line::from(spans)
}

/// Where the columns would be when there are none.
fn draw_nothing(app: &App, area: Rect, frame: &mut Frame) {
    let words = if app.fetched_at.is_some() {
        "no issue matches the query (/ edits it, Esc clears it, F lists the fields)"
    } else {
        "asking GitHub…"
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Plain)
        .border_style(active().style(Role::Rule));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    frame.render_widget(
        Paragraph::new(Span::styled(format!(" {words}"), dim())),
        inner,
    );
}

/// The field list: name, example, counts, one or more rows each.
fn draw_fields(app: &mut App, area: Rect, frame: &mut Frame) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Plain)
        .border_style(active().style(Role::Rule))
        .title(Span::styled(
            tx_client::theme::titled("fields"),
            text().add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let Some(fields) = &app.fields else {
        frame.render_widget(
            Paragraph::new(Span::styled(" counting the issues…", dim())),
            inner,
        );
        return;
    };
    let heading = |by: &str, query: &str, values: &str| {
        Line::from(Span::styled(
            format!(" {by:<11} {query:<34} {values}"),
            dim(),
        ))
    };
    let width = usize::from(inner.width);
    let mut lines = vec![heading("columns by", "in a query", "open issues")];
    for field in &fields.columns {
        lines.extend(field_lines(field, width));
    }
    lines.push(Line::default());
    for field in &fields.queries {
        lines.extend(field_lines(field, width));
    }
    lines.push(Line::default());
    lines.push(Line::from(Span::styled(format!(" {COMBINING}"), dim())));
    let last = (lines.len() as u16).saturating_sub(inner.height);
    app.detail_scroll = app.detail_scroll.min(last);
    frame.render_widget(Paragraph::new(lines).scroll((app.detail_scroll, 0)), inner);
}

fn field_lines(field: &Field, width: usize) -> Vec<Line<'static>> {
    const VALUES_AT: usize = 48;
    let grey = active().style(Role::Rule);
    let or_grey = |style: Style| if field.used { style } else { grey };
    let mut lines = Vec::new();
    let mut spans = vec![
        Span::styled(format!(" {:<11} ", field.name), or_grey(accent())),
        Span::styled(
            format!("{:<34} ", field.query),
            or_grey(active().style(Role::Signal)),
        ),
    ];
    let mut used = VALUES_AT;
    let counts = field.counts.iter().map(|count| {
        let style = match &count.color {
            _ if count.count == 0 => grey,
            Some(color) => label_style(color),
            None => text(),
        };
        (format!("{} {}  ", count.name, count.count), style)
    });
    let note = (!field.note.is_empty()).then(|| (field.note.clone(), dim()));
    for (word, style) in counts.chain(note) {
        let length = word.trim_end().chars().count();
        if used + length > width && used > VALUES_AT {
            lines.push(Line::from(std::mem::take(&mut spans)));
            spans.push(Span::raw(" ".repeat(VALUES_AT)));
            used = VALUES_AT;
        }
        used += word.chars().count();
        spans.push(Span::styled(word, or_grey(style)));
    }
    lines.push(Line::from(spans));
    lines
}

fn draw_drawer(app: &App, area: Rect, frame: &mut Frame) {
    let theme = active();
    let border = theme.style(Role::Rule);
    let (title, lines) = match (app.help, app.selected()) {
        (true, _) => ("keys (J/K scroll)".to_owned(), help_lines()),
        (false, Some(card)) => (
            format!("#{} {}", card.issue.number, card.issue.title),
            detail_lines(card, app.now),
        ),
        (false, None) => (
            "board".to_owned(),
            vec![Line::from(Span::styled(
                "no issue selected (h/l to move, n files one)",
                dim(),
            ))],
        ),
    };
    let clipped = truncate(&title, usize::from(area.width.saturating_sub(8)));
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Plain)
        .border_style(border)
        .title(Span::styled(
            tx_client::theme::titled(&clipped),
            text().add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .scroll((app.detail_scroll, 0)),
        inner,
    );
}

fn detail_lines(card: &Card, now: f64) -> Vec<Line<'static>> {
    let issue: &Issue = &card.issue;
    let mut first = vec![Span::styled(" ", text())];
    for label in &issue.labels {
        first.push(Span::styled(
            format!("{} ", label.name),
            label_style(&label.color),
        ));
    }
    if let Some(milestone) = &issue.milestone {
        first.push(Span::styled(format!("◆ {} ", milestone.title), accent()));
    }
    let who = if issue.assignees.is_empty() {
        String::new()
    } else {
        format!(
            "  assigned {}",
            issue
                .assignees
                .iter()
                .map(|user| format!("@{}", user.login))
                .collect::<Vec<_>>()
                .join(" ")
        )
    };
    first.push(Span::styled(
        format!(
            "  {} by @{}, opened {} ago, updated {} ago{who}",
            issue.state.to_lowercase(),
            issue.author.login,
            age(&issue.created_at, now),
            age(&issue.updated_at, now)
        ),
        dim(),
    ));
    if let Some(pull_request) = &issue.pull_request {
        first.push(Span::styled(
            format!("  PR #{} {}", pull_request.number, pull_request.state()),
            active().style(Role::Working),
        ));
    }
    let mut lines = vec![Line::from(first)];
    let mut agents = vec![Span::styled(" agents: ", dim())];
    if card.agents.is_empty() {
        agents.push(Span::styled("none (s starts one)", dim()));
    }
    for (index, agent) in card.agents.iter().enumerate() {
        if index > 0 {
            agents.push(Span::styled(", ", dim()));
        }
        agents.push(agent_span(agent));
    }
    lines.push(Line::from(agents));
    lines.push(Line::default());
    for line in issue.body.lines() {
        lines.push(Line::from(Span::styled(format!(" {line}"), text())));
    }
    lines
}

fn agent_span(agent: &CardAgent) -> Span<'static> {
    let label = if agent.waiting {
        "needs you"
    } else {
        agent.state.as_str()
    };
    Span::styled(
        format!(
            "{} {} {label}",
            state_mark(agent.state, agent.waiting),
            agent.name
        ),
        state_style(agent.state, agent.waiting),
    )
}

fn help_lines() -> Vec<Line<'static>> {
    [
        (
            "j/k  h/l",
            "move between cards and columns; g/G first and last card",
        ),
        ("J/K", "scroll the issue body"),
        (
            ":",
            "a command: query is:open label:bug | by area; plain, fields, refresh, help, quit; Tab completes, up recalls",
        ),
        ("/", "the query, to edit: which issues, in GitHub's search language"),
        (
            "b  B",
            "columns by the next field, or the one before: area, author, updated…",
        ),
        (
            "Esc",
            "clear the query, then the columns: back to the plain board",
        ),
        (
            "F",
            "every field a query and the columns can use, with counts",
        ),
        (
            "L",
            "the issue's labels: space ticks, Enter applies, Esc cancels",
        ),
        (
            "s",
            "start a developer agent on the issue (tagged issue-<n>), in this checkout",
        ),
        (
            "Enter  f  a  p",
            "show the agent working on it: open it, focus its pane, attach it into a pane, popup",
        ),
        ("A", "the agent's artifacts"),
        ("o", "open the issue in the browser"),
        (
            "c  n",
            "comment on the issue; file a new issue (gh opens your editor)",
        ),
        ("x", "close the issue, or reopen a closed one"),
        ("m", "assign yourself, or unassign"),
        (
            "r",
            "fetch again now (every 60 s otherwise; agents every 3 s)",
        ),
        ("?  q", "this list; quit (the popup's resident stays warm)"),
    ]
    .into_iter()
    .map(|(keys, what)| {
        Line::from(vec![
            Span::styled(format!(" {keys:<15}"), accent()),
            Span::styled(what.to_owned(), text()),
        ])
    })
    .collect()
}

fn footer_line(app: &App, width: u16) -> Line<'static> {
    let width = usize::from(width);
    if let Some(prompt) = &app.prompt {
        // The end of a line too long to fit is what is being typed.
        let hidden = prompt.text.chars().count().saturating_sub(width - 3);
        let shown: String = prompt.text.chars().skip(hidden).collect();
        return Line::from(vec![
            Span::styled(" :", accent().add_modifier(Modifier::BOLD)),
            Span::styled(shown, text()),
            Span::styled("█", accent()),
            Span::styled("   Tab completes  Enter runs  Esc goes back", dim()),
        ]);
    }
    if app.listing_fields {
        return Line::from(Span::styled(
            " j/k scroll  : command  / query  F back to the board  q quit",
            dim(),
        ));
    }
    match app.notice.clone().or_else(|| app.warning()) {
        Some(notice) => Line::from(Span::styled(
            truncate(&format!(" {notice}"), width),
            active().style(Role::Signal),
        )),
        None => Line::from(Span::styled(truncate(&format!(" {KEYS}"), width), dim())),
    }
}

/// The completions of the command line, over the bottom of `area`, where their word starts.
fn draw_completions(prompt: &Prompt, area: Rect, frame: &mut Frame) {
    const ROWS: usize = 10;
    let words = &prompt.completion.words;
    let Some(longest) = words.iter().map(|word| word.chars().count()).max() else {
        return;
    };
    let rows = words
        .len()
        .min(ROWS)
        .min(usize::from(area.height.saturating_sub(2)));
    let width = (longest as u16 + 4).min(area.width);
    let typed = prompt.text[..prompt.completion.start].chars().count() as u16;
    let menu = Rect::new(
        area.x + typed.min(area.width - width),
        area.bottom() - rows as u16 - 2,
        width,
        rows as u16 + 2,
    );
    let theme = active();
    let first = prompt
        .chosen
        .map_or(0, |chosen| (chosen + 1).saturating_sub(rows));
    let lines: Vec<Line<'static>> = words
        .iter()
        .enumerate()
        .skip(first)
        .take(rows)
        .map(|(index, word)| {
            let line = Line::from(format!(" {word:<longest$} "));
            if prompt.chosen == Some(index) {
                line.style(theme.selection_style())
            } else {
                line.style(text())
            }
        })
        .collect();
    frame.render_widget(Clear, menu);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(accent());
    frame.render_widget(Paragraph::new(lines).block(block), menu);
}

/// What stands where the columns would be while `gh` cannot be used: what is wrong and the
/// one command that fixes it.
fn draw_problem(problem: &Failure, area: Rect, frame: &mut Frame) {
    let theme = active();
    let (title, lines): (&str, Vec<(String, Style)>) = match problem {
        Failure::NotInstalled => (
            "GitHub CLI is not installed",
            vec![
                (
                    "The board reads and edits issues through gh, GitHub's command line, which is not on PATH."
                        .to_owned(),
                    text(),
                ),
                (String::new(), text()),
                (
                    format!("  {INSTALL_GH:<20}   https://cli.github.com"),
                    accent(),
                ),
                ("  gh auth login          then sign in once".to_owned(), accent()),
                (String::new(), text()),
                ("r retries once it is there.".to_owned(), dim()),
            ],
        ),
        Failure::NotLoggedIn(said) => (
            "gh is not signed in",
            vec![
                (
                    "The board uses your GitHub login through gh; gh has none yet.".to_owned(),
                    text(),
                ),
                (String::new(), text()),
                ("  gh auth login          in any shell".to_owned(), accent()),
                (String::new(), text()),
                (format!("gh said: {said}"), dim()),
                ("r retries once you are signed in.".to_owned(), dim()),
            ],
        ),
        Failure::Failed(reason) => ("GitHub did not answer", vec![(reason.clone(), text())]),
    };
    let signal = theme.style(Role::Signal);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(signal)
        .title(Span::styled(
            tx_client::theme::titled(title),
            signal.add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let top = inner.height.saturating_sub(lines.len() as u16) / 2;
    let mut body: Vec<Line<'static>> = (0..top).map(|_| Line::default()).collect();
    body.extend(
        lines
            .into_iter()
            .map(|(line, style)| Line::from(Span::styled(format!("   {line}"), style))),
    );
    frame.render_widget(Paragraph::new(body).wrap(Wrap { trim: false }), inner);
}

/// The label picker, centred over `area`: one row per label of the repository.
fn draw_picker(picker: &mut Picker, area: Rect, frame: &mut Frame) {
    let longest = picker
        .choices
        .iter()
        .map(|choice| choice.label.name.chars().count() + choice.label.description.chars().count())
        .max()
        .unwrap_or(0) as u16;
    let width = (longest + 12).clamp(40, area.width.saturating_sub(4).max(20));
    let rows = picker.choices.len() as u16 + 3;
    let height = rows.clamp(5, area.height.saturating_sub(2).max(5));
    let popup = Rect::new(
        area.x + (area.width.saturating_sub(width)) / 2,
        area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    );
    let theme = active();
    frame.render_widget(Clear, popup);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(accent())
        .title(Span::styled(
            tx_client::theme::titled(&format!("labels of #{}", picker.number)),
            accent().add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(popup);
    frame.render_widget(block, popup);
    let visible = usize::from(inner.height.saturating_sub(1));
    picker.keep_cursor_visible(visible);
    let name_width = picker
        .choices
        .iter()
        .map(|choice| choice.label.name.chars().count())
        .max()
        .unwrap_or(0);
    let selection = theme.selection_style();
    let mut lines: Vec<Line<'static>> = picker
        .choices
        .iter()
        .enumerate()
        .skip(picker.scroll)
        .take(visible)
        .map(|(index, choice)| {
            let tick = if choice.checked { "[x] " } else { "[ ] " };
            let name = format!("{:<name_width$}", choice.label.name);
            let description = truncate(
                &format!("  {}", choice.label.description),
                usize::from(inner.width).saturating_sub(name_width + 6),
            );
            let mut line = Line::from(vec![
                Span::styled(" ", text()),
                Span::styled(tick, if choice.checked { text() } else { dim() }),
                Span::styled("● ", label_style(&choice.label.color)),
                Span::styled(name, text()),
                Span::styled(description, dim()),
            ]);
            if index == picker.cursor {
                line.style = selection;
            }
            line
        })
        .collect();
    while lines.len() < visible {
        lines.push(Line::default());
    }
    lines.push(Line::from(Span::styled(
        " space ticks  Enter applies  Esc cancels",
        dim(),
    )));
    frame.render_widget(Paragraph::new(lines), inner);
}

/// The frame as plain text, trailing blanks trimmed: what `--snapshot` prints.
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
    fn truncation_keeps_the_width() {
        assert_eq!(truncate("abc", 3), "abc");
        assert_eq!(truncate("abcd", 3), "ab…");
        assert_eq!(truncate("abcd", 0), "");
    }

    #[test]
    fn a_column_shows_the_selected_card_whole() {
        assert_eq!(window(&[], 0, 0, 10), 0..0);
        assert_eq!(window(&[2, 2, 2], 0, 0, 6), 0..3);
        // a row goes to "… more"
        assert_eq!(window(&[2, 2, 2, 2], 0, 0, 6), 0..2);
        assert_eq!(window(&[2, 3, 2, 3], 2, 0, 6), 1..3);
        assert_eq!(window(&[2, 3, 2, 3], 3, 0, 6), 2..4);
        assert_eq!(window(&[2, 2, 2], 0, 2, 10), 0..3);
        // too small for even one card: it is drawn all the same, cut
        assert_eq!(window(&[2, 2], 1, 0, 1), 1..2);
    }

    #[test]
    fn a_long_title_wraps_only_in_a_narrow_column() {
        let card = |title: &str| Card {
            issue: Issue {
                number: 12,
                title: title.to_owned(),
                ..Issue::default()
            },
            agents: Vec::new(),
        };
        let long = card("remote: a host where tx can't run is shown as connected");
        assert_eq!(
            title_rows(&long, 26),
            ["remote: a host where", "tx can't run is show…"]
        );
        assert_eq!(title_rows(&long, 40).len(), 1);
        assert_eq!(title_rows(&card("short"), 26), ["short"]);
        assert_eq!(title_rows(&card(&"x".repeat(40)), 26).len(), 1);
        assert_eq!(title_rows(&card("żółć żółć żółć żółć żółć"), 20).len(), 2);
    }

    #[test]
    fn a_missing_or_signed_out_gh_is_explained_where_the_columns_were() {
        use crate::github::Repository;
        use crate::model::{Board, View};
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        let frame = |problem: Failure| {
            let mut app = App::new(
                Board::empty(Repository::parse("o/n").unwrap(), &View::default()),
                View::default(),
                0.0,
            );
            app.problem = Some(problem);
            let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
            terminal.draw(|frame| render(&mut app, frame)).unwrap();
            buffer_text(terminal.backend().buffer())
        };
        let missing = frame(Failure::NotInstalled);
        assert!(missing.contains("GitHub CLI is not installed"), "{missing}");
        assert!(missing.contains(INSTALL_GH), "{missing}");
        assert!(missing.contains("https://cli.github.com"), "{missing}");
        assert!(!missing.contains("Backlog"), "{missing}");
        let signed_out = frame(Failure::NotLoggedIn("run gh auth login".to_owned()));
        assert!(signed_out.contains("gh is not signed in"), "{signed_out}");
        assert!(
            signed_out.contains("gh said: run gh auth login"),
            "{signed_out}"
        );
    }

    #[test]
    fn labels_wear_their_github_colour() {
        let theme = active();
        let expected = match theme.depth {
            ColorDepth::Truecolor => Some(Color::Rgb(0xd7, 0x3a, 0x4a)),
            ColorDepth::Ansi256 => Some(indexed(Color::Rgb(0xd7, 0x3a, 0x4a))),
            ColorDepth::Ansi16 => theme.color(Role::Text),
            ColorDepth::None => None,
        };
        assert_eq!(label_style("d73a4a").fg, expected);
        assert_eq!(label_style("").fg, theme.style(Role::Signal).fg);
    }
}
