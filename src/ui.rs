//! Rendering.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, Clear, Paragraph, Row, Scrollbar, ScrollbarOrientation, ScrollbarState, Table, Wrap,
};

use crate::app::{AnalysisState, App, GraphView, Pane};
use crate::diff::{DiffLine, FileDiff, LineKind};
use crate::git::FileStatus;
use crate::theme::{self, ADDED, BORDER, CANVAS, CYAN, ELEVATED, MUTED, REMOVED, TEXT};

/// Diff colours; the palette itself lives in `theme`.
const CONTEXT: Color = TEXT;
const HUNK: Color = CYAN;
const META: Color = MUTED;
/// Width reserved on the right of each pane for its scrollbar.
const SCROLLBAR: u16 = 1;

pub struct PaneAreas {
    /// The step picker popup, or an empty rect when it is closed.
    steps: Rect,
    files: Rect,
    summary: Rect,
    diff: Rect,
}

impl PaneAreas {
    pub fn pane_at(&self, x: u16, y: u16) -> Option<Pane> {
        [
            (Pane::Files, self.files),
            (Pane::Summary, self.summary),
            (Pane::Diff, self.diff),
        ]
        .into_iter()
        .find_map(|(pane, rect)| rect.contains((x, y).into()).then_some(pane))
    }

    pub fn diff_content(&self) -> Rect {
        content_area(Block::bordered().inner(self.diff))
    }

    pub fn steps_popup(&self) -> Rect {
        self.steps
    }

    pub fn steps_content(&self) -> Rect {
        content_area(Block::bordered().inner(self.steps))
    }

    pub fn files_content(&self) -> Rect {
        content_area(Block::bordered().inner(self.files))
    }
}

fn layout(area: Rect, summary: bool) -> (Rect, PaneAreas, Rect) {
    let rows = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(1),
    ])
    .split(area);

    let columns = Layout::horizontal([
        Constraint::Length(files_width(area.width)),
        Constraint::Min(1),
    ])
    .split(rows[1]);

    let (summary, diff) = if summary {
        let column = Layout::vertical([
            Constraint::Length(summary_height(columns[1].height)),
            Constraint::Min(3),
        ])
        .split(columns[1]);
        (column[0], column[1])
    } else {
        (Rect::default(), columns[1])
    };
    (
        rows[0],
        PaneAreas {
            steps: Rect::default(),
            files: columns[0],
            summary,
            diff,
        },
        rows[2],
    )
}

pub fn draw(frame: &mut Frame, app: &mut App) -> PaneAreas {
    let area = frame.area();
    let (header, mut panes, footer) = layout(area, app.show_summary() && app.step_count() > 0);
    frame.render_widget(Block::new().style(theme::text().bg(CANVAS)), area);
    frame.render_widget(Block::new().style(Style::new().bg(ELEVATED)), header);
    frame.render_widget(Block::new().style(Style::new().bg(ELEVATED)), footer);
    draw_header(frame, header, app);
    draw_files(frame, panes.files, app);
    if panes.summary.height > 0 {
        draw_summary(frame, panes.summary, app);
    }
    draw_diff(frame, panes.diff, app);
    draw_footer(frame, footer, app);
    if app.show_steps() {
        panes.steps = steps_popup(area, app.step_count());
        draw_steps(frame, panes.steps, app);
    }
    if app.show_graph() {
        draw_graph(frame, area, app);
    }
    if app.show_help() {
        draw_help(frame, area);
    }
    panes
}

/// The file list gets about a third of the width, but never so much that the
/// diff becomes unusable.
fn files_width(available: u16) -> u16 {
    if available < 40 {
        (available / 4).max(6)
    } else {
        (available / 3).clamp(20, 44)
    }
}

/// The step picker sits centred over the panes. Titles are capped at 60
/// characters by the prompt, so it is wide enough for one with its number
/// and line counts, and tall enough for every step, as far as the screen
/// allows: the header and footer rows stay visible.
fn steps_popup(area: Rect, steps: usize) -> Rect {
    let width = area.width.saturating_sub(4).min(80);
    // One row per step inside the borders; a single row for the hint when
    // there are none yet.
    let wanted = u16::try_from(steps.max(1))
        .unwrap_or(u16::MAX)
        .saturating_add(2);
    let height = wanted.min(area.height.saturating_sub(2));
    Rect {
        x: area.x + area.width.saturating_sub(width) / 2,
        y: area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    }
}

/// The summary pane stacked over the diff takes a quarter of its column, so
/// the diff keeps three quarters. Below a quarter it is floored at three rows,
/// a border plus one line of notes, but only while the diff can still keep
/// three of its own.
fn summary_height(column: u16) -> u16 {
    (column / 4).max(3).min(column.saturating_sub(3))
}

