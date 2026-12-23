//! Application state and input handling.

use std::collections::HashMap;
use std::io;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread;
use std::time::Duration;

use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use ratatui::layout::Alignment;
use ratatui::style::Style;
use ratatui::text::{Line, Span, Text};

use ratatui::widgets::{Cell, Row, TableState};
use tokio::runtime::Runtime;
use tokio::task::JoinHandle;

use crate::ai::{self, Config};
use crate::annotation::{self, Anchor, Comment};
use crate::cache::Cache;
use crate::diff::FileDiff;
use crate::forgejo;
use crate::git::{self, FileEntry, Review};
use crate::graph::Graph;
use crate::split::{FilePatch, Step, Verification};
use crate::syntax::{self, Syntax};
use crate::theme;
use crate::ui;

/// Stands in for "this diff is not scoped to a step".
const WHOLE: usize = usize::MAX;

/// Which pane key presses are directed at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pane {
    Files,
    Summary,
    Diff,
}

/// Panes in the order `Tab` cycles through them.
const PANES: [Pane; 3] = [Pane::Files, Pane::Summary, Pane::Diff];

/// A partially typed two key vim motion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pending {
    /// `g` was pressed, waiting for a second `g`.
    G,
    /// `z` was pressed, waiting for a fold command.
    Z,
    /// `]` or `[` was pressed, waiting for `c` or `s`.
    Bracket(char),
}

/// A diff that finished loading on a worker thread.
struct Loaded {
    key: (usize, usize),
    result: Result<FileDiff, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SyntaxKey {
    file: usize,
    old: String,
    new: String,
}

type SyntaxResult = (SyntaxKey, Result<Syntax, &'static str>);

/// What a finished analysis hands back: the split, and the patches it was cut
/// from, so the panes can slice sub-diffs out of them.
struct Job {
    analysis: ai::Analysis,
    patches: Arc<Vec<FilePatch>>,
    /// The split was made earlier and loaded from the cache.
    cached: bool,
}

/// The graph overlay's geometry, as the renderer last laid it out.
#[derive(Debug, Clone, Copy, Default)]
pub struct GraphView {
    /// Inner rows and columns of the overlay.
    pub height: usize,
    pub width: usize,
    /// The row the edge list starts on, within the content.
    pub list_start: usize,
    /// The content's full size.
    pub rows: usize,
    pub columns: usize,
}

/// Where analysis stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnalysisState {
    Idle,
    Running,
    Failed(String),
}

/// Incremental search state for the diff pane.
#[derive(Debug, Default)]
pub struct Search {
    /// True while the prompt at the bottom of the screen is being edited.
    pub active: bool,
    pub query: String,
    /// Indices into the current file's diff lines.
    pub matches: Vec<usize>,
}

impl Search {
    pub fn is_empty(&self) -> bool {
        self.query.is_empty()
    }
}

/// Lines one wheel notch scrolls the diff or the summary.
const SCROLL_LINES: isize = 3;

/// What a worker thread should do with one saved comment.
enum Sync {
    /// Post a new inline comment to the pull request.
    Post {
        path: String,
        body: String,
        old_position: Option<u64>,
        new_position: Option<u64>,
    },
    /// Replace the text of a comment the pull request already holds.
    Edit {
        remote: forgejo::Remote,
        body: String,
    },
    /// Remove a comment from the pull request.
    Delete { remote: forgejo::Remote },
}

/// Which way a saved comment moved.
#[derive(Clone, Copy, PartialEq)]
enum PushOp {
    Post,
    Edit,
    Delete,
}

/// A comment sync that finished on a worker thread, correlated back to the
/// comment by its anchor (comments are keyed by anchor, so indices shift).
struct Push {
    anchor: Anchor,
    op: PushOp,
    /// The posted comment's home for `Post`/`Edit`; nothing for `Delete`.
    result: Result<Option<forgejo::Remote>, String>,
}

pub struct App {
    review: Review,
    files: Vec<FileEntry>,
    pub added: u64,
    pub removed: u64,

    focus: Pane,
    /// The file indices shown in the list pane, in display order.
    displayed: Vec<usize>,
    /// Index into `displayed`.
    selected: usize,
    table_state: TableState,
    steps_state: TableState,

    /// The split, once a model has produced one.
    steps: Vec<Step>,
    selected_step: usize,
    /// What the change as a whole is for.
    summary: String,
    verification: Option<Verification>,
    /// Show only the selected step's files, rather than every file.
    step_filter: bool,
    show_summary: bool,

    /// Every file's patch, split into hunks, when analysis has run.
    patches: Option<Arc<Vec<FilePatch>>>,
    /// For each file in `files`, the index of its patch in `patches`.
    patch_of: Vec<Option<usize>>,
    /// For each patch in `patches`, the index of its file in `files`.
    file_of: Vec<Option<usize>>,
    /// How far the split and the file list disagree, as `(patches with no
    /// file, files with no patch)`. Both come from separate `git diff` runs,
    /// so the worktree can change in between.
    drift: (usize, usize),

    ai: Config,
    ai_enabled: bool,
    runtime: Arc<Runtime>,
    job: Option<JoinHandle<()>>,
    analysis_rx: Option<Receiver<Result<Job, String>>>,
    analysis_state: AnalysisState,

    /// The data-flow graph, once the model has drawn one.
    graph: Option<Graph>,
    graph_state: AnalysisState,
    graph_job: Option<JoinHandle<()>>,
    graph_rx: Option<Receiver<Result<(Graph, bool), String>>>,
    /// The graph overlay is showing.
    graph_open: bool,
    /// The selected edge, highlighted in the drawing and the list.
    graph_edge: usize,
    /// The overlay's scroll position, as `(row, column)`.
    graph_scroll: (usize, usize),
    /// Reported by the renderer: the overlay's inner height, the row the edge
    /// list starts on, and the content's size.
    graph_view: GraphView,
    graph_copy_pending: bool,
    /// After a jump from the graph, the file and `@@` header to put the
    /// cursor on once that file's diff is on screen.
    hunk_target: Option<(usize, String)>,

    /// Parsed diffs, keyed by `(step, file)`; [`WHOLE`] means the whole file.
    diffs: HashMap<(usize, usize), FileDiff>,
    /// The key whose diff is being fetched from git, if any.
    loading: Option<(usize, usize)>,
    receiver: Option<Receiver<Loaded>>,
    syntax_mode: bool,
    syntax_cache: Option<SyntaxResult>,
    syntax_rx: Option<Receiver<SyntaxResult>>,

    /// Indices into the current diff's lines, in render order (folds removed).
    visible: Vec<usize>,
    /// Index into `visible` of the line the cursor sits on.
    cursor: usize,
    /// Index into `visible` of the first rendered line.
    offset: usize,
    /// One flag per hunk: is it folded?
    folded: Vec<bool>,

    /// First visible line of the summary pane.
    summary_scroll: usize,
    /// The summary pane's inner height, reported by the renderer.
    summary_height: usize,
    /// Wrapped rows the summary's notes need, reported by the renderer.
    summary_rows: usize,

    search: Search,
    pending: Option<Pending>,
    /// A vim count typed before a motion, like the 10 in `10j`.
    count: Option<usize>,

    /// Viewport heights from the last frame, needed for paging.
    list_height: usize,
    diff_height: usize,

    /// The step picker popup is open. Moving in it selects steps as it
    /// goes; `steps_origin` is the step to go back to if it is cancelled.
    steps_open: bool,
    steps_origin: usize,

    help_open: bool,
    message: Option<String>,
    should_quit: bool,
    draft: Option<Comment>,
    /// Char index of the insertion point in the draft, in chars from its
    /// start. Typing, backspace and paste act here, not only at the end.
    draft_cursor: usize,
    /// The saved comment the draft is editing, hidden while it is.
    editing: Option<usize>,
    comments: Vec<Comment>,
    clipboard_pending: bool,
    /// The forgejo client when the review came from a pull request URL;
    /// saved comments are posted through it. `None` in git reviews.
    forgejo_client: Option<Arc<forgejo::Client>>,
    /// Comment syncs in flight: the channel they report through, kept alive
    /// while any is, and how many results have not arrived yet.
    push_tx: Option<Sender<Push>>,
    push_rx: Option<Receiver<Push>>,
    push_inflight: usize,
    /// What each screen row of the diff pane shows, as reported by the
    /// renderer: an index into `visible`, or `None` for a comment row.
    diff_rows: Vec<Option<usize>>,
}

impl App {
    pub fn new(review: Review, files: Vec<FileEntry>, ai: Config, runtime: Arc<Runtime>) -> Self {
        let (added, removed) = files
            .iter()
            .fold((0, 0), |(a, r), file| (a + file.added, r + file.removed));
        let displayed = (0..files.len()).collect();
        let mut app = Self {
            review,
            files,
            added,
            removed,
            focus: Pane::Files,
            displayed,
            selected: 0,
            table_state: TableState::default(),
            steps_state: TableState::default(),
            steps: Vec::new(),
            selected_step: 0,
            summary: String::new(),
            verification: None,
            step_filter: true,
            show_summary: true,
            patches: None,
            patch_of: Vec::new(),
            file_of: Vec::new(),
            drift: (0, 0),
            ai_enabled: true,
            ai,
            runtime,
            job: None,
            analysis_rx: None,
            analysis_state: AnalysisState::Idle,
            graph: None,
            graph_state: AnalysisState::Idle,
            graph_job: None,
            graph_rx: None,
            graph_open: false,
            graph_edge: 0,
            graph_scroll: (0, 0),
            graph_view: GraphView::default(),
            graph_copy_pending: false,
            hunk_target: None,
            diffs: HashMap::new(),
            loading: None,
            receiver: None,
            syntax_mode: false,
            syntax_cache: None,
            syntax_rx: None,
            visible: Vec::new(),
            cursor: 0,
            offset: 0,
            folded: Vec::new(),
            summary_scroll: 0,
            summary_height: 0,
            summary_rows: 0,
            search: Search::default(),
            pending: None,
            count: None,
            list_height: 0,
            diff_height: 0,
            steps_open: false,
            steps_origin: 0,
            help_open: false,
            message: None,
            should_quit: false,
            draft: None,
            draft_cursor: 0,
            editing: None,
            comments: Vec::new(),
            clipboard_pending: false,
            forgejo_client: None,
            push_tx: None,
            push_rx: None,
            push_inflight: 0,
            diff_rows: Vec::new(),
        };
        app.table_state.select(Some(0));
        app.ensure_diff();
        app
    }

    /// Turn the model off, as `--no-ai` does.
    pub fn disable_ai(&mut self) {
        self.ai_enabled = false;
    }

    /// Connect a forgejo pull request so saved comments are posted to it.
    pub fn attach_pull_request(&mut self, client: Arc<forgejo::Client>) {
        let pr = client.pr();
        let state = if client.has_token() {
            "comments are posted to the pull request"
        } else {
            "no token (--pr-token): comments stay local"
        };
        self.message = Some(format!(
            " reviewing {}#{} · {state} ",
            pr.web_url().split("/pulls/").next().unwrap_or(&pr.host),
            pr.index
        ));
        self.forgejo_client = Some(client);
    }

    /// Whether saving a comment posts it to the pull request under review.
    pub fn pr_pushes(&self) -> bool {
        self.forgejo_client
            .as_ref()
            .is_some_and(|client| client.has_token())
    }

    /// The event loop.
    pub fn run(&mut self, terminal: &mut DefaultTerminal, mouse: bool) -> io::Result<()> {
        while !self.should_quit {
            self.collect_loaded();
            self.collect_analysis();
            self.collect_graph();
            self.collect_pushes();
            self.update_syntax();
            let mut panes = None;
            terminal.draw(|frame| {
                panes = Some(ui::draw(frame, self));
            })?;
            // Poll often while something is in flight so the panes update the
            // moment it lands, and rarely otherwise.
            let busy = self.loading.is_some()
                || self.is_analyzing()
                || self.is_graphing()
                || self.push_inflight > 0
                || self.syntax_rx.is_some();
            let timeout = if busy {
                Duration::from_millis(10)
            } else {
                Duration::from_millis(250)
            };
            if event::poll(timeout)? {
                match event::read()? {
                    Event::Key(key) if key.kind == KeyEventKind::Press => self.handle_key(key),
                    Event::Paste(text) => self.handle_paste(&text),
                    Event::Mouse(event) if mouse => {
                        if let Some(panes) = &panes {
                            self.handle_mouse(event, panes);
                        }
                    }
                    _ => {}
                }
                if std::mem::take(&mut self.clipboard_pending) {
                    // An empty payload would only wipe the clipboard.
                    self.message = Some(if self.comments.is_empty() {
                        " deleted the comment; none left to copy ".into()
                    } else {
                        match annotation::copy(&self.comments, io::stdout().lock()) {
                            Ok(()) => " sent comments to clipboard (OSC 52) ".into(),
                            Err(error) => {
                                format!(" could not send comments to clipboard: {error} ")
                            }
                        }
                    });
                }
                if std::mem::take(&mut self.graph_copy_pending)
                    && let Some(graph) = &self.graph
                {
                    self.message = Some(
                        match annotation::copy_text(&graph.mermaid(), io::stdout().lock()) {
                            Ok(()) => {
                                " sent the graph to the clipboard as Mermaid (OSC 52) ".into()
                            }
                            Err(error) => {
                                format!(" could not send the graph to the clipboard: {error} ")
                            }
                        },
                    );
                }
            }
        }
        Ok(())
    }

    fn handle_mouse(&mut self, event: MouseEvent, panes: &ui::PaneAreas) {
        if self.help_open || self.graph_open || self.search.active || self.draft.is_some() {
            return;
        }
        if self.steps_open {
            self.handle_steps_mouse(event, panes);
            return;
        }
        let delta = match event.kind {
            MouseEventKind::ScrollDown => Some(1),
            MouseEventKind::ScrollUp => Some(-1),
            _ => None,
        };
        if let Some(delta) = delta {
            // The wheel moves whichever pane is under the pointer, by the
            // same motions as j/k: one item in a list, a few lines of text.
            match panes.pane_at(event.column, event.row) {
                Some(Pane::Files) => self.move_selection(delta),
                Some(Pane::Summary) => self.scroll_summary(delta * SCROLL_LINES),
                Some(Pane::Diff) => self.scroll_lines(delta * SCROLL_LINES),
                None => {}
            }
            return;
        }
        if event.kind != MouseEventKind::Down(MouseButton::Left) {
            return;
        }
        let Some(pane) = panes.pane_at(event.column, event.row) else {
            return;
        };
        self.focus = pane;
        self.pending = None;
        self.count = None;
        match pane {
            Pane::Files => {
                let content = panes.files_content();
                if content.contains((event.column, event.row).into()) {
                    let index = self.table_state.offset() + usize::from(event.row - content.y);
                    if index < self.displayed.len() {
                        self.select(index);
                    }
                }
                return;
            }
            Pane::Summary => return,
            Pane::Diff => {}
        }

        let content = panes.diff_content();
        if !content.contains((event.column, event.row).into()) {
            return;
        }
        // Comment rows sit between diff lines, so ask the renderer which
        // line, if any, is on the clicked row.
        let Some(&Some(index)) = self.diff_rows.get(usize::from(event.row - content.y)) else {
            return;
        };
        let Some(diff) = self.current_diff().filter(|diff| !diff.binary) else {
            return;
        };
        // Any row with a line on it, numbered or not (hunk headers too), is
        // somewhere the keyboard cursor can go, so a click puts it there.
        if index < self.visible.len() && self.visible[index] < diff.lines.len() {
            self.cursor = index;
        }
    }

