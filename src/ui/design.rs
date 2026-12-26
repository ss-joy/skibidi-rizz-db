//! The dialog that makes a table, or changes the columns of one.

use super::{column_glyph, em, error_box, icon, workspace::Workspace, zoom};
use crate::db::{
    self, CancellationToken, Database, Engine, Kind, Schema, Table,
    design::{self, Design, Draft, Plan},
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
use std::sync::Arc;

struct Row {
    /// Stays the same when rows above are removed.
    id: usize,
    origin: Option<usize>,
    /// Name, type and default at the start, and the way the boxes show them.
    original: [(String, SharedString); 3],
    name: Entity<InputState>,
    type_name: Entity<InputState>,
    default: Entity<InputState>,
    required: bool,
    key: bool,
    /// A column that exists and will be deleted.
    removed: bool,
    _subscriptions: Vec<Subscription>,
}

pub struct DesignDialog {
    workspace: Entity<Workspace>,
    db: Arc<Database>,
    schema: Arc<Schema>,
    table: Option<Arc<Table>>,
    /// `None` while the table is being read.
    design: Option<Design>,
    name: Entity<InputState>,
    original_name: (String, SharedString),
    places: Vec<String>,
    place: Option<String>,
    rows: Vec<Row>,
    next_id: usize,
    show_sql: bool,
    running: Option<CancellationToken>,
    error: Option<String>,
    id: Option<DialogId>,
    focus: FocusHandle,
    scroll: ScrollHandle,
    _subscription: Subscription,
}

/// Asks for a new table, or for changes to `table`.
pub fn open(
    workspace: Entity<Workspace>,
    db: Arc<Database>,
    schema: Arc<Schema>,
    table: Option<Arc<Table>>,
    window: &mut Window,
    cx: &mut App,
) {
    if window.has_active_dialog(cx) {
        return;
    }
    let title: SharedString = match &table {
        Some(table) => format!("Edit table {}", table.name).into(),
        None => "New table".into(),
    };
    let view = cx.new(|cx| DesignDialog::new(workspace, db, schema, table, window, cx));
    let content = view.clone();
    let id = window.open_dialog(cx, move |dialog, _, cx| {
        // Enter is handled by the content. Without this it would close the dialog.
        dialog
            .title(title.clone())
            .w(px(780. * zoom(cx)))
            // A click next to it should not throw away what was typed.
            .overlay_closable(false)
            .on_ok(|_, _, _| false)
            .child(content.clone())
    });
    view.update(cx, |view, cx| {
        view.id = Some(id);
        match view.table {
            Some(_) => view.focus.focus(window, cx),
            None => view.name.update(cx, |input, cx| input.focus(window, cx)),
        }
    });
}

impl DesignDialog {
    fn new(
        workspace: Entity<Workspace>,
        db: Arc<Database>,
        schema: Arc<Schema>,
        table: Option<Arc<Table>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let name = cx.new(|cx| InputState::new(window, cx).placeholder("Name of the table"));
        let subscription = cx.subscribe_in(&name, window, |this, _, event, window, cx| match event {
            InputEvent::PressEnter { .. } => match this.table {
                Some(_) => this.start(window, cx),
                None => this.next_row(None, window, cx),
            },
            InputEvent::Change => this.changed(cx),
            _ => {}
        });
        let (places, place) = places(&db, &schema);
        let mut this = Self {
            workspace,
            db: db.clone(),
            schema,
            table: table.clone(),
            design: None,
            name,
            original_name: Default::default(),
            places,
            place,
            rows: Vec::new(),
            next_id: 0,
            show_sql: false,
            running: None,
            error: None,
            id: None,
            focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
            _subscription: subscription,
        };
        let Some(table) = table else {
            let engine = db.engine();
            this.design = Some(Design::new(&db));
            let id = Draft {
                origin: None,
                name: "id".into(),
                type_name: design::key_type(engine).into(),
                default: String::new(),
                required: true,
                key: true,
            };
            this.add_row(id, window, cx);
            this.add_row(blank(engine), window, cx);
            return this;
        };
        this.place = table.schema.clone();
        this.name.update(cx, |input, cx| input.set_value(table.name.clone(), window, cx));
        this.original_name = (table.name.clone(), this.name.read(cx).value());
        let task = db::spawn(async move { Design::load(&db, table).await });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, window, cx| {
                match result {
                    Ok(design) => {
                        for column in &design.columns {
                            this.add_row(column.draft.clone(), window, cx);
                        }
                        this.design = Some(design);
                    }
                    Err(error) => this.error = Some(error),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        this
    }

    fn add_row(&mut self, draft: Draft, window: &mut Window, cx: &mut Context<Self>) {
        let input = |text: String, hint: &'static str, window: &mut Window, cx: &mut Context<Self>| {
            cx.new(|cx| InputState::new(window, cx).placeholder(hint).default_value(text))
        };
        let id = self.next_id;
        self.next_id += 1;
        let name = input(draft.name.clone(), "Name", window, cx);
        let type_name = input(draft.type_name.clone(), "Type", window, cx);
        let default = input(draft.default.clone(), "None", window, cx);
        let original = [(draft.name, &name), (draft.type_name, &type_name), (draft.default, &default)]
            .map(|(text, input)| (text, input.read(cx).value()));
        let subscriptions = [&name, &type_name, &default].map(|input| {
            cx.subscribe_in(input, window, move |this, _, event, window, cx| match event {
                InputEvent::PressEnter { secondary: true, .. } => this.start(window, cx),
                InputEvent::PressEnter { .. } => this.next_row(Some(id), window, cx),
                InputEvent::Change => this.changed(cx),
                _ => {}
            })
        });
        self.rows.push(Row {
            id,
            origin: draft.origin,
            original,
            name,
            type_name,
            default,
            required: draft.required,
            key: draft.key,
            removed: false,
            _subscriptions: subscriptions.into(),
        });
    }

    fn changed(&mut self, cx: &mut Context<Self>) {
        self.error = None;
        cx.notify();
    }

    /// Goes to the name below, and adds a column after the last one.
    fn next_row(&mut self, id: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        if self.running.is_some() || self.design.is_none() {
            return;
        }
        let from = match id {
            Some(id) => self.rows.iter().position(|row| row.id == id).map_or(0, |ix| ix + 1),
            None => 0,
        };
        let ix = match (from..self.rows.len()).find(|ix| !self.rows[*ix].removed) {
            Some(ix) => ix,
            None => {
                self.add_row(blank(self.db.engine()), window, cx);
                self.scroll.scroll_to_bottom();
                self.rows.len() - 1
            }
        };
        self.rows[ix].name.update(cx, |input, cx| input.focus(window, cx));
        self.changed(cx);
    }

    fn drafts(&self, cx: &App) -> Vec<Draft> {
        self.lines(cx).into_iter().map(|(_, draft)| draft).collect()
    }

    /// The columns, with the ids of their lines.
    fn lines(&self, cx: &App) -> Vec<(usize, Draft)> {
        let row = |row: &Row| (row.id, Draft {
            origin: row.origin,
            name: typed(&row.name, &row.original[0], cx),
            type_name: typed(&row.type_name, &row.original[1], cx),
            default: typed(&row.default, &row.original[2], cx),
            required: row.required,
            key: row.key,
        });
        let rows = self.rows.iter().filter(|row| !row.removed).map(row);
        // An empty line at the end is not a mistake.
        rows.filter(|(_, draft)| draft.origin.is_some() || !draft.name.is_empty() || !draft.default.is_empty())
            .collect()
    }

    /// What has to be done, or what is wrong.
    fn plan(&self, cx: &App) -> Result<Plan, String> {
        let design = self.design.as_ref().ok_or("")?;
        let name = typed(&self.name, &self.original_name, cx);
        let drafts = self.drafts(cx);
        design.check(&name, &drafts)?;
        let is_own = self.table.as_ref().is_some_and(|table| table.name == name);
        let taken = self.schema.tables.iter().any(|t| t.name == name && t.schema == self.place);
        if taken && !is_own {
            return Err(format!("There is already a table called “{name}”"));
        }
        Ok(design.plan(self.place.as_deref(), &name, &drafts))
    }

    fn deleted(&self) -> Vec<String> {
        let Some(design) = &self.design else { return Vec::new() };
        let removed = self.rows.iter().filter(|row| row.removed);
        removed.filter_map(|row| Some(design.columns[row.origin?].draft.name.clone())).collect()
    }

    fn start(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Ok(plan), Some(design)) = (self.plan(cx), self.design.clone()) else { return };
        if self.running.is_some() || plan.is_empty() {
            return;
        }
        let cancel = CancellationToken::new();
        self.running = Some(cancel.clone());
        self.error = None;
        cx.notify();
        let name = typed(&self.name, &self.original_name, cx);
        let new = Table {
            schema: self.place.clone(),
            name: name.clone(),
            kind: db::TableKind::Table,
            columns: Vec::new(),
            estimate: None,
            has_rowid: false,
        };
        let task = db::spawn({
            let db = self.db.clone();
            async move { db.carry_out(&design, &plan, &cancel).await }
        });
        let (this, workspace, db) = (cx.weak_entity(), self.workspace.clone(), self.db.clone());
        let old = self.table.clone();
        // Runs on when the dialog is closed early, and then reports as a note.
        window
            .spawn(cx, async move |cx| {
                let result = task.await;
                cx.update(|window, cx| match result {
                    Ok(()) => {
                        if let Ok(Some(id)) = this.read_with(cx, |this, _| this.id) {
                            window.close_dialog_by_id(id, cx);
                        }
                        let done = if old.is_some() { "Changed" } else { "Created" };
                        window.push_notification(Notification::success(format!("{done} {name}")), cx);
                        workspace.update(cx, |workspace, cx| {
                            workspace.show_changed(&db, old, Arc::new(new), window, cx)
                        });
                    }
                    Err(error) => {
                        let cancelled = error == db::CANCELLED;
                        let error = format!("Nothing was changed.\n{error}");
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

    fn render_name(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let busy = self.running.is_some();
        let choose = self.table.is_none() && self.places.len() > 1;
        h_flex()
            .gap_3()
            .text_sm()
            .child(div().text_color(muted).child("Name"))
            .child(div().flex_1().min_w_0().child(
                Input::new(&self.name).small().aria_label("Name of the table").disabled(busy),
            ))
            .when(choose, |this| {
                let (view, place) = (cx.entity(), self.place.clone().unwrap_or_default());
                this.child(div().text_color(muted).child("in")).child(
                    Button::new("place")
                        .outline()
                        .small()
                        .accessibility_label(place.clone())
                        .child(div().max_w(em(160.)).truncate().child(place))
                        .dropdown_caret(true)
                        .disabled(busy)
                        .dropdown_menu(move |menu, _, cx| {
                            let mut menu = menu.scrollable(true).max_h(px(320. * zoom(cx)));
                            let this = view.read(cx);
                            for name in &this.places {
                                let checked = this.place.as_ref() == Some(name);
                                let (view, name) = (view.clone(), name.clone());
                                menu = menu.item(PopupMenuItem::new(name.clone()).checked(checked).on_click(
                                    move |_, _, cx| {
                                        view.update(cx, |this, cx| {
                                            this.place = Some(name.clone());
                                            this.changed(cx);
                                        })
                                    },
                                ));
                            }
                            menu
                        }),
                )
            })
    }

    fn render_row(&self, ix: usize, numbered: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let row = &self.rows[ix];
        let id = row.id;
        let engine = self.db.engine();
        let busy = self.running.is_some();
        let current = row.origin.and_then(|ix| self.design.as_ref()?.columns.get(ix));
        let computed = current.is_some_and(|column| column.computed);
        let fixed_type = computed || current.is_some_and(|column| column.fixed_type);
        let numbered = numbered || current.is_some_and(|column| column.numbered);
        let is_new = self.table.is_none();
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let change = move |this: &mut Self, cx: &mut Context<Self>, change: &dyn Fn(&mut Row)| {
            if let Some(row) = this.rows.iter_mut().find(|row| row.id == id) {
                change(row);
            }
            this.changed(cx);
        };
        let line = h_flex().flex_none().h(em(38.)).px_2().gap_2();
        if row.removed {
            return line
                .bg(theme.danger.opacity(0.08))
                .child(div().w(em(KEY)).flex_none())
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .line_through()
                        .text_color(muted)
                        .child(current.map(|column| column.draft.name.clone()).unwrap_or_default()),
                )
                .child(div().text_xs().text_color(theme.danger).child("Will be deleted"))
                .child(
                    Button::new(("undo", id))
                        .ghost()
                        .xsmall()
                        .icon(icon("undo-2"))
                        .tooltip("Keep this column")
                        .disabled(busy)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            change(this, cx, &|row| row.removed = false)
                        })),
                );
        }
        let key_icon = icon("key-round").size_3p5();
        let view = cx.entity();
        let automatic = |text: &'static str| {
            div().w_full().px_2().text_xs().text_color(muted).truncate().child(text)
        };
        line.child(
            div().w(em(KEY)).flex_none().map(|this| match is_new {
                true => this.child(
                    Button::new(("key", id))
                        .ghost()
                        .xsmall()
                        .icon(key_icon.text_color(if row.key { theme.yellow } else { muted.opacity(0.35) }))
                        .tooltip(if row.key { "Part of the primary key" } else { "Make it the primary key" })
                        .disabled(busy)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            change(this, cx, &|row| {
                                row.key = !row.key;
                                row.required |= row.key;
                            })
                        })),
                ),
                false if row.key => this.pl_1p5().child(key_icon.text_color(theme.yellow)),
                false => this,
            }),
        )
        .child(div().flex_1().min_w_0().child(
            Input::new(&row.name).small().aria_label("Name of the column").disabled(busy),
        ))
        .child(
            div().w(em(TYPE)).flex_none().child(
                Input::new(&row.type_name)
                    .small()
                    .prefix(column_glyph(
                        Kind::of(engine, &row.type_name.read(cx).value().trim().to_lowercase()),
                        false,
                        false,
                        theme,
                    ))
                    .aria_label("Type")
                    .disabled(busy || fixed_type)
                    .when(!fixed_type, |this| {
                        this.suffix(
                            Button::new(("types", id))
                                .ghost()
                                .xsmall()
                                .icon(icon("chevron-down").text_color(muted))
                                .accessibility_label("Choose a type")
                                .tab_stop(false)
                                .disabled(busy)
                                .dropdown_menu(move |menu, _, cx| {
                                    let mut menu = menu.scrollable(true).max_h(px(320. * zoom(cx)));
                                    for name in design::common_types(engine) {
                                        let view = view.clone();
                                        menu = menu.item(PopupMenuItem::new(*name).on_click(
                                            move |_, window, cx| {
                                                view.update(cx, |this, cx| {
                                                    let row = this.rows.iter().find(|row| row.id == id);
                                                    let input = row.map(|row| row.type_name.clone());
                                                    if let Some(input) = input {
                                                        input.update(cx, |input, cx| {
                                                            input.set_value(*name, window, cx)
                                                        });
                                                    }
                                                    this.changed(cx);
                                                })
                                            },
                                        ));
                                    }
                                    menu
                                }),
                        )
                    }),
            ),
        )
        .child(div().w(em(DEFAULT)).flex_none().map(|this| {
            if computed {
                this.child(automatic("Computed"))
            } else if numbered {
                this.child(automatic("Next number"))
            } else {
                this.child(Input::new(&row.default).small().aria_label("Default value").disabled(busy))
            }
        }))
        .child(
            h_flex().w(em(REQUIRED)).flex_none().justify_center().child(
                Checkbox::new(("required", id))
                    .accessibility_label("Required")
                    .checked(row.required || row.key)
                    .disabled(busy || row.key || computed)
                    .on_change(cx.listener(move |this, checked: &bool, _, cx| {
                        let checked = *checked;
                        change(this, cx, &|row| row.required = checked)
                    })),
            ),
        )
        .child(
            Button::new(("remove", id))
                .ghost()
                .xsmall()
                .icon(icon("trash"))
                .tooltip(if row.origin.is_some() { "Delete this column" } else { "Remove" })
                .disabled(busy)
                .on_click(cx.listener(move |this, _, window, cx| {
                    if let Some(row) = this.rows.iter_mut().find(|row| row.id == id) {
                        row.removed = true;
                    }
                    this.rows.retain(|row| !row.removed || row.origin.is_some());
                    // The box that had the focus is gone.
                    this.focus.focus(window, cx);
                    this.changed(cx);
                })),
        )
    }

    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(id) = self.id {
            window.close_dialog_by_id(id, cx);
        }
    }
}