/// The step picker: every step with its number and line counts.
fn draw_steps(frame: &mut Frame, area: Rect, app: &mut App) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let title = if app.step_count() == 0 {
        " Steps ".to_string()
    } else {
        format!(" Steps ({}) ", app.step_count())
    };
    let block = Block::bordered()
        .title(Line::styled(title, theme::section()))
        .border_style(Style::new().fg(CYAN))
        .style(theme::text().bg(ELEVATED))
        .title_bottom(
            Line::from(Span::styled(
                " j/k move · NG step N · enter pick · esc cancel ",
                theme::muted(),
            ))
            .right_aligned(),
        );
    let inner = block.inner(area);
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);

    if app.is_analyzing() {
        frame.render_widget(
            Paragraph::new(Line::from(" Splitting… ").style(theme::muted())),
            inner,
        );
        return;
    }
    if app.step_count() == 0 {
        // Say why splitting is not offered, rather than inviting a key press
        // that would only produce an error.
        let hint = if app.ai_enabled() {
            format!(" press a to split with {} ", app.model_name())
        } else {
            " the model is off (--no-ai) ".to_string()
        };
        frame.render_widget(
            Paragraph::new(Line::from(hint).style(theme::muted())).wrap(Wrap { trim: true }),
            inner,
        );
        return;
    }

    let content = content_area(inner);
    // The line counts are a nice-to-have; on a narrow pane the title matters
    // more, so they are dropped rather than squeezing it.
    let show_counts = content.width >= 26;
    let constraints = if show_counts {
        vec![Constraint::Min(1), Constraint::Length(9)]
    } else {
        vec![Constraint::Min(1)]
    };
    let rows: Vec<Row> = if show_counts {
        app.step_rows()
    } else {
        app.step_titles()
    };
    let table = Table::new(rows, constraints)
        .column_spacing(1)
        .row_highlight_style(theme::selected());
    frame.render_stateful_widget(table, content, app.steps_state_mut());
}

fn draw_header(frame: &mut Frame, area: Rect, app: &App) {
    let title = Line::from(vec![
        Span::styled(" diffreview ", theme::badge(theme::GREEN)),
        Span::raw(" "),
        Span::styled(app.review_title().to_string(), theme::text().bold()),
        Span::styled(
            app.review_detail()
                .map(|detail| format!("  · {detail}"))
                .unwrap_or_default(),
            theme::muted(),
        ),
    ]);

    let mut stats = vec![
        Span::styled(app.file_count().to_string(), theme::number()),
        Span::styled(
            if app.file_count() == 1 {
                " file "
            } else {
                " files "
            },
            theme::muted(),
        ),
    ];
    if app.step_count() > 0 {
        stats.push(Span::styled("· ", theme::muted()));
        stats.push(Span::styled(app.step_count().to_string(), theme::number()));
        stats.push(Span::styled(" steps ", theme::muted()));
    }
    stats.push(Span::styled(
        format!("+{} ", app.added()),
        Style::new().fg(ADDED).bold(),
    ));
    stats.push(Span::styled(
        format!("-{}", app.removed()),
        Style::new().fg(REMOVED).bold(),
    ));
    let totals = Line::from(stats);

    // Split so the totals stay glued to the right edge however long the title.
    let width = format!(
        "{} files +{} -{}",
        app.file_count(),
        app.added(),
        app.removed()
    )
    .chars()
    .count() as u16;
    let halves = Layout::horizontal([
        Constraint::Min(1),
        Constraint::Length(width.min(area.width)),
    ])
    .split(area);
    frame.render_widget(title, halves[0]);
    frame.render_widget(totals.right_aligned(), halves[1]);
}

fn draw_footer(frame: &mut Frame, area: Rect, app: &App) {
    if let Some(draft) = app.draft() {
        let prompt = Line::from(vec![
            Span::styled(" COMMENT ", theme::badge(theme::GREEN)),
            Span::styled(format!(" {} ", draft.anchor.label()), theme::muted()),
            Span::styled(" enter", theme::key()),
            Span::styled(
                if app.pr_pushes() {
                    " to post · "
                } else {
                    " to save · "
                },
                theme::muted(),
            ),
            Span::styled("esc", theme::key()),
            Span::styled(" to cancel · ", theme::muted()),
            Span::styled("←/→", theme::key()),
            Span::styled(" move", theme::muted()),
        ]);
        frame.render_widget(prompt, area);
        return;
    }
    if app.search_active() {
        let prompt = Line::from(vec![
            Span::styled(" /", theme::key()),
            Span::styled(app.search_query(), theme::warning()),
            Span::raw("  "),
            Span::styled(app.search_matches().to_string(), theme::number()),
            Span::styled(" matches · ", theme::muted()),
            Span::styled("enter", theme::key()),
            Span::styled(" to jump · ", theme::muted()),
            Span::styled("esc", theme::key()),
            Span::styled(" to cancel", theme::muted()),
        ]);
        frame.render_widget(prompt, area);
        return;
    }

    let hints: &[(&str, &str)] = match app.focus() {
        _ if app.show_steps() => &[
            ("j/k", "move"),
            ("NG", "step N"),
            ("enter", "pick"),
            ("esc", "cancel"),
        ],
        Pane::Files if app.show_summary() && app.step_count() > 0 => &[
            ("j/k", "move"),
            ("h/l", "diff / summary"),
            ("S", "steps"),
            ("x", "all/step files"),
        ],
        Pane::Files => &[
            ("j/k", "move"),
            ("h/l", "diff"),
            ("S", "steps"),
            ("x", "all/step files"),
        ],
        Pane::Summary => &[
            ("j/k", "scroll"),
            ("l", "diff"),
            ("S", "steps"),
            ("s", "hide"),
        ],
        Pane::Diff => &[
            ("j/k", "move"),
            ("Ctrl-d/u", "half page"),
            ("]c [c", "hunk"),
            ("zc zo", "fold"),
            ("/", "search"),
        ],
    };

    let label = if app.show_steps() {
        "STEPS"
    } else {
        app.focus_label()
    };
    let mut spans = vec![Span::styled(
        format!(" {label} "),
        theme::badge(theme::GREEN),
    )];
    for (key, action) in hints {
        spans.push(Span::styled(format!(" {key} "), theme::key()));
        spans.push(Span::styled(format!("{action}   "), theme::muted()));
    }

    // Analysis progress, or how faithfully the split covers the diff.
    // A transient note from the last key press takes the status slot, since
    // it is what the user just asked about.
    let status: Span<'static> = if let Some(message) = app.message() {
        Span::styled(format!(" {message} "), theme::warning())
    } else if app.is_analyzing() {
        Span::styled(
            " ⋯ splitting with the model   esc to cancel ",
            Style::new().fg(CYAN),
        )
    } else if app.is_graphing() {
        Span::styled(
            " ⋯ drawing the data flow   F to watch · esc to cancel ",
            Style::new().fg(CYAN),
        )
    } else if let Some(verification) = app.verification() {
        // A tick only for a plan the model got right on its own; a repaired
        // one is still reviewable, but should not look the same.
        let (mark, style) = if verification.is_complete() {
            ("✓", theme::success())
        } else {
            ("!", theme::warning())
        };
        Span::styled(format!(" {mark} {} ", verification.label()), style)
    } else {
        match app.analysis_state() {
            AnalysisState::Failed(message) => {
                Span::styled(format!(" ✗ {message} "), theme::error())
            }
            AnalysisState::Idle if app.ai_enabled() => Span::styled(" a: split ", theme::muted()),
            AnalysisState::Idle => Span::raw(""),
            AnalysisState::Running => Span::raw(""),
        }
    };

    if let Some(count) = app.count() {
        spans.push(Span::styled(format!(" {count} "), theme::key()));
    }
    spans.push(status);
    // Unlike the status slot, this stays until the next split: the panes are
    // incomplete for as long as the split and the file list disagree.
    if let Some(note) = app.drift_note() {
        spans.push(Span::styled(format!(" ⚠ {note} "), theme::warning()));
    }
    spans.push(Span::styled(" ? ", theme::key()));
    spans.push(Span::styled("help  ", theme::muted()));
    spans.push(Span::styled(" q ", theme::key()));
    spans.push(Span::styled("quit", theme::muted()));

    frame.render_widget(Line::from(spans), area);
}

