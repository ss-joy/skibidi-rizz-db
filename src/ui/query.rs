//! A tab with a SQL editor and its results.

use super::{
    duration, em, empty_state, error_box,
    export::{self, locate, starts},
    grid::{Cell, Grid, GridEvent, Source},
    icon, icon_text, inspector, progress_line, table, thousands, workspace::ShowHistory, zoom,
};
use crate::db::{
    self, CancellationToken, Chunk, ColumnMeta, Database, Engine, Event, Kind, RunOptions, Schema,
    Session, complete, history, sql,
};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Selectable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{
        CompletionProvider, Editor, EditorState, Enter, IndentInline, InputEvent, Rope, RopeExt as _,
        highlight_contains,
    },
    menu::{DropdownMenu as _, PopupMenuItem},
    resizable::{h_resizable, resizable_panel, v_resizable},
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use lsp_types::{
    CompletionContext, CompletionItem, CompletionResponse, CompletionTextEdit,
    CompletionTriggerKind, TextEdit,
};
use std::{
    cell::RefCell,
    cmp::Ordering,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

actions!(query, [RunStatement, RunAll]);

/// Longer scripts would push everything else out of the history.
const MAX_HISTORY_PER_RUN: usize = 100;

/// Results are held in memory, so ad hoc queries stop here.
const MAX_ROWS: usize = 500_000;

/// How many statements of a script are shown above the results, around the one
/// that is selected. Thousands of buttons would slow down everything.
const MAX_TABS: usize = 100;

pub enum QueryEvent {
    /// The text was edited.
    Changed,
    /// A statement may have created, changed or dropped tables.
    SchemaChanged,
    ShowHistory,
}

#[derive(Default)]
pub struct ResultSet {
    columns: Vec<ColumnMeta>,
    chunks: Vec<Arc<Chunk>>,
    starts: Vec<usize>,
    rows: usize,
    /// Row numbers in display order, when sorted.
    order: Option<Arc<Vec<u32>>>,
}

impl ResultSet {
    fn push(&mut self, chunk: Chunk) {
        self.starts.push(self.rows);
        self.rows += chunk.len();
        self.chunks.push(Arc::new(chunk));
    }
}

impl Source for ResultSet {
    fn rows(&self) -> u64 {
        self.rows as u64
    }

    fn cell(&self, row: u64, col: usize) -> Cell<'_> {
        let row = match &self.order {
            Some(order) => order.get(row as usize).map_or(usize::MAX, |row| *row as usize),
            None => row as usize,
        };
        if row >= self.rows {
            return Cell::Missing;
        }
        let (chunk, row) = locate(&self.starts, row);
        self.chunks[chunk].get(row, col).map_or(Cell::Null, Cell::Text)
    }
}

/// Sorts by one column: numbers by value, the rest as text, NULLs last.
fn sort_rows(chunks: &[Arc<Chunk>], col: usize, kind: Kind, descending: bool) -> Vec<u32> {
    fn sorted<K>(
        keys: Vec<Option<K>>,
        descending: bool,
        compare: impl Fn(&K, &K) -> Ordering,
    ) -> Vec<u32> {
        let mut order: Vec<u32> = (0..keys.len() as u32).collect();
        order.sort_by(|a, b| match (&keys[*a as usize], &keys[*b as usize]) {
            (Some(a), Some(b)) if descending => compare(b, a),
            (Some(a), Some(b)) => compare(a, b),
            (a, b) => b.is_some().cmp(&a.is_some()),
        });
        order
    }
    let cells = || chunks.iter().flat_map(|c| (0..c.len()).map(move |row| c.get(row, col)));
    let number = |text: &str| text.replace(['$', ','], "").parse::<f64>().ok();
    match kind {
        // SQLite can have any value in any column.
        Kind::Integer if cells().flatten().all(|c| c.parse::<i128>().is_ok()) => {
            let keys: Vec<Option<i128>> = cells().map(|c| c?.parse().ok()).collect();
            sorted(keys, descending, Ord::cmp)
        }
        Kind::Integer | Kind::Number => {
            // Text comes after all numbers.
            let keys: Vec<Option<(Option<f64>, &str)>> =
                cells().map(|c| c.map(|c| (number(c), c))).collect();
            sorted(keys, descending, |a, b| match (&a.0, &b.0) {
                (Some(a), Some(b)) => a.total_cmp(b),
                (None, None) => a.1.cmp(b.1),
                (a, b) => a.is_none().cmp(&b.is_none()),
            })
        }
        _ => sorted(cells().collect::<Vec<Option<&str>>>(), descending, |a, b| a.cmp(b)),
    }
}

