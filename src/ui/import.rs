//! The dialog that loads a CSV file into a table.

use super::{column_glyph, design::places, em, error_box, field_icon, icon, thousands, workspace::Workspace, zoom};
use crate::db::{
    self, CancellationToken, Database, Kind, Schema, Table,
    csv::{self, Format, Scan, Type},
    import::{self, Import},
    sql,
};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    dialog::DialogId,
    h_flex,
    input::{Input, InputEvent, InputState},
    menu::{DropdownMenu as _, PopupMenuItem},
    notification::Notification,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

/// How many tables the menu offers. Any other one has the import in its own menu.
const MAX_CHOICES: usize = 200;

struct Running {
    cancel: CancellationToken,
    done: Arc<AtomicU64>,
}

pub struct ImportDialog {
    workspace: Entity<Workspace>,
    db: Arc<Database>,
    schema: Arc<Schema>,
    /// Only shown on desktops without a file dialog.
    path_box: Entity<InputState>,
    path: Option<PathBuf>,
    /// The path was written by hand, so it can be wrong.
    typed: bool,
    scan: Option<Scan>,
    /// Stops the reading that is going on.
    scanning: Option<CancellationToken>,
    /// `None` for a new table.
    target: Option<Arc<Table>>,
    name: Entity<InputState>,
    /// Where a new table can go, if there is a choice.
    places: Vec<String>,
    place: Option<String>,
    /// For each column of the file, one of the table.
    columns: Vec<Option<usize>>,
    /// For each column of the file, the type in a new table.
    types: Vec<Option<Type>>,
    /// The column that can be the primary key of a new table.
    key: Option<usize>,
    use_key: bool,
    running: Option<Running>,
    error: Option<String>,
    id: Option<DialogId>,
    /// Keeps Esc working when the box for the path goes away.
    focus: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

/// What can be chosen in one of the menus.
enum Choice {
    Separator(u8),
    Target(Option<Arc<Table>>),
    Place(String),
    Column(usize, Option<usize>),
    Type(usize, Option<Type>),
}

type Choices = Vec<(String, bool, Choice)>;

/// Asks for a file, and then what to do with it.
pub fn open(
    workspace: Entity<Workspace>,
    db: Arc<Database>,
    schema: Arc<Schema>,
    target: Option<Arc<Table>>,
    window: &mut Window,
    cx: &mut App,
) {
    let paths = cx.prompt_for_paths(PathPromptOptions {
        files: true,
        directories: false,
        multiple: false,
        prompt: Some("Import".into()),
    });
    window
        .spawn(cx, async move |cx| {
            let path = match paths.await {
                Ok(Ok(Some(paths))) => paths.into_iter().next(),
                // Some Linux desktops have no file dialog service.
                Ok(Err(_)) => None,
                _ => return,
            };
            cx.update(|window, cx| show(workspace, db, schema, target, path, window, cx)).ok();
        })
        .detach();
}

fn show(
    workspace: Entity<Workspace>,
    db: Arc<Database>,
    schema: Arc<Schema>,
    target: Option<Arc<Table>>,
    path: Option<PathBuf>,
    window: &mut Window,
    cx: &mut App,
) {
    if window.has_active_dialog(cx) {
        return;
    }
    let view = cx.new(|cx| {
        let mut this = ImportDialog::new(workspace, db, schema, target, window, cx);
        match path {
            Some(path) => this.load(path, window, cx),
            None => this.path_box.update(cx, |input, cx| input.focus(window, cx)),
        }
        this
    });
    let content = view.clone();
    let id = window.open_dialog(cx, move |dialog, _, cx| {
        let title = match &content.read(cx).path {
            Some(path) => format!("Import {}", file_name(path)),
            None => "Import a CSV file".into(),
        };
        // Enter is handled by the content. Without this it would close the dialog.
        dialog.title(title).w(px(680. * zoom(cx))).on_ok(|_, _, _| false).child(content.clone())
    });
    view.update(cx, |view, _| view.id = Some(id));
}

fn file_name(path: &Path) -> String {
    path.file_name().unwrap_or(path.as_os_str()).to_string_lossy().into_owned()
}

/// A simple name for a table made from the name of a file.
fn table_name(path: &Path) -> String {
    let stem = path.file_stem().unwrap_or_default().to_string_lossy().to_lowercase();
    let words: Vec<_> = stem.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
    let name: String = words.join("_").chars().take(40).collect();
    if name.starts_with(|c: char| c.is_alphabetic()) { name } else { format!("import_{name}") }
}

impl ImportDialog {
    fn new(
        workspace: Entity<Workspace>,
        db: Arc<Database>,
        schema: Arc<Schema>,
        target: Option<Arc<Table>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let path_box = cx.new(|cx| InputState::new(window, cx).placeholder("/path/to/file.csv"));
        let name = cx.new(|cx| InputState::new(window, cx).placeholder("Name of the table"));
        let subscriptions = vec![
            cx.subscribe_in(&path_box, window, |this, input, event, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    let path = input.read(cx).value().trim().to_string();
                    if !path.is_empty() {
                        this.typed = true;
                        this.load(path.into(), window, cx);
                    }
                }
            }),
            cx.subscribe_in(&name, window, |this, _, event, window, cx| match event {
                InputEvent::PressEnter { .. } => this.start(window, cx),
                InputEvent::Change => {
                    this.error = None;
                    cx.notify();
                }
                _ => {}
            }),
        ];
        let (places, place) = places(&db, &schema);
        Self {
            workspace,
            db,
            schema,
            path_box,
            path: None,
            typed: false,
            scan: None,
            scanning: None,
            target,
            name,
            places,
            place,
            columns: Vec::new(),
            types: Vec::new(),
            key: None,
            use_key: false,
            running: None,
            error: None,
            id: None,
            focus: cx.focus_handle(),
            _subscriptions: subscriptions,
        }
    }

    fn load(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let name = table_name(&path);
        self.name.update(cx, |input, cx| input.set_value(name, window, cx));
        self.path = Some(path);
        self.focus.focus(window, cx);
        self.read(None, cx);
    }

    /// Reads the whole file, with a guess at its format or the one given.
    fn read(&mut self, format: Option<Format>, cx: &mut Context<Self>) {
        let Some(path) = self.path.clone() else { return };
        if let Some(cancel) = self.scanning.take() {
            cancel.cancel();
        }
        let cancel = CancellationToken::new();
        self.scanning = Some(cancel.clone());
        self.error = None;
        cx.notify();
        let task = cx.background_spawn({
            let cancel = cancel.clone();
            async move {
                let format = format.map_or_else(|| csv::detect(&path), Ok)?;
                Ok::<_, String>((format, csv::scan(&path, format, &cancel)))
            }
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                // Another format was chosen in the meantime.
                if cancel.is_cancelled() {
                    return;
                }
                this.scanning = None;
                match result {
                    Ok((_, Ok(scan))) => this.set_scan(scan),
                    Ok((format, Err(error))) => {
                        // Keeps the format, because another one may fit.
                        this.scan = Some(Scan {
                            format,
                            stamp: None,
                            columns: Vec::new(),
                            rows: 0,
                            short: 0,
                        });
                        this.error = Some(error);
                    }
                    Err(error) => {
                        this.scan = None;
                        if this.typed {
                            this.path = None;
                        }
                        this.error = Some(error);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn set_scan(&mut self, scan: Scan) {
        let engine = self.db.engine();
        self.types = scan.columns.iter().map(|c| Some(c.guess.kind(engine))).collect();
        // A column that is called `id`, or else none.
        self.key = scan
            .columns
            .iter()
            .position(|c| c.name.eq_ignore_ascii_case("id") && c.guess.is_key());
        self.use_key = self.key.is_some();
        self.scan = Some(scan);
        self.match_columns();
    }

    fn match_columns(&mut self) {
        if let (Some(table), Some(scan)) = (&self.target, &self.scan) {
            self.columns = import::match_columns(table, scan);
        }
    }

    fn choose(&mut self, choice: &Choice, cx: &mut Context<Self>) {
        self.error = None;
        match choice {
            Choice::Separator(separator) => {
                if let Some(scan) = &self.scan {
                    self.read(Some(Format { separator: *separator, ..scan.format }), cx);
                }
            }
            Choice::Target(target) => {
                self.target = target.clone();
                self.match_columns();
            }
            Choice::Place(name) => self.place = Some(name.clone()),
            Choice::Column(ix, column) => {
                // Each column of the table can only be filled once.
                for other in &mut self.columns {
                    if *other == *column {
                        *other = None;
                    }
                }
                self.columns[*ix] = *column;
            }
            Choice::Type(ix, kind) => self.types[*ix] = *kind,
        }
        cx.notify();
    }

    /// The key only works as long as its column is a number.
    fn key(&self) -> Option<usize> {
        self.key.filter(|ix| self.types.get(*ix) == Some(&Some(Type::Integer)))
    }

    /// Why the import can't start, if there is something to say about it.
    fn problem(&self, cx: &App) -> Option<String> {
        let chosen = if self.target.is_some() {
            self.columns.iter().any(Option::is_some)
        } else {
            self.types.iter().any(Option::is_some)
        };
        if !chosen {
            return Some("Choose at least one column.".into());
        }
        if let Some(table) = &self.target {
            let missing = import::missing(table, &self.columns);
            return (!missing.is_empty()).then(|| {
                format!("The table needs a value for {}, but no column is chosen for it.", missing.join(", "))
            });
        }
        let name = self.name.read(cx).value().trim().to_string();
        if let Err(error) = sql::check_database_name(self.db.engine(), &name) {
            return Some(format!("{error}."));
        }
        let taken = self.schema.tables.iter().any(|t| t.name == name && t.schema == self.place);
        taken.then(|| format!("There is already a table called “{name}”."))
    }

    fn start(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(path), Some(scan)) = (self.path.clone(), &self.scan) else { return };
        if self.running.is_some()
            || self.scanning.is_some()
            || scan.rows == 0
            || self.problem(cx).is_some()
        {
            return;
        }
        let create = self.target.is_none();
        let (table, columns) = match &self.target {
            Some(table) => (table.clone(), self.columns.clone()),
            None => {
                let name = self.name.read(cx).value().trim().to_string();
                let key = self.key().filter(|_| self.use_key);
                let engine = self.db.engine();
                let place = self.place.clone();
                let (table, columns) = import::new_table(engine, place, name, scan, &self.types, key);
                (Arc::new(table), columns)
            }
        };
        let (format, stamp) = (scan.format, scan.stamp);
        let import = Import { path, format, table: table.clone(), create, columns, stamp };
        let (cancel, done) = (CancellationToken::new(), Arc::new(AtomicU64::new(0)));
        self.running = Some(Running { cancel: cancel.clone(), done: done.clone() });
        self.error = None;
        cx.notify();
        let task = db::spawn({
            let db = self.db.clone();
            async move { db.import(&import, &done, &cancel).await }
        });
        // Shows the progress.
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(100)).await;
                let running = this.update(cx, |this, cx| {
                    cx.notify();
                    this.running.is_some()
                });
                if !running.unwrap_or(false) {
                    break;
                }
            }
        })
        .detach();
        let (this, workspace, db) = (cx.weak_entity(), self.workspace.clone(), self.db.clone());
        // Runs on when the dialog is closed early, and then reports as a note.
        window
            .spawn(cx, async move |cx| {
                let result = task.await;
                cx.update(|window, cx| match result {
                    Ok(rows) => {
                        if let Ok(Some(id)) = this.read_with(cx, |this, _| this.id) {
                            window.close_dialog_by_id(id, cx);
                        }
                        let noun = if rows == 1 { "row" } else { "rows" };
                        let text = format!("Imported {} {noun} into {}", thousands(rows), table.name);
                        window.push_notification(Notification::success(text), cx);
                        workspace.update(cx, |workspace, cx| {
                            workspace.show_imported(&db, table, window, cx)
                        });
                    }
                    Err(error) => {
                        let cancelled = error == db::CANCELLED;
                        let error = format!("Nothing was imported.\n{error}");
                        let shown = this.update(cx, |this, cx| {
                            this.running = None;
                            this.error = (!cancelled).then(|| error.clone());
                            cx.notify();
                        });
                        if shown.is_err() && !cancelled {
                            window.push_notification(Notification::error(error), cx);
                        }
                    }
                })
                .ok();
            })
            .detach();
    }

    // Rendering

    fn menu(
        &self,
        id: impl Into<ElementId>,
        label: impl Into<SharedString>,
        choices: impl Fn(&Self) -> Choices + 'static,
        cx: &mut Context<Self>,
    ) -> Div {
        let (view, label) = (cx.entity(), label.into());
        let button = Button::new(id)
            .w_full()
            .outline()
            .small()
            .accessibility_label(label.clone())
            .child(div().min_w_0().truncate().child(label))
            .dropdown_caret(true)
            .disabled(self.running.is_some() || self.scanning.is_some())
            .dropdown_menu(move |menu, _, cx| {
                let zoom = zoom(cx);
                let mut menu = menu.scrollable(true).max_h(px(320. * zoom)).min_w(px(180. * zoom));
                for (label, checked, choice) in choices(view.read(cx)) {
                    let view = view.clone();
                    let is_last = matches!(choice, Choice::Column(_, None) | Choice::Type(_, None));
                    if is_last {
                        menu = menu.separator();
                    }
                    let is_new = matches!(choice, Choice::Target(None));
                    menu = menu.item(PopupMenuItem::new(label).checked(checked).on_click(
                        move |_, _, cx| view.update(cx, |this, cx| this.choose(&choice, cx)),
                    ));
                    if is_new {
                        menu = menu.separator();
                    }
                }
                menu
            });
        div().min_w_0().child(button)
    }

    fn render_format(&self, scan: &Scan, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let separator = scan.format.separator;
        let label = csv::SEPARATORS.iter().find(|(s, _)| *s == separator).map_or("", |(_, l)| *l);
        let busy = self.running.is_some() || self.scanning.is_some();
        let rows = match scan.rows {
            _ if scan.columns.is_empty() => String::new(),
            1 => "1 row".to_string(),
            rows => format!("{} rows", thousands(rows)),
        };
        h_flex()
            .gap_3()
            .text_sm()
            .child(div().text_color(muted).child("Separator"))
            .child(self.menu(
                "separator",
                label,
                move |_| {
                    let item = |(value, label): &(u8, &str)| {
                        (label.to_string(), *value == separator, Choice::Separator(*value))
                    };
                    csv::SEPARATORS.iter().map(item).collect()
                },
                cx,
            ))
            .child(
                Checkbox::new("header")
                    .label("The first line holds the names")
                    .checked(scan.format.header)
                    .disabled(busy)
                    .on_change(cx.listener(|this, checked, _, cx| {
                        if let Some(scan) = &this.scan {
                            this.read(Some(Format { header: *checked, ..scan.format }), cx);
                        }
                    })),
            )
            .child(div().flex_1())
            .child(
                div()
                    .text_color(muted)
                    .child(if self.scanning.is_some() { "Reading…".into() } else { rows }),
            )
    }

    fn render_target(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let label = match &self.target {
            Some(table) => self.label_of(table),
            None => "New table".into(),
        };
        let place = self.place.clone().unwrap_or_default();
        h_flex()
            .gap_3()
            .text_sm()
            .child(div().text_color(cx.theme().muted_foreground).child("Import into"))
            .child(self.menu("target", label, Self::targets, cx).max_w(em(300.)))
            .when(self.target.is_none(), |this| {
                this.child(
                    div().flex_1().min_w_0().child(
                        Input::new(&self.name)
                            .small()
                            .aria_label("Name of the table")
                            .disabled(self.running.is_some()),
                    ),
                )
                .when(self.places.len() > 1, |this| {
                    let places = |this: &Self| {
                        let item = |name: &String| {
                            (name.clone(), this.place.as_ref() == Some(name), Choice::Place(name.clone()))
                        };
                        this.places.iter().map(item).collect()
                    };
                    this.child(div().text_color(cx.theme().muted_foreground).child("in"))
                        .child(self.menu("place", place, places, cx).max_w(em(160.)))
                })
            })
    }

    fn label_of(&self, table: &Table) -> String {
        match &table.schema {
            Some(schema) if self.places.len() > 1 => format!("{schema}.{}", table.name),
            _ => table.name.clone(),
        }
    }

    fn targets(&self) -> Choices {
        let engine = self.db.engine();
        let is_target =
            |table: &Table| self.target.as_ref().is_some_and(|target| target.same_as(table));
        let tables = self.schema.tables.iter().filter(|t| sql::read_only(engine, t).is_none());
        let tables = tables.take(MAX_CHOICES).map(|table| {
            (self.label_of(table), is_target(table), Choice::Target(Some(table.clone())))
        });
        let new = ("New table".to_string(), self.target.is_none(), Choice::Target(None));
        std::iter::once(new).chain(tables).collect()
    }

    fn render_columns(&self, scan: &Scan, cx: &mut Context<Self>) -> impl IntoElement {
        let rows: Vec<_> = (0..scan.columns.len())
            .map(|ix| {
                let (label, choices): (String, fn(&Self, usize) -> Choices) = match &self.target {
                    Some(table) => {
                        let column = self.columns.get(ix).copied().flatten();
                        let label = column.map(|column| table.columns[column].name.clone());
                        (label.unwrap_or_else(|| LEAVE_OUT.into()), Self::column_choices)
                    }
                    None => {
                        let kind = self.types.get(ix).copied().flatten();
                        (kind.map_or(LEAVE_OUT, Type::label).into(), Self::type_choices)
                    }
                };
                let used = label != LEAVE_OUT;
                let kind = match &self.target {
                    Some(table) => {
                        self.columns.get(ix).copied().flatten().map(|ix| table.columns[ix].kind)
                    }
                    None => self.types.get(ix).copied().flatten().map(kind_of),
                };
                let menu =
                    self.menu(("column", ix), label, move |this| choices(this, ix), cx).w_full();
                let theme = cx.theme();
                let column = &scan.columns[ix];
                let name = match column.name.is_empty() {
                    true => format!("Column {}", ix + 1),
                    false => column.name.clone(),
                };
                let sample = column.sample.join(" · ").replace(['\n', '\r'], " ");
                h_flex()
                    .flex_none()
                    .h(em(38.))
                    .px_3()
                    .gap_3()
                    .when(ix > 0, |this| this.border_t_1().border_color(theme.border))
                    .when(!used, |this| this.text_color(theme.muted_foreground))
                    .child(match kind {
                        Some(kind) => column_glyph(kind, false, false, theme),
                        None => icon("minus").size_3p5().flex_none(),
                    })
                    .child(div().w(em(160.)).flex_none().truncate().child(name))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .font_family(theme.mono_font_family.clone())
                            .text_color(theme.muted_foreground)
                            .child(sample),
                    )
                    .child(
                        icon("arrow-right").size_3p5().flex_none().text_color(theme.muted_foreground),
                    )
                    .child(div().w(em(180.)).flex_none().child(menu))
            })
            .collect();
        let theme = cx.theme();
        v_flex()
            .id("columns")
            .max_h(em(300.))
            .overflow_y_scroll()
            .rounded(theme.radius)
            .border_1()
            .border_color(theme.border)
            .text_sm()
            .children(rows)
    }

    fn column_choices(&self, ix: usize) -> Choices {
        let current = self.columns.get(ix).copied().flatten();
        let columns = self.target.iter().flat_map(|table| table.columns.iter().enumerate());
        columns
            .map(|(target, column)| {
                (column.name.clone(), current == Some(target), Choice::Column(ix, Some(target)))
            })
            .chain([(LEAVE_OUT.into(), current.is_none(), Choice::Column(ix, None))])
            .collect()
    }

    fn type_choices(&self, ix: usize) -> Choices {
        let current = self.types.get(ix).copied().flatten();
        Type::ALL
            .iter()
            .map(|kind| (kind.label().into(), current == Some(*kind), Choice::Type(ix, Some(*kind))))
            .chain([(LEAVE_OUT.into(), current.is_none(), Choice::Type(ix, None))])
            .collect()
    }

    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(id) = self.id {
            window.close_dialog_by_id(id, cx);
        }
    }
}