fn draw_files(frame: &mut Frame, area: Rect, app: &mut App) {
    let mut title = format!(" Files ({}) ", app.listed_count());
    if app.scoped() {
        title = format!(" Files ({}) of {} ", app.listed_count(), app.file_count());
    }
    let block = panel(
        Line::from(title),
        app.focus() == Pane::Files,
        &app.file_position_label(),
    );
    let inner = block.inner(area);
    frame.render_widget(block, area);

    // Report the height before any early return, so it is never stale.
    let content = content_area(inner);
    app.set_list_height(content.height as usize);

    if app.listed_count() == 0 {
        frame.render_widget(
            Paragraph::new(Line::from(" No changes to review ").style(theme::muted())),
            inner,
        );
        return;
    }

    let table = Table::new(
        app.file_rows(),
        [Constraint::Min(1), Constraint::Length(10)],
    )
    .column_spacing(1)
    .row_highlight_style(theme::selected());

    frame.render_stateful_widget(table, content, app.table_state_mut());

    // Only scroll when there is something to scroll.
    if app.listed_count() > content.height as usize {
        let mut state = scroll_state(app.listed_count(), content.height, app.list_offset());
        frame.render_stateful_widget(scrollbar(), scrollbar_area(inner), &mut state);
    }
}

/// The selected step's notes: what it changes, why, and what to check.
fn draw_summary(frame: &mut Frame, area: Rect, app: &mut App) {
    let position = format!(" {} / {} ", app.selected_step() + 1, app.step_count());
    // The step picker is closed most of the time, so the title goes here too.
    let heading = match app.current_step() {
        Some(step) => format!(" {} · {} ", app.selected_step() + 1, step.title()),
        None => " Summary ".to_string(),
    };
    let block = panel(Line::from(heading), app.focus() == Pane::Summary, &position);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let Some(step) = app.current_step().cloned() else {
        frame.render_widget(
            Paragraph::new(Line::from(" Nothing selected ").style(theme::muted())),
            inner,
        );
        return;
    };

    let files: Vec<String> = app.step_paths(&step);

    let mut lines: Vec<Line> = Vec::new();
    // The planner's view of the change as a whole, then this step's notes.
    let overall = app.overall_summary();
    if !overall.is_empty() {
        lines.push(Line::from(Span::styled("The change", theme::section())));
        lines.push(Line::from(Span::styled(
            overall.to_string(),
            theme::muted(),
        )));
        lines.push(Line::from(""));
    }
    lines.push(Line::from(Span::styled("What changes", theme::section())));
    lines.push(Line::styled(step.summary.clone(), theme::text()));
    if !step.rationale.is_empty() {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled("Why", theme::section())));
        lines.push(Line::styled(step.rationale.clone(), theme::text()));
    }
    if !step.risks.is_empty() {
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "Look closely",
            theme::warning().bold(),
        )));
        for risk in &step.risks {
            lines.push(Line::from(vec![
                Span::styled("  • ", theme::warning()),
                Span::styled(risk.clone(), theme::text()),
            ]));
        }
    }
    lines.push(Line::from(""));
    lines.push(Line::from(vec![
        Span::styled("Files  ", theme::muted()),
        Span::styled(files.join(", "), theme::muted()),
    ]));
    lines.push(Line::from(vec![
        Span::styled(" Changes  ", theme::muted()),
        Span::styled(format!("+{}", step.added), Style::new().fg(ADDED)),
        Span::raw(" "),
        Span::styled(format!("-{}", step.removed), Style::new().fg(REMOVED)),
    ]));

    let content = content_area(inner);
    // The renderer knows both the content and the width it has to fit it in,
    // so it reports how many rows the notes need; the app only clamps with it.
    let rows = wrapped_rows(&lines, content.width as usize);
    app.set_summary_metrics(content.height as usize, rows);

    let scroll = app.summary_scroll();
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .scroll((scroll as u16, 0)),
        content,
    );

    // The notes run long enough to need scrolling, so show where we are.
    let total = app.summary_line_count();
    if total > content.height as usize {
        let mut state = scroll_state(total, content.height, scroll);
        frame.render_stateful_widget(scrollbar(), scrollbar_area(inner), &mut state);
    }
}

