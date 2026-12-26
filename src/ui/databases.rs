//! The dialogs that create and delete databases, and delete tables.

use super::{em, error_box, field_icon, icon, zoom, workspace::{Workspace, table_color, table_icon}};
use crate::db::{Database, Engine, Table, TableKind, sql};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, WindowExt as _,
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
use std::{cell::Cell, rc::Rc, sync::Arc};

enum Mode {
    Create { name: Entity<InputState>, _enter: Subscription },
    Delete { choices: Vec<String>, selected: Option<String>, disconnect: bool, discard: bool },
    /// `db` is where the tables are, which may not stay the open database.
    Tables { db: Arc<Database>, tables: Vec<Arc<Table>>, force: bool },
}

pub struct DatabaseDialog {
    workspace: Entity<Workspace>,
    engine: Engine,
    mode: Mode,
    busy: bool,
    error: Option<String>,
    id: Option<DialogId>,
}

pub fn create(
    workspace: Entity<Workspace>,
    engine: Engine,
    window: &mut Window,
    cx: &mut App,
) {
    let view = cx.new(|cx| {
        let name = cx.new(|cx| InputState::new(window, cx).placeholder("my_database"));
        let enter = cx.subscribe_in(&name, window, |this: &mut DatabaseDialog, _, event, window, cx| {
            match event {
                InputEvent::PressEnter { .. } => this.submit(window, cx),
                InputEvent::Change => {
                    this.error = None;
                    cx.notify();
                }
                _ => {}
            }
        });
        DatabaseDialog::new(workspace, engine, Mode::Create { name, _enter: enter })
    });
    open("New database", view, window, cx);
}

/// `selected` is offered first; nothing is deleted before the button is pressed.
pub fn delete(
    workspace: Entity<Workspace>,
    engine: Engine,
    choices: Vec<String>,
    selected: Option<String>,
    window: &mut Window,
    cx: &mut App,
) {
    let mode = Mode::Delete { choices, selected, disconnect: false, discard: false };
    let view = cx.new(|_| DatabaseDialog::new(workspace, engine, mode));
    open("Delete a database", view, window, cx);
}

/// Asks before deleting tables and views.
pub fn delete_tables(
    workspace: Entity<Workspace>,
    db: Arc<Database>,
    tables: Vec<Arc<Table>>,
    window: &mut Window,
    cx: &mut App,
) {
    let engine = db.engine();
    let mode = Mode::Tables { db, tables, force: false };
    let view = cx.new(|_| DatabaseDialog::new(workspace, engine, mode));
    open("Delete tables", view, window, cx);
}

/// Asks before unsaved changes to the rows of `tables` are lost by `proceed`.
pub fn ask_discard(
    tables: &[String],
    window: &mut Window,
    cx: &mut App,
    proceed: impl Fn(&mut Window, &mut App) + 'static,
) {
    let message = match tables {
        [table] => format!("Your changes in “{table}” are not saved yet."),
        _ => format!("Your changes in these tables are not saved yet: {}.", tables.join(", ")),
    };
    let proceed = Rc::new(proceed);
    window.open_dialog(cx, move |dialog, _, cx| {
        let proceed = proceed.clone();
        dialog.title("Discard changes?").w(px(420. * zoom(cx))).on_ok(|_, _, _| false).child(
            v_flex().pt_2().gap_4().child(div().text_sm().child(message.clone())).child(
                h_flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("keep-editing")
                            .outline()
                            .label("Keep editing")
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(Button::new("discard").danger().label("Discard changes").on_click(
                        move |_, window, cx| {
                            window.close_dialog(cx);
                            proceed(window, cx);
                        },
                    )),
            ),
        )
    });
}

/// The name on a button that chooses a database, on its left side.
pub fn database_label(name: impl Into<SharedString>) -> impl IntoElement {
    h_flex()
        .min_w_0()
        .gap_2()
        .child(icon("database").size_3p5().flex_none())
        .child(div().min_w_0().truncate().child(name.into()))
}

/// Such as `table` or `3 views`.
fn describe(tables: &[Arc<Table>]) -> String {
    let views = tables.iter().filter(|t| t.kind == TableKind::View).count();
    match (tables.len(), views) {
        (1, 0) => "table".into(),
        (1, _) => "view".into(),
        (n, 0) => format!("{n} tables"),
        (n, views) if n == views => format!("{n} views"),
        (n, _) => format!("{n} tables and views"),
    }
}