    /// The mouse over the step picker: the wheel moves the selection, a
    /// click on a step picks it, and a click outside the popup cancels.
    fn handle_steps_mouse(&mut self, event: MouseEvent, panes: &ui::PaneAreas) {
        match event.kind {
            MouseEventKind::ScrollDown => self.move_step(1),
            MouseEventKind::ScrollUp => self.move_step(-1),
            MouseEventKind::Down(MouseButton::Left) => {
                let at = (event.column, event.row).into();
                if !panes.steps_popup().contains(at) {
                    self.cancel_steps();
                    return;
                }
                let content = panes.steps_content();
                if content.contains(at) {
                    let index = self.steps_state.offset() + usize::from(event.row - content.y);
                    if index < self.steps.len() {
                        self.select_step(index);
                        self.pick_step();
                    }
                }
            }
            _ => {}
        }
    }

    // ---------------------------------------------------------------- queries

    pub fn review_title(&self) -> &str {
        &self.review.title
    }

    pub fn review_detail(&self) -> Option<&str> {
        self.review.detail.as_deref()
    }

    pub fn added(&self) -> u64 {
        self.added
    }

    pub fn removed(&self) -> u64 {
        self.removed
    }

    /// The file the cursor is on, as an index into the whole file list.
    pub fn selected_file_index(&self) -> Option<usize> {
        self.displayed.get(self.selected).copied()
    }

    pub fn selected_file(&self) -> Option<&FileEntry> {
        self.files.get(self.selected_file_index()?)
    }

    pub fn file_count(&self) -> usize {
        self.files.len()
    }

    pub fn listed_count(&self) -> usize {
        self.displayed.len()
    }

    /// The step whose files are listed, when the list is scoped to one.
    pub fn current_step(&self) -> Option<&Step> {
        self.steps.get(self.selected_step)
    }

    pub fn step_count(&self) -> usize {
        self.steps.len()
    }

    pub fn selected_step(&self) -> usize {
        self.selected_step
    }

    pub fn overall_summary(&self) -> &str {
        &self.summary
    }

    pub fn verification(&self) -> Option<&Verification> {
        self.verification.as_ref()
    }

    /// True when the file list is narrowed to the selected step.
    pub fn scoped(&self) -> bool {
        !self.steps.is_empty() && self.step_filter
    }

    pub fn show_summary(&self) -> bool {
        self.show_summary
    }

    /// Whether the summary pane is actually rendered: the toggle is on and
    /// there is a split to summarise. Mirrors the condition in `ui::draw`.
    fn summary_visible(&self) -> bool {
        self.show_summary && !self.steps.is_empty()
    }

    /// Panes that are not rendered right now, which focus has to skip.
    fn hidden_panes(&self) -> Vec<Pane> {
        let mut hidden = Vec::new();
        if !self.summary_visible() {
            hidden.push(Pane::Summary);
        }
        hidden
    }

    /// Whether the step picker popup is open.
    pub fn show_steps(&self) -> bool {
        self.steps_open
    }

    pub fn analysis_state(&self) -> &AnalysisState {
        &self.analysis_state
    }

    /// A transient note from the last key press, shown in the footer.
    pub fn message(&self) -> Option<&str> {
        self.message.as_deref()
    }

    pub fn is_analyzing(&self) -> bool {
        self.analysis_state == AnalysisState::Running
    }

    pub fn model_name(&self) -> &str {
        self.ai
            .model
            .as_deref()
            .unwrap_or("the server's default model")
    }

    /// False when `--no-ai` turned the model off.
    pub fn ai_enabled(&self) -> bool {
        self.ai_enabled
    }

    pub fn diff_mode_label(&self) -> String {
        if !self.syntax_mode {
            return "Unified".into();
        }
        match self.syntax_status() {
            Ok(Some(syntax)) if syntax.is_unchanged() => "Syntax · no syntax changes".into(),
            Ok(Some(_)) => "Syntax".into(),
            Ok(None) => "Syntax · loading".into(),
            Err(reason) => format!("Syntax → Unified ({reason})"),
        }
    }

    pub fn syntax_overlay(&self) -> Option<&Syntax> {
        if self.syntax_mode {
            self.syntax_status().ok().flatten()
        } else {
            None
        }
    }

    fn syntax_ids(&self) -> Result<Option<(&str, &str)>, &'static str> {
        let file = self.selected_file().ok_or("no file")?;
        if !git::has_blob_snapshots(&self.review) {
            return Err("no local blob snapshots");
        }
        if file.binary {
            return Err("unsupported file");
        }
        let Some(diff) = self.current_diff() else {
            return Ok(None);
        };
        let mut ids = None;
        let mut added = false;
        let mut deleted = false;
        for row in diff
            .lines
            .iter()
            .take_while(|row| row.kind == crate::diff::LineKind::Meta)
        {
            let text = &row.text;
            added |= text.starts_with("new file mode ");
            deleted |= text.starts_with("deleted file mode ");
            if let Some((_, mode)) = text.split_once("mode ")
                && [
                    "old mode ",
                    "new mode ",
                    "new file mode ",
                    "deleted file mode ",
                ]
                .iter()
                .any(|prefix| text.starts_with(prefix))
                && !git::is_regular_mode(mode)
            {
                return Err("not a regular file");
            }
            if text.starts_with("index ") {
                ids = git::patch_blob_ids(text);
            }
        }
        let (old, new) = ids.ok_or("no source blobs")?;
        let zero = |id: &str| id.bytes().all(|b| b == b'0');
        if zero(old) != added || zero(new) != deleted {
            return Err("unexpected source blob IDs");
        }
        Ok(Some((old, new)))
    }

