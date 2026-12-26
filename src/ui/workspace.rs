//! An open database: the table list and the tabs.

use super::{databases, design, em, empty_state, engine_badge, history::{HistoryEvent, HistoryView}, icon, icon_text, import, one_line, query::{QueryEvent, QueryView}, short_count, table::{SaveChanges, TableEvent, TableView, jumps}, zoom};
use crate::db::{
    self, ConnectionConfig, Database, Engine, Schema, Table, TableKind, config::{LastUsed, OpenTabs, SavedTab, Settings, TableTab}, history::Place, sql::{self, Filter},
};
use gpui_kit::component::{
    ActiveTheme as _, Theme, Disableable as _, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    command::{Command, CommandGroup, CommandItem, CommandState},
    h_flex,
    input::{Input, InputEvent, InputState},
    menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenu, PopupMenuItem},
    notification::Notification,
    resizable::{ResizableState, h_resizable, resizable_panel},
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use std::{collections::HashSet, ops::Range, sync::Arc, time::Duration};

actions!(
    workspace,
    [NewQuery, CloseTab, NextTab, PreviousTab, Refresh, OpenPalette, ShowHistory, FindTable, FilterRows]
);

/// On a Mac, ⌘ H hides the program.
const HISTORY_KEYS: &str = if cfg!(target_os = "macos") { "⌘ Y" } else { "Ctrl H" };

pub enum WorkspaceEvent {
    Disconnect,
    ToggleTheme,
}