enum Status {
    Running,
    Done { summary: String, elapsed: Duration },
    Failed(String),
}

struct Outcome {
    statement: String,
    status: Status,
    grid: Option<Entity<Grid<ResultSet>>>,
    sort: Option<(usize, bool)>,
    _subscription: Option<Subscription>,
}

enum Message {
    Started(String),
    Columns(Vec<ColumnMeta>),
    Rows(Chunk),
    Done { result: Result<db::Done, String>, elapsed: Duration, in_transaction: bool },
}

pub struct QueryView {
    db: Arc<Database>,
    pub title: SharedString,
    editor: Entity<EditorState>,
    schema: Rc<RefCell<Arc<Schema>>>,
    /// Opened on the first run and kept, so that transactions and session
    /// settings work across runs.
    session: Arc<tokio::sync::Mutex<Session>>,
    running: Option<CancellationToken>,
    in_transaction: bool,
    /// Others can't see that before the transaction is over.
    schema_changed: bool,
    outcomes: Vec<Outcome>,
    active: usize,
    tabs_scroll: ScrollHandle,
    inspecting: bool,
    exporting: bool,
    /// The text as it came from the history.
    recalled: Option<String>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<QueryEvent> for QueryView {}

impl Drop for QueryView {
    fn drop(&mut self) {
        if let Some(cancel) = &self.running {
            cancel.cancel();
        }
    }
}

impl QueryView {
    pub fn new(
        db: Arc<Database>,
        schema: Arc<Schema>,
        title: SharedString,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let schema = Rc::new(RefCell::new(schema));
        let editor = cx.new(|cx| {
            let mut editor = EditorState::new(window, cx)
                .language("sql")
                .line_number(true)
                .folding(false)
                .indent_guides(false)
                .searchable(true)
                .placeholder("SELECT …")
                .default_value(text.to_string());
            let lsp = editor.lsp_mut();
            lsp.completion_provider =
                Some(Rc::new(Completions { schema: schema.clone(), engine: db.engine() }));
            lsp.completion_menu.max_width = px(420.);
            lsp.set_completion_highlighter(Rc::new(|typed, item| {
                // Without the names and dots in front.
                let is_word = |c: char| c.is_alphanumeric() || c == '_';
                highlight_contains(&typed[typed.trim_end_matches(is_word).len()..], item)
            }));
            editor
        });
        let subscriptions = vec![cx.subscribe(&editor, |_, _, event, cx| {
            if matches!(event, InputEvent::Change) {
                cx.emit(QueryEvent::Changed);
            }
        })];
        Self {
            db,
            title,
            editor,
            schema,
            session: Default::default(),
            running: None,
            in_transaction: false,
            schema_changed: false,
            outcomes: Vec::new(),
            active: 0,
            tabs_scroll: ScrollHandle::new(),
            inspecting: false,
            exporting: false,
            recalled: None,
            _subscriptions: subscriptions,
        }
    }

    pub fn in_transaction(&self) -> bool {
        self.in_transaction
    }

    pub fn text(&self, cx: &App) -> String {
        self.editor.read(cx).value().to_string()
    }

    pub fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.editor.update(cx, |editor, cx| editor.focus(window, cx));
    }

    pub fn set_schema(&mut self, schema: Arc<Schema>) {
        *self.schema.borrow_mut() = schema;
    }

    /// Whether another statement can take the place of this one without
    /// losing anything the user wrote or is in the middle of.
    pub fn is_spare(&self, cx: &App) -> bool {
        let text = self.text(cx);
        self.running.is_none()
            && !self.in_transaction
            && (text.trim().is_empty() || self.recalled.as_ref() == Some(&text))
    }

    /// Replaces the text with a statement from the history.
    pub fn recall(&mut self, sql: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.text(cx) != sql {
            self.outcomes.clear();
            self.active = 0;
            self.editor.update(cx, |editor, cx| editor.set_value(sql.clone(), window, cx));
            cx.emit(QueryEvent::Changed);
        }
        self.recalled = Some(sql);
        cx.notify();
    }