/// How many rows `lines` occupy once wrapped to `width` columns. An estimate
/// good enough to clamp scrolling and size a scrollbar: it charges each line
/// for the rows it wraps into, which is what ratatui's wrapping does too.
fn wrapped_rows(lines: &[Line], width: usize) -> usize {
    let width = width.max(1);
    lines
        .iter()
        .map(|line| line.width().max(1).div_ceil(width))
        .sum()
}

fn draw_diff(frame: &mut Frame, area: Rect, app: &mut App) {
    let mut title = match app.selected_file() {
        Some(file) => {
            let mut spans = vec![];
            // Renames and copies start from where the file used to live.
            if let Some(old) = &file.old_path {
                spans.push(Span::styled(
                    format!(" {} ", old.display()),
                    theme::muted().add_modifier(Modifier::CROSSED_OUT),
                ));
                spans.push(Span::styled("→ ", Style::new().fg(CYAN)));
            }
            spans.push(Span::styled(
                format!(" {} ", file.path.display()),
                theme::text(),
            ));
            spans.push(Span::styled(
                format!("{} ", file.status.label()),
                status_style(file.status),
            ));
            // Say when the diff shown is only part of the file.
            if app.scoped() {
                spans.push(Span::styled(" part of step ", theme::muted()));
                spans.push(Span::styled(
                    format!("{} ", app.selected_step() + 1),
                    theme::number(),
                ));
            }
            Line::from(spans)
        }
        None => Line::from(" Diff "),
    };
    title.spans.push(Span::styled(
        format!("· {} ", app.diff_mode_label()),
        theme::muted(),
    ));
    let block = panel(title, app.focus() == Pane::Diff, &app.diff_position_label());
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let content = content_area(inner);
    // The renderer owns the viewport height, so let the app clamp its
    // offsets, before any early return so the height is never stale.
    app.sync_viewport(content.height as usize);

    if app.file_count() == 0 {
        frame.render_widget(
            Paragraph::new(Line::from(" Nothing to show ").style(theme::muted())),
            content,
        );
        return;
    }

    if app.is_loading() && app.current_diff().is_none() {
        frame.render_widget(
            Paragraph::new(Line::from(" Loading… ").style(theme::muted())),
            content,
        );
        return;
    }

    let Some(diff) = app.current_diff().cloned() else {
        frame.render_widget(
            Paragraph::new(Line::from(" No textual changes ").style(theme::muted())),
            content,
        );
        return;
    };

    if diff.binary {
        frame.render_widget(
            Paragraph::new(Line::from(" Binary file, nothing to show ").style(theme::muted())),
            content,
        );
        return;
    }

    let query = app.search_query().to_string();
    let cursor = app.cursor_line();
    let height = content.height as usize;
    let width = usize::from(content.width);
    // Comments go under their line, indented to the code past the gutters.
    let indent = diff.old_width + diff.new_width + 2;
    // The second value is the draft cursor's position within these rows:
    // its row offset from the first note and its column in the pane.
    let notes = |app: &App, index: usize| -> (Vec<Line<'static>>, Option<(usize, usize)>) {
        let mut rows = Vec::new();
        for text in app.comments_at(index) {
            rows.extend(comment_rows(text, indent, width, false, None).0);
        }
        let mut draft_pos = None;
        if Some(index) == cursor
            && let Some(draft) = app.draft()
        {
            let (draft_rows, pos) =
                comment_rows(&draft.text, indent, width, true, Some(app.draft_cursor()));
            draft_pos = pos.map(|(row, column)| (rows.len() + row, column));
            rows.extend(draft_rows);
        }
        (rows, draft_pos)
    };

    // The comments on the lines above the cursor push it down, so scroll on
    // until it and its own comments (the draft, too) fit in the pane.
    if let Some(cursor_line) = cursor {
        let mut offset = app.diff_offset();
        let rows_from = |app: &App, offset: usize| {
            app.visible_lines()[offset..]
                .iter()
                .copied()
                .take_while(|&index| index != cursor_line)
                .map(|index| 1 + notes(app, index).0.len())
                .sum::<usize>()
                + 1
                + notes(app, cursor_line).0.len()
        };
        while offset < app.diff_cursor() && rows_from(app, offset) > height {
            offset += 1;
        }
        app.set_diff_offset(offset);
    }

    let mut lines = Vec::with_capacity(height);
    let mut rows = Vec::with_capacity(height);
    let mut draft_end = None;
    let syntax = app.syntax_overlay();
    for (position, index) in app.visible_range(height).enumerate() {
        if lines.len() >= height {
            break;
        }
        lines.push(render_diff_line(
            &diff.lines[index],
            &diff,
            &query,
            Some(index) == cursor,
            syntax.and_then(|syntax| syntax.spans(&diff.lines[index])),
        ));
        rows.push(Some(app.diff_offset() + position));
        let (note_lines, draft_pos) = notes(app, index);
        let base = lines.len();
        for note in note_lines {
            lines.push(note);
            rows.push(None);
        }
        if let Some((row, column)) = draft_pos {
            draft_end = Some((base + row, column));
        }
    }
    lines.truncate(height);
    rows.truncate(height);
    frame.render_widget(Paragraph::new(lines), content);
    app.set_diff_rows(rows);
    if let Some((row, column)) = draft_end
        && row < height
    {
        frame.set_cursor_position((
            content.x + (column as u16).min(content.width.saturating_sub(1)),
            content.y + row as u16,
        ));
    }

    if app.visible_len() > content.height as usize {
        let mut state = scroll_state(app.visible_len(), content.height, app.diff_offset());
        frame.render_stateful_widget(scrollbar(), scrollbar_area(inner), &mut state);
    }
}