    fn syntax_status(&self) -> Result<Option<&Syntax>, &'static str> {
        let Some((old, new)) = self.syntax_ids()? else {
            return Ok(None);
        };
        if let Some((key, result)) = &self.syntax_cache
            && self.selected_file_index() == Some(key.file)
            && key.old == old
            && key.new == new
        {
            return result.as_ref().map(Some).map_err(|reason| *reason);
        }
        Ok(None)
    }

    fn update_syntax(&mut self) {
        use std::sync::mpsc::TryRecvError;
        if let Some(rx) = &self.syntax_rx {
            match rx.try_recv() {
                Ok(result) => self.syntax_cache = Some(result),
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => {}
            }
            self.syntax_rx = None;
        }
        if !self.syntax_mode || !matches!(self.syntax_status(), Ok(None)) {
            return;
        }
        let (Some(file), Ok(Some((old, new)))) = (self.selected_file_index(), self.syntax_ids())
        else {
            return;
        };
        let key = SyntaxKey {
            file,
            old: old.into(),
            new: new.into(),
        };
        let path = self.files[file].path.clone();
        let (tx, rx) = channel();
        self.syntax_rx = Some(rx);
        thread::spawn(move || {
            // Don't respawn indefinitely if a dependency panics for this file.
            let result = std::panic::catch_unwind(|| {
                let old = git::read_blob(&key.old, syntax::BYTE_LIMIT)?;
                let new = git::read_blob(&key.new, syntax::BYTE_LIMIT)?;
                syntax::compare(&path, &old, &new)
            })
            .unwrap_or(Err("syntax engine failed"));
            let _ = tx.send((key, result));
        });
    }

    pub fn current_diff(&self) -> Option<&FileDiff> {
        let (step, file) = self.diff_key();
        self.diffs.get(&(step, file))
    }

    pub fn is_loading(&self) -> bool {
        self.loading.is_some()
    }

    pub fn show_help(&self) -> bool {
        self.help_open
    }

    pub fn draft(&self) -> Option<&Comment> {
        self.draft.as_ref()
    }

    /// Char index of the insertion point in the draft.
    pub fn draft_cursor(&self) -> usize {
        self.draft_cursor
    }

    /// Every saved comment, in the order they were made.
    pub fn comments(&self) -> &[Comment] {
        &self.comments
    }

    /// The saved comments on a line of the current diff, oldest first.
    pub fn comments_at(&self, line: usize) -> Vec<&str> {
        let anchor = self
            .selected_file()
            .and_then(|file| Anchor::for_line(file, self.current_diff()?.lines.get(line)?));
        let Some(anchor) = anchor else {
            return Vec::new();
        };
        self.comments
            .iter()
            .enumerate()
            .filter(|&(index, comment)| comment.anchor == anchor && Some(index) != self.editing)
            .map(|(_, comment)| comment.text.as_str())
            .collect()
    }

    fn start_annotation(&mut self) {
        let target = self.selected_file().and_then(|file| {
            let row = self.current_diff()?.lines.get(self.cursor_line()?)?;
            Some((Anchor::for_line(file, row)?, annotation::quote(row)))
        });
        if let Some((anchor, quote)) = target {
            // A line holds one comment: commenting again edits it.
            self.editing = self
                .comments
                .iter()
                .position(|comment| comment.anchor == anchor);
            let text = self
                .editing
                .map(|index| self.comments[index].text.clone())
                .unwrap_or_default();
            // Start at the end, as typing used to always append there.
            self.draft_cursor = text.chars().count();
            self.draft = Some(Comment {
                anchor,
                text,
                quote,
                remote: None,
            });
        } else {
            self.message = Some(" move to a numbered line to comment ".into());
        }
    }

    fn handle_annotation_key(&mut self, key: KeyEvent) {
        let Some(draft) = self.draft.as_mut() else {
            return;
        };
        // Byte offset of a char index in `text`, or its end past the last.
        let byte_index = |text: &str, char_index: usize| -> usize {
            text.char_indices()
                .nth(char_index)
                .map_or(text.len(), |(byte, _)| byte)
        };
        match key.code {
            KeyCode::Esc => {
                self.draft = None;
                self.draft_cursor = 0;
                self.editing = None;
            }
            KeyCode::Enter => {
                let empty = draft.text.trim().is_empty();
                // The file and anchor the draft sits on, for posting to a
                // pull request; `None` when the cursor is not on a line.
                let context = self.annotation_context();
                match self.editing.take() {
                    // Emptying a saved comment deletes it, remotely too.
                    Some(index) if empty => {
                        let removed = self.comments.remove(index);
                        self.draft = None;
                        if let (Some(remote), Some((_, anchor))) =
                            (removed.remote, context.as_ref())
                        {
                            self.schedule_push(anchor, PushOp::Delete, String::new(), Some(remote));
                        }
                    }
                    Some(index) => {
                        let mut saved = self.draft.take().unwrap();
                        // Keep the post state: an edit updates the comment on
                        // the pull request; one that never posted posts now.
                        saved.remote = self.comments[index].remote;
                        let (op, remote) = match saved.remote {
                            Some(remote) => (PushOp::Edit, Some(remote)),
                            None => (PushOp::Post, None),
                        };
                        let body = saved.text.trim().to_string();
                        self.comments[index] = saved;
                        if let Some((_, anchor)) = &context {
                            self.schedule_push(anchor, op, body, remote);
                        }
                    }
                    // An empty new comment is nothing to save; keep typing.
                    None if empty => return,
                    None => {
                        let saved = self.draft.take().unwrap();
                        let body = saved.text.trim().to_string();
                        self.comments.push(saved);
                        if let Some((_, anchor)) = &context {
                            self.schedule_push(anchor, PushOp::Post, body, None);
                        }
                    }
                }
                self.draft_cursor = 0;
                self.clipboard_pending = true;
            }
            KeyCode::Left => {
                self.draft_cursor = self.draft_cursor.saturating_sub(1);
            }
            KeyCode::Right => {
                if self.draft_cursor < draft.text.chars().count() {
                    self.draft_cursor += 1;
                }
            }
            KeyCode::Home => {
                self.draft_cursor = 0;
            }
            KeyCode::End => {
                self.draft_cursor = draft.text.chars().count();
            }
            KeyCode::Backspace => {
                if self.draft_cursor > 0 {
                    let start = byte_index(&draft.text, self.draft_cursor - 1);
                    let end = byte_index(&draft.text, self.draft_cursor);
                    draft.text.drain(start..end);
                    self.draft_cursor -= 1;
                }
            }
            KeyCode::Delete => {
                if self.draft_cursor < draft.text.chars().count() {
                    let start = byte_index(&draft.text, self.draft_cursor);
                    let end = byte_index(&draft.text, self.draft_cursor + 1);
                    draft.text.drain(start..end);
                }
            }
            KeyCode::Char(c)
                if !c.is_control()
                    && !key.modifiers.intersects(
                        KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER,
                    ) =>
            {
                let at = byte_index(&draft.text, self.draft_cursor);
                draft.text.insert(at, c);
                self.draft_cursor += 1;
            }
            _ => {}
        }
    }

    /// The selected file and the anchor of the cursor's line, when both exist.
    fn annotation_context(&self) -> Option<(FileEntry, Anchor)> {
        let file = self.selected_file()?.clone();
        let row = self.current_diff()?.lines.get(self.cursor_line()?)?;
        let anchor = Anchor::for_line(&file, row)?;
        Some((file, anchor))
    }

    /// The channel comment syncs report through, created on first use.
    fn push_sender(&mut self) -> Sender<Push> {
        if self.push_tx.is_none() {
            let (sender, receiver) = channel();
            self.push_tx = Some(sender.clone());
            self.push_rx = Some(receiver);
        }
        self.push_tx
            .clone()
            .expect("the push channel was just created")
    }

    /// Send one saved comment's sync to a worker thread. In git reviews there
    /// is no client, so nothing happens and comments stay local, as before.
    fn schedule_push(
        &mut self,
        anchor: &Anchor,
        op: PushOp,
        body: String,
        existing: Option<forgejo::Remote>,
    ) {
        let Some(client) = self.forgejo_client.clone() else {
            return;
        };
        if !client.has_token() {
            if op != PushOp::Delete {
                self.message = Some(
                    " no forgejo token (--pr-token or [forgejo] token): comment stays local "
                        .into(),
                );
            }
            return;
        }
        let sync = match (op, existing) {
            (PushOp::Delete, Some(remote)) => Sync::Delete { remote },
            // An edit only changes the text; the comment is already anchored.
            (PushOp::Edit, Some(remote)) => Sync::Edit { remote, body },
            _ => {
                // Only lines in the fetched patch can hold a comment. The
                // API's path is the file's own path, not the anchor's: an
                // old-side anchor of a rename still comments on the new path.
                let Some(file) = self.selected_file() else {
                    return;
                };
                let path = file.path.to_string_lossy().into_owned();
                let Some(patch) = self.review.pull_request_patch(&path) else {
                    self.message =
                        Some(" the pull request's diff has no patch for this file ".into());
                    return;
                };
                let new_side = anchor.side() == "new";
                let line = anchor.line();
                if !forgejo::patch_contains_line(patch, new_side, line) {
                    self.message = Some(format!(
                        " could not anchor {} in the pull request's diff; the comment stays local ",
                        anchor.label()
                    ));
                    return;
                }
                let (old_position, new_position) = if new_side {
                    (None, Some(line))
                } else {
                    (Some(line), None)
                };
                Sync::Post {
                    path,
                    body,
                    old_position,
                    new_position,
                }
            }
        };
        let anchor = anchor.clone();
        let sender = self.push_sender();
        self.push_inflight += 1;
        thread::spawn(move || {
            let result = match sync {
                Sync::Post {
                    path,
                    body,
                    old_position,
                    new_position,
                } => client
                    .post_comment(&path, &body, old_position, new_position)
                    .map(Some),
                Sync::Edit { remote, body } => client
                    .edit_comment(remote.comment, &body)
                    .map(|()| Some(remote)),
                Sync::Delete { remote } => client.delete_comment(remote).map(|()| None),
            };
            // Error strings never carry the token: they come from the API's
            // own messages or ureq's transport descriptions.
            let result = result.map_err(|error| error.to_string());
            let _ = sender.send(Push { anchor, op, result });
        });
    }

    /// Apply the comment syncs that finished on worker threads.
    fn collect_pushes(&mut self) {
        let Some(receiver) = self.push_rx.take() else {
            return;
        };
        let mut pushed = Vec::new();
        while let Ok(push) = receiver.try_recv() {
            pushed.push(push);
        }
        if pushed.is_empty() {
            // Still in flight: keep the channel so the next frame checks again.
            self.push_rx = Some(receiver);
            return;
        }
        self.push_inflight = self.push_inflight.saturating_sub(pushed.len());
        let pull = self
            .forgejo_client
            .as_ref()
            .map(|client| format!(" #{}", client.pr().index));
        for push in pushed {
            match &push.result {
                Ok(Some(remote)) => {
                    // Record where the comment lives so a later save edits it.
                    if let Some(comment) = self
                        .comments
                        .iter_mut()
                        .find(|comment| comment.anchor == push.anchor)
                    {
                        comment.remote = Some(*remote);
                    }
                    let pull = pull.clone().unwrap_or_default();
                    self.message = Some(match push.op {
                        PushOp::Post => format!(" comment posted to the pull request{pull} "),
                        _ => format!(" comment updated on the pull request{pull} "),
                    });
                }
                Ok(None) => self.message = Some(" comment deleted from the pull request ".into()),
                Err(message) => {
                    self.message = Some(format!(" could not sync the comment: {message} "))
                }
            }
        }
        if self.push_inflight == 0 {
            // Nothing left in flight: let the channel close until the next one.
            self.push_tx = None;
        } else {
            // More results are coming on this same channel.
            self.push_rx = Some(receiver);
        }
    }

    fn handle_paste(&mut self, text: &str) {
        let text: String = text
            .replace("\r\n", "\n")
            .chars()
            .filter_map(|ch| match ch {
                '\n' | '\r' | '\t' => Some(' '),
                ch if !ch.is_control() => Some(ch),
                _ => None,
            })
            .collect();
        if let Some(draft) = self.draft.as_mut() {
            let at = draft
                .text
                .char_indices()
                .nth(self.draft_cursor)
                .map_or(draft.text.len(), |(byte, _)| byte);
            draft.text.insert_str(at, &text);
            self.draft_cursor += text.chars().count();
        } else if self.search.active {
            self.search.query.push_str(&text);
            self.refresh_matches();
        }
    }

    pub fn focus(&self) -> Pane {
        self.focus
    }

    pub fn focus_label(&self) -> &'static str {
        match self.focus {
            Pane::Files => "FILES",
            Pane::Summary => "SUMMARY",
            Pane::Diff => "DIFF",
        }
    }

    pub fn table_state_mut(&mut self) -> &mut TableState {
        &mut self.table_state
    }

    pub fn steps_state_mut(&mut self) -> &mut TableState {
        // Keep the selection in sync so the pane scrolls with the step.
        self.steps_state.select(Some(self.selected_step));
        &mut self.steps_state
    }

    pub fn list_offset(&self) -> usize {
        self.table_state.offset()
    }

    /// The count typed so far, shown until the motion that uses it.
    pub fn count(&self) -> Option<usize> {
        self.count
    }

    pub fn search_active(&self) -> bool {
        self.search.active
    }

    pub fn search_query(&self) -> &str {
        &self.search.query
    }

    pub fn search_matches(&self) -> usize {
        self.search.matches.len()
    }

    pub fn visible_len(&self) -> usize {
        self.visible.len()
    }

    pub fn diff_offset(&self) -> usize {
        self.offset
    }

    /// Scroll the diff pane further down, for the renderer to keep the cursor
    /// in view when comment rows take up some of the pane.
    pub fn set_diff_offset(&mut self, offset: usize) {
        self.offset = offset.min(self.cursor);
    }

    pub fn diff_cursor(&self) -> usize {
        self.cursor
    }

    /// Every diff line the pane can show, in order, folds applied.
    pub fn visible_lines(&self) -> &[usize] {
        &self.visible
    }

    pub fn set_diff_rows(&mut self, rows: Vec<Option<usize>>) {
        self.diff_rows = rows;
    }

    pub fn summary_scroll(&self) -> usize {
        self.summary_scroll
    }

    /// The renderer reports the summary pane's size so scrolling can clamp.
    pub fn set_summary_metrics(&mut self, height: usize, lines: usize) {
        self.summary_height = height;
        self.summary_rows = lines;
        let last = self.summary_line_count().saturating_sub(height);
        self.summary_scroll = self.summary_scroll.min(last);
    }

    /// How many wrapped rows the summary needs, as reported by the renderer;
    /// used only to clamp scrolling and to draw the scrollbar.
    pub fn summary_line_count(&self) -> usize {
        self.summary_rows
    }

    /// The diff line indices that should be rendered in a viewport of
    /// `height` rows.
    pub fn visible_range(&self, height: usize) -> impl Iterator<Item = usize> + '_ {
        let end = (self.offset + height).min(self.visible.len());
        self.visible[self.offset.min(end)..end].iter().copied()
    }

    /// The diff line index under the cursor.
    pub fn cursor_line(&self) -> Option<usize> {
        self.visible.get(self.cursor).copied()
    }

    /// Something like ` 4/17 ` for the bottom of the file list pane.
    pub fn file_position_label(&self) -> String {
        format!(" {} / {} ", self.selected + 1, self.displayed.len())
    }

    /// Something like ` 4/17 ` for the bottom of the diff pane.
    pub fn diff_position_label(&self) -> String {
        format!(" {} / {} ", self.cursor + 1, self.visible.len())
    }

    /// The step list without its line counts, for a narrow pane.
    pub fn step_titles(&self) -> Vec<Row<'static>> {
        self.steps
            .iter()
            .enumerate()
            .map(|(index, step)| {
                let title = if index == self.selected_step {
                    Span::styled(
                        step.title().to_string(),
                        Style::new().fg(theme::GREEN).bold(),
                    )
                } else {
                    Span::raw(step.title().to_string())
                };
                Row::new(vec![Cell::from(Line::from(vec![
                    Span::styled(format!("{:>2} ", index + 1), theme::number()),
                    title,
                ]))])
            })
            .collect()
    }

    /// The rows of the step list: a number, the title, and the line counts.
    pub fn step_rows(&self) -> Vec<Row<'static>> {
        self.steps
            .iter()
            .enumerate()
            .map(|(index, step)| {
                let title = if index == self.selected_step {
                    Span::styled(
                        step.title().to_string(),
                        Style::new().fg(theme::GREEN).bold(),
                    )
                } else {
                    Span::raw(step.title().to_string())
                };
                Row::new(vec![
                    Cell::from(Line::from(vec![
                        Span::styled(format!("{:>2} ", index + 1), theme::number()),
                        title,
                    ])),
                    Cell::from(
                        Text::from(Line::from(vec![
                            Span::styled(format!("+{}", step.added), Style::new().fg(theme::ADDED)),
                            Span::raw(" "),
                            Span::styled(
                                format!("-{}", step.removed),
                                Style::new().fg(theme::REMOVED),
                            ),
                        ]))
                        .alignment(Alignment::Right),
                    ),
                ])
            })
            .collect()
    }

    /// The rows of the file list, with the status letter, the path split into
    /// a dim directory and a bright file name, and the line counts.
    pub fn file_rows(&self) -> Vec<Row<'static>> {
        self.displayed
            .iter()
            .map(|index| &self.files[*index])
            .map(|file| {
                let (directory, name) = file.split_path();
                let path = Line::from(vec![
                    Span::styled(
                        format!("{} ", file.status.letter()),
                        ui::status_style(file.status),
                    ),
                    Span::styled(directory.to_string(), theme::muted()),
                    Span::styled(name.to_string(), theme::text()),
                ]);
                let stats = if file.binary {
                    Line::from(Span::styled("binary".to_string(), theme::muted()))
                } else {
                    Line::from(vec![
                        Span::styled(format!("+{}", file.added), Style::new().fg(theme::ADDED)),
                        Span::raw(" "),
                        Span::styled(
                            format!("-{}", file.removed),
                            Style::new().fg(theme::REMOVED),
                        ),
                    ])
                };
                Row::new(vec![
                    Cell::from(path),
                    Cell::from(Text::from(stats).alignment(Alignment::Right)),
                ])
            })
            .collect()
    }

    // ------------------------------------------------------------- diff state

    /// The cache key of the diff on screen: the step it is scoped to, and the
    /// file it belongs to.
    fn diff_key(&self) -> (usize, usize) {
        let step = if self.scoped() {
            self.selected_step
        } else {
            WHOLE
        };
        (step, self.selected_file_index().unwrap_or(0))
    }

    /// Make sure the diff on screen is available, fetching it if needed.
    ///
    /// With a split in hand the text is already in memory and is sliced
    /// synchronously; otherwise the file's diff is fetched from git on a
    /// worker thread.
    fn ensure_diff(&mut self) {
        let Some(file) = self.selected_file_index() else {
            return;
        };
        let key = self.diff_key();
        if self.diffs.contains_key(&key) {
            // The caller cleared the view when the selection moved, so a
            // cached diff still has to be laid out before it can be drawn.
            self.reset_diff_view();
            return;
        }
        if self.loading == Some(key) {
            return;
        }
        // An empty chunk means the patch list has no entry for this file, so
        // there is nothing to slice and we fall through to git.
        let sliced = self.patches.is_some().then(|| self.chunk_text(file));
        if let Some(text) = sliced.filter(|text| !text.is_empty()) {
            let diff = FileDiff::parse(&text);
            self.diffs.insert(key, diff);
            self.reset_diff_view();
            return;
        }
        let Some(entry) = self.files.get(file).cloned() else {
            return;
        };
        let review = self.review.clone();
        let (sender, receiver) = channel();
        self.loading = Some(key);
        self.receiver = Some(receiver);
        thread::spawn(move || {
            let result = git::file_diff(&review, &entry)
                .map(|text| FileDiff::parse(&text))
                .map_err(|error| error.to_string());
            // A closed receiver only means the app is gone; nothing to do.
            let _ = sender.send(Loaded { key, result });
        });
    }

    /// The patch text the current step owns for a file, or the whole file when
    /// the list is not scoped to a step.
    fn chunk_text(&self, file: usize) -> String {
        // The patch list came from a separate `git diff` invocation, so it can
        // disagree with the file list if the working tree changed in between.
        // Anything unexpected falls back to fetching the diff from git.
        // Files and patches are matched by path, so a file that changed in
        // between gets no patch and is fetched from git instead of showing
        // some other file's hunks.
        let Some(index) = self.patch_of.get(file).copied().flatten() else {
            return String::new();
        };
        let Some(patch) = self.patches.as_ref().and_then(|patches| patches.get(index)) else {
            return String::new();
        };
        if !self.scoped() {
            return patch.patch.clone();
        }
        let owned = self
            .current_step()
            .map_or_else(Vec::new, |step| step.hunks_for(index));
        patch.chunk(&owned)
    }

    /// Install the patches a split was cut from, and match them to the file
    /// list by path.
    fn set_patches(&mut self, patches: Arc<Vec<FilePatch>>) {
        let by_path: HashMap<String, usize> = self
            .files
            .iter()
            .enumerate()
            .map(|(index, file)| (file.path.to_string_lossy().into_owned(), index))
            .collect();
        self.file_of = patches
            .iter()
            .map(|patch| by_path.get(&patch.path).copied())
            .collect();
        self.patch_of = vec![None; self.files.len()];
        for (patch, file) in self.file_of.iter().enumerate() {
            if let Some(file) = file {
                self.patch_of[*file] = Some(patch);
            }
        }
        self.drift = (
            self.file_of.iter().filter(|file| file.is_none()).count(),
            self.patch_of.iter().filter(|patch| patch.is_none()).count(),
        );
        self.patches = Some(patches);
    }

    /// The paths a step touches, in the order it first touches them. A path
    /// the file list does not have is marked, since the list cannot show it.
    pub fn step_paths(&self, step: &Step) -> Vec<String> {
        let Some(patches) = &self.patches else {
            return Vec::new();
        };
        step.files()
            .into_iter()
            .filter_map(|patch| {
                let path = &patches.get(patch)?.path;
                Some(match self.file_of.get(patch).copied().flatten() {
                    Some(_) => path.clone(),
                    None => format!("{path} (not listed)"),
                })
            })
            .collect()
    }

    /// A standing note when the split and the file list disagree, for the
    /// footer. Unlike [`App::message`] it lasts until the next split.
    pub fn drift_note(&self) -> Option<String> {
        let plural = |count: usize| if count == 1 { "file" } else { "files" };
        let (unlisted, unsplit) = self.drift;
        let mut parts = Vec::new();
        if unlisted > 0 {
            parts.push(format!("{unlisted} {} not listed", plural(unlisted)));
        }
        if unsplit > 0 {
            parts.push(format!("{unsplit} {} not in the split", plural(unsplit)));
        }
        if parts.is_empty() {
            return None;
        }
        Some(format!("diff changed: {}, restart", parts.join(", ")))
    }

    /// Move any diff that finished loading into the cache.
    fn collect_loaded(&mut self) {
        let Some(receiver) = self.receiver.take() else {
            return;
        };
        let mut loaded = None;
        while let Ok(result) = receiver.try_recv() {
            loaded = Some(result);
        }
        let Some(loaded) = loaded else {
            // Still in flight: keep the receiver so the next frame checks again.
            self.receiver = Some(receiver);
            return;
        };

        if self.loading == Some(loaded.key) {
            self.loading = None;
        }
        if loaded.key != self.diff_key() {
            // The user moved on while this diff was in flight.
            self.ensure_diff();
            return;
        }
        match loaded.result {
            Ok(diff) => {
                self.diffs.insert(loaded.key, diff);
                self.reset_diff_view();
            }
            Err(message) => self.message = Some(message),
        }
    }

    /// Reset the diff pane when a new file or step is opened.
    fn reset_diff_view(&mut self) {
        self.folded = self
            .current_diff()
            .map_or_else(Vec::new, |diff| vec![false; diff.hunks.len()]);
        self.visible = self
            .current_diff()
            .map(|diff| diff.visible_lines(&self.folded))
            .unwrap_or_default();
        self.cursor = 0;
        self.offset = 0;
        self.refresh_matches();
        self.apply_hunk_target();
    }

    /// Rebuild the list of renderable lines after folding changes.
    fn rebuild_visible(&mut self) {
        let Some(diff) = self.current_diff() else {
            self.visible.clear();
            self.cursor = 0;
            self.offset = 0;
            return;
        };
        let cursor_line = self.cursor_line();
        self.visible = diff.visible_lines(&self.folded);
        self.cursor = cursor_line
            .and_then(|line| self.visible.binary_search(&line).ok())
            .unwrap_or(0);
        if self.cursor >= self.visible.len() {
            self.cursor = self.visible.len().saturating_sub(1);
        }
        self.offset = self.offset.min(self.cursor);
    }

    /// The renderer reports the file list height so paging knows how far to go.
    pub fn set_list_height(&mut self, height: usize) {
        self.list_height = height;
    }

    /// Keep the viewport in sync with the cursor. Called from the renderer,
    /// which knows the real pane height.
    pub fn sync_viewport(&mut self, height: usize) {
        self.diff_height = height;
        if self.visible.is_empty() {
            self.cursor = 0;
            self.offset = 0;
            return;
        }
        self.cursor = self.cursor.min(self.visible.len() - 1);
        if self.cursor < self.offset {
            self.offset = self.cursor;
        } else if self.cursor >= self.offset + height {
            self.offset = self.cursor + 1 - height;
        }
    }

    fn select(&mut self, index: usize) {
        if self.displayed.is_empty() {
            return;
        }
        let index = index.min(self.displayed.len() - 1);
        if index == self.selected {
            return;
        }
        self.selected = index;
        self.table_state.select(Some(index));
        self.folded.clear();
        self.search.matches.clear();
        self.cursor = 0;
        self.offset = 0;
        self.visible.clear();
        self.ensure_diff();
    }

    /// Which files the list shows, and reset the panes that depend on it.
    fn rebuild_displayed(&mut self) {
        self.displayed = if self.scoped() {
            // Steps name patches; the list shows files.
            match self.current_step() {
                Some(step) => step
                    .files()
                    .into_iter()
                    .filter_map(|patch| self.file_of.get(patch).copied().flatten())
                    .collect(),
                None => (0..self.files.len()).collect(),
            }
        } else {
            (0..self.files.len()).collect()
        };
        self.selected = self.selected.min(self.displayed.len().saturating_sub(1));
        self.table_state.select(if self.displayed.is_empty() {
            None
        } else {
            Some(self.selected)
        });
        self.folded.clear();
        self.search.matches.clear();
        self.cursor = 0;
        self.offset = 0;
        self.visible.clear();
        self.ensure_diff();
    }

    // ------------------------------------------------------------------ steps

    fn select_step(&mut self, index: usize) {
        if self.steps.is_empty() {
            return;
        }
        let index = index.min(self.steps.len() - 1);
        if index == self.selected_step {
            return;
        }
        self.selected_step = index;
        self.summary_scroll = 0;
        self.selected = 0;
        self.rebuild_displayed();
    }

    fn next_step(&mut self) {
        if self.steps.is_empty() {
            self.message = Some("not split yet: press a".to_string());
            return;
        }
        self.select_step((self.selected_step + 1) % self.steps.len());
    }

    fn prev_step(&mut self) {
        if self.steps.is_empty() {
            self.message = Some("not split yet: press a".to_string());
            return;
        }
        let last = self.steps.len() - 1;
        self.select_step(if self.selected_step == 0 {
            last
        } else {
            self.selected_step - 1
        });
    }

    // -------------------------------------------------------------- analysis

    /// Ask the model to split the diff. An earlier split of the same diff is
    /// reused unless `fresh`.
    pub fn start_analysis(&mut self, fresh: bool) {
        if !self.ai_enabled {
            self.message = Some("the model is off (--no-ai)".to_string());
            return;
        }
        if self.is_analyzing() {
            return;
        }
        if self.files.is_empty() {
            self.message = Some("there is nothing to split".to_string());
            return;
        }

        let config = self.ai.clone();
        let review = self.review.clone();
        let runtime = self.runtime.clone();
        let (sender, receiver) = channel();
        self.analysis_state = AnalysisState::Running;
        self.analysis_rx = Some(receiver);
        self.job = Some(runtime.spawn(async move {
            let _ = sender.send(run_analysis(&review, &config, fresh).await);
        }));
    }

    /// Give up on the analysis in flight.
    fn cancel_analysis(&mut self) {
        if let Some(job) = self.job.take() {
            job.abort();
        }
        self.analysis_rx = None;
        self.analysis_state = AnalysisState::Idle;
        self.message = Some("analysis cancelled".to_string());
    }

    /// Pick up a finished analysis.
    fn collect_analysis(&mut self) {
        let Some(receiver) = self.analysis_rx.take() else {
            return;
        };
        let Ok(result) = receiver.try_recv() else {
            self.analysis_rx = Some(receiver);
            return;
        };
        self.analysis_rx = None;
        self.job = None;
        match result {
            Ok(job) => {
                self.summary = job.analysis.summary.clone();
                self.verification = Some(job.analysis.verification.clone());
                self.steps = job.analysis.steps;
                self.set_patches(job.patches);
                self.selected_step = 0;
                // A new split has nothing to go back to.
                self.steps_origin = 0;
                self.summary_scroll = 0;
                self.diffs.clear();
                self.loading = None;
                self.receiver = None;
                self.analysis_state = AnalysisState::Idle;
                self.rebuild_displayed();
                if job.cached {
                    self.message = Some("loaded cached split · A to redo".to_string());
                }
                // No transient message for a new split: the verification badge in
                // the footer says the same thing and stays, as does the drift
                // note when the split and the file list disagree.
            }
            Err(message) => {
                // The failed state is persistent and shows in the footer; a
                // transient message would only cover it up for one key press.
                self.analysis_state = AnalysisState::Failed(message);
            }
        }
    }

    // ------------------------------------------------------------- data flow

    pub fn graph(&self) -> Option<&Graph> {
        self.graph.as_ref()
    }

    pub fn graph_state(&self) -> &AnalysisState {
        &self.graph_state
    }

    pub fn is_graphing(&self) -> bool {
        self.graph_state == AnalysisState::Running
    }

    pub fn show_graph(&self) -> bool {
        self.graph_open
    }

    pub fn graph_edge(&self) -> usize {
        self.graph_edge
    }

    pub fn graph_scroll(&self) -> (usize, usize) {
        self.graph_scroll
    }

    /// The renderer reports the overlay's geometry so scrolling and edge
    /// selection can keep the selected edge in view.
    pub fn set_graph_view(&mut self, view: GraphView) {
        self.graph_view = view;
        self.clamp_graph_scroll();
    }

    /// `F`: show the graph, drawing it first when there is none yet.
    fn open_graph(&mut self) {
        if !self.ai_enabled {
            self.message = Some("the model is off (--no-ai)".to_string());
            return;
        }
        if self.graph.is_none() && !self.is_graphing() {
            self.start_graph(false);
        }
        if self.graph_state != AnalysisState::Idle || self.graph.is_some() {
            self.graph_open = true;
        }
    }

    /// Ask the model to draw the diff's data flow. An earlier graph of the same
    /// diff is reused unless `fresh`.
    fn start_graph(&mut self, fresh: bool) {
        if self.is_graphing() {
            return;
        }
        if self.files.is_empty() {
            self.message = Some("there is nothing to graph".to_string());
            return;
        }
        let config = self.ai.clone();
        let review = self.review.clone();
        let (sender, receiver) = channel();
        self.graph = None;
        self.graph_state = AnalysisState::Running;
        self.graph_rx = Some(receiver);
        self.graph_job = Some(self.runtime.spawn(async move {
            let _ = sender.send(run_graph(&review, &config, fresh).await);
        }));
    }

    /// Give up on the graph in flight.
    fn cancel_graph(&mut self) {
        if let Some(job) = self.graph_job.take() {
            job.abort();
        }
        self.graph_rx = None;
        self.graph_state = AnalysisState::Idle;
        self.graph_open = false;
        self.message = Some("graph cancelled".to_string());
    }

    /// Pick up a finished graph.
    fn collect_graph(&mut self) {
        let Some(receiver) = self.graph_rx.take() else {
            return;
        };
        let Ok(result) = receiver.try_recv() else {
            self.graph_rx = Some(receiver);
            return;
        };
        self.graph_job = None;
        match result {
            Ok((graph, cached)) => {
                self.graph = Some(graph);
                self.graph_state = AnalysisState::Idle;
                self.graph_edge = 0;
                self.graph_scroll = (0, 0);
                if !self.graph_open {
                    self.message = Some("data-flow graph ready: press F".to_string());
                } else if cached {
                    self.message = Some("loaded cached graph · r to redraw".to_string());
                }
            }
            Err(message) => {
                if !self.graph_open {
                    self.message = Some(format!("could not draw the data flow: {message}"));
                }
                self.graph_state = AnalysisState::Failed(message);
            }
        }
    }

    /// Keys while the graph overlay is open; nothing reaches the panes.
    ///
    /// Paging matches the panes: `d`/`u` and `Ctrl-d`/`Ctrl-u` move half a
    /// screen, `f`/`b` and `Ctrl-f`/`Ctrl-b` a whole one, `gg`/`G` the ends.
    fn handle_graph_key(&mut self, key: KeyEvent, chord: bool) {
        let page = self.graph_view.height.saturating_sub(1).max(1) as isize;
        let half = (self.graph_view.height / 2).max(1) as isize;
        if chord {
            if key.modifiers == KeyModifiers::CONTROL {
                match key.code {
                    KeyCode::Char('d') => self.scroll_graph(half, 0),
                    KeyCode::Char('u') => self.scroll_graph(-half, 0),
                    KeyCode::Char('f') => self.scroll_graph(page, 0),
                    KeyCode::Char('b') => self.scroll_graph(-page, 0),
                    _ => {}
                }
            }
            return;
        }
        match key.code {
            KeyCode::Esc if self.is_graphing() => self.cancel_graph(),
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('F') => self.graph_open = false,
            KeyCode::Char('j') | KeyCode::Down => self.move_graph_edge(1),
            KeyCode::Char('k') | KeyCode::Up => self.move_graph_edge(-1),
            KeyCode::Char('h') | KeyCode::Left => self.scroll_graph(0, -4),
            KeyCode::Char('l') | KeyCode::Right => self.scroll_graph(0, 4),
            KeyCode::Char('d') => self.scroll_graph(half, 0),
            KeyCode::Char('u') => self.scroll_graph(-half, 0),
            KeyCode::PageDown | KeyCode::Char(' ') | KeyCode::Char('f') => {
                self.scroll_graph(page, 0)
            }
            KeyCode::PageUp | KeyCode::Char('b') => self.scroll_graph(-page, 0),
            KeyCode::Char('g') | KeyCode::Home => self.graph_scroll = (0, 0),
            KeyCode::Char('G') | KeyCode::End => self.scroll_graph(isize::MAX / 2, 0),
            KeyCode::Char('y') if self.graph.is_some() => self.graph_copy_pending = true,
            KeyCode::Char('r') if !self.is_graphing() => self.start_graph(true),
            KeyCode::Enter => self.jump_to_edge(),
            _ => {}
        }
    }

    fn move_graph_edge(&mut self, delta: isize) {
        let Some(graph) = &self.graph else {
            return;
        };
        let last = graph.flow.edges.len().saturating_sub(1) as isize;
        if delta < 0 && self.graph_edge == 0 {
            // Nothing above the first edge to select: go back to the drawing.
            self.graph_scroll.0 = 0;
            return;
        }
        self.graph_edge = (self.graph_edge as isize + delta).clamp(0, last) as usize;
        // Keep the edge's line in the list visible.
        let row = self.graph_view.list_start + self.graph_edge;
        let height = self.graph_view.height.max(1);
        if row < self.graph_scroll.0 {
            self.graph_scroll.0 = row;
        } else if row >= self.graph_scroll.0 + height {
            self.graph_scroll.0 = row + 1 - height;
        }
    }

    fn scroll_graph(&mut self, rows: isize, columns: isize) {
        let (row, column) = self.graph_scroll;
        self.graph_scroll = (
            row.saturating_add_signed(rows),
            column.saturating_add_signed(columns),
        );
        self.clamp_graph_scroll();
    }

    fn clamp_graph_scroll(&mut self) {
        let view = self.graph_view;
        self.graph_scroll.0 = self
            .graph_scroll
            .0
            .min(view.rows.saturating_sub(view.height));
        self.graph_scroll.1 = self
            .graph_scroll
            .1
            .min(view.columns.saturating_sub(view.width));
    }

    /// Enter: close the overlay and put the diff cursor on the first hunk the
    /// selected edge cites, in its step when there is a split.
    fn jump_to_edge(&mut self) {
        let Some(target) = self
            .graph
            .as_ref()
            .and_then(|graph| graph.links.get(self.graph_edge))
            .and_then(|links| links.first())
            .cloned()
        else {
            self.message = Some("this edge cites no hunk".to_string());
            return;
        };
        let Some(file) = self
            .files
            .iter()
            .position(|entry| entry.path.to_string_lossy() == target.path)
        else {
            self.message = Some(format!("{} is not in the file list", target.path));
            return;
        };
        self.graph_open = false;

        // With a split, open the step that owns the hunk. The split has its
        // own patches, so the hunk is found there by its header.
        let owner = self.patches.as_ref().and_then(|patches| {
            let patch = patches.iter().position(|patch| patch.path == target.path)?;
            let hunk = patches[patch]
                .hunks
                .iter()
                .position(|slice| slice.header == target.header)
                .unwrap_or(target.hunk);
            self.steps
                .iter()
                .position(|step| step.plan.hunks.contains(&(patch, hunk)))
        });
        if let Some(step) = owner {
            self.select_step(step);
        }
        if !self.displayed.contains(&file) {
            // The file list is scoped away from it: show every file.
            self.step_filter = false;
            self.rebuild_displayed();
        }
        let Some(row) = self.displayed.iter().position(|&shown| shown == file) else {
            return;
        };
        self.focus = Pane::Diff;
        self.hunk_target = Some((file, target.header));
        if row == self.selected {
            // Same file: its diff may already be on screen.
            self.apply_hunk_target();
        } else {
            // Selecting loads the diff, which applies the target once it is in.
            self.select(row);
        }
    }

    /// Put the cursor on a hunk a graph jump asked for, once its diff is in.
    fn apply_hunk_target(&mut self) {
        let Some((file, header)) = &self.hunk_target else {
            return;
        };
        if self.selected_file_index() != Some(*file) {
            return;
        }
        let Some(diff) = self.current_diff() else {
            return;
        };
        let line = diff.hunks.iter().map(|hunk| hunk.line).find(|&line| {
            header.is_empty()
                || diff
                    .lines
                    .get(line)
                    .is_some_and(|row| row.text.trim_end() == header)
        });
        self.hunk_target = None;
        if let Some(index) = line.and_then(|line| self.visible_index(line)) {
            self.cursor = index;
            self.offset = index;
        }
    }

    // ----------------------------------------------------------------- motion

    fn move_selection(&mut self, delta: isize) {
        if self.displayed.is_empty() {
            return;
        }
        let last = self.displayed.len() - 1;
        let next = (self.selected as isize)
            .saturating_add(delta)
            .clamp(0, last as isize) as usize;
        self.select(next);
    }

    fn move_cursor(&mut self, delta: isize) {
        if self.visible.is_empty() {
            return;
        }
        let last = self.visible.len() - 1;
        self.cursor = (self.cursor as isize)
            .saturating_add(delta)
            .clamp(0, last as isize) as usize;
    }

    fn jump_cursor(&mut self, bottom: bool) {
        self.cursor = if bottom {
            self.visible.len().saturating_sub(1)
        } else {
            0
        };
        if bottom {
            // Scroll so the last line ends up at the bottom of the viewport.
            self.offset = self
                .cursor
                .saturating_sub(self.diff_height.saturating_sub(1));
        } else {
            self.offset = 0;
        }
    }

    fn scroll_lines(&mut self, delta: isize) {
        self.move_cursor(delta);
    }

    /// Half a viewport, for `Ctrl-d`/`Ctrl-u` and `d`/`u`.
    fn half_page(&mut self, down: bool) {
        let delta = (self.viewport_height() / 2).max(1) as isize;
        match self.focus {
            Pane::Files => self.move_selection(if down { delta } else { -delta }),
            Pane::Diff => self.scroll_lines(if down { delta } else { -delta }),
            Pane::Summary => self.scroll_summary(if down { delta } else { -delta }),
        }
    }

    /// A full viewport, for `Ctrl-f`/`Ctrl-b` and `f`/`b`.
    fn full_page(&mut self, down: bool) {
        let delta = self.viewport_height().max(1) as isize;
        match self.focus {
            Pane::Files => self.move_selection(if down { delta } else { -delta }),
            Pane::Diff => self.scroll_lines(if down { delta } else { -delta }),
            Pane::Summary => self.scroll_summary(if down { delta } else { -delta }),
        }
    }

    fn viewport_height(&self) -> usize {
        match self.focus {
            Pane::Files => self.list_height,
            Pane::Diff => self.diff_height,
            Pane::Summary => self.summary_height,
        }
    }

    fn move_step(&mut self, delta: isize) {
        if self.steps.is_empty() {
            return;
        }
        let last = self.steps.len() - 1;
        let next = (self.selected_step as isize)
            .saturating_add(delta)
            .clamp(0, last as isize) as usize;
        self.select_step(next);
    }

    fn scroll_summary(&mut self, delta: isize) {
        let last = self
            .summary_line_count()
            .saturating_sub(self.summary_height);
        self.summary_scroll = (self.summary_scroll as isize)
            .saturating_add(delta)
            .clamp(0, last as isize) as usize;
    }

    // ------------------------------------------------------------- hunks/fold

    /// Index of the hunk that contains a diff line, if any.
    fn hunk_at(&self, line: usize) -> Option<usize> {
        self.current_diff()?
            .hunks
            .iter()
            .rposition(|hunk| hunk.line <= line)
    }

    fn next_hunk(&mut self) {
        let Some(diff) = self.current_diff() else {
            return;
        };
        let current = self.cursor_line();
        let target = diff
            .hunks
            .iter()
            .find(|hunk| current.is_none_or(|line| hunk.line > line))
            .or_else(|| diff.hunks.first())
            .map(|hunk| hunk.line);
        if let Some(target) = target {
            self.cursor = self.visible_index(target).unwrap_or(0);
        }
    }

    fn prev_hunk(&mut self) {
        let Some(diff) = self.current_diff() else {
            return;
        };
        let current = self.cursor_line().unwrap_or(0);
        let target = diff
            .hunks
            .iter()
            .rev()
            .find(|hunk| hunk.line < current)
            .or_else(|| diff.hunks.first())
            .map(|hunk| hunk.line);
        if let Some(target) = target {
            self.cursor = self.visible_index(target).unwrap_or(0);
        }
    }

    /// Map a diff line index to an index in the renderable list.
    fn visible_index(&self, line: usize) -> Option<usize> {
        self.visible.binary_search(&line).ok()
    }

    fn fold_hunk(&mut self) {
        let Some(hunk) = self.cursor_line().and_then(|line| self.hunk_at(line)) else {
            self.message = Some("no hunk here".to_string());
            return;
        };
        if let Some(folded) = self.folded.get_mut(hunk) {
            *folded = true;
        }
        self.rebuild_visible();
    }

    fn unfold_hunk(&mut self) {
        let Some(hunk) = self.cursor_line().and_then(|line| self.hunk_at(line)) else {
            self.message = Some("no hunk here".to_string());
            return;
        };
        if let Some(folded) = self.folded.get_mut(hunk) {
            *folded = false;
        }
        self.rebuild_visible();
    }

    fn fold_all(&mut self) {
        if let Some(diff) = self.current_diff() {
            self.folded = vec![true; diff.hunks.len()];
        }
        self.rebuild_visible();
    }

    fn unfold_all(&mut self) {
        if let Some(diff) = self.current_diff() {
            self.folded = vec![false; diff.hunks.len()];
        }
        self.rebuild_visible();
    }

    // ----------------------------------------------------------------- search

    fn start_search(&mut self) {
        self.focus = Pane::Diff;
        self.search.active = true;
    }

    fn handle_search_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc => self.search.active = false,
            KeyCode::Enter => {
                self.search.active = false;
                if !self.search.is_empty() {
                    self.goto_match(true);
                }
            }
            KeyCode::Backspace => {
                self.search.query.pop();
                self.refresh_matches();
            }
            // Ctrl and Alt chords are not text.
            KeyCode::Char(_)
                if key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) => {}
            KeyCode::Char(character) => {
                self.search.query.push(character);
                self.refresh_matches();
            }
            _ => {}
        }
    }

    /// Recompute the matching lines for the current query.
    fn refresh_matches(&mut self) {
        self.search.matches.clear();
        if self.search.is_empty() {
            return;
        }
        let Some(diff) = self.current_diff() else {
            return;
        };
        let needle = self.search.query.to_lowercase();
        let matches: Vec<usize> = diff
            .lines
            .iter()
            .enumerate()
            .filter(|(_, line)| line.text.to_lowercase().contains(&needle))
            .map(|(index, _)| index)
            .collect();
        self.search.matches = matches;
    }

    /// Jump to the next (`forward`) or previous match, wrapping around.
    fn goto_match(&mut self, forward: bool) {
        if self.search.is_empty() {
            self.message = Some("no search query".to_string());
            return;
        }
        if self.search.matches.is_empty() {
            self.refresh_matches();
        }
        let matches: Vec<usize> = self
            .search
            .matches
            .iter()
            .filter_map(|line| self.visible_index(*line))
            .collect();
        if matches.is_empty() {
            self.message = Some(format!("no matches for '{}'", self.search.query));
            return;
        }
        let current = self.cursor;
        self.cursor = if forward {
            matches
                .iter()
                .copied()
                .find(|index| *index > current)
                .unwrap_or_else(|| matches[0])
        } else {
            matches
                .iter()
                .rev()
                .copied()
                .find(|index| *index < current)
                .unwrap_or_else(|| *matches.last().unwrap())
        };
        if self.cursor < self.offset || self.cursor >= self.offset + self.diff_height {
            self.offset = self.cursor.saturating_sub(self.diff_height / 2);
        }
    }

    // ------------------------------------------------------------------- keys

    fn handle_key(&mut self, key: KeyEvent) {
        self.message = None;

        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.should_quit = true;
            return;
        }

        // Crossterm reports Ctrl-a as `Char('a')` with CONTROL set, so a
        // chord would otherwise fire the bare letter's action.
        let chord = key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);

        if self.help_open {
            if !chord
                && matches!(
                    key.code,
                    KeyCode::Char('q') | KeyCode::Esc | KeyCode::Char('?')
                )
            {
                self.help_open = false;
            }
            return;
        }

        if self.graph_open {
            self.handle_graph_key(key, chord);
            return;
        }

        if self.steps_open {
            self.handle_steps_key(key, chord);
            return;
        }

        if self.search.active {
            self.handle_search_key(key);
            return;
        }

        if self.draft.is_some() {
            self.handle_annotation_key(key);
            return;
        }

        if chord {
            // Only the paging chords mean anything; everything else is
            // ignored rather than treated as its bare letter.
            self.pending = None;
            self.count = None;
            if key.modifiers == KeyModifiers::CONTROL {
                match key.code {
                    KeyCode::Char('d') => self.half_page(true),
                    KeyCode::Char('u') => self.half_page(false),
                    KeyCode::Char('f') => self.full_page(true),
                    KeyCode::Char('b') => self.full_page(false),
                    _ => {}
                }
            }
            return;
        }

        // Esc cancels an analysis in flight instead of doing nothing.
        if self.is_analyzing() && key.code == KeyCode::Esc {
            self.cancel_analysis();
            return;
        }
        if self.is_graphing() && key.code == KeyCode::Esc {
            self.cancel_graph();
            return;
        }

        // A vim count: digits build it up, the next key uses or drops it. A
        // leading 0 is not a count, and digits do not interrupt `g`, `z`,
        // `[` or `]`.
        if self.pending.is_none()
            && let KeyCode::Char(c @ '0'..='9') = key.code
            && (c != '0' || self.count.is_some())
        {
            let digit = c.to_digit(10).unwrap() as usize;
            self.count = Some(
                self.count
                    .unwrap_or(0)
                    .saturating_mul(10)
                    .saturating_add(digit),
            );
            return;
        }
        let count = self.count.take();

        // Two key vim motions. When the second key is not part of the motion
        // the key is handled on its own below.
        if let Some(pending) = self.pending.take()
            && self.complete_pending(pending, &key, count)
        {
            return;
        }
        self.pending = match key.code {
            KeyCode::Char('g') => Some(Pending::G),
            KeyCode::Char('z') => Some(Pending::Z),
            KeyCode::Char(']') | KeyCode::Char('[') => {
                Some(Pending::Bracket(if key.code == KeyCode::Char(']') {
                    ']'
                } else {
                    '['
                }))
            }
            _ => None,
        };
        // The count belongs to the motion the pending key starts, as in `5gg`.
        if self.pending.is_some() {
            self.count = count;
        }
        let steps = count.map_or(1, |n| isize::try_from(n).unwrap_or(isize::MAX));

        match (self.focus, key.code) {
            (_, KeyCode::Char('q')) => self.should_quit = true,
            (_, KeyCode::Char('?')) => self.help_open = true,
            (_, KeyCode::Char('/')) => self.start_search(),
            (_, KeyCode::Tab) => self.focus = next_pane(self.focus, &self.hidden_panes()),
            (_, KeyCode::BackTab) => self.focus = previous_pane(self.focus, &self.hidden_panes()),
            (_, KeyCode::Esc) => {}

            // Focus moves with the layout: h left, l right, wrapping around
            // the pane cycle and skipping any pane that is not rendered.
            (_, KeyCode::Char('h') | KeyCode::Left) => {
                self.focus = previous_pane(self.focus, &self.hidden_panes())
            }
            (_, KeyCode::Char('l') | KeyCode::Right) => {
                self.focus = next_pane(self.focus, &self.hidden_panes())
            }

            // Splitting.
            (_, KeyCode::Char('a')) => self.start_analysis(false),
            (_, KeyCode::Char('A')) => self.start_analysis(true),
            (_, KeyCode::Char('F')) => self.open_graph(),
            (_, KeyCode::Char('S')) => self.open_steps(),
            (_, KeyCode::Char('x')) => self.toggle_step_filter(),
            (_, KeyCode::Char('v')) => self.syntax_mode = !self.syntax_mode,
            (_, KeyCode::Char('s')) => {
                self.show_summary = !self.show_summary;
                // Hiding the pane under the cursor would leave focus on
                // something invisible, so drop it into the diff.
                if !self.summary_visible() && self.focus == Pane::Summary {
                    self.focus = Pane::Diff;
                }
            }
            // With a count, G goes to that item or line rather than the end.
            (_, KeyCode::Char('G')) if count.is_some() => self.goto(count.unwrap()),

            (Pane::Files, KeyCode::Char('j') | KeyCode::Down) => self.move_selection(steps),
            (Pane::Files, KeyCode::Char('k') | KeyCode::Up) => self.move_selection(-steps),
            (Pane::Files, KeyCode::Enter) => self.focus = Pane::Diff,
            (Pane::Files, KeyCode::Char('G')) => self.move_selection(isize::MAX),
            (Pane::Files, KeyCode::Char('g')) => {}

            (Pane::Summary, KeyCode::Char('j') | KeyCode::Down) => self.scroll_summary(steps),
            (Pane::Summary, KeyCode::Char('k') | KeyCode::Up) => self.scroll_summary(-steps),
            (Pane::Summary, KeyCode::Enter) => self.focus = Pane::Diff,
            (Pane::Diff, KeyCode::Enter) => self.start_annotation(),
            (Pane::Summary, KeyCode::Char('G')) => self.scroll_summary(isize::MAX),
            (Pane::Summary, KeyCode::Char('g')) => {}

            (Pane::Diff, KeyCode::Char('j') | KeyCode::Down) => self.move_cursor(steps),
            (Pane::Diff, KeyCode::Char('k') | KeyCode::Up) => self.move_cursor(-steps),
            (Pane::Diff, KeyCode::Char('G')) => self.jump_cursor(true),
            (Pane::Diff, KeyCode::Char('g')) => {}

            (_, KeyCode::Char('d')) => self.half_page(true),
            (_, KeyCode::Char('u')) => self.half_page(false),
            (_, KeyCode::Char('f')) => self.full_page(true),
            (_, KeyCode::Char('b')) => self.full_page(false),
            (_, KeyCode::Char('n')) => self.goto_match(true),
            (_, KeyCode::Char('N')) => self.goto_match(false),

            _ => {}
        }
    }

    /// Show every file, or only the ones the selected step touches.
    fn toggle_step_filter(&mut self) {
        if self.steps.is_empty() {
            self.message = Some("not split yet: press a".to_string());
            return;
        }
        self.step_filter = !self.step_filter;
        self.selected = 0;
        self.rebuild_displayed();
    }

    /// `S`: open the step picker, remembering the step to return to.
    fn open_steps(&mut self) {
        self.pending = None;
        self.count = None;
        self.steps_origin = self.selected_step;
        self.steps_open = true;
    }

    /// Close the step picker on the step it is on, ready to review its files.
    fn pick_step(&mut self) {
        self.steps_open = false;
        self.focus = Pane::Files;
    }

    /// Close the step picker and go back to the step it was opened on.
    fn cancel_steps(&mut self) {
        self.steps_open = false;
        self.select_step(self.steps_origin);
    }

    /// Keys while the step picker is open; nothing reaches the panes.
    ///
    /// The selection moves as you go, so the panes behind follow it:
    /// `Enter` keeps the step, `Esc` returns to the one it was opened on.
    fn handle_steps_key(&mut self, key: KeyEvent, chord: bool) {
        if chord {
            self.pending = None;
            self.count = None;
            return;
        }
        // A vim count, as in the panes: `3G` or `3gg` goes to step 3.
        if let KeyCode::Char(c @ '0'..='9') = key.code
            && (c != '0' || self.count.is_some())
        {
            self.pending = None;
            let digit = c.to_digit(10).unwrap() as usize;
            self.count = Some(
                self.count
                    .unwrap_or(0)
                    .saturating_mul(10)
                    .saturating_add(digit),
            );
            return;
        }
        let count = self.count.take();
        let pending = self.pending.take();
        let steps = count.map_or(1, |n| isize::try_from(n).unwrap_or(isize::MAX));
        match key.code {
            KeyCode::Esc if self.is_analyzing() => self.cancel_analysis(),
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('S') => self.cancel_steps(),
            KeyCode::Enter => self.pick_step(),
            KeyCode::Char('j') | KeyCode::Down => self.move_step(steps),
            KeyCode::Char('k') | KeyCode::Up => self.move_step(-steps),
            KeyCode::Char('g') if pending == Some(Pending::G) => {
                self.select_step(count.map_or(0, |n| n.saturating_sub(1)))
            }
            KeyCode::Char('g') => {
                self.pending = Some(Pending::G);
                self.count = count;
            }
            KeyCode::Char('G') => match count {
                Some(n) => self.select_step(n.saturating_sub(1)),
                None => self.move_step(isize::MAX),
            },
            KeyCode::Home => self.select_step(0),
            KeyCode::End => self.move_step(isize::MAX),
            KeyCode::Char('a') => self.start_analysis(false),
            KeyCode::Char('A') => self.start_analysis(true),
            _ => {}
        }
    }

    /// Handle the second key of a two key motion. Returns true when the key
    /// was consumed.
    fn complete_pending(&mut self, pending: Pending, key: &KeyEvent, count: Option<usize>) -> bool {
        match pending {
            Pending::G => {
                if key.code == KeyCode::Char('g') {
                    if let Some(count) = count {
                        self.goto(count);
                        return true;
                    }
                    match self.focus {
                        Pane::Files => self.move_selection(isize::MIN),
                        Pane::Diff => self.jump_cursor(false),
                        Pane::Summary => self.scroll_summary(isize::MIN),
                    }
                    return true;
                }
                return false;
            }
            Pending::Bracket(direction) => {
                let forward = direction == ']';
                if key.code == KeyCode::Char('c') {
                    if forward {
                        self.next_hunk();
                    } else {
                        self.prev_hunk();
                    }
                    return true;
                }
                if key.code == KeyCode::Char('s') {
                    if forward {
                        self.next_step();
                    } else {
                        self.prev_step();
                    }
                    return true;
                }
                return false;
            }
            Pending::Z => match key.code {
                KeyCode::Char('c') => self.fold_hunk(),
                KeyCode::Char('o') => self.unfold_hunk(),
                KeyCode::Char('M') => self.fold_all(),
                KeyCode::Char('R') => self.unfold_all(),
                _ => return false,
            },
        }
        true
    }

    /// `NG` or `Ngg`: item N of a list, row N of the summary, or line N of
    /// the new file in the diff. Counts from 1, like vim.
    fn goto(&mut self, n: usize) {
        let index = n.saturating_sub(1);
        match self.focus {
            Pane::Files => self.select(index),
            Pane::Summary => {
                self.summary_scroll = 0;
                self.scroll_summary(isize::try_from(index).unwrap_or(isize::MAX));
            }
            Pane::Diff => self.goto_line(n as u64),
        }
    }

    /// Put the cursor on line `n` of the new file. The diff only holds the
    /// lines around each change, so when `n` is not among them (or is folded
    /// away) the cursor goes to the next line that is, and says so.
    fn goto_line(&mut self, n: u64) {
        let Some(diff) = self.current_diff().filter(|diff| !diff.binary) else {
            return;
        };
        let numbered = |index: usize| {
            self.visible
                .get(index)
                .and_then(|&row| diff.lines.get(row))
                .and_then(|line| line.new_no)
        };
        let found = (0..self.visible.len())
            .find_map(|index| numbered(index).filter(|&no| no >= n).map(|no| (index, no)))
            .or_else(|| {
                (0..self.visible.len())
                    .rev()
                    .find_map(|index| numbered(index).map(|no| (index, no)))
            });
        let Some((index, no)) = found else {
            return;
        };
        if no != n {
            self.message = Some(format!("line {n} is not in the diff; went to {no}"));
        }
        self.cursor = index;
        if self.cursor < self.offset || self.cursor >= self.offset + self.diff_height {
            self.offset = self.cursor.saturating_sub(self.diff_height / 2);
        }
    }
}