// Widths of the parts of a line
const KEY: f32 = 26.;
const TYPE: f32 = 190.;
const DEFAULT: f32 = 160.;
const REQUIRED: f32 = 62.;

/// What is in a box. As long as nobody touches it, that is the original text,
/// also where the box can't show it, because of line breaks for example.
fn typed(input: &Entity<InputState>, original: &(String, SharedString), cx: &App) -> String {
    let text = input.read(cx).value();
    if text == original.1 { original.0.clone() } else { text.trim().to_string() }
}

fn blank(engine: Engine) -> Draft {
    Draft {
        origin: None,
        name: String::new(),
        type_name: design::common_types(engine)[0].into(),
        default: String::new(),
        required: false,
        key: false,
    }
}

/// Where a new table can go, and where it goes unless something else is chosen.
pub fn places(db: &Database, schema: &Schema) -> (Vec<String>, Option<String>) {
    let internal = |name: &&String| !sql::is_internal_schema(db.engine(), name);
    let places: Vec<String> = schema.schemas.iter().filter(internal).cloned().collect();
    let public = places.iter().find(|name| *name == "public");
    let place = public.or(places.first()).cloned().or_else(|| {
        // In MySQL, a table belongs to a schema that is the database.
        let database = &db.config.database;
        (db.engine() == Engine::Mysql && !database.is_empty()).then(|| database.clone())
    });
    (places, place)
}