/// Scrollbar state for `total` rows shown `height` at a time from `offset`.
///
/// ratatui reads `content_length` as the number of scroll positions and puts
/// the thumb at the end only when `position == content_length - 1`. The last
/// offset we can reach is `total - height`, so there are `total - height + 1`
/// positions; the viewport length keeps the thumb sized to the visible share.
fn scroll_state(total: usize, height: u16, offset: usize) -> ScrollbarState {
    let height = height as usize;
    ScrollbarState::new(total.saturating_sub(height) + 1)
        .viewport_content_length(height)
        .position(offset)
}

fn scrollbar() -> Scrollbar<'static> {
    Scrollbar::new(ScrollbarOrientation::VerticalRight)
        .begin_symbol(None)
        .end_symbol(None)
        .track_style(Style::new().fg(BORDER))
        .thumb_style(theme::muted())
}

/// The area for content, with the rightmost column reserved for the scrollbar.
fn content_area(inner: Rect) -> Rect {
    Rect {
        width: inner.width.saturating_sub(SCROLLBAR),
        ..inner
    }
}

/// The one column wide strip the scrollbar is drawn into.
fn scrollbar_area(inner: Rect) -> Rect {
    let width = SCROLLBAR.min(inner.width);
    Rect {
        x: inner.x + inner.width.saturating_sub(width),
        width,
        ..inner
    }
}

/// A pane's frame. Focus shows in the border colour and a bold title, not a
/// fill, so every pane keeps the same canvas behind it.
fn panel(title: Line<'static>, focused: bool, position: &str) -> Block<'static> {
    let (border, title_style) = if focused {
        (CYAN, Style::new().fg(CYAN).add_modifier(Modifier::BOLD))
    } else {
        (BORDER, theme::muted())
    };
    Block::bordered()
        .title(title.patch_style(title_style))
        .border_style(Style::new().fg(border))
        .title_bottom(
            Line::from(Span::styled(position.to_string(), theme::number())).right_aligned(),
        )
}

/// A comment as rows under its diff line: a bar in the gutter, then the text
/// wrapped to the pane. A draft is marked as such and always gets a row, even
/// while empty, for the cursor to sit on.
///
/// The second value, when `cursor` is given, is where that char index sits
/// in the wrapped rows: its row from the first and its column in the pane,
/// prefix included, so the terminal cursor can be placed there.
fn comment_rows(
    text: &str,
    indent: usize,
    width: usize,
    draft: bool,
    cursor: Option<usize>,
) -> (Vec<Line<'static>>, Option<(usize, usize)>) {
    let cursor = cursor.map(|index| index.min(text.chars().count()));
    let lead = if draft { "▌ ✎ " } else { "▌ " };
    let prefix = format!("{}{lead}", " ".repeat(indent));
    let prefix_width = Line::raw(prefix.as_str()).width();
    // On a pane too narrow for the indent, give up the indent, not the text.
    let (prefix, prefix_width) = if prefix_width + 8 > width {
        (lead.to_string(), Line::raw(lead).width())
    } else {
        (prefix, prefix_width)
    };
    let available = width.saturating_sub(prefix_width).max(1);

    let mut wrapped = vec![String::new()];
    let mut used = 0;
    let mut cursor_pos = None;
    for (index, ch) in text.chars().enumerate() {
        let w = Span::raw(ch.to_string()).width();
        if used + w > available && used > 0 {
            wrapped.push(String::new());
            used = 0;
        }
        if cursor == Some(index) {
            cursor_pos = Some((wrapped.len() - 1, prefix_width + used));
        }
        wrapped.last_mut().unwrap().push(ch);
        used += w;
    }
    if cursor == Some(text.chars().count()) {
        // Past the last char, on whatever row it landed on.
        cursor_pos = Some((wrapped.len() - 1, prefix_width + used));
    }

    let (bar, body) = if draft {
        (Style::new().fg(theme::YELLOW), theme::text())
    } else {
        (
            Style::new().fg(CYAN),
            theme::text().add_modifier(Modifier::ITALIC),
        )
    };
    let blank = " ".repeat(prefix_width.saturating_sub(2));
    let rows = wrapped
        .into_iter()
        .enumerate()
        .map(|(row, chunk)| {
            let lead = if row == 0 {
                prefix.clone()
            } else {
                format!("{blank}▌ ")
            };
            Line::from(vec![Span::styled(lead, bar), Span::styled(chunk, body)])
                .style(Style::new().bg(ELEVATED))
        })
        .collect::<Vec<_>>();
    (rows, cursor_pos)
}

/// Build one rendered diff line: two line number gutters, a marker, and the
/// text with any search matches highlighted.
fn render_diff_line<'a>(
    line: &'a DiffLine,
    diff: &FileDiff,
    query: &str,
    cursor: bool,
    syntax: Option<&[std::ops::Range<usize>]>,
) -> Line<'a> {
    let base = match line.kind {
        LineKind::Addition => ADDED,
        LineKind::Deletion => REMOVED,
        LineKind::Context => CONTEXT,
        LineKind::HunkHeader => HUNK,
        LineKind::Meta | LineKind::NoNewline => META,
    };
    let dim = theme::number();

    // Lines without a number (headers, `@@`) get blank gutters so the text
    // still lines up with the numbered lines below them.
    let gutter = |number: Option<u64>, width: usize| {
        Span::styled(
            number.map_or_else(|| " ".repeat(width), |n| format!("{n:>width$}")),
            dim,
        )
    };
    let mut spans = vec![
        gutter(line.old_no, diff.old_width),
        Span::raw(" "),
        gutter(line.new_no, diff.new_width),
        Span::raw(" "),
    ];

    match line.kind {
        LineKind::HunkHeader => spans.push(Span::styled(
            line.text.clone(),
            Style::new().fg(HUNK).add_modifier(Modifier::BOLD),
        )),
        LineKind::NoNewline => spans.push(Span::styled(
            format!("\\ {}", line.text),
            Style::new().fg(META).add_modifier(Modifier::ITALIC),
        )),
        LineKind::Meta => spans.push(Span::styled(line.text.clone(), Style::new().fg(META))),
        _ => {
            spans.push(Span::styled(
                format!("{} ", line.kind.marker()),
                Style::new().fg(base),
            ));
            spans.extend(match syntax {
                Some(ranges) => syntax_highlight(&line.text, query, base, ranges),
                None => highlight(&line.text, query, base),
            });
        }
    }

    let mut text = Line::from(spans);
    if cursor {
        text = text.style(Style::new().bg(theme::SELECTION));
    }
    text
}