/// The pane `l` and `Tab` move to. Panes in `hidden` are not rendered and
/// are skipped, so focus never lands on an invisible pane.
fn next_pane(pane: Pane, hidden: &[Pane]) -> Pane {
    cycle_pane(pane, 1, hidden)
}

/// The pane `h` and `Shift-Tab` move to.
fn previous_pane(pane: Pane, hidden: &[Pane]) -> Pane {
    cycle_pane(pane, -1, hidden)
}

fn cycle_pane(pane: Pane, direction: isize, hidden: &[Pane]) -> Pane {
    let mut index = PANES
        .iter()
        .position(|candidate| *candidate == pane)
        .unwrap_or(0);
    // At most one lap: the files and diff panes are never hidden.
    for _ in 0..PANES.len() {
        index = (index as isize + direction).rem_euclid(PANES.len() as isize) as usize;
        let candidate = PANES[index];
        if !hidden.contains(&candidate) {
            return candidate;
        }
    }
    pane
}

/// Fetch the diff, split it, and summarise every step. Runs on the runtime.
async fn run_analysis(review: &Review, config: &Config, fresh: bool) -> Result<Job, String> {
    let review = review.clone();
    let patch = tokio::task::spawn_blocking(move || git::full_patch(&review))
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())?;

    let patches: Arc<Vec<FilePatch>> = Arc::new(crate::split::split_patch(&patch));
    if patches.is_empty() {
        return Err("the diff has no changes to split".to_string());
    }
    let client = Arc::new(
        ai::Client::connect(config.clone())
            .await
            .map_err(|error| error.to_string())?,
    );
    let (analysis, cached) =
        ai::analyze_cached(client, Arc::clone(&patches), patch, Cache::splits(), fresh)
            .await
            .map_err(|error| error.to_string())?;
    Ok(Job {
        analysis,
        patches,
        cached,
    })
}