fn open(
    title: &'static str,
    view: Entity<DatabaseDialog>,
    window: &mut Window,
    cx: &mut App,
) {
    let input = match &view.read(cx).mode {
        Mode::Create { name, .. } => Some(name.clone()),
        Mode::Delete { .. } | Mode::Tables { .. } => None,
    };
    let first = Cell::new(true);
    let content = view.clone();
    let id = window.open_dialog(cx, move |dialog, window, cx| {
        if first.replace(false)
            && let Some(input) = &input
        {
            input.update(cx, |input, cx| input.focus(window, cx));
        }
        // Enter is handled by the content. Without this it would close the dialog.
        let title = match &content.read(cx).mode {
            Mode::Tables { tables, .. } => format!("Delete {}", describe(tables)),
            _ => title.to_string(),
        };
        dialog.title(title).w(px(420. * zoom(cx))).on_ok(|_, _, _| false).child(content.clone())
    });
    view.update(cx, |view, _| view.id = Some(id));
}

impl DatabaseDialog {
    fn new(workspace: Entity<Workspace>, engine: Engine, mode: Mode) -> Self {
        Self { workspace, engine, mode, busy: false, error: None, id: None }
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let (task, done) = match &self.mode {
            Mode::Create { name, .. } => {
                let name = name.read(cx).value().trim().to_string();
                if let Err(error) = sql::check_database_name(self.engine, &name) {
                    self.error = Some(error);
                    return cx.notify();
                }
                let done = format!("Created {name}");
                let task = self
                    .workspace
                    .update(cx, |workspace, cx| workspace.create_database(name, window, cx));
                (task, done)
            }
            Mode::Delete { selected, disconnect, discard, .. } => {
                let Some(name) = selected.clone() else { return };
                // They would be lost even when the database can't be deleted.
                let workspace = self.workspace.read(cx);
                let unsaved = match workspace.current_database().as_ref() == Some(&name) {
                    true if !discard => workspace.unsaved(cx),
                    _ => Vec::new(),
                };
                if !unsaved.is_empty() {
                    let view = cx.entity();
                    return ask_discard(&unsaved, window, cx, move |window, cx| {
                        view.update(cx, |this, cx| {
                            if let Mode::Delete { discard, .. } = &mut this.mode {
                                *discard = true;
                            }
                            this.submit(window, cx);
                        })
                    });
                }
                let done = format!("Deleted {name}");
                let disconnect = *disconnect;
                let task = self.workspace.update(cx, |workspace, cx| {
                    workspace.delete_database(name, disconnect, window, cx)
                });
                (task, done)
            }
            Mode::Tables { db, tables, force } => {
                let done = match &tables[..] {
                    [table] => format!("Deleted {}", table.name),
                    _ => format!("Deleted {}", describe(tables)),
                };
                let (db, tables, force) = (db.clone(), tables.clone(), *force);
                let task = self.workspace.update(cx, |workspace, cx| {
                    workspace.delete_tables(db, tables, force, window, cx)
                });
                (task, done)
            }
        };
        self.busy = true;
        self.error = None;
        cx.notify();
        let this = cx.weak_entity();
        // Runs on when the dialog is closed early, and then reports as a note.
        window
            .spawn(cx, async move |cx| {
                let result = task.await;
                cx.update(|window, cx| match result {
                    Ok(()) => {
                        if let Ok(Some(id)) = this.read_with(cx, |this, _| this.id) {
                            window.close_dialog_by_id(id, cx);
                        }
                        window.push_notification(Notification::success(done), cx);
                    }
                    Err(error) => {
                        let error = error.replace(
                            "Hint: Use DROP ... CASCADE to drop the dependent objects too.",
                            "Tick the box above to delete those as well.",
                        );
                        let shown = this.update(cx, |this, cx| {
                            this.busy = false;
                            this.error = Some(this.keep_remaining(&error, cx));
                            cx.notify();
                        });
                        if shown.is_err() {
                            window.push_notification(Notification::error(error), cx);
                        }
                    }
                })
                .ok();
            })
            .detach();
    }

    /// MySQL can fail halfway. Then only what is left is offered again.
    fn keep_remaining(&mut self, error: &str, cx: &App) -> String {
        let Mode::Tables { db, tables, .. } = &mut self.mode else { return error.into() };
        let workspace = self.workspace.read(cx);
        if !Arc::ptr_eq(workspace.db(), db) {
            return error.into();
        }
        let left: Vec<_> = tables.iter().filter(|t| workspace.has_table(t)).cloned().collect();
        let deleted = tables.len() - left.len();
        if deleted == 0 || left.is_empty() {
            return error.into();
        }
        let message = format!("{deleted} of {} were deleted, but not the rest.\n{error}", tables.len());
        *tables = left;
        message
    }

    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(id) = self.id {
            window.close_dialog_by_id(id, cx);
        }
    }
}