/// Split `text` on `query`, giving matching pieces a highlight style.
fn highlight<'a>(text: &'a str, query: &str, base: Color) -> Vec<Span<'a>> {
    if query.is_empty() {
        return vec![Span::styled(text, Style::new().fg(base))];
    }
    // Lowercasing can change a character's length in bytes (`İ` grows, the
    // Kelvin sign shrinks), so offsets into the lowercased text are mapped
    // back to the character in `text` they came from before slicing.
    let needle = query.to_lowercase();
    let mut haystack = String::with_capacity(text.len());
    // For each byte of `haystack`: the byte range of its source character.
    let mut source: Vec<(usize, usize)> = Vec::with_capacity(text.len());
    for (index, character) in text.char_indices() {
        let end = index + character.len_utf8();
        for lower in character.to_lowercase() {
            haystack.push(lower);
            source.resize(haystack.len(), (index, end));
        }
    }

    let mut spans = Vec::new();
    let mut start = 0; // in `text`
    let mut from = 0; // in `haystack`
    while let Some(offset) = haystack[from..].find(&needle) {
        let found = from + offset;
        let found_end = found + needle.len();
        let index = source[found].0;
        let end = source[found_end - 1].1;
        from = found_end;
        if index < start {
            // Starts inside a character already highlighted.
            continue;
        }
        if index > start {
            spans.push(Span::styled(&text[start..index], Style::new().fg(base)));
        }
        spans.push(Span::styled(&text[index..end], theme::search_match()));
        start = end;
    }
    if start < text.len() {
        spans.push(Span::styled(&text[start..], Style::new().fg(base)));
    }
    spans
}

/// Apply token styling after finding matches across the entire source line.
fn syntax_highlight<'a>(
    text: &'a str,
    query: &str,
    base: Color,
    ranges: &[std::ops::Range<usize>],
) -> Vec<Span<'a>> {
    let mut styled = Vec::new();
    let mut ranges = ranges.iter().peekable();
    let mut offset = 0;
    for span in highlight(text, query, CONTEXT) {
        let end = offset + span.content.len();
        if span.style == theme::search_match() {
            styled.push(span);
            offset = end;
            continue;
        }
        while offset < end {
            while ranges.peek().is_some_and(|range| range.end <= offset) {
                ranges.next();
            }
            let (next, style) = match ranges.peek() {
                Some(range) if range.start <= offset => {
                    (range.end.min(end), Style::new().fg(base).bold())
                }
                Some(range) => (range.start.min(end), Style::new().fg(CONTEXT)),
                None => (end, Style::new().fg(CONTEXT)),
            };
            styled.push(Span::styled(&text[offset..next], style));
            offset = next;
        }
    }
    styled
}

/// Colour for the single letter status shown with a file.
pub(crate) fn status_style(status: FileStatus) -> Style {
    let color = match status {
        FileStatus::Added => ADDED,
        FileStatus::Modified => theme::YELLOW,
        FileStatus::Deleted => REMOVED,
        FileStatus::Renamed | FileStatus::Copied => CYAN,
        FileStatus::TypeChanged | FileStatus::Unmerged => theme::ORANGE,
        FileStatus::Unknown => MUTED,
    };
    Style::new().fg(color).bold()
}