    // Running

    /// Runs the selection, or else the statement at the cursor.
    pub fn run(&mut self, all: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.running.is_some() {
            return;
        }
        let engine = self.db.engine();
        let (text, selection, cursor) = {
            let editor = self.editor.read(cx);
            (editor.value().to_string(), editor.selected_range(), editor.cursor())
        };
        let statements: Vec<String> = if all {
            sql::split(engine, &text).into_iter().map(|r| text[r].to_string()).collect()
        } else if !selection.is_empty() {
            let selected = &text[selection];
            sql::split(engine, selected).into_iter().map(|r| selected[r].to_string()).collect()
        } else {
            sql::statement_at(engine, &text, cursor).map(|r| text[r].to_string()).into_iter().collect()
        };
        if statements.is_empty() {
            return;
        }
        let cancel = CancellationToken::new();
        self.running = Some(cancel.clone());
        self.outcomes.clear();
        self.active = 0;

        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let (config, session) = (self.db.config.clone(), self.session.clone());
        db::runtime().spawn(async move {
            let mut session = session.lock().await;
            let place = history::Place::of(&config);
            for (ix, statement) in statements.into_iter().enumerate() {
                let _ = sender.send(Message::Started(statement.clone()));
                let start = Instant::now();
                let mut rows = None;
                // Complete, because the results can be exported and copied.
                let options =
                    RunOptions { max_rows: MAX_ROWS, max_binary: usize::MAX, ..Default::default() };
                let result = session
                    .run(&config, &statement, &options, &cancel, &mut |event| {
                        let _ = sender.send(match event {
                            Event::Columns(columns) => {
                                rows = Some(0);
                                Message::Columns(columns)
                            }
                            Event::Rows(chunk) => {
                                *rows.get_or_insert(0) += chunk.len() as u64;
                                Message::Rows(chunk)
                            }
                        });
                    })
                    .await;
                let elapsed = start.elapsed();
                let failed = result.is_err();
                if ix < MAX_HISTORY_PER_RUN {
                    remember(&place, statement, rows, &result, elapsed);
                }
                let in_transaction = session.in_transaction();
                let _ = sender.send(Message::Done { result, elapsed, in_transaction });
                if failed {
                    break;
                }
            }
        });

        cx.spawn_in(window, async move |this, cx| {
            while let Some(message) = receiver.recv().await {
                let updated =
                    this.update_in(cx, |this, window, cx| this.receive(message, window, cx));
                if updated.is_err() {
                    return;
                }
            }
            this.update(cx, |this, cx| {
                this.running = None;
                if !this.in_transaction && std::mem::take(&mut this.schema_changed) {
                    cx.emit(QueryEvent::SchemaChanged);
                }
                // Prefer showing rows over "Done" messages.
                if this.outcomes.last().is_some_and(|o| {
                    o.grid.is_none() && !matches!(o.status, Status::Failed(_))
                }) && let Some(ix) = this.outcomes.iter().rposition(|o| o.grid.is_some())
                {
                    this.select(ix);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// Shows the result of this statement.
    fn select(&mut self, ix: usize) {
        self.active = ix;
        self.tabs_scroll.scroll_to_item(ix - self.first_tab());
    }

    fn first_tab(&self) -> usize {
        let last = self.outcomes.len().saturating_sub(MAX_TABS);
        self.active.saturating_sub(MAX_TABS / 2).min(last)
    }

    fn receive(&mut self, message: Message, window: &mut Window, cx: &mut Context<Self>) {
        if let Message::Started(statement) = message {
            self.outcomes.push(Outcome {
                statement,
                status: Status::Running,
                grid: None,
                sort: None,
                _subscription: None,
            });
            self.select(self.outcomes.len() - 1);
            return cx.notify();
        }
        let ix = self.outcomes.len() - 1;
        match message {
            Message::Started(_) => {}
            Message::Columns(columns) => {
                let grid = cx.new(|cx| {
                    let source = ResultSet { columns: columns.clone(), ..Default::default() };
                    Grid::new(source, columns, cx)
                });
                let subscription = cx.subscribe_in(&grid, window, move |this, _, event, window, cx| {
                    this.on_grid(ix, event, window, cx)
                });
                let outcome = &mut self.outcomes[ix];
                outcome.grid = Some(grid);
                outcome._subscription = Some(subscription);
            }
            Message::Rows(rows) => {
                if let Some(grid) = &self.outcomes[ix].grid {
                    grid.update(cx, |grid, cx| {
                        let first = grid.source.rows == 0;
                        grid.source.push(rows);
                        if first {
                            grid.fit_columns();
                        }
                        cx.notify();
                    });
                }
            }
            Message::Done { result, elapsed, in_transaction } => {
                self.in_transaction = in_transaction;
                let outcome = &mut self.outcomes[ix];
                let statement = &outcome.statement;
                outcome.status = match result {
                    Ok(done) => {
                        self.schema_changed |= sql::changes_schema(statement);
                        let rows = outcome.grid.as_ref().map(|g| g.read(cx).source.rows as u64);
                        let summary = summarize(statement, rows, &done);
                        Status::Done { summary, elapsed }
                    }
                    Err(error) => Status::Failed(error),
                };
            }
        }
        cx.notify();
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        if let Some(cancel) = &self.running {
            cancel.cancel();
        }
        cx.notify();
    }

    fn on_grid(
        &mut self,
        ix: usize,
        event: &GridEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            GridEvent::Sort(col) => {
                let sort = match self.outcomes[ix].sort {
                    Some((sorted, true)) if sorted == *col => None,
                    Some((sorted, false)) if sorted == *col => Some((*col, true)),
                    _ => Some((*col, false)),
                };
                self.sort(ix, sort, cx);
            }
            GridEvent::SortBy { col, descending } => self.sort(ix, Some((*col, *descending)), cx),
            GridEvent::Open => {
                self.inspecting = true;
                cx.notify();
            }
            GridEvent::Selected => cx.notify(),
            GridEvent::Copied(result) => table::notify_copied(result, window, cx),
            GridEvent::Visible
            | GridEvent::Filter { .. }
            | GridEvent::Condition(_)
            | GridEvent::Follow { .. }
            // Results of a query can't be edited.
            | GridEvent::Edit(..)
            | GridEvent::Edited { .. }
            | GridEvent::Revert(..)
            | GridEvent::AddRow
            | GridEvent::Duplicate
            | GridEvent::Delete { .. }
            | GridEvent::Tick { .. }
            | GridEvent::TickAll
            | GridEvent::StopPicking => {}
        }
    }

    fn sort(&mut self, ix: usize, sort: Option<(usize, bool)>, cx: &mut Context<Self>) {
        // Rows still arriving would not be part of the order.
        if self.running.is_some() {
            return;
        }
        let outcome = &mut self.outcomes[ix];
        let Some(grid) = outcome.grid.clone() else { return };
        outcome.sort = sort;
        grid.update(cx, |grid, cx| {
            grid.set_sort(sort);
            cx.notify();
        });
        let chunks = grid.read(cx).source.chunks.clone();
        let kinds: Vec<_> = grid.read(cx).source.columns.iter().map(|c| c.kind).collect();
        let task = cx.background_spawn(async move {
            sort.map(|(col, descending)| {
                Arc::new(sort_rows(&chunks, col, kinds[col], descending))
            })
        });
        cx.spawn(async move |this, cx| {
            let order = task.await;
            this.update(cx, |this, cx| {
                // Another click or run may have happened in the meantime.
                if this.outcomes.get(ix).is_none_or(|o| o.sort != sort) {
                    return;
                }
                grid.update(cx, |grid, cx| {
                    grid.source.order = order;
                    grid.clear_selection();
                    grid.scroll_to_top();
                    cx.notify();
                });
            })
            .ok();
        })
        .detach();
    }

    fn export(&mut self, format: &'static str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(grid) = self.outcomes.get(self.active).and_then(|o| o.grid.clone()) else {
            return;
        };
        let source = &grid.read(cx).source;
        let rows = export::Rows::Loaded {
            columns: source.columns.clone(),
            chunks: source.chunks.clone(),
            order: source.order.clone(),
        };
        debug_assert_eq!(starts(&source.chunks), source.starts);
        self.exporting = true;
        let cancel = CancellationToken::new();
        table::save_export(rows, format!("query.{format}"), cancel, window, cx, |this, cx| {
            this.exporting = false;
            cx.notify();
        });
        cx.notify();
    }

    // Rendering

    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let outcome = self.outcomes.get(self.active);
        let has_rows = outcome.is_some_and(|o| o.grid.is_some());
        let complete = outcome.is_some_and(|o| !matches!(o.status, Status::Running));
        let view = cx.entity();
        h_flex()
            .h(em(44.))
            .flex_none()
            .px_2()
            .gap_2()
            .border_b_1()
            .border_color(theme.border)
            .child(if self.running.is_some() {
                Button::new("cancel")
                    .danger()
                    .small()
                    .icon(icon("square"))
                    .label("Cancel")
                    .on_click(cx.listener(|this, _, _, cx| this.cancel(cx)))
            } else {
                Button::new("run")
                    .primary()
                    .small()
                    .icon(icon("play"))
                    .label("Run")
                    .tooltip_with_action("Run statement or selection", &RunStatement, None)
                    .on_click(cx.listener(|this, _, window, cx| this.run(false, window, cx)))
            })
            .child(
                Button::new("run-all")
                    .ghost()
                    .small()
                    .icon(icon("list-video"))
                    .label("Run all")
                    .tooltip_with_action("Run every statement", &RunAll, None)
                    .on_click(cx.listener(|this, _, window, cx| this.run(true, window, cx))),
            )
            .child(
                Button::new("history")
                    .ghost()
                    .small()
                    .icon(icon("clock"))
                    .label("History")
                    .tooltip_with_action("Queries you ran before", &ShowHistory, None)
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(QueryEvent::ShowHistory))),
            )
            .when(self.in_transaction, |this| {
                this.child(
                    h_flex()
                        .px_2()
                        .py(px(2.))
                        .rounded(theme.radius)
                        .bg(theme.yellow.opacity(0.14))
                        .text_xs()
                        .gap_1p5()
                        .text_color(theme.yellow)
                        .child(icon("git-commit-horizontal").size_3p5().flex_none())
                        .child("Transaction open"),
                )
            })
            .child(div().flex_1())
            .when(has_rows, |this| {
                this.child(
                    Button::new("inspector")
                        .ghost()
                        .small()
                        .icon(icon("panel-right"))
                        .tooltip("Row details (Space)")
                        .selected(self.inspecting)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.inspecting = !this.inspecting;
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("export")
                        .ghost()
                        .small()
                        .icon(icon("download"))
                        .loading(self.exporting)
                        .disabled(!complete)
                        .tooltip("Export these rows")
                        .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, _| {
                            let entry = |label: &'static str, glyph: &str, format: &'static str| {
                                let view = view.clone();
                                PopupMenuItem::new(label).icon(icon(glyph)).on_click(move |_, window, cx| {
                                    view.update(cx, |this, cx| this.export(format, window, cx))
                                })
                            };
                            menu.item(entry("Export as CSV", "file-spreadsheet", "csv"))
                                .item(entry("Export as JSON", "file-braces", "json"))
                        }),
                )
            })
    }