fn kind_of(kind: Type) -> Kind {
    match kind {
        Type::Text => Kind::Text,
        Type::Integer => Kind::Integer,
        Type::Number => Kind::Number,
        Type::Bool => Kind::Bool,
        Type::Date | Type::DateTime => Kind::Temporal,
    }
}

const LEAVE_OUT: &str = "Leave out";

impl Drop for ImportDialog {
    fn drop(&mut self) {
        if let Some(cancel) = &self.scanning {
            cancel.cancel();
        }
    }
}

impl Render for ImportDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ready = self.scan.as_ref().filter(|scan| !scan.columns.is_empty());
        let problem = ready.and_then(|_| self.problem(cx));
        let has_rows = ready.is_some_and(|scan| scan.rows > 0);
        let can_start = has_rows && problem.is_none() && self.scanning.is_none();
        let key = self.key().filter(|_| self.target.is_none());
        let mut notes = Vec::new();
        if let Some(scan) = ready {
            if scan.rows == 0 {
                notes.push("There are no rows in this file.".to_string());
            }
            if scan.format.encoding == encoding_rs::WINDOWS_1252 {
                // One damaged letter is enough, and then all the others are wrong.
                notes.push(
                    "This file is not UTF-8, so it is read as Windows-1252. \
                     Check that letters like é look right."
                        .into(),
                );
            }
            if scan.short > 0 {
                notes.push(match scan.short {
                    1 => "1 line is shorter than the others. Its last fields stay empty.".into(),
                    n => format!("{} lines are shorter than the others. Their last fields stay empty.", thousands(n)),
                });
            }
        }
        notes.extend(problem);

        let body = match self.scan.clone() {
            _ if self.path.is_none() => v_flex()
                .gap_1()
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child("Path of the file, then Enter"),
                )
                .child(
                    Input::new(&self.path_box)
                        .aria_label("Path of the file")
                        .prefix(field_icon("file-spreadsheet", cx)),
                )
                .into_any_element(),
            None if self.scanning.is_none() => div().into_any_element(),
            None => h_flex()
                .h(em(80.))
                .justify_center()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child("Reading…")
                .into_any_element(),
            Some(scan) => v_flex()
                .gap_3()
                .child(self.render_format(&scan, cx))
                .when(!scan.columns.is_empty(), |this| {
                    this.child(self.render_target(cx)).child(self.render_columns(&scan, cx))
                })
                .when_some(key, |this, ix| {
                    let name = scan.columns[ix].name.clone();
                    this.child(
                        Checkbox::new("key")
                            .label(format!("“{name}” is the primary key"))
                            .checked(self.use_key)
                            .disabled(self.running.is_some())
                            .on_change(cx.listener(|this, checked, _, cx| {
                                this.use_key = *checked;
                                cx.notify();
                            })),
                    )
                })
                .into_any_element(),
        };
        let theme = cx.theme();
        let total = ready.map_or(0, |scan| scan.rows);
        let progress = self.running.as_ref().map(|running| {
            let done = running.done.load(Ordering::Relaxed);
            let part = done as f32 / total.max(1) as f32;
            v_flex()
                .flex_1()
                .gap_1()
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(format!("{} of {} rows", thousands(done), thousands(total))),
                )
                .child(
                    div().h(em(4.)).w_full().rounded_full().bg(theme.border).child(
                        div().h_full().rounded_full().bg(theme.primary).w(relative(part.min(1.))),
                    ),
                )
        });
        v_flex()
            .track_focus(&self.focus)
            .pt_2()
            .gap_4()
            .child(body)
            .children((!notes.is_empty()).then(|| {
                v_flex()
                    .gap_1()
                    .text_sm()
                    .text_color(theme.yellow)
                    .children(notes.into_iter().map(|note| {
                        h_flex()
                            .items_start()
                            .gap_2()
                            .child(icon("triangle-alert").size_3p5().mt(px(3.)).flex_none())
                            .child(div().flex_1().min_w_0().child(note))
                    }))
            }))
            .when_some(self.error.clone(), |this, error| this.child(error_box(error, cx)))
            .child(
                h_flex()
                    .justify_end()
                    .gap_2()
                    .children(progress)
                    .child(match &self.running {
                        Some(running) => {
                            let cancel = running.cancel.clone();
                            let stopping = cancel.is_cancelled();
                            Button::new("stop")
                                .outline()
                                .label(if stopping { "Stopping…" } else { "Stop" })
                                .disabled(stopping)
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    cancel.cancel();
                                    cx.notify();
                                }))
                        }
                        None => Button::new("close")
                            .outline()
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, window, cx| this.close(window, cx))),
                    })
                    .child(
                        Button::new("import")
                            .primary()
                            .icon(icon("file-input"))
                            .label(match total {
                                _ if self.running.is_some() => "Importing…".into(),
                                0 => "Import".into(),
                                1 => "Import 1 row".into(),
                                n => format!("Import {} rows", thousands(n)),
                            })
                            .loading(self.running.is_some())
                            .disabled(!can_start || self.running.is_some())
                            .on_click(cx.listener(|this, _, window, cx| this.start(window, cx))),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::prelude::v1::test;

    #[test]
    fn names_tables() {
        assert_eq!(table_name(Path::new("/a/Sales Report (2024).csv")), "sales_report_2024");
        assert_eq!(table_name(Path::new("2024-orders.csv")), "import_2024_orders");
        assert_eq!(table_name(Path::new("Käufer.csv")), "käufer");
    }
}