/// Fetch the diff and have the model draw its data flow, or reuse a cached
/// graph; the flag says which. Runs on the runtime.
async fn run_graph(review: &Review, config: &Config, fresh: bool) -> Result<(Graph, bool), String> {
    let review = review.clone();
    let patch = tokio::task::spawn_blocking(move || git::full_patch(&review))
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())?;
    let patches = crate::split::split_patch(&patch);
    if patches.is_empty() {
        return Err("the diff has no changes to graph".to_string());
    }
    let client = ai::Client::connect(config.clone())
        .await
        .map_err(|error| error.to_string())?;
    let (flow, cached) = ai::flow_cached(&client, &patches, &patch, Cache::graphs(), fresh)
        .await
        .map_err(|error| error.to_string())?;
    Ok((Graph::new(flow, &patches), cached))
}

#[cfg(test)]
mod tests {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use super::*;

    const PATCH: &str = "\
diff --git a/src/main.rs b/src/main.rs
index 1111111..2222222 100644
--- a/src/main.rs
+++ b/src/main.rs
@@ -1,3 +1,4 @@
 fn main() {
-    old();
+    new();
+    more();
 }
diff --git a/README.md b/README.md
index 3333333..4444444 100644
--- a/README.md
+++ b/README.md
@@ -1 +1 @@
-old
+new
";