    fn render_results(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let hint = |glyph: &str, text: &str| {
            empty_state(glyph, text.to_string(), cx).size_full().into_any_element()
        };
        let Some(outcome) = self.outcomes.get(self.active) else {
            return if self.running.is_some() {
                hint("hourglass", "Running…")
            } else if cfg!(target_os = "macos") {
                hint("play", "Press ⌘ Enter to run the statement at the cursor")
            } else {
                hint("play", "Press Ctrl+Enter to run the statement at the cursor")
            };
        };
        let body = match (&outcome.status, &outcome.grid) {
            (Status::Failed(error), _) => {
                let message = div().p_3().child(error_box(error.clone(), cx));
                div().id("error").size_full().overflow_y_scroll().child(message).into_any_element()
            }
            (_, Some(grid)) if self.inspecting => {
                let view = cx.entity();
                let close = move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
                    view.update(cx, |this, cx| {
                        this.inspecting = false;
                        cx.notify();
                    })
                };
                h_resizable("inspector-split")
                    .child(resizable_panel().child(grid.clone()))
                    .child(
                        resizable_panel()
                            .size(px(340. * zoom(cx)))
                            .size_range(px(220.)..px(900.))
                            .child(inspector::render(grid, close, cx)),
                    )
                    .into_any_element()
            }
            (_, Some(grid)) => grid.clone().into_any_element(),
            (Status::Running, None) => hint("hourglass", "Running…"),
            (Status::Done { summary, .. }, None) => hint("check", summary),
        };
        v_flex()
            .size_full()
            .when(self.outcomes.len() > 1, |this| {
                this.child(
                    h_flex()
                        .id("result-tabs")
                        .flex_none()
                        .px_2()
                        .py_1()
                        .gap_1()
                        .overflow_x_scroll()
                        .track_scroll(&self.tabs_scroll)
                        .border_b_1()
                        .border_color(theme.border)
                        .children(self.outcomes.iter().enumerate().skip(self.first_tab()).take(MAX_TABS).map(|(ix, outcome)| {
                            let failed = matches!(outcome.status, Status::Failed(_));
                            Button::new(("result", ix))
                                .ghost()
                                .xsmall()
                                .when(failed, |b| b.icon(icon("circle-alert")))
                                .label(preview(&outcome.statement))
                                .selected(ix == self.active)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.select(ix);
                                    cx.notify();
                                }))
                        })),
                )
            })
            .child(div().flex_1().min_h_0().child(body))
            .into_any_element()
    }

    fn render_status(&self, cx: &App) -> impl IntoElement {
        let theme = cx.theme();
        let (glyph, left, right) = match self.outcomes.get(self.active) {
            Some(Outcome { status: Status::Done { summary, elapsed }, .. }) => {
                (Some(("circle-check", theme.green)), summary.clone(), duration(*elapsed))
            }
            Some(Outcome { status: Status::Running, grid: Some(grid), .. }) => {
                let text = format!("{} rows so far…", thousands(grid.read(cx).source.rows as u64));
                (Some(("hourglass", theme.muted_foreground)), text, String::new())
            }
            Some(Outcome { status: Status::Failed(_), .. }) => {
                (Some(("circle-x", theme.red)), "Failed".into(), String::new())
            },
            _ => Default::default(),
        };
        h_flex()
            .h(em(26.))
            .flex_none()
            .px_3()
            .border_t_1()
            .border_color(theme.border)
            .text_xs()
            .text_color(theme.muted_foreground)
            .gap_1p5()
            .children(glyph.map(|(name, color)| icon(name).size_3().flex_none().text_color(color)))
            .child(left)
            .child(div().flex_1())
            .when(!right.is_empty(), |this| this.child(icon_text("timer", right)))
    }
}