fn draw_help(frame: &mut Frame, area: Rect) {
    let width = area.width.clamp(20, 60);
    // Leave the header and footer rows visible around the popup, and use as
    // much height as the content needs rather than a fixed cap.
    let height = area.height.saturating_sub(2).max(1);
    let popup = Rect {
        x: area.x + area.width.saturating_sub(width) / 2,
        y: area.y + area.height.saturating_sub(height) / 2,
        width,
        height,
    };

    let lines: Vec<Line> = vec![
        Line::from(""),
        section("Steps"),
        key("a", "split the diff with the model"),
        key("A", "split again, ignoring the cached split"),
        key(
            "Enter",
            "comment on a line, or edit its comment; save empty to delete",
        ),
        key("S", "pick a step from a list"),
        key("  j/k NG Enter Esc", "move, step N, pick, cancel"),
        key("]s / [s", "next / previous step"),
        key("x", "show all files, or one step's"),
        key("s", "show / hide the summary pane"),
        key("F", "draw / show the diff's data flow"),
        key("  j/k Enter y r", "edge, jump to it, copy Mermaid, redraw"),
        Line::from(""),
        section("Navigation"),
        key("j / k, 10j", "down / up, by a count"),
        key("h / l", "focus left / right"),
        key("Tab / Shift-Tab", "cycle panes"),
        key("Ctrl-d / Ctrl-u", "half page down / up"),
        key("Ctrl-f / Ctrl-b", "full page down / up"),
        key("gg / G, 100G", "top / bottom, line or item N"),
        Line::from(""),
        section("Diff"),
        key("]c / [c", "next / previous hunk"),
        key("v", "toggle Unified / Syntax diff"),
        key("zc / zo", "fold / unfold hunk"),
        key("zM / zR", "fold all / unfold all"),
        key("/ then n / N", "search, next / previous match"),
        Line::from(""),
        section("General"),
        key("?", "toggle this help"),
        key("q / Ctrl-c", "quit"),
        Line::from(""),
        Line::from(" press q, ? or esc to close ").style(theme::muted()),
    ];

    frame.render_widget(Clear, popup);
    frame.render_widget(
        Paragraph::new(lines)
            .block(
                Block::bordered()
                    .title(Line::styled(" diffreview ", theme::section()))
                    .border_style(Style::new().fg(CYAN))
                    .style(theme::text().bg(ELEVATED)),
            )
            .wrap(Wrap { trim: true }),
        popup,
    );
}

/// The data-flow overlay: the model's one-line summary, the drawing with the
/// selected edge lit, and the list of every edge.
fn draw_graph(frame: &mut Frame, area: Rect, app: &mut App) {
    let popup = Rect {
        x: area.x + 2.min(area.width / 8),
        y: area.y + 1.min(area.height / 8),
        width: area.width.saturating_sub(2 * 2.min(area.width / 8)),
        height: area.height.saturating_sub(2 * 1.min(area.height / 8)),
    };
    let block = Block::bordered()
        .title(Line::styled(" Data flow ", theme::section()))
        .border_style(Style::new().fg(CYAN))
        .style(theme::text().bg(ELEVATED))
        .title_bottom(
            Line::from(Span::styled(
                " j/k edge · enter jump · d/u scroll · gg/G top/end · h/l pan · y mermaid · r redraw · esc close ",
                theme::muted(),
            ))
            .right_aligned(),
        );
    let inner = block.inner(popup);
    let width = inner.width as usize;

    let mut lines: Vec<Line> = Vec::new();
    let mut list_start = 0;
    match (app.graph(), app.graph_state()) {
        (_, AnalysisState::Running) => {
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                " ⋯ drawing the data flow with the model   esc to cancel · q to hide ",
                Style::new().fg(CYAN),
            )));
        }
        (_, AnalysisState::Failed(message)) => {
            lines.push(Line::from(""));
            for row in wrap_words(&format!("✗ {message}"), width.saturating_sub(2)) {
                lines.push(Line::from(Span::styled(format!(" {row}"), theme::error())));
            }
            lines.push(Line::from(""));
            lines.push(Line::from(" press r to try again ").style(theme::muted()));
        }
        (Some(graph), AnalysisState::Idle) => {
            let selected = app.graph_edge();
            for row in wrap_words(&graph.flow.summary, width.saturating_sub(2)) {
                lines.push(Line::from(format!(" {row}")));
            }
            lines.push(Line::from(""));
            for runs in graph.drawing.rows(Some(selected)) {
                let mut spans = vec![Span::raw(" ")];
                spans.extend(runs.into_iter().map(|(text, lit)| {
                    Span::styled(
                        text,
                        if lit {
                            theme::warning().bold()
                        } else {
                            Style::new().fg(CONTEXT)
                        },
                    )
                }));
                lines.push(Line::from(spans));
            }
            lines.push(Line::from(""));
            lines.push(Line::from(vec![
                Span::raw(" "),
                section("Edges").spans[0].clone(),
            ]));
            list_start = lines.len();
            for edge in 0..graph.flow.edges.len() {
                let text = format!(" {}", graph.edge_line(edge));
                lines.push(if edge == selected {
                    Line::from(Span::styled(
                        text,
                        theme::selected().fg(theme::GREEN).bold(),
                    ))
                } else {
                    Line::from(text)
                });
            }
        }
        (None, AnalysisState::Idle) => {
            lines.push(Line::from(" no graph yet: press r to draw one ").style(theme::muted()));
        }
    }

    let columns = lines.iter().map(Line::width).max().unwrap_or(0);
    app.set_graph_view(GraphView {
        height: inner.height as usize,
        width,
        list_start,
        rows: lines.len(),
        columns,
    });
    let (row, column) = app.graph_scroll();
    frame.render_widget(Clear, popup);
    frame.render_widget(
        Paragraph::new(lines).block(block).scroll((
            row.min(u16::MAX as usize) as u16,
            column.min(u16::MAX as usize) as u16,
        )),
        popup,
    );
}