    #[test]
    fn pane_cycling_goes_around() {
        assert_eq!(next_pane(Pane::Files, &[]), Pane::Summary);
        assert_eq!(next_pane(Pane::Summary, &[]), Pane::Diff);
        assert_eq!(next_pane(Pane::Diff, &[]), Pane::Files);
        assert_eq!(previous_pane(Pane::Files, &[]), Pane::Diff);
        assert_eq!(previous_pane(Pane::Diff, &[]), Pane::Summary);
    }

    #[test]
    fn pane_cycling_skips_a_hidden_summary() {
        // With the summary skipped, files and the diff are immediate
        // neighbours in both directions.
        assert_eq!(next_pane(Pane::Files, &[Pane::Summary]), Pane::Diff);
        assert_eq!(previous_pane(Pane::Diff, &[Pane::Summary]), Pane::Files);
        // Wrapping still works around the two-pane cycle.
        assert_eq!(next_pane(Pane::Diff, &[Pane::Summary]), Pane::Files);
        assert_eq!(previous_pane(Pane::Files, &[Pane::Summary]), Pane::Diff);
    }

    /// An app with a split already in hand, as if analysis had finished.
    fn analyzed() -> App {
        let patches: Arc<Vec<FilePatch>> = Arc::new(crate::split::split_patch(PATCH));
        let mut app = App::new(
            git::synthetic_review("HEAD"),
            vec![git::synthetic_file("src/main.rs", 2, 1)],
            Config::default(),
            Arc::new(Runtime::new().unwrap()),
        );
        app.set_patches(patches);
        app.summary = "Rewrites main() to call new().".to_string();
        app.steps = vec![Step {
            plan: crate::split::StepPlan {
                title: "Switch main to new()".to_string(),
                hunks: vec![(0, 0)],
            },
            summary: "Calls new() instead of old(), and adds a second call.".to_string(),
            rationale: "Steps towards the new entry point.".to_string(),
            risks: vec!["Check that new() is defined.".to_string()],
            added: 2,
            removed: 1,
        }];
        app.verification = Some(Verification {
            steps: 1,
            total: 1,
            assigned: 1,
            reconstructs: true,
            ..Default::default()
        });
        app.ensure_diff();
        app
    }