impl Render for DesignDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let plan = self.plan(cx);
        let (ids, drafts): (Vec<_>, Vec<_>) = self.lines(cx).into_iter().unzip();
        let numbered = |row: &Row| {
            let ix = ids.iter().position(|id| *id == row.id);
            ix.is_some_and(|ix| self.design.as_ref().is_some_and(|d| d.is_numbered(&drafts, ix)))
        };
        let numbers: Vec<bool> = self.rows.iter().map(numbered).collect();
        let rows: Vec<_> =
            (0..self.rows.len()).map(|ix| self.render_row(ix, numbers[ix], cx).into_any_element()).collect();
        let name = self.render_name(cx).into_any_element();
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let busy = self.running.is_some();
        let deleted = self.deleted();
        let converted = drafts.iter().any(|draft| {
            let old = draft.origin.and_then(|ix| self.design.as_ref()?.columns.get(ix));
            old.is_some_and(|old| {
                design::converts(self.db.engine(), &old.draft.type_name, &draft.type_name)
            })
        });
        let touched = self.table.is_some() || !self.name.read(cx).value().is_empty();
        let sql = plan.as_ref().ok().filter(|plan| !plan.is_empty()).map(Plan::text);
        let can_start = sql.is_some() && !busy;
        let loading = self.design.is_none() && self.error.is_none();
        let head = |text: &'static str| div().flex_none().child(text);

        v_flex()
            .track_focus(&self.focus)
            .pt_2()
            .gap_4()
            .child(name)
            .when(loading, |this| {
                this.child(
                    h_flex().h(em(80.)).justify_center().text_sm().text_color(muted).child("Loading…"),
                )
            })
            .when(!rows.is_empty(), |this| {
                this.child(
                    v_flex()
                        .rounded(theme.radius)
                        .border_1()
                        .border_color(theme.border)
                        .text_sm()
                        .child(
                            h_flex()
                                .h(em(28.))
                                .px_2()
                                .gap_2()
                                .border_b_1()
                                .border_color(theme.border)
                                .text_xs()
                                .text_color(muted)
                                .child(div().w(em(KEY)).flex_none())
                                .child(div().flex_1().pl_2().child("Column"))
                                .child(head("Type").w(em(TYPE)).pl_2())
                                .child(head("Default").w(em(DEFAULT)).pl_2())
                                .child(head("Required").w(em(REQUIRED)).text_center())
                                .child(div().w(em(22.)).flex_none()),
                        )
                        .child(
                            v_flex()
                                .id("design-columns")
                                .track_scroll(&self.scroll)
                                .max_h(em(320.))
                                .py_1()
                                .overflow_y_scroll()
                                .children(rows),
                        ),
                )
                .child(
                    h_flex()
                        .child(
                            Button::new("add-column")
                                .ghost()
                                .small()
                                .icon(icon("plus"))
                                .label("Add column")
                                .disabled(busy)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    let last = this.rows.last().map(|row| row.id);
                                    this.next_row(last, window, cx)
                                })),
                        )
                        .child(div().flex_1())
                        .child(
                            Button::new("show-sql")
                                .ghost()
                                .small()
                                .icon(icon("code"))
                                .label(if self.show_sql { "Hide SQL" } else { "Show SQL" })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.show_sql = !this.show_sql;
                                    cx.notify();
                                })),
                        ),
                )
            })
            .when(self.show_sql && !loading, |this| {
                this.child(
                    div()
                        .id("design-sql")
                        .max_h(em(150.))
                        .overflow_y_scroll()
                        .p_3()
                        .rounded(theme.radius)
                        .bg(theme.muted)
                        .font_family(theme.mono_font_family.clone())
                        .text_xs()
                        .map(|this| match &sql {
                            Some(sql) => this.child(sql.clone()),
                            None => this.text_color(muted).child("Nothing to do yet."),
                        }),
                )
            })
            .when(converted, |this| {
                this.child(div().text_sm().text_color(theme.yellow).child(
                    "The values are converted to the new type. \
                     Decimals, times of day and leading zeros may get lost.",
                ))
            })
            .when(!deleted.is_empty(), |this| {
                let names: Vec<_> = deleted.iter().map(|name| format!("“{name}”")).collect();
                let them = if names.len() == 1 { "it" } else { "them" };
                // SQLite refuses it instead.
                let rules = match self.db.engine() {
                    Engine::Sqlite => String::new(),
                    _ => format!(" Indexes and rules lose {them}, too, or are deleted."),
                };
                this.child(div().text_sm().text_color(theme.danger).child(format!(
                    "Deletes {} and every value in {them}.{rules} This can't be undone.",
                    names.join(", "),
                )))
            })
            .when_some(plan.err().filter(|error| touched && !error.is_empty()), |this, error| {
                this.child(div().text_sm().text_color(theme.yellow).child(format!("{error}.")))
            })
            .when_some(self.error.clone(), |this, error| this.child(error_box(error, cx)))
            .child(
                h_flex()
                    .justify_end()
                    .gap_2()
                    .child(match &self.running {
                        Some(running) => {
                            let cancel = running.clone();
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
                        Button::new("carry-out")
                            .map(|this| if deleted.is_empty() { this.primary() } else { this.danger() })
                            .icon(icon("check"))
                            .label(match &self.table {
                                None => "Create table",
                                Some(_) => "Apply changes",
                            })
                            .loading(busy)
                            .disabled(!can_start)
                            .on_click(cx.listener(|this, _, window, cx| this.start(window, cx))),
                    ),
            )
    }
}