enum View {
    Table(Entity<TableView>, #[allow(dead_code)] Subscription),
    Query(Entity<QueryView>, #[allow(dead_code)] Subscription),
}

struct Tab {
    id: usize,
    view: View,
    /// Replaced by the next table that is opened, until it is pinned.
    preview: bool,
    /// Opened from a row of another table, for the rows that belong to it.
    related: bool,
}

impl Tab {
    /// The name of the table or query, if it has changes that are not saved.
    fn unsaved(&self, cx: &App) -> Option<String> {
        match &self.view {
            View::Table(view, _) if view.read(cx).is_unsaved(cx) => {
                Some(view.read(cx).table.name.clone())
            }
            // Closing the tab rolls it back.
            View::Query(view, _) if view.read(cx).in_transaction() => {
                Some(format!("{} (open transaction)", view.read(cx).title))
            }
            _ => None,
        }
    }
}

/// A line in the table list.
enum Entry {
    /// The top of the tree, which holds every schema.
    Root { collapsed: bool, count: usize },
    Schema { name: String, collapsed: bool, count: usize },
    Table(Arc<Table>),
}

/// Schema and name, which stay the same when the schema is loaded again.
type TableId = (Option<String>, String);

fn table_id(table: &Table) -> TableId {
    (table.schema.clone(), table.name.clone())
}

pub struct Workspace {
    db: Arc<Database>,
    schema: Arc<Schema>,
    tabs: Vec<Tab>,
    active: usize,
    tab_scroll: ScrollHandle,
    next_id: usize,
    next_query: usize,
    search: Entity<InputState>,
    panels: Entity<ResizableState>,
    /// The text size that the width of the sidebar goes with.
    zoom: f32,
    /// Schemas the user opened or closed. Internal ones start out closed.
    toggled: HashSet<String>,
    root_collapsed: bool,
    /// Ticked tables while several are being selected.
    selection: Option<HashSet<TableId>>,
    /// Where a range starts that is selected with Shift.
    range_start: Option<TableId>,
    /// The table whose menu is open. Its button stays visible.
    menu_open: Option<TableId>,
    entries: Vec<Entry>,
    refreshing: bool,
    /// Counts the databases that were chosen, because only the last one counts.
    switches: usize,
    palette: Option<Entity<CommandState>>,
    history: Option<(Entity<HistoryView>, Subscription)>,
    save_tabs: Option<Task<()>>,
    /// What the settings hold about the tabs, to write them only for changes.
    saved: (Vec<String>, OpenTabs),
    /// Queries in `saved` that were written in this window.
    written: Vec<String>,
    focus: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<WorkspaceEvent> for Workspace {}

impl Focusable for Workspace {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Workspace {
    pub fn new(
        db: Arc<Database>,
        schema: Arc<Schema>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Find a table…"));
        let subscriptions = vec![cx.subscribe_in(&search, window, |this, _, event, window, cx| {
            match event {
                InputEvent::Change => {
                    this.update_entries(cx);
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => {
                    let first = this.entries.iter().find_map(|entry| match entry {
                        Entry::Table(table) => Some(table.clone()),
                        _ => None,
                    });
                    if let Some(table) = first {
                        this.open_table(table, false, window, cx);
                    }
                }
                _ => {}
            }
        })];
        let mut this = Self {
            db,
            schema,
            tabs: Vec::new(),
            active: 0,
            tab_scroll: ScrollHandle::new(),
            next_id: 0,
            next_query: 1,
            search,
            toggled: HashSet::new(),
            root_collapsed: false,
            selection: None,
            range_start: None,
            menu_open: None,
            panels: cx.new(|_| ResizableState::default()),
            zoom: zoom(cx),
            entries: Vec::new(),
            refreshing: false,
            switches: 0,
            palette: None,
            history: None,
            save_tabs: None,
            saved: Default::default(),
            written: Vec::new(),
            focus: cx.focus_handle(),
            _subscriptions: subscriptions,
        };
        this.update_entries(cx);
        let mut settings = Settings::load();
        this.remember_last();
        let config = &this.db.config;
        let open = settings.open_tabs(&config.id, &config.database);
        let drafts = settings.drafts.remove(&config.id).unwrap_or_default();
        this.saved = (drafts.clone(), open.clone());
        this.restore(open, drafts, window, cx);
        this.focus_active(window, cx);
        // When a focused part disappears, keep the shortcuts working.
        let lost = cx.on_focus_lost(window, |this, window, cx| this.focus.focus(window, cx));
        this._subscriptions.push(lost);
        this
    }

    pub fn db(&self) -> &Arc<Database> {
        &self.db
    }

    /// The next start opens this database again.
    fn remember_last(&self) {
        let config = &self.db.config;
        if config.id.is_empty() {
            return;
        }
        let last = LastUsed { connection: config.id.clone(), database: config.database.clone() };
        Settings::update_later(|settings| settings.last = Some(last));
    }

    fn update_entries(&mut self, cx: &App) {
        let needle = self.search.read(cx).value().trim().to_lowercase();
        let matches = |table: &&Arc<Table>| table.name.to_lowercase().contains(&needle);
        self.entries.clear();
        if self.schema.schemas.is_empty() {
            self.entries.extend(self.schema.tables.iter().filter(matches).cloned().map(Entry::Table));
            return;
        }
        let root_collapsed = needle.is_empty() && self.root_collapsed;
        let mut schemas = 0;
        let mut rest = &self.schema.tables[..];
        for name in self.schema.schemas.clone() {
            // Both lists have the same order.
            let end = rest.iter().take_while(|t| t.schema.as_ref() == Some(&name)).count();
            let (tables, later) = rest.split_at(end);
            rest = later;
            let tables: Vec<_> = tables.iter().filter(matches).cloned().collect();
            if tables.is_empty() && !needle.is_empty() {
                continue;
            }
            schemas += 1;
            if root_collapsed {
                continue;
            }
            // Searching looks inside of collapsed schemas too.
            let collapsed = needle.is_empty()
                && sql::is_internal_schema(self.db.engine(), &name) != self.toggled.contains(&name);
            self.entries.push(Entry::Schema { name, collapsed, count: tables.len() });
            if !collapsed {
                self.entries.extend(tables.into_iter().map(Entry::Table));
            }
        }
        if schemas > 0 {
            self.entries.insert(0, Entry::Root { collapsed: root_collapsed, count: schemas });
        }
    }

    // Tabs

    /// Tables with changes that are not saved.
    pub fn unsaved(&self, cx: &App) -> Vec<String> {
        self.tabs.iter().filter_map(|tab| tab.unsaved(cx)).collect()
    }

    /// Opens the tabs from the last time. Tables that are gone are left out.
    /// Returns the positions of the queries.
    fn restore(
        &mut self,
        open: OpenTabs,
        queries: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<usize> {
        let mut queries = queries.into_iter();
        let mut places = Vec::new();
        let count = open.tabs.len();
        for (ix, saved) in open.tabs.into_iter().enumerate() {
            if ix == open.active {
                self.active = self.tabs.len();
            }
            match saved {
                SavedTab::Query => {
                    let Some(text) = queries.next() else { continue };
                    let view = self.query_view(&text, window, cx);
                    places.push(self.tabs.len());
                    self.push_tab(view, false, false);
                }
                SavedTab::Table(saved) => {
                    let mut tables = self.schema.tables.iter();
                    let table = tables.find(|t| t.schema == saved.schema && t.name == saved.name);
                    let Some(table) = table.cloned() else { continue };
                    let (preview, related) = (saved.preview, saved.related);
                    let view = self.table_view(table, saved, window, cx);
                    self.push_tab(view, preview, related);
                }
            }
        }
        for text in queries {
            let view = self.query_view(&text, window, cx);
            places.push(self.tabs.len());
            self.push_tab(view, false, false);
        }
        if count == 0 {
            self.active = 0;
        }
        self.active = self.active.min(self.tabs.len().saturating_sub(1));
        places
    }

    fn push_tab(&mut self, view: View, preview: bool, related: bool) {
        self.next_id += 1;
        self.tabs.push(Tab { id: self.next_id, view, preview, related });
    }

    fn add_tab(&mut self, view: View, preview: bool, window: &mut Window, cx: &mut Context<Self>) {
        for tab in &mut self.tabs {
            tab.preview &= tab.unsaved(cx).is_none();
        }
        self.next_id += 1;
        let tab = Tab { id: self.next_id, view, preview, related: false };
        let reusable = |tab: &Tab| tab.preview;
        match self.tabs.iter().position(reusable) {
            Some(ix) if preview => {
                self.tabs[ix] = tab;
                self.active = ix;
            }
            _ => {
                self.tabs.push(tab);
                self.active = self.tabs.len() - 1;
            }
        }
        self.schedule_save(cx);
        self.focus_active(window, cx);
        cx.notify();
    }

    fn open_table(
        &mut self,
        table: Arc<Table>,
        pin: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let open = self.tabs.iter().position(|tab| match &tab.view {
            View::Table(view, _) => !tab.related && view.read(cx).table.same_as(&table),
            _ => false,
        });
        if let Some(ix) = open {
            self.tabs[ix].preview &= !pin;
            self.activate(ix, window, cx);
            return;
        }
        let view = self.table_view(table, TableTab::default(), window, cx);
        self.add_tab(view, !pin, window, cx);
    }

    fn table_view(
        &self,
        table: Arc<Table>,
        saved: TableTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> View {
        let jumps = jumps(&self.schema, &table);
        let view = cx.new(|cx| {
            let mut view = TableView::new(self.db.clone(), table, saved, window, cx);
            view.set_jumps(jumps, cx);
            view
        });
        let subscription = cx.subscribe_in(&view, window, |this, view, event, window, cx| {
            let TableEvent::Open { table, filters } = event;
            this.open_related(view, table.clone(), filters.clone(), window, cx);
        });
        // Filters, order and hidden columns are remembered as well.
        let changes = cx.observe(&view, |this, _, cx| this.schedule_save(cx));
        View::Table(view, Subscription::join(subscription, changes))
    }

    /// Opens the rows of a table that belong to a row in `from`. That stays
    /// open, and so does the table itself with its own filters.
    fn open_related(
        &mut self,
        from: &Entity<TableView>,
        table: Arc<Table>,
        filters: Vec<Filter>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut open = None;
        for (ix, tab) in self.tabs.iter_mut().enumerate() {
            let View::Table(view, _) = &tab.view else { continue };
            if view == from {
                tab.preview = false;
            } else if tab.related
                && view.read(cx).table.same_as(&table)
                && !view.read(cx).is_unsaved(cx)
            {
                open = Some((ix, view.clone()));
            }
        }
        if let Some((ix, view)) = open {
            view.update(cx, |view, cx| view.show(filters, window, cx));
            return self.activate(ix, window, cx);
        }
        let saved = TableTab { filters, ..Default::default() };
        let view = self.table_view(table, saved, window, cx);
        self.add_tab(view, true, window, cx);
        self.tabs[self.active].related = true;
    }

    fn open_query(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        let view = self.query_view(text, window, cx);
        self.add_tab(view, false, window, cx);
    }

    fn query_view(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) -> View {
        let title = format!("Query {}", self.next_query).into();
        self.next_query += 1;
        let (db, schema) = (self.db.clone(), self.schema.clone());
        let view = cx.new(|cx| QueryView::new(db, schema, title, text, window, cx));
        let subscription = cx.subscribe_in(&view, window, |this, _, event, window, cx| match event {
            QueryEvent::Changed => this.schedule_save(cx),
            QueryEvent::SchemaChanged => this.refresh(false, window, cx),
            QueryEvent::ShowHistory => this.toggle_history(window, cx),
        });
        View::Query(view, subscription)
    }

    fn activate(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if ix < self.tabs.len() {
            self.active = ix;
            self.schedule_save(cx);
            self.focus_active(window, cx);
            cx.notify();
        }
    }

    fn cycle(&mut self, step: isize, window: &mut Window, cx: &mut Context<Self>) {
        let count = self.tabs.len() as isize;
        if count > 0 {
            let ix = (self.active as isize + step).rem_euclid(count);
            self.activate(ix as usize, window, cx);
        }
    }

    /// Closes a tab, but not without asking when that loses changes.
    fn ask_close(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(ix) else { return };
        let Some(table) = tab.unsaved(cx) else { return self.close(ix, window, cx) };
        let (id, view) = (tab.id, cx.entity());
        databases::ask_discard(&[table], window, cx, move |window, cx| {
            view.update(cx, |this, cx| {
                if let Some(ix) = this.tabs.iter().position(|tab| tab.id == id) {
                    this.close(ix, window, cx);
                }
            })
        });
    }

    /// Does something that closes all tables.
    fn leave_tables(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        proceed: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) {
        let unsaved = self.unsaved(cx);
        if unsaved.is_empty() {
            return proceed(self, window, cx);
        }
        let view = cx.entity();
        databases::ask_discard(&unsaved, window, cx, move |window, cx| {
            view.update(cx, |this, cx| proceed(this, window, cx))
        });
    }

    fn close(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if ix >= self.tabs.len() {
            return;
        }
        self.tabs.remove(ix);
        self.schedule_save(cx);
        if self.active > ix || self.active >= self.tabs.len() {
            self.active = self.active.saturating_sub(1);
        }
        self.focus_active(window, cx);
        cx.notify();
    }

    fn focus_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // They would cover what has the focus.
        self.palette = None;
        self.history = None;
        if let Some(View::Table(view, _)) = self.tabs.get(self.active).map(|tab| &tab.view) {
            view.update(cx, |view, cx| view.wake(cx));
        }
        // With many tabs, it can be outside of the bar.
        self.tab_scroll.scroll_to_item(self.active);
        if window.has_active_dialog(cx) {
            return;
        }
        match self.tabs.get(self.active).map(|tab| &tab.view) {
            Some(View::Table(view, _)) => view.update(cx, |view, cx| view.focus(window, cx)),
            Some(View::Query(view, _)) => view.update(cx, |view, cx| view.focus(window, cx)),
            None => self.focus.focus(window, cx),
        }
    }

    // The tabs and the text of queries survive a restart.

    fn schedule_save(&mut self, cx: &mut Context<Self>) {
        self.save_tabs = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(600)).await;
            this.update(cx, |this, cx| {
                // Scrolling alone is not worth writing a file.
                let (drafts, open) = this.open_tabs(cx);
                if drafts != this.saved.0 || !open.same_except_positions(&this.saved.1) {
                    this.save_now(cx);
                }
            })
            .ok();
        }));
    }

    /// The queries and the tabs to remember. Empty queries are left out.
    fn open_tabs(&self, cx: &App) -> (Vec<String>, OpenTabs) {
        let mut drafts = Vec::new();
        let mut open = OpenTabs::default();
        for (ix, tab) in self.tabs.iter().enumerate() {
            if ix == self.active {
                open.active = open.tabs.len();
            }
            open.tabs.push(match &tab.view {
                View::Query(view, _) => {
                    let text = view.read(cx).text(cx);
                    if text.trim().is_empty() {
                        continue;
                    }
                    drafts.push(text);
                    SavedTab::Query
                }
                View::Table(view, _) => SavedTab::Table(TableTab {
                    preview: tab.preview,
                    related: tab.related,
                    ..view.read(cx).saved(cx)
                }),
            });
        }
        open.active = open.active.min(open.tabs.len().saturating_sub(1));
        (drafts, open)
    }

    pub fn save_now(&mut self, cx: &App) {
        self.save_tabs = None;
        let config = &self.db.config;
        let current = self.open_tabs(cx);
        if config.id.is_empty() {
            return;
        }
        if current == self.saved {
            // Another window may have closed what is still open here.
            let drafts = Settings::load().drafts.remove(&config.id).unwrap_or_default();
            if self.written.iter().all(|text| drafts.contains(text)) {
                return;
            }
        }
        let (drafts, open) = current.clone();
        let (old, _) = std::mem::replace(&mut self.saved, current);
        let mut written = drafts.clone();
        written.retain(|text| !old.contains(text) || self.written.contains(text));
        self.written = written;
        let (id, database) = (config.id.clone(), config.database.clone());
        Settings::update_later(move |settings| {
            settings.set_drafts(&id, &old, drafts);
            settings.set_open_tabs(&id, &database, open);
        });
    }

    // Schema

    /// Reloads the schema, and with `rows` the active table as well.
    fn refresh(&mut self, rows: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.refreshing = true;
        cx.notify();
        let db = self.db.clone();
        let task = db::spawn({
            let db = db.clone();
            async move { db.schema().await }
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, window, cx| {
                if !Arc::ptr_eq(&this.db, &db) {
                    return;
                }
                this.refreshing = false;
                match result {
                    Ok(schema) => this.set_schema(Arc::new(schema), rows, cx),
                    Err(error) => {
                        let note = Notification::error(error).title("Could not load the tables");
                        window.push_notification(note, cx);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn set_schema(&mut self, schema: Arc<Schema>, rows: bool, cx: &mut Context<Self>) {
        self.schema = schema;
        if let Some(selection) = &mut self.selection {
            let existing: HashSet<_> = self.schema.tables.iter().map(|t| table_id(t)).collect();
            selection.retain(|id| existing.contains(id));
        }
        self.update_entries(cx);
        for (ix, tab) in self.tabs.iter().enumerate() {
            match &tab.view {
                View::Query(view, _) => {
                    view.update(cx, |view, _| view.set_schema(self.schema.clone()))
                }
                View::Table(view, _) => {
                    let jumps = jumps(&self.schema, &view.read(cx).table);
                    view.update(cx, |view, cx| view.set_jumps(jumps, cx));
                    let old = view.read(cx).table.clone();
                    let new = self.schema.tables.iter().find(|t| t.same_as(&old));
                    if new.is_none() && rows && ix == self.active {
                        // Says that the table is gone instead of showing old rows.
                        view.update(cx, |view, cx| view.set_table(old.clone(), cx));
                    }
                    if let Some(new) = new.cloned() {
                        let changed = format!("{:?}", old.columns) != format!("{:?}", new.columns);
                        if changed || (rows && ix == self.active) {
                            view.update(cx, |view, cx| view.set_table(new, cx));
                        }
                    }
                }
            }
        }
    }

    /// Opens another database on the same server. Queries stay open.
    fn switch_database(&mut self, name: String, window: &mut Window, cx: &mut Context<Self>) {
        self.refreshing = true;
        self.switches += 1;
        let (switch, given_up) = (self.switches, self.unsaved(cx));
        cx.notify();
        let config = ConnectionConfig { database: name, ..self.db.config.clone() };
        cx.spawn_in(window, async move |this, cx| {
            let result = open_database(config).await;
            this.update_in(cx, |this, window, cx| {
                if this.switches != switch {
                    return;
                }
                this.refreshing = false;
                match result {
                    Ok((db, schema)) if this.unsaved(cx) == given_up => {
                        this.adopt(db, schema, window, cx)
                    }
                    // More was changed while the other database was loading.
                    Ok((db, schema)) => this.leave_tables(window, cx, move |this, window, cx| {
                        this.adopt(db.clone(), schema.clone(), window, cx)
                    }),
                    Err(error) => {
                        let note = Notification::error(error).title("Could not switch database");
                        window.push_notification(note, cx);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Shows `db` instead of the current database, with the tables that were
    /// open there. Queries stay open.
    fn adopt(
        &mut self,
        db: Arc<Database>,
        schema: Arc<Schema>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.save_now(cx);
        self.switches += 1;
        window.set_window_title(&format!("{} – Skibidi Rizz DB", db.config.display_name()));
        let mut queries = Vec::new();
        // A query in front stays there, to run it in the other database.
        let mut front = None;
        // Empty ones come last, because they have no place among the saved tabs.
        for empty in [false, true] {
            for (ix, tab) in self.tabs.iter().enumerate() {
                let View::Query(view, _) = &tab.view else { continue };
                let text = view.read(cx).text(cx);
                if text.trim().is_empty() == empty {
                    if ix == self.active {
                        front = Some(queries.len());
                    }
                    queries.push(text);
                }
            }
        }
        let open = Settings::load().open_tabs(&db.config.id, &db.config.database);
        self.saved.1 = open.clone();
        self.db = db;
        self.schema = schema;
        self.switches += 1;
        self.selection = None;
        self.menu_open = None;
        self.tabs.clear();
        self.active = 0;
        self.next_query = 1;
        self.refreshing = false;
        self.remember_last();
        self.update_entries(cx);
        let places = self.restore(open, queries, window, cx);
        if let Some(place) = front.and_then(|front| places.get(front)) {
            self.active = *place;
        }
        self.schedule_save(cx);
        self.focus_active(window, cx);
        cx.notify();
    }

    // Creating and deleting databases

    /// The database that is open. MySQL can show all of them at once.
    pub fn current_database(&self) -> Option<String> {
        let config = &self.db.config;
        match self.db.engine() {
            Engine::Postgres if config.database.is_empty() => Some("postgres".into()),
            _ => Some(config.database.clone()).filter(|name| !name.is_empty()),
        }
    }

    fn deletable_databases(&self) -> Vec<String> {
        let engine = self.db.engine();
        let names = self.schema.databases.iter();
        names.filter(|name| !sql::is_system_database(engine, name)).cloned().collect()
    }

    fn ask_create_database(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // The new database is opened, which closes the tables of this one.
        self.leave_tables(window, cx, |this, window, cx| {
            databases::create(cx.entity(), this.db.engine(), window, cx)
        });
    }

    fn ask_delete_database(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let choices = self.deletable_databases();
        let current = self.current_database().filter(|name| choices.contains(name));
        databases::delete(cx.entity(), self.db.engine(), choices, current, window, cx);
    }

    /// Creates a database and opens it.
    pub fn create_database(
        &mut self,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<db::Result<()>> {
        let db = self.db.clone();
        let given_up = self.unsaved(cx);
        cx.spawn_in(window, async move |this, cx| {
            let config = ConnectionConfig { database: name.clone(), ..db.config.clone() };
            let work = db.clone();
            db::spawn(async move { work.create_database(&name).await }).await?;
            let opened = open_database(config).await;
            this.update_in(cx, |this, window, cx| match opened {
                // The user went on with something else in the meantime.
                Ok(_) if !Arc::ptr_eq(&this.db, &db) || this.unsaved(cx) != given_up => {
                    this.refresh(false, window, cx);
                    Ok(())
                }
                Ok((db, schema)) => {
                    this.adopt(db, schema, window, cx);
                    Ok(())
                }
                Err(error) => {
                    this.refresh(false, window, cx);
                    Err(format!("The database was created but could not be opened: {error}"))
                }
            })
            .unwrap_or(Ok(()))
        })
    }

    /// Deletes a database. When it is the open one, another one is opened first.
    pub fn delete_database(
        &mut self,
        name: String,
        disconnect: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<db::Result<()>> {
        let original = self.db.config.clone();
        let is_open = self.current_database().as_ref() == Some(&name);
        // They would be gone even when the database can't be deleted.
        if is_open && let [table, ..] = &self.unsaved(cx)[..] {
            return Task::ready(Err(format!("Save or discard your changes in “{table}” first.")));
        }
        let fallback = match self.db.engine() {
            // Shows all databases.
            Engine::Mysql => Some(String::new()),
            _ => {
                let engine = self.db.engine();
                let usable = |other: &&String| {
                    **other != name
                        && !self.schema.closed.contains(other)
                        && !sql::is_internal_database(engine, other)
                };
                let others = || self.schema.databases.iter().filter(usable);
                others().find(|other| *other == "postgres").or_else(|| others().next()).cloned()
            }
        };
        cx.spawn_in(window, async move |this, cx| {
            let gone = |_| "The connection was closed".to_string();
            if is_open {
                let fallback = fallback.ok_or("The server has no other database to connect to")?;
                let config = ConnectionConfig { database: fallback, ..original.clone() };
                let (db, schema) = open_database(config).await?;
                this.update_in(cx, |this, window, cx| {
                    // Maybe the user opened another one in the meantime.
                    if this.current_database().as_ref() == Some(&name) {
                        this.adopt(db, schema, window, cx);
                    }
                })
                .map_err(gone)?;
            }
            let db = this.read_with(cx, |this, _| this.db.clone()).map_err(gone)?;
            let used = db.clone();
            let config = db.config.clone();
            let target = name.clone();
            let result =
                db::spawn(async move { db.drop_database(&target, disconnect).await }).await;
            if result.is_err() && is_open {
                // Nothing was deleted, so go back to where the user was.
                if let Ok((db, schema)) = open_database(original).await {
                    this.update_in(cx, |this, window, cx| {
                        if Arc::ptr_eq(&this.db, &used) && this.unsaved(cx).is_empty() {
                            this.adopt(db, schema, window, cx);
                        }
                    })
                    .ok();
                }
            }
            result?;
            let saved = Settings::update(|settings| {
                settings.set_open_tabs(&config.id, &name, OpenTabs::default());
                // The saved connection would point to a database that is gone.
                for saved in &mut settings.connections {
                    if saved.id == config.id && saved.database == name {
                        saved.database = config.database.clone();
                    }
                }
            });
            if let Err(error) = saved {
                eprintln!("skibidi-rizz-db: {error}");
            }
            let work = used.clone();
            let schema = db::spawn(async move { work.schema().await }).await;
            this.update_in(cx, |this, window, cx| match schema {
                Ok(schema) if Arc::ptr_eq(&this.db, &used) => {
                    this.set_schema(Arc::new(schema), false, cx);
                    this.close_missing(window, cx);
                    cx.notify();
                }
                _ => this.refresh(false, window, cx),
            })
            .ok();
            Ok(())
        })
    }

    // Selecting and deleting tables

    fn is_deletable(&self, table: &Table) -> bool {
        let schema = table.schema.as_deref();
        !schema.is_some_and(|name| sql::is_internal_schema(self.db.engine(), name))
    }

    /// Starts selecting several tables, or adds one to the selection.
    fn select(&mut self, table: &Table, window: &mut Window, cx: &mut Context<Self>) {
        self.selection.get_or_insert_default().insert(table_id(table));
        self.range_start = Some(table_id(table));
        // Escape ends it.
        self.focus.focus(window, cx);
        cx.notify();
    }

    fn stop_selecting(&mut self, cx: &mut Context<Self>) {
        self.selection = None;
        self.range_start = None;
        cx.notify();
    }

    /// Ticks or unticks a table; with `range` everything up to it as well.
    fn toggle_selected(&mut self, table: &Table, range: bool, cx: &mut Context<Self>) {
        let id = table_id(table);
        let shown = self.selectable();
        let position = |id: &TableId| shown.iter().position(|other| other == id);
        let start = self.range_start.as_ref().filter(|_| range).and_then(position);
        let Some(selection) = &mut self.selection else { return };
        match (start, position(&id)) {
            (Some(a), Some(b)) => selection.extend(shown[a.min(b)..=a.max(b)].iter().cloned()),
            _ => {
                if !selection.remove(&id) {
                    selection.insert(id.clone());
                }
                self.range_start = Some(id);
            }
        }
        cx.notify();
    }

    /// Tables in the list that can be ticked, as far as they are shown.
    fn selectable(&self) -> Vec<TableId> {
        let entries = self.entries.iter();
        entries
            .filter_map(|entry| match entry {
                Entry::Table(table) if self.is_deletable(table) => Some(table_id(table)),
                _ => None,
            })
            .collect()
    }

    /// Ticks every table shown, or none when they all are ticked.
    fn toggle_all(&mut self, cx: &mut Context<Self>) {
        let shown = self.selectable();
        let Some(selection) = &mut self.selection else { return };
        if shown.iter().all(|id| selection.contains(id)) {
            selection.clear();
        } else {
            selection.extend(shown);
        }
        cx.notify();
    }

    fn ask_delete_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(selection) = &self.selection else { return };
        let tables = self.schema.tables.iter();
        let tables: Vec<_> =
            tables.filter(|table| selection.contains(&table_id(table))).cloned().collect();
        self.ask_delete_tables(tables, window, cx);
    }

    fn ask_delete_tables(
        &mut self,
        tables: Vec<Arc<Table>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !tables.is_empty() {
            databases::delete_tables(cx.entity(), self.db.clone(), tables, window, cx);
        }
    }

    /// Deletes tables of `db` and closes their tabs.
    pub fn delete_tables(
        &mut self,
        db: Arc<Database>,
        tables: Vec<Arc<Table>>,
        force: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<db::Result<()>> {
        // The other database can have tables with the same names.
        if !Arc::ptr_eq(&self.db, &db) {
            let error = "Another database was opened in the meantime, so nothing was deleted.";
            return Task::ready(Err(error.into()));
        }
        cx.spawn_in(window, async move |this, cx| {
            let work = db.clone();
            let (result, schema) = db::spawn(async move {
                let result = work.drop_tables(&tables, force).await;
                // MySQL may have deleted some of them before it failed.
                Ok((result, work.schema().await))
            })
            .await?;
            this.update_in(cx, |this, window, cx| {
                if !Arc::ptr_eq(&this.db, &db) {
                    return;
                }
                if let Ok(schema) = schema {
                    this.set_schema(Arc::new(schema), false, cx);
                    this.close_missing(window, cx);
                }
                if result.is_ok() {
                    this.stop_selecting(cx);
                }
                cx.notify();
            })
            .ok();
            result
        })
    }

    pub fn has_table(&self, table: &Table) -> bool {
        self.schema.tables.iter().any(|t| t.same_as(table))
    }

    /// Closes the tabs of tables that no longer exist.
    fn close_missing(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for ix in (0..self.tabs.len()).rev() {
            if let View::Table(view, _) = &self.tabs[ix].view {
                let table = view.read(cx).table.clone();
                if !self.has_table(&table) {
                    self.close(ix, window, cx);
                }
            }
        }
    }

    /// The menu of a table, behind the right mouse button and the dots.
    fn table_menu(menu: PopupMenu, view: &Entity<Self>, table: &Arc<Table>, cx: &App) -> PopupMenu {
        let deletable = view.read(cx).is_deletable(table);
        let item = |label: &'static str,
                    glyph: &str,
                    action: fn(&mut Self, &Arc<Table>, &mut Window, &mut Context<Self>)| {
            let (view, table) = (view.clone(), table.clone());
            PopupMenuItem::new(label).icon(icon(glyph)).on_click(move |_, window, cx| {
                view.update(cx, |this, cx| {
                    this.menu_open = None;
                    action(this, &table, window, cx)
                })
            })
        };
        menu.item(item("Open in new tab", "external-link", |this, table, window, cx| {
            this.open_table(table.clone(), true, window, cx)
        }))
        .item(item("Query this table", "square-terminal", |this, table, window, cx| {
            let name = sql::readable_name(this.db.engine(), table);
            this.open_query(&format!("SELECT *\nFROM {name}\nLIMIT 100;"), window, cx);
            this.schedule_save(cx);
        }))
        .item(item("Copy name", "copy", |_, table, _, cx| {
            cx.write_to_clipboard(ClipboardItem::new_string(table.name.clone()))
        }))
        .item(
            item("Import CSV…", "file-input", |this, table, window, cx| {
                this.import(Some(table.clone()), window, cx)
            })
            .disabled(sql::read_only(view.read(cx).db.engine(), table).is_some()),
        )
        .item(
            item("Edit table…", "pencil", |this, table, window, cx| {
                this.design(Some(table.clone()), window, cx)
            })
            .disabled(crate::db::design::read_only(view.read(cx).db.engine(), table).is_some()),
        )
        .separator()
        .item(
            item("Select", "square-check", |this, table, window, cx| this.select(table, window, cx))
                .disabled(!deletable),
        )
        .item(
            item("Delete", "trash", |this, table, window, cx| {
                this.ask_delete_tables(vec![table.clone()], window, cx)
            })
            .danger()
            .disabled(!deletable),
        )
    }

    // Importing

    fn import(&mut self, table: Option<Arc<Table>>, window: &mut Window, cx: &mut Context<Self>) {
        import::open(cx.entity(), self.db.clone(), self.schema.clone(), table, window, cx);
    }

    /// Shows a table that got new rows, or that is new itself.
    pub fn show_imported(
        &mut self,
        db: &Arc<Database>,
        table: Arc<Table>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.show_changed(db, None, table, window, cx);
    }

    /// Shows a table that is different now. `old` is what it was before, maybe
    /// with another name.
    pub fn show_changed(
        &mut self,
        db: &Arc<Database>,
        old: Option<Arc<Table>>,
        table: Arc<Table>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !Arc::ptr_eq(&self.db, db) {
            return;
        }
        let db = db.clone();
        let task = db::spawn({
            let db = db.clone();
            async move { db.schema().await }
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, window, cx| {
                if !Arc::ptr_eq(&this.db, &db) {
                    return;
                }
                if let Ok(schema) = result {
                    this.set_schema(Arc::new(schema), false, cx);
                }
                let tables = this.schema.tables.iter();
                // A name can end up in lower case.
                let found = tables.clone().find(|t| t.same_as(&table)).or_else(|| {
                    tables.clone().find(|t| {
                        t.schema == table.schema && t.name.eq_ignore_ascii_case(&table.name)
                    })
                });
                let Some(table) = found.cloned() else { return };
                let jumps = jumps(&this.schema, &table);
                for tab in &this.tabs {
                    if let View::Table(view, _) = &tab.view
                        && [Some(&table), old.as_ref()]
                            .into_iter()
                            .flatten()
                            .any(|t| view.read(cx).table.same_as(t))
                    {
                        view.update(cx, |view, cx| {
                            view.set_table(table.clone(), cx);
                            view.set_jumps(jumps.clone(), cx);
                        });
                    }
                }
                this.open_table(table, true, window, cx);
            })
            .ok();
        })
        .detach();
    }

    // Creating and changing tables

    fn design(&mut self, table: Option<Arc<Table>>, window: &mut Window, cx: &mut Context<Self>) {
        let is_unsaved = |tab: &Tab| match (&tab.view, &table) {
            (View::Table(view, _), Some(table)) => {
                view.read(cx).table.same_as(table) && view.read(cx).is_unsaved(cx)
            }
            _ => false,
        };
        if let Some(ix) = self.tabs.iter().position(is_unsaved) {
            self.activate(ix, window, cx);
            let text = "Save or discard the changed rows first.";
            return window.push_notification(Notification::warning(text), cx);
        }
        design::open(cx.entity(), self.db.clone(), self.schema.clone(), table, window, cx);
    }

    // History

    fn toggle_history(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.history.is_some() {
            return self.close_history(window, cx);
        }
        if window.has_active_dialog(cx) {
            return;
        }
        self.palette = None;
        let place = Place::of(&self.db.config);
        let view = cx.new(|cx| HistoryView::new(place, window, cx));
        let subscription = cx.subscribe_in(&view, window, |this, _, event, window, cx| {
            this.close_history(window, cx);
            if let HistoryEvent::Use { sql, run } = event {
                this.recall(sql, *run, window, cx);
            }
        });
        self.history = Some((view, subscription));
        cx.notify();
    }

    fn close_history(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.history = None;
        self.focus_active(window, cx);
        cx.notify();
    }

    /// Shows a statement from the history in a query tab: a spare one, or
    /// else a new one.
    fn recall(&mut self, sql: &str, run: bool, window: &mut Window, cx: &mut Context<Self>) {
        let is_spare = |tab: &Tab| match &tab.view {
            View::Query(view, _) => view.read(cx).is_spare(cx),
            _ => false,
        };
        let active = self.tabs.get(self.active).is_some_and(is_spare).then_some(self.active);
        match active.or_else(|| self.tabs.iter().rposition(is_spare)) {
            Some(ix) => self.activate(ix, window, cx),
            None => self.open_query("", window, cx),
        }
        if let Some(View::Query(view, _)) = self.tabs.get(self.active).map(|tab| &tab.view) {
            view.clone().update(cx, |view, cx| {
                view.recall(sql.to_string(), window, cx);
                if run {
                    view.run(true, window, cx);
                }
            });
        }
    }

    // Palette

    fn open_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.history = None;
        let state = cx.new(|cx| CommandState::new(window, cx));
        state.update(cx, |state, cx| state.focus(window, cx));
        self.palette = Some(state);
        cx.notify();
    }

    fn close_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.palette = None;
        self.focus_active(window, cx);
        cx.notify();
    }

    fn render_palette(
        &self,
        state: Entity<CommandState>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        // The end of the list has to be inside of a small window.
        let room = window.viewport_size().height - px(190. * zoom(cx));
        let height = px(420. * zoom(cx)).min(room).max(px(60.));
        let commands = ["New query", "Query history", "New table", "Import CSV", "Refresh", "Switch theme", "Disconnect"];
        let icons = ["square-terminal", "clock", "table", "file-input", "refresh-cw", "sun-moon", "log-out"];
        // Internal tables would bury the commands.
        let engine = self.db.engine();
        let internal = |name: &String| sql::is_internal_schema(engine, name);
        let tables = self.schema.tables.iter();
        let tables: Vec<_> =
            tables.filter(|t| !t.schema.as_ref().is_some_and(internal)).cloned().collect();
        let grouped = tables.iter().any(|t| t.schema != tables[0].schema);
        let items = tables.iter().map(|table| {
            let label = match &table.schema {
                Some(schema) if grouped => format!("{schema}.{}", table.name),
                _ => table.name.clone(),
            };
            CommandItem::new().label(one_line(&label)).icon(table_icon(table))
        });
        let (confirm, cancel, backdrop) = (cx.entity(), cx.entity(), cx.entity());
        div()
            .absolute()
            .inset_0()
            .occlude()
            .bg(theme.overlay)
            .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                backdrop.update(cx, |this, cx| this.close_palette(window, cx))
            })
            .child(
                div()
                    .mx_auto()
                    .mt(em(90.))
                    .w(em(560.))
                    .max_w(relative(0.95))
                    .rounded(theme.radius_lg)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.popover)
                    .shadow_lg()
                    .overflow_hidden()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        Command::new(&state)
                            .bordered(false)
                            .rounded(theme.radius_lg)
                            .placeholder("Go to a table or run a command…")
                            .max_h(height)
                            .group(CommandGroup::new().label("Tables").items(items))
                            .group(CommandGroup::new().label("Commands").items(
                                commands.iter().zip(icons).map(|(label, name)| {
                                    CommandItem::new().label(*label).icon(icon(name))
                                }),
                            ))
                            .on_confirm(move |index, window, cx| {
                                confirm.update(cx, |this, cx| {
                                    this.close_palette(window, cx);
                                    if index.section == 0 {
                                        if let Some(table) = tables.get(index.row) {
                                            this.open_table(table.clone(), true, window, cx);
                                        }
                                        return;
                                    }
                                    match index.row {
                                        0 => this.open_query("", window, cx),
                                        1 => this.toggle_history(window, cx),
                                        2 => this.design(None, window, cx),
                                        3 => this.import(None, window, cx),
                                        4 => this.refresh(true, window, cx),
                                        5 => cx.emit(WorkspaceEvent::ToggleTheme),
                                        _ => cx.emit(WorkspaceEvent::Disconnect),
                                    }
                                })
                            })
                            .on_cancel(move |window, cx| {
                                cancel.update(cx, |this, cx| this.close_palette(window, cx))
                            }),
                    ),
            )
    }

    // Rendering

    fn render_entries(&self, range: Range<usize>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let theme = cx.theme();
        let active = self.tabs.get(self.active).and_then(|tab| match &tab.view {
            View::Table(view, _) => Some(view.read(cx).table.clone()),
            _ => None,
        });
        let grouped = matches!(self.entries.first(), Some(Entry::Root { .. }));
        // In MySQL a schema is a database.
        let (root_label, schema_icons) = match self.db.engine() {
            Engine::Mysql => ("Databases", ["database", "database"]),
            _ => ("Schemas", ["folder", "folder-open"]),
        };
        let schema_color = match self.db.engine() {
            Engine::Mysql => theme.primary,
            _ => theme.yellow.opacity(0.8),
        };
        const INDENT: f32 = 16.;
        const TABLE_ROW: &str = "table-row";
        range
            .filter_map(|ix| Some((ix, self.entries.get(ix)?)))
            .map(|(ix, entry)| {
                let level = match entry {
                    Entry::Root { .. } => 0,
                    Entry::Schema { .. } => 1,
                    Entry::Table(_) if grouped => 2,
                    Entry::Table(_) => 0,
                };
                // Lines that run down from the arrows of the parents.
                let guides = (0..level).map(|parent| {
                    div()
                        .absolute()
                        .top_0()
                        .bottom_0()
                        .left(em(15. + INDENT * parent as f32))
                        .w(px(1.))
                        .bg(theme.border)
                });
                let row = h_flex()
                    .id(ix)
                    .relative()
                    .children(guides)
                    .h(em(28.))
                    .mx_2()
                    .pr_2()
                    .pl(em(8. + INDENT * level as f32))
                    .gap_2()
                    .rounded(theme.radius)
                    .cursor_pointer()
                    .text_size(em(13.));
                match entry {
                    Entry::Root { collapsed, count } => {
                        let chevron = if *collapsed { "chevron-right" } else { "chevron-down" };
                        let row = row
                            .text_color(theme.muted_foreground)
                            .hover(|this| this.bg(theme.sidebar_accent))
                            .child(icon(chevron).size_3p5().flex_none())
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(root_label),
                            )
                            .child(div().text_xs().child(count.to_string()))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.root_collapsed = !this.root_collapsed;
                                this.update_entries(cx);
                                cx.notify();
                            }));
                        // The wrapper stretches the row to the full width.
                        div().child(row).into_any_element()
                    }
                    Entry::Schema { name, collapsed, count } => {
                        let name = name.clone();
                        let chevron = if *collapsed { "chevron-right" } else { "chevron-down" };
                        let row = row
                            .text_color(theme.muted_foreground)
                            .hover(|this| this.bg(theme.sidebar_accent))
                            .child(icon(chevron).size_3p5().flex_none())
                            .child(icon(schema_icons[usize::from(!*collapsed)])
                                    .size_3p5()
                                    .flex_none()
                                    .text_color(schema_color),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(one_line(&name)),
                            )
                            .child(div().text_xs().child(count.to_string()))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if !this.toggled.remove(&name) {
                                    this.toggled.insert(name.clone());
                                }
                                this.update_entries(cx);
                                cx.notify();
                            }));
                        // The wrapper stretches the row to the full width.
                        div().child(row).into_any_element()
                    }
                    Entry::Table(table) => {
                        let id = table_id(table);
                        let ticked = self.selection.as_ref().map(|s| s.contains(&id));
                        let enabled = ticked.is_none() || self.is_deletable(table);
                        let selected = match ticked {
                            Some(ticked) => ticked,
                            None => active.as_ref().is_some_and(|t| t.same_as(table)),
                        };
                        let row_icon = match ticked {
                            Some(true) => icon("square-check"),
                            Some(false) if enabled => icon("square"),
                            _ => table_icon(table),
                        };
                        let menu_open = self.menu_open.as_ref() == Some(&id);
                        let view = cx.entity();
                        let count = table.estimate.filter(|_| table.kind == TableKind::Table);
                        let count = count.map(|n| {
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground.opacity(0.8))
                                .when(menu_open, |this| this.invisible())
                                .when(ticked.is_none(), |this| {
                                    this.group_hover(TABLE_ROW, |this| this.invisible())
                                })
                                .child(short_count(n))
                        });
                        // Takes the place of the row count.
                        let dots = ticked.is_none().then(|| {
                            let (view, table) = (view.clone(), table.clone());
                            let owner = view.clone();
                            div()
                                .absolute()
                                .right_1()
                                .top(em(4.))
                                .when(!menu_open, |this| {
                                    this.invisible().group_hover(TABLE_ROW, |this| this.visible())
                                })
                                // Keeps the click from opening the table.
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .child(
                                    Button::new("more")
                                        .ghost()
                                        .xsmall()
                                        .icon(icon("ellipsis"))
                                        .accessibility_label(format!("Options for {}", table.name))
                                        .dropdown_menu(move |menu, _, cx| {
                                            Self::table_menu(menu, &view, &table, cx)
                                        })
                                        .on_open_change(move |open, _, cx| {
                                            owner.update(cx, |this, cx| {
                                                if *open {
                                                    this.menu_open = Some(id.clone());
                                                } else if this.menu_open.as_ref() == Some(&id) {
                                                    this.menu_open = None;
                                                }
                                                cx.notify();
                                            })
                                        }),
                                )
                        });
                        let (clicked, menu_table) = (table.clone(), table.clone());
                        let row = row
                            .group(TABLE_ROW)
                            .when(selected, |this| {
                                this.bg(theme.primary.opacity(0.14)).font_weight(FontWeight::MEDIUM)
                            })
                            .when(!selected && enabled, |this| {
                                this.hover(|this| this.bg(theme.sidebar_accent))
                            })
                            .when(!enabled, |this| this.opacity(0.5).cursor_default())
                            .child(row_icon.size_3p5().flex_none().text_color(
                                match ticked {
                                    Some(false) => theme.muted_foreground,
                                    Some(true) => theme.primary,
                                    None => table_color(table, theme),
                                },
                            ))
                            .child(div().flex_1().min_w_0().truncate().child(one_line(&table.name)))
                            .children(count)
                            .children(dots)
                            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                                if this.selection.is_none() {
                                    let pin = event.click_count() > 1;
                                    this.open_table(clicked.clone(), pin, window, cx);
                                } else if this.is_deletable(&clicked) {
                                    this.toggle_selected(&clicked, event.modifiers().shift, cx);
                                }
                            }));
                        let menu = row.context_menu(move |menu, _, cx| {
                            Self::table_menu(menu, &view, &menu_table, cx)
                        });
                        // Keeps menu state apart between rows.
                        div().id(("table", ix)).child(menu).into_any_element()
                    }
                }
            })
            .collect()
    }

    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let database = &self.db.config.database;
        let current = match self.db.engine() {
            Engine::Postgres if database.is_empty() => "postgres".to_string(),
            Engine::Mysql if database.is_empty() => "All databases".to_string(),
            _ => database.clone(),
        };
        let engine = self.db.engine();
        let schema = self.schema.clone();
        let databases = &schema.databases;
        let database_count = match self.db.engine() {
            // A file is one database.
            Engine::Sqlite => 1,
            _ => databases.len(),
        };
        let view = cx.entity();
        let count = self.entries.len();
        v_flex()
            .size_full()
            .bg(theme.sidebar)
            .child(
                v_flex()
                    .flex_none()
                    .px_2()
                    .pt_2()
                    .pb_2()
                    .gap_2()
                    .when(database_count > 0, |this| {
                        let count = |n: usize, noun: &str| {
                            format!("{n} {noun}{}", if n == 1 { "" } else { "s" })
                        };
                        let mut text = count(database_count, "database");
                        if engine == Engine::Postgres {
                            text += &format!(" · {}", count(schema.schemas.len(), "schema"));
                        }
                        this.child(
                            div()
                                .px_1()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(icon_text(
                                    if engine == Engine::Sqlite { "database" } else { "server" },
                                    text,
                                )),
                        )
                    })
                    .when(self.db.engine() != Engine::Sqlite, |this| {
                        let selected = current.clone();
                        let schema = schema.clone();
                        this.child(
                            h_flex()
                                .gap_1()
                                .child(
                                    div().flex_1().min_w_0().child(
                                    Button::new("database")
                                                .w_full()
                                        .outline()
                                        .small()
                                        .accessibility_label(current.clone())
                                        .child(databases::database_label(current))
                                        .dropdown_caret(true)
                                        .dropdown_menu(move |menu, _, cx| {
                                            let mut menu = menu.scrollable(true).max_h(px(420. * zoom(cx))).min_w(px(200. * zoom(cx)));
                                            let internal = |name: &String| {
                                                sql::is_internal_database(engine, name)
                                            };
                                            let first = schema.databases.iter().position(internal);
                                            for (ix, name) in schema.databases.iter().enumerate() {
                                                if first == Some(ix) {
                                                    menu = menu.separator().label("Internal");
                                                }
                                                let closed = schema.closed.contains(name);
                                                let label = if closed {
                                                    format!("{name} (does not allow connections)")
                                                } else {
                                                    name.clone()
                                                };
                                                let (view, name) = (view.clone(), name.clone());
                                                menu = menu.item(
                                                    PopupMenuItem::new(label)
                                                        .disabled(closed)
                                                        .checked(name == selected)
                                                        .on_click(move |_, window, cx| {
                                                            view.update(cx, |this, cx| {
                                                                {
                                                                    let name = name.clone();
                                                                    this.leave_tables(window, cx, move |this, window, cx| {
                                                                        this.switch_database(name.clone(), window, cx)
                                                                    })
                                                                }
                                                            })
                                                        }),
                                                );
                                            }
                                            menu
                                        }),
                                    ),
                                )
                                .child(
                                    Button::new("create-database")
                                        .ghost()
                                        .small()
                                        .icon(icon("plus"))
                                        .tooltip("New database")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.ask_create_database(window, cx)
                                        })),
                                )
                                .child(
                                    Button::new("delete-database")
                                        .ghost()
                                        .small()
                                        .icon(icon("trash"))
                                        .tooltip("Delete a database")
                                        .disabled(self.deletable_databases().is_empty())
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.ask_delete_database(window, cx)
                                        })),
                                ),
                        )
                    })
                    .child(
                        h_flex()
                            .gap_1()
                            .child(
                                div().flex_1().min_w_0().child(
                                    Input::new(&self.search)
                                        .small()
                                        .cleanable(true)
                                        .prefix(icon("search").size_3p5().text_color(theme.muted_foreground)),
                                ),
                            )
                            .child(
                                Button::new("new-table")
                                    .ghost()
                                    .small()
                                    .icon(icon("plus"))
                                    .tooltip("New table")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.design(None, window, cx)
                                    })),
                            )
                            .child(
                                Button::new("import")
                                    .ghost()
                                    .small()
                                    .icon(icon("file-input"))
                                    .tooltip("Import a CSV file")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.import(None, window, cx)
                                    })),
                            )
                            .child(
                                Button::new("refresh")
                                    .ghost()
                                    .small()
                                    .icon(icon("refresh-cw"))
                                    .loading(self.refreshing)
                                    .tooltip_with_action("Refresh", &Refresh, None)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.refresh(true, window, cx)
                                    })),
                            ),
                    ),
            )
            .child(if count == 0 {
                if self.schema.tables.is_empty() {
                    empty_state("table-2", "This database has no tables yet.", cx)
                } else {
                    empty_state("search-x", "No table matches.", cx)
                }
                .pt(em(48.))
                .into_any_element()
            } else {
                uniform_list(
                    "tables",
                    count,
                    cx.processor(|this, range, _, cx| this.render_entries(range, cx)),
                )
                .flex_1()
                .min_h_0()
                .into_any_element()
            })
            // Below the list, so that opening it does not move the rows.
            .children(self.selection.as_ref().map(|selection| {
                h_flex()
                    .flex_none()
                    .mx_2()
                    .my_2()
                    .pl_2()
                    .p_1()
                    .gap_1()
                    .rounded(theme.radius)
                    .bg(theme.primary.opacity(0.1))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .child(format!("{} selected", selection.len())),
                    )
                    .child(
                        Button::new("select-all")
                            .ghost()
                            .xsmall()
                            .label("All")
                            .tooltip("Select all tables shown, or none")
                            .on_click(cx.listener(|this, _, _, cx| this.toggle_all(cx))),
                    )
                    .child(
                        Button::new("delete-selected")
                            .danger()
                            .xsmall()
                            .icon(icon("trash"))
                            .label("Delete")
                            .disabled(selection.is_empty())
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.ask_delete_selected(window, cx)
                            })),
                    )
                    .child(
                        Button::new("stop-selecting")
                            .ghost()
                            .xsmall()
                            .icon(icon("x"))
                            .tooltip("Stop selecting")
                            .on_click(cx.listener(|this, _, _, cx| this.stop_selecting(cx))),
                    )
            }))
    }

    fn render_tabs(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let tabs = self.tabs.iter().enumerate().map(|(ix, tab)| {
            let active = ix == self.active;
            let (label, tab_icon, color): (SharedString, _, _) = match &tab.view {
                View::Table(view, _) => {
                    let view = view.read(cx);
                    let name = if tab.related { view.title() } else { view.table.name.clone() };
                    (one_line(&name).into(), table_icon(&view.table), table_color(&view.table, theme))
                }
                View::Query(view, _) => {
                    (view.read(cx).title.clone(), icon("square-terminal"), theme.green)
                },
            };
            let group = SharedString::from(format!("tab-{}", tab.id));
            h_flex()
                .id(("tab", tab.id))
                .group(group.clone())
                .relative()
                .h_full()
                .flex_none()
                .max_w(em(220.))
                .pl_3()
                .pr_1()
                .gap_2()
                .border_r_1()
                .border_color(theme.border)
                .text_size(em(13.))
                .cursor_pointer()
                .when(active, |this| {
                    this.bg(theme.background).child(
                        div().absolute().top_0().left_0().right_0().h(px(2.)).bg(theme.primary),
                    )
                })
                .when(!active, |this| {
                    this.text_color(theme.muted_foreground).hover(|this| this.bg(theme.sidebar_accent))
                })
                .child(
                    tab_icon
                        .size_3p5()
                        .flex_none()
                        .text_color(if active { color } else { color.opacity(0.6) }),
                )
                .child(div().min_w_0().truncate().when(tab.preview, |this| this.italic()).child(label))
                .when(tab.unsaved(cx).is_some(), |this| {
                    this.child(div().size(em(6.)).flex_none().rounded_full().bg(theme.yellow))
                })
                .child(
                    div()
                        .when(!active, |this| this.invisible().group_hover(group, |s| s.visible()))
                        .child(
                            Button::new(("close", tab.id))
                                .ghost()
                                .xsmall()
                                .icon(icon("x"))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.ask_close(ix, window, cx);
                                })),
                        ),
                )
                .on_mouse_down(
                    MouseButton::Middle,
                    cx.listener(move |this, _, window, cx| this.ask_close(ix, window, cx)),
                )
                .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                    if event.click_count() > 1 {
                        this.tabs[ix].preview = false;
                    }
                    this.activate(ix, window, cx);
                }))
        });
        h_flex()
            .h(em(36.))
            .flex_none()
            .bg(theme.sidebar)
            .border_b_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .id("tabs")
                    .h_full()
                    .min_w_0()
                    .overflow_x_scroll()
                    .track_scroll(&self.tab_scroll)
                    .children(tabs),
            )
            .child(
                div().px_1().flex_none().child(
                    Button::new("new-query")
                        .ghost()
                        .small()
                        .icon(icon("plus"))
                        .tooltip_with_action("New query", &NewQuery, None)
                        .on_click(cx.listener(|this, _, window, cx| this.open_query("", window, cx))),
                ),
            )
    }

    fn render_welcome(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let command = if cfg!(target_os = "macos") { "⌘" } else { "Ctrl" };
        let tip = |glyph: &str, keys: String, text: &'static str| {
            h_flex()
                .gap_3()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(icon(glyph).size_4().flex_none().text_color(theme.primary.opacity(0.85)))
                .child(div().flex_1().child(text))
                .child(
                    div()
                        .px_1p5()
                        .py(px(2.))
                        .rounded(em(5.))
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.muted)
                        .font_family(theme.mono_font_family.clone())
                        .text_xs()
                        .text_color(theme.foreground)
                        .child(keys),
                )
        };
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap_5()
            .child(engine_badge(self.db.engine(), 52.))
            .child(
                v_flex()
                    .w(em(270.))
                    .gap_2p5()
                    .child(tip("table-2", format!("{command} P"), "Go to a table"))
                    .child(tip("square-terminal", format!("{command} T"), "New SQL query"))
                    .child(tip("clock", HISTORY_KEYS.into(), "Queries you ran before"))
                    .child(tip("refresh-cw", "F5".into(), "Refresh"))
                    .child(tip("a-large-small", format!("{command} + / −"), "Text size")),
            )
    }
}