/// What a statement did; `rows` if it returned any columns.
fn summarize(statement: &str, rows: Option<u64>, done: &db::Done) -> String {
    let Some(rows) = rows else { return sql::summary(statement, done.affected) };
    let noun = if rows == 1 { "row" } else { "rows" };
    if done.truncated {
        format!("First {} {noun} (limit reached)", thousands(rows))
    } else if done.more_results {
        format!("{} {noun} (first of several results)", thousands(rows))
    } else {
        format!("{} {noun}", thousands(rows))
    }
}

fn remember(
    place: &history::Place,
    sql: String,
    rows: Option<u64>,
    result: &Result<db::Done, String>,
    elapsed: Duration,
) {
    let Some(path) = history::path() else { return };
    let entry = history::Entry {
        at: history::now(),
        place: place.clone(),
        result: match result {
            Ok(done) => summarize(&sql, rows, done),
            Err(error) => error.chars().take(300).collect(),
        },
        sql,
        failed: result.is_err(),
        ms: elapsed.as_secs_f64() * 1000.,
    };
    if let Err(error) = history::add(&path, &entry) {
        eprintln!("skibidi-rizz-db: {error}");
    }
}

/// The beginning of a statement, for a tab label.
fn preview(statement: &str) -> String {
    let line = statement.split_whitespace().collect::<Vec<_>>().join(" ");
    match line.char_indices().nth(28) {
        Some((end, _)) => format!("{}…", &line[..end]),
        None => line,
    }
}