/// Break text into lines of at most `width` characters at spaces; a word
/// longer than the width gets a line of its own.
fn wrap_words(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut rows: Vec<String> = Vec::new();
    let mut current = String::new();
    for word in text.split_whitespace() {
        let needed =
            current.chars().count() + usize::from(!current.is_empty()) + word.chars().count();
        if !current.is_empty() && needed > width {
            rows.push(std::mem::take(&mut current));
        }
        if !current.is_empty() {
            current.push(' ');
        }
        current.push_str(word);
    }
    if !current.is_empty() {
        rows.push(current);
    }
    rows
}

fn section(title: &str) -> Line<'static> {
    Line::from(Span::styled(title.to_string(), theme::section()))
}

fn key(keys: &str, description: &str) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("  {keys:<20}"), theme::key()),
        Span::styled(description.to_string(), theme::text()),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn highlighted(text: &str, query: &str) -> Vec<String> {
        highlight(text, query, TEXT)
            .into_iter()
            .filter(|span| span.style.bg == Some(theme::YELLOW))
            .map(|span| span.content.into_owned())
            .collect()
    }

    #[test]
    fn syntax_emphasis_preserves_search_across_token_boundaries() {
        let spans = syntax_highlight("a=2; next", "=2", ADDED, &[2..3, 5..9]);
        let rebuilt: String = spans.iter().map(|span| span.content.as_ref()).collect();
        assert_eq!(rebuilt, "a=2; next");
        assert_eq!(
            spans.iter().find(|s| s.content == "=2").unwrap().style,
            theme::search_match()
        );
        assert_eq!(
            spans.iter().find(|s| s.content == "next").unwrap().style.fg,
            Some(ADDED)
        );
        assert_eq!(
            spans.iter().find(|s| s.content == "a").unwrap().style.fg,
            Some(CONTEXT)
        );
    }

    #[test]
    fn highlight_is_case_insensitive() {
        assert_eq!(highlighted("Foo foo FOO", "foo"), vec!["Foo", "foo", "FOO"]);
        assert_eq!(highlighted("nothing here", "zzz"), Vec::<String>::new());
    }

    #[test]
    fn highlight_survives_case_changes_that_resize_characters() {
        // `İ` lowercases to two characters (3 bytes from 2); `K` (Kelvin)
        // lowercases to a plain `k` (1 byte from 3).
        assert_eq!(highlighted("İx", "x"), vec!["x"]);
        assert_eq!(highlighted("aİb", "i"), vec!["İ"]);
        assert_eq!(highlighted("\u{212A}ey", "key"), vec!["\u{212A}ey"]);
        let spans = highlight("İxİx", "x", TEXT);
        let rebuilt: String = spans.iter().map(|span| span.content.as_ref()).collect();
        assert_eq!(rebuilt, "İxİx");
    }

    #[test]
    fn draft_cursor_position_follows_wrapping() {
        // Indent 0, so the draft prefix "▌ ✎ " is four columns wide and a
        // ten-column pane wraps the text every six chars.
        let pos = |text: &str, cursor: usize| comment_rows(text, 0, 10, true, Some(cursor)).1;
        assert_eq!(pos("", 0), Some((0, 4)));
        assert_eq!(pos("abcdefgh", 0), Some((0, 4)));
        assert_eq!(pos("abcdefgh", 3), Some((0, 7)));
        // The first char of a wrapped row sits at its prefix, not at the
        // end of the previous row.
        assert_eq!(pos("abcdefgh", 6), Some((1, 4)));
        assert_eq!(pos("abcdefgh", 8), Some((1, 6)));
        // A wide char counts for two columns.
        assert_eq!(pos("a中b", 2), Some((0, 7)));
        // Past the end clamps to the end.
        assert_eq!(pos("ab", 99), Some((0, 6)));
    }

    #[test]
    fn the_summary_takes_a_quarter_of_its_column() {
        for column in [12u16, 16, 24, 28, 40, 60, 120] {
            assert_eq!(summary_height(column), column / 4, "column {column}");
        }
    }

    #[test]
    fn a_short_column_floors_the_summary_then_yields_to_the_diff() {
        // Three rows is a border plus one line of notes.
        assert_eq!(summary_height(10), 3);
        assert_eq!(summary_height(6), 3);
        // Once the column is too short for the diff to keep three rows, the
        // summary gives up its floor and then its place entirely.
        assert_eq!(summary_height(4), 1);
        assert_eq!(summary_height(3), 0);
        // The diff always keeps whatever is left, and never a negative share.
        for column in 0u16..=80 {
            assert!(summary_height(column) <= column, "column {column}");
        }
    }
}