async fn open_database(config: ConnectionConfig) -> db::Result<(Arc<Database>, Arc<Schema>)> {
    db::spawn(async move {
        let db = Database::connect(config).await?;
        let schema = db.schema().await?;
        Ok((db, Arc::new(schema)))
    })
    .await
}

pub fn table_icon(table: &Table) -> gpui_kit::component::Icon {
    icon(if table.kind == TableKind::View { "eye" } else { "table-2" })
}

/// Tells tables from views at a glance.
pub fn table_color(table: &Table, theme: &Theme) -> Hsla {
    match table.kind {
        TableKind::View => theme.magenta.opacity(0.85),
        TableKind::Table => theme.blue.opacity(0.85),
    }
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let zoom = zoom(cx);
        if self.zoom != zoom {
            let ratio = zoom / self.zoom;
            self.zoom = zoom;
            self.panels.update(cx, |panels, cx| {
                if let Some(width) = panels.sizes().first().copied() {
                    panels.resize_panel(0, width * ratio, window, cx);
                }
            });
        }
        let content = match self.tabs.get(self.active).map(|tab| &tab.view) {
            Some(View::Table(view, _)) => view.clone().into_any_element(),
            Some(View::Query(view, _)) => view.clone().into_any_element(),
            None => self.render_welcome(cx).into_any_element(),
        };
        div()
            .key_context("Workspace")
            .track_focus(&self.focus)
            .relative()
            .size_full()
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                let escape = event.keystroke.key == "escape";
                if escape && this.selection.is_some() && !window.has_active_dialog(cx) {
                    this.stop_selecting(cx);
                }
            }))
            .on_action(cx.listener(|this, _: &NewQuery, window, cx| this.open_query("", window, cx)))
            .on_action(cx.listener(|this, _: &SaveChanges, window, cx| {
                if this.palette.is_some() || this.history.is_some() {
                    this.close_palette(window, cx);
                }
                if let Some(View::Table(view, _)) = this.tabs.get(this.active).map(|tab| &tab.view) {
                    view.update(cx, |view, cx| view.save(window, cx));
                }
            }))
            .on_action(cx.listener(|this, _: &CloseTab, window, cx| {
                if this.palette.is_some() || this.history.is_some() {
                    return this.close_palette(window, cx);
                }
                this.ask_close(this.active, window, cx)
            }))
            .on_action(cx.listener(|this, _: &NextTab, window, cx| this.cycle(1, window, cx)))
            .on_action(cx.listener(|this, _: &PreviousTab, window, cx| this.cycle(-1, window, cx)))
            .on_action(cx.listener(|this, _: &Refresh, window, cx| this.refresh(true, window, cx)))
            .on_action(cx.listener(|this, _: &OpenPalette, window, cx| this.open_palette(window, cx)))
            .on_action(cx.listener(|this, _: &ShowHistory, window, cx| this.toggle_history(window, cx)))
            .on_action(cx.listener(|this, _: &FindTable, window, cx| {
                this.palette = None;
                this.history = None;
                cx.notify();
                this.search.update(cx, |search, cx| search.focus(window, cx))
            }))
            .on_action(cx.listener(|this, _: &FilterRows, window, cx| {
                if this.palette.is_some() || this.history.is_some() {
                    this.close_palette(window, cx);
                }
                if let Some(View::Table(view, _)) = this.tabs.get(this.active).map(|tab| &tab.view) {
                    view.update(cx, |view, cx| view.focus_filter(window, cx));
                }
            }))
            .child(
                h_resizable("workspace")
                    .with_state(&self.panels)
                    .child(
                        resizable_panel()
                            .size(px(250. * zoom))
                            .size_range(px(100.)..px(1000.))
                            .child(self.render_sidebar(cx)),
                    )
                    .child(
                        resizable_panel().child(
                            v_flex()
                                .size_full()
                                .min_w_0()
                                .child(self.render_tabs(cx))
                                .child(div().flex_1().min_h_0().child(content)),
                        ),
                    ),
            )
            .children(self.palette.clone().map(|state| self.render_palette(state, window, cx)))
            .children(self.history.as_ref().map(|(view, _)| view.clone()))
    }
}