    fn render(app: &mut App, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| {
                ui::draw(frame, app);
            })
            .unwrap();
        let buffer = terminal.backend().buffer().clone();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol().to_string())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn screen(app: &mut App) -> String {
        render(app, 120, 30)
    }

    #[test]
    fn renders_all_three_panes() {
        let mut app = analyzed();
        let text = screen(&mut app);
        // The files pane is labelled; the summary pane carries the step's
        // title and the diff pane carries the file's path. The step list is
        // a popup, closed until asked for.
        assert!(!text.contains("Steps (1)"), "{text}");
        assert!(text.contains("Files (1) of 1"), "{text}");
        assert!(text.contains("1 · Switch main to new()"), "{text}");
        assert!(text.contains("src/main.rs modified"), "{text}");
    }

    #[test]
    fn shows_step_summary_and_verification() {
        let mut app = analyzed();
        let text = screen(&mut app);
        assert!(text.contains("Switch main to new()"), "{text}");
        assert!(text.contains("What changes"), "{text}");
        assert!(text.contains("verified"), "{text}");
        assert!(text.contains("1/1 hunks"), "{text}");
    }

    #[test]
    fn the_summary_pane_is_short_enough_to_scroll() {
        let mut app = analyzed();
        // A quarter of the column shows the change and what it does; the rest
        // of the notes are below the fold until the pane is scrolled.
        let text = screen(&mut app);
        assert!(!text.contains("Look closely"), "{text}");

        press(&mut app, KeyCode::Char('l'));
        assert_eq!(app.focus(), Pane::Summary);
        press(&mut app, KeyCode::Char('G'));
        let text = screen(&mut app);
        assert!(text.contains("Look closely"), "{text}");
        assert!(text.contains("Check that new() is defined."), "{text}");
    }

    #[test]
    fn v_toggles_the_diff_mode_without_moving_the_cursor() {
        let mut app = analyzed();
        assert!(screen(&mut app).contains("Unified"));
        let cursor = app.diff_cursor();
        press(&mut app, KeyCode::Char('v'));
        assert!(screen(&mut app).contains("Syntax"));
        assert_eq!(app.diff_cursor(), cursor);
        press(&mut app, KeyCode::Char('v'));
        assert!(screen(&mut app).contains("Unified"));
        assert_eq!(app.diff_cursor(), cursor);
    }

    #[test]
    fn syntax_uses_the_blob_ids_from_the_patch() {
        let old = "a".repeat(40);
        let new = "b".repeat(40);
        let absent = "0".repeat(40);
        assert_eq!(
            git::patch_blob_ids(&format!("index {old}..{new} 100644")),
            Some((old.as_str(), new.as_str()))
        );
        assert_eq!(
            git::patch_blob_ids(&format!("index {absent}..{new}")),
            Some((absent.as_str(), new.as_str()))
        );
        assert_eq!(git::patch_blob_ids("index 00000..0000"), None);
        assert_eq!(git::patch_blob_ids(&format!("index -v..{new}")), None);
        assert_eq!(
            git::patch_blob_ids(&format!("index {old}..{new} 160000")),
            None
        );
    }

    #[test]
    fn shows_the_step_diff() {
        let mut app = analyzed();
        let text = screen(&mut app);
        assert!(text.contains("fn main()"), "{text}");
        assert!(text.contains("more();"), "{text}");
        // The file header travels with the chunk so the hunks have context.
        assert!(text.contains("src/main.rs"), "{text}");
    }

    #[test]
    fn before_analysis_the_step_picker_says_so() {
        let mut app = App::new(
            git::synthetic_review("HEAD"),
            vec![git::synthetic_file("src/main.rs", 2, 1)],
            Config::default(),
            Arc::new(Runtime::new().unwrap()),
        );
        let text = screen(&mut app);
        assert!(text.contains("a: split"), "{text}");
        press(&mut app, KeyCode::Char('S'));
        let text = screen(&mut app);
        assert!(text.contains("press a to split"), "{text}");
    }

    #[test]
    fn hiding_the_summary_gives_the_diff_the_room() {
        let mut app = analyzed();
        app.show_summary = false;
        let text = screen(&mut app);
        assert!(!text.contains("What changes"), "{text}");
        assert!(text.contains("fn main()"), "{text}");
    }

    #[test]
    fn a_narrow_terminal_does_not_panic() {
        let mut app = analyzed();
        for width in [20u16, 40, 60, 80, 200] {
            for height in [5u16, 10, 40] {
                let _ = render(&mut app, width, height);
            }
        }
    }

    #[test]
    fn a_diff_that_has_not_loaded_yet_is_handled() {
        let mut app = analyzed();
        app.diffs.clear();
        let text = screen(&mut app);
        assert!(text.contains("Loading"), "{text}");
    }

    #[test]
    fn an_empty_diff_renders() {
        let mut app = App::new(
            git::synthetic_review("HEAD"),
            Vec::new(),
            Config::default(),
            Arc::new(Runtime::new().unwrap()),
        );
        let text = screen(&mut app);
        assert!(text.contains("No changes"), "{text}");
    }

    #[test]
    fn help_lists_the_splitting_keys() {
        let mut app = analyzed();
        app.help_open = true;
        let text = screen(&mut app);
        assert!(text.contains("split the diff"), "{text}");
        assert!(text.contains("draw / show the diff's data flow"), "{text}");
    }

    #[test]
    fn unscoped_shows_every_file() {
        let mut app = analyzed();
        app.step_filter = false;
        assert!(!app.scoped());
        assert_eq!(app.listed_count(), 1);
    }

    #[test]
    fn a_failed_analysis_is_reported_in_the_footer() {
        let mut app = analyzed();
        app.analysis_state = AnalysisState::Failed("connection refused".to_string());
        app.verification = None;
        let text = screen(&mut app);
        assert!(text.contains("connection refused"), "{text}");
    }

    #[test]
    fn step_selection_moves_the_file_list() {
        let mut app = analyzed();
        app.steps.push(Step {
            plan: crate::split::StepPlan {
                title: "Second".to_string(),
                hunks: vec![],
            },
            summary: String::new(),
            rationale: String::new(),
            risks: Vec::new(),
            added: 0,
            removed: 0,
        });
        app.select_step(1);
        assert_eq!(app.selected_step(), 1);
        // The second step owns no files, so the list empties rather than
        // showing the first step's.
        assert_eq!(app.listed_count(), 0);
    }

    fn press(app: &mut App, code: ratatui::crossterm::event::KeyCode) {
        app.handle_key(ratatui::crossterm::event::KeyEvent::new(
            code,
            ratatui::crossterm::event::KeyModifiers::NONE,
        ));
    }

    fn two_files() -> App {
        let patches: Arc<Vec<FilePatch>> = Arc::new(crate::split::split_patch(PATCH));
        let mut app = App::new(
            git::synthetic_review("HEAD"),
            vec![
                git::synthetic_file("src/main.rs", 2, 1),
                git::synthetic_file("README.md", 1, 1),
            ],
            Config::default(),
            Arc::new(Runtime::new().unwrap()),
        );
        app.set_patches(patches);
        app.steps = vec![
            Step {
                plan: crate::split::StepPlan {
                    title: "Main".to_string(),
                    hunks: vec![(0, 0)],
                },
                summary: "Main changes.".to_string(),
                rationale: String::new(),
                risks: Vec::new(),
                added: 2,
                removed: 1,
            },
            Step {
                plan: crate::split::StepPlan {
                    title: "Docs".to_string(),
                    hunks: vec![(1, 0)],
                },
                summary: "Docs changes.".to_string(),
                rationale: String::new(),
                risks: Vec::new(),
                added: 1,
                removed: 1,
            },
        ];
        app.ensure_diff();
        // Mirrors what `collect_analysis` does when a split lands.
        app.rebuild_displayed();
        app
    }

    #[test]
    fn x_toggles_step_scoping() {
        let mut app = two_files();
        // Scoped by default, so only the first step's file is listed.
        assert!(app.scoped());
        assert_eq!(app.listed_count(), 1);
        press(&mut app, KeyCode::Char('x'));
        assert!(!app.scoped());
        assert_eq!(app.listed_count(), 2);
        press(&mut app, KeyCode::Char('x'));
        assert!(app.scoped());
        assert_eq!(app.listed_count(), 1);
    }

    #[test]
    fn scrolling_back_to_a_cached_file_still_shows_its_diff() {
        let mut app = two_files();
        // `App::new` starts a git fetch for the first file before any patches
        // exist; drop it so the test only exercises the synchronous and the
        // cached paths.
        app.loading = None;
        app.receiver = None;
        // List every file, so both can be visited.
        press(&mut app, KeyCode::Char('x'));
        assert_eq!(app.listed_count(), 2);
        // Visit the second file, then go back to the first: its diff is in
        // the cache by now, and the view has to be rebuilt for it rather than
        // left cleared by the selection change.
        press(&mut app, KeyCode::Char('j'));
        assert!(app.visible_len() > 0);
        press(&mut app, KeyCode::Char('k'));
        assert!(app.visible_len() > 0);
        let text = screen(&mut app);
        assert!(text.contains("more();"), "{text}");
    }

    fn keys(app: &mut App, keys: &str) {
        for c in keys.chars() {
            press(app, KeyCode::Char(c));
        }
    }

    #[test]
    fn a_count_with_g_goes_to_that_step() {
        let mut app = two_files();
        press(&mut app, KeyCode::Char('S'));
        // A digit on its own is only the start of a count.
        keys(&mut app, "2");
        assert_eq!(app.selected_step(), 0);
        keys(&mut app, "G");
        assert_eq!(app.selected_step(), 1);
        keys(&mut app, "1gg");
        assert_eq!(app.selected_step(), 0);
        // Out of range clamps rather than panicking.
        keys(&mut app, "99G");
        assert_eq!(app.selected_step(), 1);
    }

    #[test]
    fn a_count_repeats_j_and_k() {
        let mut app = analyzed();
        app.focus = Pane::Diff;
        let last = app.visible.len() - 1;
        assert!(last >= 2);
        keys(&mut app, "2j");
        assert_eq!(app.cursor, 2);
        keys(&mut app, "1k");
        assert_eq!(app.cursor, 1);
        keys(&mut app, "100j");
        assert_eq!(app.cursor, last);
        // A key that takes no count drops it.
        keys(&mut app, "5");
        press(&mut app, KeyCode::Esc);
        keys(&mut app, "k");
        assert_eq!(app.cursor, last - 1);
    }

    #[test]
    fn a_count_with_g_goes_to_a_line_of_the_new_file() {
        let mut app = analyzed();
        app.focus = Pane::Diff;
        let new_no = |app: &App| {
            let diff = app.current_diff().unwrap();
            diff.lines[app.visible[app.cursor]].new_no
        };
        keys(&mut app, "3G");
        assert_eq!(new_no(&app), Some(3));
        assert_eq!(app.message, None);
        keys(&mut app, "gg");
        assert_eq!(app.cursor, 0);
        keys(&mut app, "2gg");
        assert_eq!(new_no(&app), Some(2));
        // Past the end of the diff: the last numbered line, with a note.
        keys(&mut app, "99G");
        assert_eq!(new_no(&app), Some(4));
        assert!(app.message.as_deref().unwrap().contains("line 99"));
    }

    #[test]
    fn bracket_s_moves_between_steps() {
        let mut app = two_files();
        press(&mut app, KeyCode::Char(']'));
        press(&mut app, KeyCode::Char('s'));
        assert_eq!(app.selected_step(), 1);
        press(&mut app, KeyCode::Char(']'));
        press(&mut app, KeyCode::Char('s'));
        // Wraps around.
        assert_eq!(app.selected_step(), 0);
        press(&mut app, KeyCode::Char('['));
        press(&mut app, KeyCode::Char('s'));
        assert_eq!(app.selected_step(), 1);
    }

    #[test]
    fn s_toggles_the_summary_pane() {
        let mut app = two_files();
        assert!(app.show_summary());
        press(&mut app, KeyCode::Char('s'));
        assert!(!app.show_summary());
        press(&mut app, KeyCode::Char('s'));
        assert!(app.show_summary());
    }

    #[test]
    fn tab_cycles_all_three_panes() {
        let mut app = two_files();
        app.focus = Pane::Files;
        let seen = [
            app.focus(),
            {
                press(&mut app, KeyCode::Tab);
                app.focus()
            },
            {
                press(&mut app, KeyCode::Tab);
                app.focus()
            },
            {
                press(&mut app, KeyCode::Tab);
                app.focus()
            },
        ];
        assert_eq!(seen, [Pane::Files, Pane::Summary, Pane::Diff, Pane::Files]);
    }

    #[test]
    fn h_and_l_cycle_panes_and_skip_a_hidden_summary() {
        let mut app = two_files();
        app.focus = Pane::Files;
        press(&mut app, KeyCode::Char('h'));
        assert_eq!(app.focus(), Pane::Diff);
        press(&mut app, KeyCode::Char('l'));
        assert_eq!(app.focus(), Pane::Files);

        // With the summary rendered, l moves to it; h comes back.
        press(&mut app, KeyCode::Char('l'));
        assert_eq!(app.focus(), Pane::Summary);
        press(&mut app, KeyCode::Char('h'));
        assert_eq!(app.focus(), Pane::Files);

        // Hiding the summary makes the diff the next pane to the right.
        press(&mut app, KeyCode::Char('s'));
        press(&mut app, KeyCode::Char('l'));
        assert_eq!(app.focus(), Pane::Diff);
        press(&mut app, KeyCode::Char('h'));
        assert_eq!(app.focus(), Pane::Files);

        // Arrow keys do the same as h and l.
        press(&mut app, KeyCode::Right);
        assert_eq!(app.focus(), Pane::Diff);
        press(&mut app, KeyCode::Left);
        assert_eq!(app.focus(), Pane::Files);
    }

    #[test]
    fn hiding_the_summary_under_the_cursor_moves_to_the_diff() {
        let mut app = two_files();
        app.focus = Pane::Summary;
        press(&mut app, KeyCode::Char('s'));
        assert_eq!(app.focus(), Pane::Diff);
    }

    #[test]
    fn a_second_key_that_is_not_a_motion_falls_through() {
        let mut app = two_files();
        // `]` then something that is not `c` or `s`: the `]` is dropped and
        // the stray key is handled on its own.
        press(&mut app, KeyCode::Char(']'));
        press(&mut app, KeyCode::Char('x'));
        assert_eq!(app.selected_step(), 0);
        assert!(!app.scoped());
    }

    #[test]
    fn step_navigation_with_j_and_k() {
        let mut app = two_files();
        press(&mut app, KeyCode::Char('S'));
        assert!(app.show_steps());
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(app.selected_step(), 1);
        press(&mut app, KeyCode::Char('k'));
        assert_eq!(app.selected_step(), 0);
        // Keys stay in the popup: j did not move the file list.
        assert_eq!(app.selected, 0);
    }

    #[test]
    fn the_step_picker_keeps_a_pick_and_reverts_a_cancel() {
        let mut app = two_files();
        app.focus = Pane::Diff;
        press(&mut app, KeyCode::Char('S'));
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(app.selected_step(), 1);
        press(&mut app, KeyCode::Esc);
        assert!(!app.show_steps());
        assert_eq!(app.selected_step(), 0);
        assert_eq!(app.focus(), Pane::Diff);

        press(&mut app, KeyCode::Char('S'));
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Enter);
        assert!(!app.show_steps());
        assert_eq!(app.selected_step(), 1);
        // Picking a step moves on to its files.
        assert_eq!(app.focus(), Pane::Files);
    }

    #[test]
    fn the_step_picker_draws_over_the_panes() {
        let mut app = two_files();
        let closed = screen(&mut app);
        assert!(!closed.contains("Steps (2)"), "{closed}");
        press(&mut app, KeyCode::Char('S'));
        let open = screen(&mut app);
        assert!(open.contains("Steps (2)"), "{open}");
        assert!(open.contains("enter pick"), "{open}");
        assert!(open.contains(" STEPS "), "{open}");
        // It still fits on a narrow terminal, which the old column did not.
        let narrow = render(&mut app, 50, 12);
        assert!(narrow.contains("Steps (2)"), "{narrow}");
    }

    #[test]
    fn files_and_patches_are_matched_by_path_not_position() {
        // The file list was read before README.md changed and in a different
        // order than the patch, and lists a file the patch no longer has.
        let patches: Arc<Vec<FilePatch>> = Arc::new(crate::split::split_patch(PATCH));
        let mut app = App::new(
            git::synthetic_review("worktree"),
            vec![
                git::synthetic_file("gone.rs", 1, 0),
                git::synthetic_file("src/main.rs", 2, 1),
            ],
            Config::default(),
            Arc::new(Runtime::new().unwrap()),
        );
        app.loading = None;
        app.receiver = None;
        app.set_patches(patches);
        assert_eq!(app.patch_of, vec![None, Some(0)]);
        assert_eq!(app.file_of, vec![Some(1), None]);

        // Step 1 owns src/main.rs's hunk, which is file 1 in the list.
        app.steps = vec![Step {
            plan: crate::split::StepPlan {
                title: "Main".to_string(),
                hunks: vec![(0, 0)],
            },
            summary: String::new(),
            rationale: String::new(),
            risks: Vec::new(),
            added: 2,
            removed: 1,
        }];
        app.rebuild_displayed();
        assert_eq!(app.displayed, vec![1]);
        assert_eq!(
            app.chunk_text(1),
            app.patches.as_ref().unwrap()[0].chunk(&[0])
        );
        // The stale file has no patch, so it falls back to git, never to
        // another file's hunks.
        assert_eq!(app.chunk_text(0), "");
        assert_eq!(
            app.step_paths(&app.steps[0]),
            vec!["src/main.rs".to_string()]
        );
    }

    #[test]
    fn a_patch_with_no_file_is_marked_and_the_drift_note_stays() {
        // README.md changed after the file list was read, and gone.rs was
        // reverted: each side has a file the other lacks.
        let patches: Arc<Vec<FilePatch>> = Arc::new(crate::split::split_patch(PATCH));
        let mut app = App::new(
            git::synthetic_review("worktree"),
            vec![
                git::synthetic_file("src/main.rs", 2, 1),
                git::synthetic_file("gone.rs", 1, 0),
            ],
            Config::default(),
            Arc::new(Runtime::new().unwrap()),
        );
        app.loading = None;
        app.receiver = None;
        app.set_patches(patches);
        app.steps = vec![Step {
            plan: crate::split::StepPlan {
                title: "Everything".to_string(),
                hunks: vec![(0, 0), (1, 0)],
            },
            summary: String::new(),
            rationale: String::new(),
            risks: Vec::new(),
            added: 3,
            removed: 2,
        }];
        app.rebuild_displayed();

        // The list can only show the file it has; the summary still names
        // both, and says which one the list is missing.
        assert_eq!(app.displayed, vec![0]);
        assert_eq!(
            app.step_paths(&app.steps[0]),
            vec![
                "src/main.rs".to_string(),
                "README.md (not listed)".to_string()
            ]
        );
        let note = app.drift_note().expect("the lists disagree");
        assert!(note.contains("1 file not listed"), "{note}");
        assert!(note.contains("1 file not in the split"), "{note}");

        // A key press clears transient messages, not this.
        press(&mut app, KeyCode::Char('j'));
        let text = render(&mut app, 200, 30);
        assert!(text.contains("1 file not listed"), "{text}");
        assert!(text.contains("README.md (not listed)"), "{text}");
    }

    #[test]
    fn matching_lists_have_no_drift_note() {
        assert_eq!(two_files().drift_note(), None);
    }

    #[test]
    fn g_reaches_the_bottom_from_anywhere() {
        let mut app = two_files();
        app.loading = None;
        app.receiver = None;
        press(&mut app, KeyCode::Char('x'));
        app.focus = Pane::Files;
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char('G'));
        assert_eq!(app.selected_file_index(), Some(1));

        press(&mut app, KeyCode::Char('S'));
        app.select_step(1);
        press(&mut app, KeyCode::Char('G'));
        assert_eq!(app.selected_step(), 1);
        press(&mut app, KeyCode::Enter);

        app.focus = Pane::Diff;
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Char('G'));
        assert_eq!(app.cursor + 1, app.visible_len());
    }

    #[test]
    fn enter_on_a_diff_line_starts_annotation() {
        let mut app = analyzed();
        app.focus = Pane::Diff;
        app.jump_cursor(true);
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.focus(), Pane::Diff);
        let text = screen(&mut app);
        assert!(text.contains("COMMENT"), "{text}");
        assert!(text.contains("▌ ✎"), "{text}");
    }

    #[test]
    fn mouse_focuses_panes_and_moves_the_cursor_to_a_clicked_line() {
        let mut app = analyzed();
        let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
        let mut panes = None;
        terminal
            .draw(|frame| panes = Some(ui::draw(frame, &mut app)))
            .unwrap();
        let panes = panes.unwrap();
        let area = panes.diff_content();
        let click = |column, row| MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };
        app.focus = Pane::Diff;
        app.handle_mouse(click(1, 1), &panes);
        assert_eq!(app.focus(), Pane::Files);
        app.handle_mouse(click(area.x, 1), &panes);
        assert_eq!(app.focus(), Pane::Summary);

        let diff = app.current_diff().unwrap();
        let (index, column) = app
            .visible
            .iter()
            .enumerate()
            .find_map(|(index, &row)| {
                diff.lines[row]
                    .new_no
                    .map(|_| (index, area.x + (diff.old_width + diff.new_width) as u16))
            })
            .unwrap();
        assert_ne!(app.cursor, index);
        let row = area.y + index as u16;
        // A click on the code, away from the line numbers, still lands.
        app.handle_mouse(click(area.right() - 1, row), &panes);
        assert_eq!(app.focus(), Pane::Diff);
        assert_eq!(app.cursor, index);
        app.cursor = 0;
        app.handle_mouse(click(column, row), &panes);
        assert_eq!(app.cursor, index);
        // Below the last line there is nothing to move to.
        app.handle_mouse(click(area.x, area.bottom() - 1), &panes);
        assert_eq!(app.cursor, index);
    }

    #[test]
    fn mouse_selects_steps_and_files() {
        let mut app = analyzed();
        app.steps.push(app.steps[0].clone());
        app.files.push(git::synthetic_file("src/lib.rs", 1, 1));
        let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
        let click = |column, row| MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };

        // A click outside the open picker cancels it.
        press(&mut app, KeyCode::Char('S'));
        app.move_step(1);
        let mut panes = None;
        terminal
            .draw(|frame| panes = Some(ui::draw(frame, &mut app)))
            .unwrap();
        let panes = panes.unwrap();
        app.handle_mouse(click(0, 0), &panes);
        assert!(!app.show_steps());
        assert_eq!(app.selected_step(), 0);

        // A click on a step picks it.
        press(&mut app, KeyCode::Char('S'));
        let mut panes = None;
        terminal
            .draw(|frame| panes = Some(ui::draw(frame, &mut app)))
            .unwrap();
        let panes = panes.unwrap();
        let steps = panes.steps_content();
        app.handle_mouse(click(steps.x, steps.y + 1), &panes);
        assert!(!app.show_steps());
        assert_eq!(app.focus(), Pane::Files);
        assert_eq!(app.selected_step(), 1);

        let mut panes = None;
        terminal
            .draw(|frame| panes = Some(ui::draw(frame, &mut app)))
            .unwrap();
        let panes = panes.unwrap();

        app.step_filter = false;
        app.rebuild_displayed();
        let files = panes.files_content();
        app.handle_mouse(click(files.x, files.y + 1), &panes);
        assert_eq!(app.focus(), Pane::Files);
        assert_eq!(app.selected, 1);
    }

    #[test]
    fn mouse_wheel_scrolls_the_pane_under_the_pointer() {
        let mut app = analyzed();
        app.steps.push(app.steps[0].clone());
        let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
        let mut panes = None;
        terminal
            .draw(|frame| panes = Some(ui::draw(frame, &mut app)))
            .unwrap();
        let panes = panes.unwrap();
        let wheel = |kind, column, row| MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };

        let diff = panes.diff_content();
        assert_eq!(app.cursor, 0);
        app.handle_mouse(wheel(MouseEventKind::ScrollDown, diff.x, diff.y), &panes);
        assert!(app.cursor > 0);
        // Scrolling leaves focus where it was.
        assert_eq!(app.focus(), Pane::Files);
    }

    #[test]
    fn annotation_save_is_cumulative_and_cancel_is_not_a_save() {
        let mut app = analyzed();
        app.focus = Pane::Diff;
        app.jump_cursor(true);
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Enter);
        assert!(app.draft().is_some(), "empty input should not submit");
        press(&mut app, KeyCode::Esc);
        assert!(!app.clipboard_pending);
        assert!(app.draft().is_none());

        for (step, text) in ["quit? not through this prompt", "second café"]
            .into_iter()
            .enumerate()
        {
            // The second comment goes on the line above, not over the first.
            if step > 0 {
                press(&mut app, KeyCode::Char('k'));
            }
            press(&mut app, KeyCode::Enter);
            assert_eq!(app.draft().unwrap().text, "");
            for ch in text.chars() {
                press(&mut app, KeyCode::Char(ch));
            }
            press(&mut app, KeyCode::Enter);
            assert!(std::mem::take(&mut app.clipboard_pending));
            assert!(!app.should_quit);
        }
        assert_eq!(app.comments.len(), 2);

        let mut output = Vec::new();
        annotation::copy(&app.comments, &mut output).unwrap();
        let encoded = output
            .strip_prefix(b"\x1b]52;c;")
            .unwrap()
            .strip_suffix(b"\x1b\\")
            .unwrap();
        use base64::Engine;
        let decoded = String::from_utf8(
            base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            decoded,
            format!(
                "{}\nquit? not through this prompt\n\n{}\nsecond café",
                app.comments[0].anchor.label(),
                app.comments[1].anchor.label()
            )
        );

        let mut exported = Vec::new();
        annotation::export(app.comments(), &mut exported).unwrap();
        let [first, second] = app.comments() else {
            panic!("two comments");
        };
        assert!(first.quote.starts_with(['+', '-', ' ']));
        assert_eq!(
            String::from_utf8(exported).unwrap(),
            format!(
                "{}\n> {}\nquit? not through this prompt\n\n{}\n> {}\nsecond café\n",
                first.anchor.label(),
                first.quote,
                second.anchor.label(),
                second.quote
            )
        );
    }

    #[test]
    fn commenting_a_commented_line_edits_it_and_emptying_deletes_it() {
        let mut app = analyzed();
        app.focus = Pane::Diff;
        app.jump_cursor(true);
        let type_text = |app: &mut App, text: &str| {
            for ch in text.chars() {
                press(app, KeyCode::Char(ch));
            }
        };
        press(&mut app, KeyCode::Enter);
        type_text(&mut app, "first");
        press(&mut app, KeyCode::Enter);
        app.clipboard_pending = false;

        // Enter again opens the saved comment, not a second one.
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.draft().unwrap().text, "first");
        assert!(app.comments_at(app.cursor_line().unwrap()).is_empty());
        type_text(&mut app, " edit");
        press(&mut app, KeyCode::Enter);
        assert!(std::mem::take(&mut app.clipboard_pending));
        assert_eq!(app.comments.len(), 1);
        assert_eq!(app.comments[0].text, "first edit");

        // Esc abandons an edit and keeps the comment as it was.
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Backspace);
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.comments[0].text, "first edit");
        assert_eq!(app.comments_at(app.cursor_line().unwrap()), ["first edit"]);
        assert!(!app.clipboard_pending);

        // Clearing it and saving deletes it.
        press(&mut app, KeyCode::Enter);
        for _ in 0.."first edit".len() {
            press(&mut app, KeyCode::Backspace);
        }
        press(&mut app, KeyCode::Enter);
        assert!(app.draft().is_none());
        assert!(app.comments.is_empty());
        assert!(app.clipboard_pending);
    }

    #[test]
    fn comments_are_drafted_and_shown_under_their_line() {
        let mut app = analyzed();
        app.focus = Pane::Diff;
        app.jump_cursor(true);
        press(&mut app, KeyCode::Enter);
        for ch in "needs a test".chars() {
            press(&mut app, KeyCode::Char(ch));
        }
        let rows =
            |app: &mut App| -> Vec<String> { screen(app).lines().map(str::to_string).collect() };
        let line = app.cursor_line().unwrap();
        let code = app.current_diff().unwrap().lines[line].text.clone();
        let drafting = rows(&mut app);
        let at = drafting.iter().position(|row| row.contains(&code)).unwrap();
        assert!(drafting[at + 1].contains("✎ needs a test"), "{drafting:#?}");

        press(&mut app, KeyCode::Enter);
        app.clipboard_pending = false;
        let saved = rows(&mut app);
        let at = saved.iter().position(|row| row.contains(&code)).unwrap();
        assert!(saved[at + 1].contains("▌ needs a test"), "{saved:#?}");
        assert!(!saved[at + 1].contains('✎'));

        // The comment row maps to no line, so a click on it moves nothing.
        assert_eq!(app.diff_rows.iter().filter(|row| row.is_none()).count(), 1);
    }

    #[test]
    fn multiline_paste_is_text_not_navigation_or_submission() {
        let mut app = analyzed();
        app.focus = Pane::Diff;
        app.jump_cursor(true);
        press(&mut app, KeyCode::Enter);
        app.handle_paste("line one\r\nq\t?\x1b");
        assert_eq!(app.draft().unwrap().text, "line one q ?");
        assert!(!app.clipboard_pending);
        assert!(!app.should_quit);
    }

    #[test]
    fn arrow_keys_move_the_draft_cursor_and_editing_follows_it() {
        let mut app = analyzed();
        app.focus = Pane::Diff;
        app.jump_cursor(true);
        press(&mut app, KeyCode::Enter);
        let type_text = |app: &mut App, text: &str| {
            for ch in text.chars() {
                press(app, KeyCode::Char(ch));
            }
        };
        type_text(&mut app, "café");
        assert_eq!(app.draft_cursor(), 4);

        // Left moves one char at a time, over a multibyte char too.
        press(&mut app, KeyCode::Left);
        press(&mut app, KeyCode::Left);
        assert_eq!(app.draft_cursor(), 2);
        type_text(&mut app, "X");
        assert_eq!(app.draft().unwrap().text, "caXfé");
        assert_eq!(app.draft_cursor(), 3);
        // Backspace removes the char before the cursor, not the last one.
        press(&mut app, KeyCode::Backspace);
        assert_eq!(app.draft().unwrap().text, "café");
        assert_eq!(app.draft_cursor(), 2);
        // Paste and Delete act at the cursor as well.
        app.handle_paste("!");
        assert_eq!(app.draft().unwrap().text, "ca!fé");
        assert_eq!(app.draft_cursor(), 3);
        press(&mut app, KeyCode::Delete);
        assert_eq!(app.draft().unwrap().text, "ca!é");
        assert_eq!(app.draft_cursor(), 3);

        // The ends stop instead of running past the text.
        press(&mut app, KeyCode::Home);
        press(&mut app, KeyCode::Left);
        assert_eq!(app.draft_cursor(), 0);
        press(&mut app, KeyCode::Backspace);
        assert_eq!(app.draft().unwrap().text, "ca!é");
        press(&mut app, KeyCode::End);
        press(&mut app, KeyCode::Right);
        assert_eq!(app.draft_cursor(), 4);

        // Editing a saved comment opens at its end, ready to append.
        press(&mut app, KeyCode::Enter);
        app.clipboard_pending = false;
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.draft_cursor(), "ca!é".chars().count());
        press(&mut app, KeyCode::Left);
        type_text(&mut app, "?");
        assert_eq!(app.draft().unwrap().text, "ca!?é");
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.comments[0].text, "ca!?é");
    }

    #[test]
    fn the_wheel_moves_the_open_step_picker() {
        let mut app = two_files();
        press(&mut app, KeyCode::Char('S'));
        let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
        let mut panes = None;
        terminal
            .draw(|frame| panes = Some(ui::draw(frame, &mut app)))
            .unwrap();
        let panes = panes.unwrap();
        let wheel = |kind| MouseEvent {
            kind,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        };
        app.handle_mouse(wheel(MouseEventKind::ScrollDown), &panes);
        assert_eq!(app.selected_step(), 1);
        app.handle_mouse(wheel(MouseEventKind::ScrollUp), &panes);
        assert_eq!(app.selected_step(), 0);
        assert!(app.show_steps());
    }

    fn chord(app: &mut App, character: char) {
        app.handle_key(KeyEvent::new(
            KeyCode::Char(character),
            KeyModifiers::CONTROL,
        ));
    }

    #[test]
    fn ctrl_letters_do_not_fire_the_bare_letter() {
        let mut app = two_files();
        app.loading = None;
        app.receiver = None;
        chord(&mut app, 'a');
        assert!(!app.is_analyzing());
        chord(&mut app, 'q');
        assert!(!app.should_quit);
        chord(&mut app, 'x');
        assert!(app.scoped());
        chord(&mut app, 's');
        assert!(app.show_summary());

        // The paging chords still page.
        press(&mut app, KeyCode::Char('x'));
        app.focus = Pane::Files;
        app.list_height = 10;
        chord(&mut app, 'd');
        assert_eq!(app.selected_file_index(), Some(1));
        chord(&mut app, 'u');
        assert_eq!(app.selected_file_index(), Some(0));

        // And they are not typed into a search.
        press(&mut app, KeyCode::Char('/'));
        chord(&mut app, 'w');
        press(&mut app, KeyCode::Char('m'));
        assert_eq!(app.search_query(), "m");
    }

    #[test]
    fn a_lone_g_does_nothing_in_the_summary() {
        let mut app = two_files();
        app.focus = Pane::Summary;
        app.summary_height = 1;
        app.summary_rows = 10;
        app.summary_scroll = 3;
        press(&mut app, KeyCode::Char('g'));
        assert_eq!(app.summary_scroll(), 3);
        press(&mut app, KeyCode::Char('g'));
        assert_eq!(app.summary_scroll(), 0);
    }

    #[test]
    fn q_quits() {
        let mut app = two_files();
        press(&mut app, KeyCode::Char('q'));
        assert!(app.should_quit);
    }

    /// A graph over [`PATCH`]: one edge per file, each citing its only hunk.
    fn flow_graph() -> Graph {
        let node = |id: &str| ai::FlowNode {
            id: id.into(),
            label: id.into(),
            kind: None,
        };
        let edge = |from: &str, to: &str, label: &str, hunk: &str| ai::FlowEdge {
            from: from.into(),
            to: to.into(),
            label: label.into(),
            note: Some(format!("{label} moves")),
            hunks: vec![hunk.into()],
        };
        let flow = ai::Flow {
            summary: "main now calls new(); the readme follows.".into(),
            nodes: vec![node("main"), node("new"), node("docs"), node("readme")],
            edges: vec![
                edge("main", "new", "args", "1.1"),
                edge("docs", "readme", "text", "2.1"),
            ],
        };
        Graph::new(flow, &crate::split::split_patch(PATCH))
    }

    #[test]
    fn the_graph_overlay_shows_the_drawing_and_every_edge() {
        let mut app = two_files();
        app.graph = Some(flow_graph());
        press(&mut app, KeyCode::Char('F'));
        assert!(app.show_graph());
        let text = screen(&mut app);
        for wanted in [
            "Data flow",
            "main now calls new()",
            "│ main │",
            "▼",
            "Edges",
        ] {
            assert!(text.contains(wanted), "missing {wanted:?} in\n{text}");
        }
        assert!(text.contains("main ──args──▶ new"), "{text}");
        assert!(text.contains("[2.1]"), "{text}");
        // Keys stay in the overlay: j moves the edge, not the file list.
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(app.graph_edge(), 1);
        assert_eq!(app.focus, Pane::Files);
        press(&mut app, KeyCode::Char('j'));
        assert_eq!(app.graph_edge(), 1, "stops at the last edge");
        press(&mut app, KeyCode::Esc);
        assert!(!app.show_graph());
    }

    #[test]
    fn enter_on_an_edge_jumps_to_its_hunk_in_its_step() {
        let mut app = two_files();
        app.graph = Some(flow_graph());
        press(&mut app, KeyCode::Char('F'));
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Enter);
        assert!(!app.show_graph());
        assert_eq!(app.selected_step(), 1, "the docs step owns hunk 2.1");
        assert_eq!(app.selected_file_index(), Some(1));
        assert_eq!(app.focus, Pane::Diff);
        let line = app.cursor_line().expect("a cursor line");
        let diff = app.current_diff().expect("the readme diff");
        assert_eq!(diff.hunks[0].line, line);
    }

    #[test]
    fn enter_without_a_split_shows_every_file() {
        let mut app = two_files();
        app.steps.clear();
        app.rebuild_displayed();
        app.graph = Some(flow_graph());
        press(&mut app, KeyCode::Char('F'));
        press(&mut app, KeyCode::Char('j'));
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.selected_file_index(), Some(1));
        assert_eq!(app.focus, Pane::Diff);
    }

    #[test]
    fn the_graph_scrolls_back_up_with_the_paging_keys() {
        let mut app = two_files();
        app.graph = Some(flow_graph());
        press(&mut app, KeyCode::Char('F'));
        // Short enough that the drawing and the list do not fit together.
        render(&mut app, 100, 12);
        let bottom = |app: &mut App| {
            press(app, KeyCode::Char('G'));
            render(app, 100, 12);
            let row = app.graph_scroll().0;
            assert!(row > 0, "the content should overflow");
            row
        };
        let end = bottom(&mut app);
        press(&mut app, KeyCode::Char('u'));
        assert!(app.graph_scroll().0 < end, "u scrolls up");
        let end = bottom(&mut app);
        chord(&mut app, 'u');
        assert!(app.graph_scroll().0 < end, "Ctrl-u scrolls up");
        bottom(&mut app);
        chord(&mut app, 'b');
        assert_eq!(app.graph_scroll().0, 0, "Ctrl-b pages up");
        bottom(&mut app);
        press(&mut app, KeyCode::Char('g'));
        press(&mut app, KeyCode::Char('g'));
        assert_eq!(app.graph_scroll().0, 0, "gg goes to the top");
        assert!(app.show_graph(), "chords and gg leave the overlay open");
    }

    #[test]
    fn k_on_the_first_edge_returns_to_the_drawing() {
        let mut app = two_files();
        app.graph = Some(flow_graph());
        press(&mut app, KeyCode::Char('F'));
        render(&mut app, 100, 12);
        press(&mut app, KeyCode::Char('G'));
        render(&mut app, 100, 12);
        assert!(app.graph_scroll().0 > 0);
        assert_eq!(app.graph_edge(), 0);
        press(&mut app, KeyCode::Char('k'));
        assert_eq!(app.graph_scroll().0, 0);
        assert_eq!(app.graph_edge(), 0);
        let text = render(&mut app, 100, 12);
        assert!(text.contains("│ main │"), "{text}");
    }

    #[test]
    fn y_copies_the_graph_and_q_hides_it() {
        let mut app = two_files();
        app.graph = Some(flow_graph());
        press(&mut app, KeyCode::Char('F'));
        press(&mut app, KeyCode::Char('y'));
        assert!(app.graph_copy_pending);
        press(&mut app, KeyCode::Char('q'));
        assert!(!app.show_graph());
        assert!(!app.should_quit, "q closes the overlay, not the app");
    }

    #[test]
    fn the_graph_needs_the_model() {
        let mut app = two_files();
        app.disable_ai();
        press(&mut app, KeyCode::Char('F'));
        assert!(!app.show_graph());
        assert!(app.message().unwrap_or_default().contains("model is off"));
    }

    #[test]
    fn a_running_or_failed_graph_says_so_in_the_overlay() {
        let mut app = two_files();
        app.graph_state = AnalysisState::Running;
        app.graph_open = true;
        let text = screen(&mut app);
        assert!(text.contains("drawing the data flow"), "{text}");
        app.graph_state = AnalysisState::Failed("model went away".into());
        let text = screen(&mut app);
        assert!(text.contains("model went away"), "{text}");
        assert!(text.contains("press r to try again"), "{text}");
    }
}