impl Render for DatabaseDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let busy = self.busy;
        let (body, confirm) = match &self.mode {
            Mode::Create { name, .. } => (
                v_flex()
                    .gap_1()
                    .child(div().text_xs().text_color(theme.muted_foreground).child("Name"))
                    .child(Input::new(name)
                            .aria_label("Name")
                            .prefix(field_icon("database", cx))
                            .disabled(busy)),
                Button::new("create")
                    .primary()
                    .icon(icon("plus"))
                    .label(if busy { "Creating…" } else { "Create" })
                    .disabled(busy || name.read(cx).value().trim().is_empty()),
            ),
            Mode::Delete { choices, selected, disconnect, .. } => {
                let (view, choices, current) = (cx.entity(), choices.clone(), selected.clone());
                let label = selected.clone().unwrap_or_else(|| "Choose a database".into());
                let picker = Button::new("choice")
                    .outline()
                    .accessibility_label(label.clone())
                    .child(database_label(label))
                    .dropdown_caret(true)
                    .disabled(busy)
                    .dropdown_menu(move |menu, _, cx| {
                        let mut menu = menu.scrollable(true).max_h(px(320. * zoom(cx))).min_w(px(240. * zoom(cx)));
                        for name in &choices {
                            let (view, name) = (view.clone(), name.clone());
                            menu = menu.item(
                                PopupMenuItem::new(name.clone())
                                    .checked(Some(&name) == current.as_ref())
                                    .on_click(move |_, _, cx| {
                                        view.update(cx, |this, cx| {
                                            if let Mode::Delete { selected, .. } = &mut this.mode {
                                                *selected = Some(name.clone());
                                            }
                                            this.error = None;
                                            cx.notify();
                                        })
                                    }),
                            );
                        }
                        menu
                    });
                let body = v_flex()
                    .gap_3()
                    .child(picker)
                    .when_some(selected.clone(), |this, name| {
                        this.child(div().text_sm().child(format!(
                            "“{name}” and everything in it will be permanently deleted. \
                             This cannot be undone."
                        )))
                    })
                    // MySQL deletes databases that are in use without asking.
                    .when(self.engine == Engine::Postgres, |this| {
                        this.child(
                            Checkbox::new("disconnect")
                                .label("Disconnect anyone still using it")
                                .checked(*disconnect)
                                .disabled(busy)
                                .on_change(cx.listener(|this, checked, _, cx| {
                                    if let Mode::Delete { disconnect, .. } = &mut this.mode {
                                        *disconnect = *checked;
                                    }
                                    cx.notify();
                                })),
                        )
                    });
                let confirm = Button::new("delete")
                    .danger()
                    .icon(icon("trash"))
                    .label(if busy { "Deleting…" } else { "Delete database" })
                    .disabled(busy || selected.is_none());
                (body, confirm)
            }
            Mode::Tables { tables, force, .. } => {
                let several = tables.len() > 1;
                let names = v_flex()
                    .id("names")
                    .max_h(em(180.))
                    .overflow_y_scroll()
                    .p_2()
                    .gap_1()
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.border)
                    .text_sm()
                    .children(tables.iter().map(|table| {
                        let name = match &table.schema {
                            Some(schema) => format!("{schema}.{}", table.name),
                            None => table.name.clone(),
                        };
                        h_flex()
                            .flex_none()
                            .gap_2()
                            .child(
                                table_icon(table)
                                    .size_3p5()
                                    .flex_none()
                                    .text_color(table_color(table, theme)),
                            )
                            .child(div().min_w_0().truncate().child(name))
                    }));
                let what = match (several, tables[0].kind) {
                    (true, _) => "These and all their rows",
                    (false, TableKind::Table) => "This table and all its rows",
                    (false, TableKind::View) => "This view",
                };
                let force_label = match self.engine {
                    Engine::Postgres => "Also delete everything that depends on them, such as views, foreign keys, partitions and inheriting tables",
                    _ => "Delete even if other tables refer to them",
                };
                let body = v_flex()
                    .gap_3()
                    .child(names)
                    .child(div().text_sm().child(format!(
                        "{what} will be permanently deleted. This cannot be undone."
                    )))
                    .child(
                        Checkbox::new("force")
                            .label(force_label)
                            .checked(*force)
                            .disabled(busy)
                            .on_change(cx.listener(|this, checked, _, cx| {
                                if let Mode::Tables { force, .. } = &mut this.mode {
                                    *force = *checked;
                                }
                                cx.notify();
                            })),
                    );
                let confirm = Button::new("delete")
                    .danger()
                    .icon(icon("trash"))
                    .label(if busy {
                        "Deleting…".into()
                    } else {
                        format!("Delete {}", describe(tables))
                    })
                    .disabled(busy);
                (body, confirm)
            }
        };
        v_flex()
            .pt_2()
            .gap_4()
            .child(body)
            // PostgreSQL lists up to a hundred things that depend on a table.
            .when_some(self.error.clone(), |this, error| {
                let error = error_box(error, cx);
                this.child(div().id("error").max_h(em(220.)).overflow_y_scroll().child(error))
            })
            .child(
                h_flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("close")
                            .outline()
                            .label(if busy { "Close" } else { "Cancel" })
                            .on_click(cx.listener(|this, _, window, cx| this.close(window, cx))),
                    )
                    .child(
                        confirm
                            .loading(busy)
                            .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx))),
                    ),
            )
    }
}