impl Render for QueryView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mono = cx.theme().mono_font_family.clone();
        v_flex()
            .key_context("QueryView")
            .size_full()
            .on_action(cx.listener(|this, _: &RunStatement, window, cx| this.run(false, window, cx)))
            .on_action(cx.listener(|this, _: &RunAll, window, cx| this.run(true, window, cx)))
            .child(self.render_toolbar(cx))
            .child(
                div().flex_1().min_h_0().child(
                    v_resizable("query-split")
                        .child(
                            resizable_panel().size(px(240. * zoom(cx))).size_range(px(80.)..px(2000.)).child(
                                div()
                                    .size_full()
                                    .font_family(mono)
                                    .text_size(em(13.))
                                    // Tab takes a suggestion, just like Enter.
                                    .capture_action(cx.listener(
                                        |this, _: &IndentInline, window, cx| {
                                            let enter = Enter { secondary: false, shift: false };
                                            let taken = this.editor.update(cx, |editor, cx| {
                                                editor.route_overlay_action(Box::new(enter), window, cx)
                                            });
                                            if taken {
                                                cx.stop_propagation();
                                            }
                                        },
                                    ))
                                    .child(
                                        Editor::new(&self.editor)
                                            .appearance(false)
                                            .bordered(false)
                                            .h(relative(1.)),
                                    ),
                            ),
                        )
                        .child(
                            resizable_panel().child(
                                v_flex()
                                    .size_full()
                                    .child(progress_line(self.running.is_some(), cx))
                                    .child(
                                        div().flex_1().min_h_0().child(self.render_results(cx)),
                                    ),
                            ),
                        ),
                ),
            )
            .child(self.render_status(cx))
    }
}

// Completion

struct Completions {
    schema: Rc<RefCell<Arc<Schema>>>,
    engine: Engine,
}

impl CompletionProvider for Completions {
    fn completions(
        &self,
        text: &Rope,
        offset: usize,
        trigger: CompletionContext,
        _: &mut Window,
        _: &mut App,
    ) -> Task<anyhow::Result<CompletionResponse>> {
        let all = trigger.trigger_kind == CompletionTriggerKind::INVOKED;
        let (range, found) =
            complete::complete(self.engine, &self.schema.borrow(), &text.to_string(), offset, all);
        let position = |offset| text.offset_to_position(offset);
        let range = lsp_types::Range::new(position(range.start), position(range.end));
        let items = found
            .into_iter()
            .map(|item| CompletionItem {
                label: item.label,
                detail: (!item.detail.is_empty()).then_some(item.detail),
                text_edit: Some(CompletionTextEdit::Edit(TextEdit { range, new_text: item.insert })),
                ..Default::default()
            })
            .collect();
        Task::ready(Ok(CompletionResponse::Array(items)))
    }

    fn is_completion_trigger(&self, _: usize, new_text: &str, _: &mut App) -> bool {
        // Not for what is pasted.
        let mut typed = new_text.chars();
        matches!((typed.next(), typed.next()), (Some(c), None)
            if c.is_alphanumeric() || ['_', '.', ' ', '"', '`'].contains(&c))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::prelude::v1::test;

    #[test]
    fn sorts_by_value() {
        let mut chunk = Chunk::new(1);
        for value in [Some("10"), None, Some("9"), Some("-1")] {
            match value {
                Some(value) => chunk.push(value),
                None => chunk.push_null(),
            }
            chunk.end_row();
        }
        let chunks = [Arc::new(chunk)];
        assert_eq!(sort_rows(&chunks, 0, Kind::Integer, false), [3, 2, 0, 1]);
        assert_eq!(sort_rows(&chunks, 0, Kind::Number, true), [0, 2, 3, 1]);
        assert_eq!(sort_rows(&chunks, 0, Kind::Text, false), [3, 0, 2, 1]);

        // Not only what the first row or the column says.
        let mut chunk = Chunk::new(1);
        for value in ["b", "10", "1.5", "a", "-$1,000.00", "2"] {
            chunk.push(value);
            chunk.end_row();
        }
        let chunks = [Arc::new(chunk)];
        assert_eq!(sort_rows(&chunks, 0, Kind::Integer, false), [4, 2, 5, 1, 3, 0]);
        assert_eq!(sort_rows(&chunks, 0, Kind::Number, true), [0, 3, 1, 5, 2, 4]);
    }
}
