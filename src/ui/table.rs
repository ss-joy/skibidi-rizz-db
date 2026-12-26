//! A tab showing one table: data, filters and structure.

use super::{
    column_glyph, duration, em, empty_state, error_box, export, field_icon,
    grid::{Cell, Grid, GridEvent, Jump, RowState, Source, Ticked},
    icon, icon_text, inspector, progress_line, thousands, zoom,
};
use crate::db::config::{Position, TableTab};
use crate::db::{
    self, Anchor, CancellationToken, Chunk, ColumnMeta, Database, Engine, Kind, PageRequest,
    Schema, Structure, Table, TableKind,
    rows::is_abbreviated, schema::Column,
    sql::{self, Filter, Identity, NewRow, Op, RowUpdate, Sort, Suggestion},
};
use gpui_kit::component::{
    ActiveTheme as _, Icon, Disableable as _, Selectable as _, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Enter, Escape, IndentInline, Input, InputEvent, InputState, MoveDown, MoveUp},
    menu::{DropdownMenu as _, PopupMenuItem},
    notification::Notification,
    popover::Popover,
    resizable::{h_resizable, resizable_panel},
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use std::{
    collections::{HashMap, HashSet},
    ops::Range,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

actions!(table, [SaveChanges]);

const PAGE: u64 = 200;
/// Pages kept in memory: 80,000 rows around the current position.
const MAX_PAGES: usize = 400;
/// Fewer pages are kept when they are larger than this together.
const MAX_BYTES: usize = 512 << 20;
/// What is on screen and next to it always stays.
const MIN_PAGES: usize = 8;
const MAX_IN_FLIGHT: usize = 2;
/// Up to this many rows are loaded to be ticked or marked one by one.
const MAX_MARKED: u64 = 20_000;

/// The part of a table that is in memory.
pub struct Pages {
    pages: HashMap<u64, Chunk>,
    exact: Option<u64>,
    estimate: Option<u64>,
    /// End of the furthest page loaded so far.
    seen: u64,
    edits: Edits,
}

/// What a row is recognized by: its row number, its key, or all its values.
type RowKey = Vec<Option<String>>;

/// Changes that are not saved yet. They belong to rows, not to positions, so
/// that they survive another order or filter.
struct Edits {
    identity: Identity,
    /// Columns of the table. Pages can have one more.
    width: usize,
    rows: HashMap<RowKey, RowUpdate>,
    /// Where the changed rows are among the loaded ones.
    places: HashMap<u64, RowKey>,
    /// New rows, shown below all others.
    added: Vec<NewRow>,
    /// What to show in a new row where nothing is filled in, by column.
    unset: Vec<String>,
    /// Saved changes that stay on screen until the rows are loaded again:
    /// deleted rows, and new ones above those in `added`.
    gone: HashSet<RowKey>,
    landed: Vec<NewRow>,
    ticks: Ticks,
}

/// The rows with a tick in the box in front of them.
#[derive(Default)]
struct Ticks {
    /// Every row has one, also those that are not loaded. Then the others
    /// here are the ones without.
    all: bool,
    rows: HashMap<RowKey, RowUpdate>,
    /// New rows, by their position in [`Edits::added`].
    added: HashSet<usize>,
    /// Where a range starts that is ticked with Shift.
    anchor: Option<u64>,
}

impl Ticks {
    fn is_empty(&self) -> bool {
        !self.all && self.rows.is_empty() && self.added.is_empty()
    }
}

/// A row as the grid counts them.
#[derive(Clone, Copy, PartialEq)]
enum Place {
    Stored(u64),
    /// Saved, but not loaded yet.
    Landed(usize),
    Added(usize),
}

impl Default for Edits {
    fn default() -> Self {
        Self {
            identity: Identity::Values,
            width: 0,
            rows: HashMap::new(),
            places: HashMap::new(),
            added: Vec::new(),
            unset: Vec::new(),
            gone: HashSet::new(),
            landed: Vec::new(),
            ticks: Ticks::default(),
        }
    }
}

impl Edits {
    fn new(db: &Database, table: &Table) -> Self {
        Self {
            identity: sql::identity(db.engine(), table),
            width: table.columns.len(),
            unset: table.columns.iter().map(sql::unset_label).collect(),
            ..Default::default()
        }
    }

    fn key(&self, chunk: &Chunk, row: usize) -> RowKey {
        let cell = |col| chunk.get(row, col).map(str::to_string);
        match &self.identity {
            Identity::RowId => vec![cell(self.width)],
            Identity::Key(cols) => cols.iter().map(|col| cell(*col)).collect(),
            Identity::Values => (0..self.width).map(cell).collect(),
        }
    }

    /// A row the way it was loaded.
    fn unchanged(&self, chunk: &Chunk, row: usize) -> RowUpdate {
        let cell = |col| chunk.get(row, col).map(str::to_string);
        RowUpdate {
            rowid: cell(self.width),
            original: (0..self.width).map(cell).collect(),
            changes: Default::default(),
            delete: false,
        }
    }

    /// Adds new rows, without a tick.
    fn add(&mut self, rows: Vec<NewRow>) {
        if self.ticks.all {
            self.ticks.added.extend(self.added.len()..self.added.len() + rows.len());
        }
        self.added.extend(rows);
    }

    /// Finds the changed rows on a page.
    fn locate(&mut self, page: u64, chunk: &Chunk) {
        if self.rows.is_empty() && self.gone.is_empty() && self.ticks.rows.is_empty() {
            return;
        }
        for row in 0..chunk.len() {
            let key = self.key(chunk, row);
            if self.ticks.rows.contains_key(&key) {
                // Its other fields may have changed since.
                let fresh = self.unchanged(chunk, row);
                self.ticks.rows.insert(key.clone(), fresh);
            }
            if self.rows.contains_key(&key) || self.gone.contains(&key) {
                self.places.insert(page * PAGE + row as u64, key);
            }
        }
    }

    fn get_row(&self, row: u64) -> Option<&RowUpdate> {
        self.rows.get(self.places.get(&row)?)
    }

    fn get(&self, row: u64, col: usize) -> Option<&Option<String>> {
        self.get_row(row)?.changes.get(&col)
    }

    /// New rows, deleted rows and changed cells.
    fn counts(&self) -> [usize; 3] {
        let deleted = self.rows.values().filter(|row| row.delete).count();
        let changed = self.rows.values().filter(|row| !row.delete).map(|row| row.changes.len());
        [self.added.len(), deleted, changed.sum()]
    }

    fn count(&self) -> usize {
        self.counts().iter().sum()
    }

    fn clear(&mut self) {
        self.rows.clear();
        self.places.clear();
        self.added.clear();
        self.ticks.added.clear();
    }

    /// Forgets what was only shown until the rows are loaded again.
    fn loaded_again(&mut self) {
        self.places.clear();
        self.gone.clear();
        self.landed.clear();
        self.ticks.anchor = None;
    }
}

impl Pages {
    fn new(exact: Option<u64>, estimate: Option<u64>) -> Self {
        Self { pages: HashMap::new(), exact, estimate, seen: 0, edits: Edits::default() }
    }

    fn insert(&mut self, page: u64, chunk: Chunk, visible: u64) {
        let offset = page * PAGE;
        let end = offset + chunk.len() as u64;
        let ended = (chunk.len() as u64) < PAGE && (chunk.len() > 0 || page == 0);
        if ended && self.exact.is_none() {
            self.exact = Some(end);
        }
        self.seen = self.seen.max(end);
        // It may hold other rows than the last time it was loaded.
        self.edits.places.retain(|row, _| row / PAGE != page);
        self.edits.locate(page, &chunk);
        self.pages.insert(page, chunk);
        if self.pages.len() > MAX_PAGES
            && let Some(furthest) = self.pages.keys().copied().max_by_key(|p| p.abs_diff(visible))
        {
            self.pages.remove(&furthest);
        }
    }

    /// Drops pages far away when long values take up too much memory.
    fn trim(&mut self, visible: u64) {
        let mut bytes: usize = self.pages.values().map(Chunk::bytes).sum();
        while bytes > MAX_BYTES
            && self.pages.len() > MIN_PAGES
            && let Some(furthest) = self.pages.keys().copied().max_by_key(|p| p.abs_diff(visible))
        {
            bytes -= self.pages.remove(&furthest).map_or(0, |chunk| chunk.bytes());
        }
    }

    /// Rows of the table, as far as known, without new ones.
    fn base(&self) -> u64 {
        self.exact.unwrap_or_else(|| {
            // One more page than seen lets scrolling discover the rest.
            let discovered = if self.seen == 0 { 0 } else { self.seen + 1 };
            self.estimate.unwrap_or(0).max(discovered)
        })
    }

    /// Where the rows begin that are not saved yet.
    fn first_added(&self) -> u64 {
        self.base() + self.edits.landed.len() as u64
    }

    fn place(&self, row: u64) -> Place {
        match row.checked_sub(self.base()).map(|ix| ix as usize) {
            None => Place::Stored(row),
            Some(ix) => match ix.checked_sub(self.edits.landed.len()) {
                None => Place::Landed(ix),
                Some(ix) => Place::Added(ix),
            },
        }
    }

    /// Finds all changed rows on the loaded pages.
    fn locate_all(&mut self) {
        let pages = std::mem::take(&mut self.pages);
        for (page, chunk) in &pages {
            self.edits.locate(*page, chunk);
        }
        self.pages = pages;
    }

    /// The change that belongs to a row, a new one if it has none.
    fn change(&mut self, row: u64) -> Option<(RowKey, &mut RowUpdate)> {
        let chunk = self.pages.get(&(row / PAGE))?;
        let ix = (row % PAGE) as usize;
        if ix >= chunk.len() {
            return None;
        }
        let key = self.edits.key(chunk, ix);
        let fresh = self.edits.unchanged(chunk, ix);
        Some((key.clone(), self.edits.rows.entry(key).or_insert(fresh)))
    }

    /// The key of a row, if that is loaded and still there.
    fn key_at(&self, row: u64) -> Option<RowKey> {
        let chunk = self.pages.get(&(row / PAGE))?;
        let ix = (row % PAGE) as usize;
        let key = (ix < chunk.len()).then(|| self.edits.key(chunk, ix))?;
        (!self.edits.gone.contains(&key)).then_some(key)
    }

    /// Pages with these rows that are not loaded.
    fn missing(&self, rows: Range<u64>) -> impl Iterator<Item = u64> + '_ {
        let rows = rows.start..rows.end.min(self.base());
        (rows.start / PAGE..rows.end.div_ceil(PAGE)).filter(|page| !self.pages.contains_key(page))
    }

    /// Ticks or unticks the rows that are loaded.
    fn tick(&mut self, rows: Range<u64>, on: bool) {
        let listed = on != self.edits.ticks.all;
        for row in rows {
            match self.place(row) {
                Place::Landed(_) => {}
                Place::Added(ix) => {
                    let added = &mut self.edits.ticks.added;
                    if listed { added.insert(ix) } else { added.remove(&ix) };
                }
                Place::Stored(_) => {
                    let Some(key) = self.key_at(row) else { continue };
                    if !listed {
                        self.edits.ticks.rows.remove(&key);
                    } else if let Some(chunk) = self.pages.get(&(row / PAGE)) {
                        let fresh = self.edits.unchanged(chunk, (row % PAGE) as usize);
                        self.edits.ticks.rows.insert(key, fresh);
                    }
                }
            }
        }
        // Nothing is left of "all".
        if self.edits.ticks.all && self.exact.is_some() && self.tick_count() == 0 {
            self.edits.ticks = Ticks::default();
        }
    }

    fn tick_all(&mut self) {
        let all = self.ticked() != Ticked::All;
        self.edits.ticks = Ticks { all, ..Default::default() };
    }

    /// Whether all ticked rows are marked to be deleted already.
    fn ticked_are_deleted(&self) -> bool {
        let ticks = &self.edits.ticks;
        let deleted = |key| self.edits.rows.get(key).is_some_and(|row| row.delete);
        if ticks.all {
            let count = self.edits.rows.values().filter(|row| row.delete).count() as u64;
            return ticks.rows.is_empty() && count > 0 && count == self.tick_count();
        }
        ticks.added.is_empty() && !ticks.rows.is_empty() && ticks.rows.keys().all(deleted)
    }

    /// Marks the ticked rows to be deleted, or takes that back. All of them
    /// have to be loaded.
    fn delete_ticked(&mut self, delete: bool) {
        let ticks = std::mem::take(&mut self.edits.ticks);
        let rows: Vec<_> = if ticks.all {
            let mut pages: Vec<_> = self.pages.iter().collect();
            pages.sort_by_key(|(page, _)| **page);
            let rows = pages.into_iter().flat_map(|(_, chunk)| {
                (0..chunk.len()).map(|ix| (self.edits.key(chunk, ix), self.edits.unchanged(chunk, ix)))
            });
            rows.filter(|(key, _)| !ticks.rows.contains_key(key)).collect()
        } else {
            ticks.rows.into_iter().collect()
        };
        for (key, row) in rows {
            if !self.edits.gone.contains(&key) {
                self.edits.rows.entry(key).or_insert(row).delete = delete;
            }
        }
        if delete {
            let mut ix = 0;
            self.edits.added.retain(|_| {
                ix += 1;
                ticks.added.contains(&(ix - 1)) == ticks.all
            });
        }
        self.marked();
    }

    /// Has to be called after rows were marked, or not any more.
    fn marked(&mut self) {
        let edits = &mut self.edits;
        edits.rows.retain(|_, edit| edit.delete || !edit.changes.is_empty());
        edits.places.retain(|_, key| edits.rows.contains_key(key) || edits.gone.contains(key));
        self.locate_all();
    }

    /// Marks these rows to be deleted, or takes that back. New rows are simply
    /// left out again. Fails when not all of them are loaded.
    fn delete(&mut self, rows: Range<u64>, delete: bool) -> Result<(), ()> {
        let stored = rows.start..rows.end.min(self.base());
        if stored.clone().any(|row| {
            let chunk = self.pages.get(&(row / PAGE));
            chunk.is_none_or(|chunk| (row % PAGE) as usize >= chunk.len())
        }) {
            return Err(());
        }
        for row in stored {
            // Already deleted for good.
            if self.state(row) == RowState::Deleted && self.edits.get_row(row).is_none() {
                continue;
            }
            if let Some((_, edit)) = self.change(row) {
                edit.delete = delete;
            }
        }
        self.marked();
        if delete {
            let first = self.first_added();
            let ix = |row: u64| (row.saturating_sub(first) as usize).min(self.edits.added.len());
            let new = ix(rows.start)..ix(rows.end);
            let ticked = std::mem::take(&mut self.edits.ticks.added).into_iter();
            self.edits.ticks.added = ticked
                .filter(|ix| !new.contains(ix))
                .map(|ix| if ix < new.start { ix } else { ix - new.len() })
                .collect();
            self.edits.added.drain(new);
        }
        Ok(())
    }

    /// The value the database holds, whether changed here or not.
    fn stored(&self, row: u64, col: usize) -> Option<&str> {
        self.pages.get(&(row / PAGE))?.get((row % PAGE) as usize, col)
    }

    /// Changes a cell until it is saved. The old value takes the change back.
    fn stage(&mut self, row: u64, col: usize, value: Option<String>) {
        match self.place(row) {
            Place::Stored(_) => {}
            Place::Landed(_) => return,
            Place::Added(ix) => {
                if let Some(new) = self.edits.added.get_mut(ix) {
                    new.insert(col, value);
                }
                return;
            }
        }
        let is_known = self.edits.places.contains_key(&row);
        let Some((key, edit)) = self.change(row) else { return };
        if edit.original.get(col) == Some(&value) {
            edit.changes.remove(&col);
        } else {
            edit.changes.insert(col, value);
        }
        if edit.changes.is_empty() && !edit.delete {
            self.edits.rows.remove(&key);
            self.edits.places.retain(|_, place| *place != key);
        } else if !is_known {
            // Rows without a key can look the same.
            self.locate_all();
        }
    }

    /// Takes the change of a cell back.
    fn revert(&mut self, row: u64, col: usize) {
        match self.place(row) {
            Place::Added(ix) => {
                if let Some(new) = self.edits.added.get_mut(ix) {
                    new.remove(&col);
                }
            }
            _ => self.stage(row, col, self.stored(row, col).map(str::to_string)),
        }
    }

    /// Takes over the values a row has after its changes were saved.
    fn settle(&mut self, key: &RowKey, after: Option<Vec<Option<String>>>) {
        let Some(edit) = self.edits.rows.remove(key) else { return };
        if edit.delete {
            self.edits.gone.insert(key.clone());
            self.edits.ticks.rows.remove(key);
            return;
        }
        let same_key = match &self.edits.identity {
            Identity::RowId => true,
            Identity::Key(cols) => !edit.changes.keys().any(|col| cols.contains(col)),
            Identity::Values => false,
        };
        let values: Vec<(usize, Option<String>)> = match after {
            Some(after) => after.into_iter().enumerate().collect(),
            None => edit.changes.into_iter().collect(),
        };
        if let Some(row) = self.edits.ticks.rows.get_mut(key) {
            if same_key {
                for (col, value) in &values {
                    if let Some(cell) = row.original.get_mut(*col) {
                        cell.clone_from(value);
                    }
                }
            } else if self.edits.ticks.all {
                // The row to keep could not be recognized any more.
                self.edits.ticks = Ticks::default();
            } else {
                self.edits.ticks.rows.remove(key);
            }
        }
        let values: Vec<_> = values.iter().map(|(col, value)| (*col, value.as_deref())).collect();
        self.edits.places.retain(|row, place| {
            if place == key && let Some(chunk) = self.pages.get_mut(&(row / PAGE)) {
                chunk.set_row((row % PAGE) as usize, &values);
            }
            place != key
        });
    }

    /// The loaded row that is the cheapest starting point for `page`.
    fn anchor(&self, page: u64) -> Option<Anchor> {
        self.pages
            .iter()
            .filter(|(_, chunk)| chunk.len() > 0)
            .min_by_key(|(p, _)| p.abs_diff(page))
            .and_then(|(p, chunk)| {
                let key = chunk.get(0, chunk.width().checked_sub(1)?)?;
                Some(Anchor { row: p * PAGE, key: key.to_string() })
            })
    }
}

impl Source for Pages {
    fn rows(&self) -> u64 {
        self.first_added() + self.edits.added.len() as u64
    }

    fn cell(&self, row: u64, col: usize) -> Cell<'_> {
        let new = match self.place(row) {
            Place::Stored(_) => None,
            Place::Landed(ix) => Some(self.edits.landed.get(ix)),
            Place::Added(ix) => Some(self.edits.added.get(ix)),
        };
        if let Some(new) = new {
            return match new.map(|new| new.get(&col)) {
                None => Cell::Missing,
                Some(None) => Cell::Unset(self.edits.unset.get(col).map_or("", |text| text)),
                Some(Some(value)) => value.as_deref().map_or(Cell::Null, Cell::Text),
            };
        }
        let Some(chunk) = self.pages.get(&(row / PAGE)) else { return Cell::Loading };
        if let Some(value) = self.edits.get(row, col) {
            return value.as_deref().map_or(Cell::Null, Cell::Text);
        }
        let row = (row % PAGE) as usize;
        if row >= chunk.len() {
            return Cell::Missing;
        }
        chunk.get(row, col).map_or(Cell::Null, Cell::Text)
    }

    fn is_edited(&self, row: u64, col: usize) -> bool {
        match self.place(row) {
            Place::Stored(_) => self.edits.get(row, col).is_some(),
            Place::Landed(_) => false,
            Place::Added(ix) => self.edits.added.get(ix).is_some_and(|new| new.contains_key(&col)),
        }
    }

    fn state(&self, row: u64) -> RowState {
        match self.place(row) {
            Place::Landed(_) => RowState::Stored,
            Place::Added(_) => RowState::New,
            Place::Stored(_) => {
                let deleted = self.edits.places.get(&row).is_some_and(|key| {
                    self.edits.gone.contains(key)
                        || self.edits.rows.get(key).is_some_and(|row| row.delete)
                });
                if deleted { RowState::Deleted } else { RowState::Stored }
            }
        }
    }

    fn is_ticked(&self, row: u64) -> bool {
        let ticks = &self.edits.ticks;
        if ticks.is_empty() {
            return false;
        }
        match self.place(row) {
            Place::Landed(_) => false,
            Place::Added(ix) => ticks.all != ticks.added.contains(&ix),
            Place::Stored(_) => match self.key_at(row) {
                Some(key) => ticks.all != ticks.rows.contains_key(&key),
                None => ticks.all && !self.pages.contains_key(&(row / PAGE)),
            },
        }
    }

    fn ticked(&self) -> Ticked {
        let ticks = &self.edits.ticks;
        let listed = ticks.rows.len() + ticks.added.len();
        match (ticks.all, listed) {
            (false, 0) => Ticked::None,
            (true, 0) => Ticked::All,
            (false, n) if self.exact.is_some() && n as u64 == self.rows() => Ticked::All,
            _ => Ticked::Some,
        }
    }

    fn tick_count(&self) -> u64 {
        let ticks = &self.edits.ticks;
        let listed = (ticks.rows.len() + ticks.added.len()) as u64;
        if !ticks.all {
            return listed;
        }
        (self.base() + self.edits.added.len() as u64).saturating_sub(listed)
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Data,
    Structure,
}

/// Height of a row in the lists of columns.
const ROW: f32 = 28.;

/// The open list of suggestions below the filter box.
struct Suggestions {
    /// What the suggestions are for.
    text: SharedString,
    cursor: usize,
    /// The part of the text they replace.
    range: Range<usize>,
    items: Vec<Suggestion>,
    /// Chosen with the arrow keys. Until then Enter applies the filter.
    picked: Option<usize>,
    scroll: ScrollHandle,
}

/// What happens to rows once all of them are loaded.
enum Waiting {
    Tick(Range<u64>),
    /// Mark the ticked rows.
    Delete(bool),
}

pub enum TableEvent {
    /// Show the rows of another table that belong to one of these.
    Open { table: Arc<Table>, filters: Vec<Filter> },
}

impl EventEmitter<TableEvent> for TableView {}

/// The ways from the rows of a table to those of others and back.
pub fn jumps(schema: &Schema, table: &Table) -> Vec<Jump> {
    let mut jumps = Vec::new();
    for link in &schema.links {
        let ends = [
            (false, &link.from, &link.columns, &link.to, &link.to_columns),
            (true, &link.to, &link.to_columns, &link.from, &link.columns),
        ];
        for (incoming, own, cols, other, columns) in ends {
            if own.same_as(table) {
                let columns = columns.iter().map(|ix| other.columns[*ix].name.clone()).collect();
                let label = match &other.schema {
                    Some(schema) if other.schema != table.schema => format!("{schema}.{}", other.name),
                    _ => other.name.clone(),
                };
                jumps.push(Jump { cols: cols.clone(), table: other.clone(), columns, incoming, label });
            }
        }
    }
    // Several ways to the same table, or one to itself, need more than its name.
    let same = |a: &Jump, b: &Jump| a.incoming == b.incoming && a.table.same_as(&b.table);
    let several: Vec<_> =
        jumps.iter().map(|a| jumps.iter().filter(|b| same(a, b)).count() > 1).collect();
    for (jump, several) in jumps.iter_mut().zip(several) {
        if jump.incoming && (several || jump.table.same_as(table)) {
            jump.label += &format!(" by {}", jump.columns.join(", "));
        }
    }
    jumps
}

pub struct TableView {
    db: Arc<Database>,
    pub table: Arc<Table>,
    grid: Entity<Grid<Pages>>,
    mode: Mode,
    /// Added from the menu of a cell.
    filters: Vec<Filter>,
    /// The text in the filter box that is in effect, and what it means.
    typed: Option<(String, Filter)>,
    sort: Option<Sort>,
    /// Cancels everything that belongs to the current query.
    cancel: CancellationToken,
    /// Rows for changed filters or order. Shown once the first page is here,
    /// so that the old rows stay readable until then.
    next: Option<Pages>,
    next_keeps_position: bool,
    in_flight: HashSet<u64>,
    started: Instant,
    elapsed: Option<Duration>,
    error: Option<String>,
    structure: Option<Result<Arc<Structure>, String>>,
    inspecting: bool,
    filter_box: Entity<InputState>,
    suggestions: Option<Suggestions>,
    /// Narrows down the list of columns to show.
    column_search: Entity<InputState>,
    exporting: Option<CancellationToken>,
    saving: bool,
    waiting: Option<Waiting>,
    /// Stops deleting all rows at once.
    deleting: Option<CancellationToken>,
    /// How many changes were saved last, until something else happens.
    saved: Option<usize>,
    /// New rows were saved while a filter was on, which may leave them out.
    saved_unseen: bool,
    /// The row to show after loading, because it was just added.
    go_to: Option<u64>,
    /// Nothing is loaded before the tab is shown for the first time.
    asleep: bool,
    /// Where the table was left the last time, until it is there again.
    resume: Option<Position>,
    /// Why the changes could not be saved, or are gone.
    save_error: Option<String>,
    _subscriptions: Vec<Subscription>,
}

impl Drop for TableView {
    fn drop(&mut self) {
        self.cancel.cancel();
        // The user was asked. Nobody could stop it any more, or see how it ends.
        if let Some(deleting) = &self.deleting {
            deleting.cancel();
        }
    }
}

impl TableView {
    pub fn new(
        db: Arc<Database>,
        table: Arc<Table>,
        saved: TableTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        // The table may have changed since then.
        let exists = |name: &String| table.columns.iter().any(|c| c.name == *name);
        let mut filters = saved.filters;
        filters.retain(|filter| match filter {
            Filter::Column { column, .. } => exists(column),
            _ => true,
        });
        let sort = saved.sort.filter(|sort| exists(&sort.column));
        let typed = Filter::parse(db.engine(), &table, &saved.typed);
        let typed = typed.map(|filter| (saved.typed, filter));
        let grid = cx.new(|cx| {
            let mut grid = Grid::new(Pages::new(None, None), metas(&table), cx);
            grid.source.edits = Edits::new(&db, &table);
            grid.nullable = nullable(&db, &table);
            grid.keys = keys(&table);
            grid.filterable = true;
            if !saved.hidden.is_empty() {
                grid.hide(|col| saved.hidden.contains(&table.columns[col].name), cx);
            }
            grid
        });
        let filter_box = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder(filter_hint(&db, &table));
            if let Some((text, _)) = &typed {
                input.set_value(text.clone(), window, cx);
            }
            input
        });
        let column_search =
            cx.new(|cx| InputState::new(window, cx).placeholder("Find a column…"));
        let subscriptions = vec![
            cx.subscribe(&column_search, |_, _, event, cx| {
                if let InputEvent::Change = event {
                    cx.notify();
                }
            }),
            cx.subscribe_in(&grid, window, Self::on_grid),
            cx.subscribe_in(&filter_box, window, |this, input, event, window, cx| match event {
                InputEvent::PressEnter { .. } => {
                    this.suggestions = None;
                    this.apply_filter(cx);
                    cx.notify();
                }
                InputEvent::Change => {
                    if input.focus_handle(cx).is_focused(window) {
                        this.suggest(false, cx);
                    }
                    cx.notify();
                }
                InputEvent::Blur => {
                    this.suggestions = None;
                    cx.notify();
                }
                _ => {}
            }),
            // The suggestions are for the word at the cursor.
            cx.observe(&filter_box, |this, input, cx| {
                let cursor = input.read(cx).cursor();
                if this.suggestions.take_if(|open| open.cursor != cursor).is_some() {
                    cx.notify();
                }
            }),
        ];
        Self {
            db,
            table,
            grid,
            mode: if saved.structure { Mode::Structure } else { Mode::Data },
            filters,
            typed,
            sort,
            cancel: CancellationToken::new(),
            next: None,
            next_keeps_position: false,
            in_flight: HashSet::new(),
            started: Instant::now(),
            elapsed: None,
            error: None,
            structure: None,
            inspecting: false,
            filter_box,
            suggestions: None,
            column_search,
            exporting: None,
            saving: false,
            waiting: None,
            deleting: None,
            saved: None,
            saved_unseen: false,
            go_to: None,
            asleep: true,
            resume: Some(saved.position).filter(|position| *position != Position::default()),
            save_error: None,
            _subscriptions: subscriptions,
        }
    }

    /// Loads the rows when the tab is shown for the first time.
    pub fn wake(&mut self, cx: &mut Context<Self>) {
        if !std::mem::take(&mut self.asleep) {
            return;
        }
        let resume = self.resume.take();
        self.reload(None, false, cx);
        self.resume = resume;
        self.set_mode(self.mode, cx);
    }

    /// What is needed to open the tab again after a restart.
    pub fn saved(&self, cx: &App) -> TableTab {
        let grid = self.grid.read(cx);
        let columns = grid.columns();
        let hidden = (0..columns.len()).filter(|col| grid.is_hidden(*col));
        TableTab {
            schema: self.table.schema.clone(),
            name: self.table.name.clone(),
            filters: self.filters.clone(),
            typed: self.typed.as_ref().map(|(text, _)| text.clone()).unwrap_or_default(),
            sort: self.sort.clone(),
            hidden: hidden.map(|col| columns[col].name.clone()).collect(),
            structure: self.mode == Mode::Structure,
            position: self.resume.clone().unwrap_or_else(|| grid.position()),
            ..Default::default()
        }
    }

    /// Goes back to where the user was, once the rows up to there are known.
    fn resume(&mut self, cx: &mut Context<Self>) {
        /// Finding rows this far down takes a database long.
        const FARTHEST: u64 = 1_000_000;
        if self.next.is_some() {
            return;
        }
        let Some(mut position) = self.resume.take() else { return };
        let grid = self.grid.read(cx);
        // The user is faster.
        if !grid.is_untouched() || position.top > FARTHEST {
            return;
        }
        let rows = grid.source.base();
        if position.top >= rows {
            if grid.source.exact.is_none() {
                self.resume = Some(position);
                return;
            }
            // Rows were deleted in the meantime.
            position.top = rows.saturating_sub(1);
        }
        self.grid.update(cx, |grid, cx| grid.set_position(&position, cx));
    }

    pub fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.grid.focus_handle(cx).focus(window, cx);
    }

    pub fn set_jumps(&mut self, jumps: Vec<Jump>, cx: &mut Context<Self>) {
        self.grid.update(cx, |grid, cx| {
            grid.jumps = jumps;
            cx.notify();
        });
    }

    /// Shows only these rows.
    pub fn show(&mut self, filters: Vec<Filter>, window: &mut Window, cx: &mut Context<Self>) {
        self.mode = Mode::Data;
        self.typed = None;
        self.filter_box.update(cx, |input, cx| input.set_value("", window, cx));
        self.filters = filters;
        self.filter_changed(cx);
    }

    /// The name of the table, with what it was opened for.
    pub fn title(&self) -> String {
        match self.filters.first() {
            Some(filter) => format!("{} · {}", self.table.name, filter.label()),
            None => self.table.name.clone(),
        }
    }

    fn follow(&mut self, row: u64, jump: usize, cx: &mut Context<Self>) {
        let grid = self.grid.read(cx);
        let Some(jump) = grid.jumps.get(jump) else { return };
        let filter = |(col, column): (&usize, &String)| match grid.source.cell(row, *col) {
            Cell::Text(value) => Some(Filter::Column {
                column: column.clone(),
                op: Op::Equals,
                value: value.to_string(),
            }),
            _ => None,
        };
        let filters: Option<Vec<_>> = jump.cols.iter().zip(&jump.columns).map(filter).collect();
        if let Some(filters) = filters {
            cx.emit(TableEvent::Open { table: jump.table.clone(), filters });
        }
    }

    /// Takes over a new definition after the schema was reloaded.
    pub fn set_table(&mut self, table: Arc<Table>, cx: &mut Context<Self>) {
        let columns = metas(&table);
        self.table = table;
        self.structure = None;
        if self.mode == Mode::Structure {
            self.load_structure(cx);
        }
        let changed = **self.grid.read(cx).columns() != *columns;
        let edits = Edits::new(&self.db, &self.table);
        let nullable = nullable(&self.db, &self.table);
        let keys = keys(&self.table);
        self.grid.update(cx, |grid, _| {
            grid.nullable = nullable;
            grid.keys = keys;
            if changed || grid.source.edits.identity != edits.identity {
                if grid.source.edits.count() > 0 {
                    self.save_error =
                        Some("The table itself was changed, so your unsaved changes are gone.".into());
                }
                grid.source.edits = edits;
            }
        });
        if changed {
            self.sort = None;
            self.filters.clear();
            self.typed = None;
            self.grid.update(cx, |grid, _| {
                let edits = std::mem::take(&mut grid.source.edits);
                grid.source = Pages { edits, ..Pages::new(None, None) };
                grid.set_columns(columns);
                grid.set_sort(None);
            });
        }
        self.reload(None, !changed, cx);
    }

    // Loading

    /// Starts over with the current filters and order. `total` is the exact
    /// row count if it cannot have changed.
    fn reload(&mut self, total: Option<u64>, keep_position: bool, cx: &mut Context<Self>) {
        if self.asleep {
            return;
        }
        if !keep_position {
            self.resume = None;
        }
        self.cancel.cancel();
        self.cancel = CancellationToken::new();
        self.in_flight.clear();
        self.error = None;
        self.started = Instant::now();
        self.go_to = None;
        self.waiting = None;
        let estimate = match keep_position {
            // Keeps the place until the rows are counted again.
            true => Some(self.grid.read(cx).source.base()),
            false => self.table.estimate.filter(|_| !self.is_filtered()),
        };
        self.next = Some(Pages::new(total, estimate));
        self.next_keeps_position = keep_position;
        if total.is_none() {
            self.count(cx);
        }
        self.load(cx);
        cx.notify();
    }

    fn count(&mut self, cx: &mut Context<Self>) {
        let (db, table) = (self.db.clone(), self.table.clone());
        let (filters, cancel) = (self.all_filters(), self.cancel.clone());
        let task = db::spawn({
            let cancel = cancel.clone();
            async move { db.count(&table, &filters, &cancel).await }
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                if cancel.is_cancelled() {
                    return;
                }
                // Without a count the grid still finds the end by scrolling.
                if let Ok(count) = result {
                    let assumed = match &mut this.next {
                        Some(next) => next.exact.replace(count),
                        None => this.grid.update(cx, |grid, cx| {
                            cx.notify();
                            change_rows(grid, |source| source.exact.replace(count))
                        }),
                    };
                    // Pages can be read from the end, so a wrong total means
                    // wrong rows.
                    if assumed.is_some_and(|assumed| assumed != count) {
                        let keep = this.next.is_none() || this.next_keeps_position;
                        this.reload(Some(count), keep, cx);
                    }
                    this.resume(cx);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// Pages to load, most urgent first.
    fn wanted(&self, cx: &App) -> Vec<u64> {
        let grid = self.grid.read(cx);
        let visible = grid.visible_rows();
        let (first, last) = (visible.start / PAGE, visible.end.saturating_sub(1) / PAGE);
        if self.next.is_some() {
            // The rest follows once this is on screen.
            if !self.next_keeps_position {
                return vec![0];
            }
            // New rows are on no page.
            let end = self.next.as_ref().map_or(0, |next| next.base().div_ceil(PAGE));
            let last = last.min(end.saturating_sub(1));
            return (first.min(last)..=last).collect();
        }
        let end = grid.source.base().div_ceil(PAGE);
        let around = [last + 1, first.wrapping_sub(1), last + 2];
        let waiting = self.waited_for().map(|rows| grid.source.missing(rows));
        let waiting = waiting.into_iter().flatten().take(MAX_IN_FLIGHT);
        (first..=last).chain(waiting).chain(around).filter(|page| *page < end).collect()
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        if self.error.is_some() {
            return;
        }
        for page in self.wanted(cx) {
            if self.in_flight.len() >= MAX_IN_FLIGHT {
                return;
            }
            let pages = match &self.next {
                Some(next) => next,
                None => &self.grid.read(cx).source,
            };
            if pages.pages.contains_key(&page) || self.in_flight.contains(&page) {
                continue;
            }
            let keyed = sql::has_key(self.db.engine(), &self.table, self.sort.as_ref());
            let request = PageRequest {
                table: self.table.clone(),
                filters: self.all_filters(),
                sort: self.sort.clone(),
                offset: page * PAGE,
                limit: PAGE,
                total: pages.exact,
                anchor: keyed.then(|| pages.anchor(page)).flatten(),
            };
            self.in_flight.insert(page);
            let (db, cancel) = (self.db.clone(), self.cancel.clone());
            let task = db::spawn({
                let cancel = cancel.clone();
                async move {
                    let start = Instant::now();
                    let chunk = db.page(request, &cancel).await?;
                    Ok((chunk, start.elapsed()))
                }
            });
            cx.spawn(async move |this, cx| {
                let result = task.await;
                this.update(cx, |this, cx| {
                    if !cancel.is_cancelled() {
                        this.loaded(page, result, cx);
                    }
                })
                .ok();
            })
            .detach();
        }
    }

    fn loaded(
        &mut self,
        page: u64,
        result: Result<(Chunk, Duration), String>,
        cx: &mut Context<Self>,
    ) {
        self.in_flight.remove(&page);
        match result {
            Err(error) => {
                self.error = Some(error);
                self.waiting = None;
            }
            Ok((chunk, elapsed)) => {
                self.elapsed = Some(elapsed);
                let total = match &self.next {
                    Some(next) => next.exact,
                    None => self.grid.read(cx).source.exact,
                };
                if total.is_some_and(|total| is_short(page, chunk.len() as u64, total)) {
                    // Someone deleted rows since they were counted.
                    self.count(cx);
                }
                let next = self.next.take();
                if next.is_some() {
                    // The rows are about to get other places.
                    self.finish_edit(cx);
                }
                let keep_position = self.next_keeps_position;
                let waiting = self.waiting.is_some();
                let sort = self.sort.as_ref().and_then(|sort| {
                    let col = self.table.columns.iter().position(|c| c.name == sort.column)?;
                    Some((col, sort.descending))
                });
                let go_to = self.go_to.take_if(|_| next.is_some());
                self.grid.update(cx, |grid, cx| {
                    if let Some(mut next) = next {
                        grid.generation += 1;
                        let first_time = grid.source.pages.is_empty();
                        change_rows(grid, |source| {
                            next.edits = std::mem::take(&mut source.edits);
                            next.edits.loaded_again();
                            *source = next;
                        });
                        grid.set_sort(sort);
                        if !keep_position {
                            grid.scroll_to_top();
                            grid.clear_selection();
                        }
                        change_rows(grid, |source| source.insert(page, chunk, page));
                        if first_time {
                            grid.fit_columns();
                        }
                        if let Some(row) = go_to.filter(|row| *row < grid.source.base()) {
                            let col = grid.selection().map_or(0, |s| s.head().1);
                            grid.go_to(row, col, cx);
                        }
                        grid.trim_selection(cx);
                    } else {
                        let visible = grid.visible_rows().start / PAGE;
                        change_rows(grid, |source| {
                            source.insert(page, chunk, visible);
                            // Otherwise the same pages would be loaded over and over.
                            if !waiting {
                                source.trim(visible);
                            }
                        });
                    }
                    cx.notify();
                });
            }
        }
        self.finish_waiting(cx);
        self.resume(cx);
        self.load(cx);
        cx.notify();
    }

    fn set_sort(&mut self, sort: Option<Sort>, cx: &mut Context<Self>) {
        self.sort = sort;
        // The header reacts at once; the rows follow.
        let shown = self.sort.as_ref().and_then(|sort| {
            let col = self.table.columns.iter().position(|c| c.name == sort.column)?;
            Some((col, sort.descending))
        });
        self.grid.update(cx, |grid, _| grid.set_sort(shown));
        let total = match &self.next {
            Some(next) => next.exact,
            None => self.grid.read(cx).source.exact,
        };
        self.reload(total, false, cx);
        if total.is_some() {
            // Others may have added or deleted rows since.
            self.count(cx);
        }
    }

    fn on_grid(
        &mut self,
        _: &Entity<Grid<Pages>>,
        event: &GridEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let name = |col: usize| self.table.columns.get(col).map(|c| c.name.clone());
        match event {
            GridEvent::Visible => self.load(cx),
            GridEvent::Sort(col) => {
                let Some(column) = name(*col) else { return };
                let sort = match &self.sort {
                    Some(sort) if sort.column == column && sort.descending => None,
                    Some(sort) if sort.column == column => Some(Sort { column, descending: true }),
                    _ => Some(Sort { column, descending: false }),
                };
                self.set_sort(sort, cx);
            }
            GridEvent::SortBy { col, descending } => {
                let Some(column) = name(*col) else { return };
                self.set_sort(Some(Sort { column, descending: *descending }), cx);
            }
            GridEvent::Filter { col, value, exclude } => {
                let op = match (value.is_some(), exclude) {
                    (true, false) => Op::Equals,
                    (true, true) => Op::NotEquals,
                    (false, false) => Op::IsNull,
                    (false, true) => Op::IsNotNull,
                };
                let value = value.clone().unwrap_or_default();
                let Some(column) = name(*col) else { return };
                self.filters.push(Filter::Column { column, op, value });
                self.filter_changed(cx);
            }
            GridEvent::Follow { row, jump } => self.follow(*row, *jump, cx),
            GridEvent::Condition(col) => {
                let Some(column) = name(*col) else { return };
                let column = sql::readable(self.db.engine(), &column);
                let text = match &self.typed {
                    Some((text, Filter::Sql(_))) => format!("{} AND {column} = ", text.trim()),
                    _ => format!("{column} = "),
                };
                self.filter_box.update(cx, |input, cx| {
                    let end = text.len();
                    input.set_value(text, window, cx);
                    input.set_selected_range(end..end, cx);
                    input.focus(window, cx);
                });
                cx.notify();
            }
            // A value that was refused has to be corrected first.
            GridEvent::Edit(..) if self.grid.read(cx).is_typing(cx) => {}
            GridEvent::Edit(row, col) => self.edit_cell(*row, *col, None, window, cx),
            GridEvent::Edited { row, col, value, retry } => {
                let Err(error) = self.stage(*row, *col, value.clone(), cx) else { return };
                struct Refused;
                window.push_notification(Notification::warning(error).id::<Refused>(), cx);
                // The user gets the chance to correct it.
                if *retry {
                    self.edit_cell(*row, *col, Some(value.clone().unwrap_or_default()), window, cx);
                }
            }
            GridEvent::Revert(row, col) => {
                let (row, col) = (*row, *col);
                self.change(cx, |source| source.revert(row, col));
            }
            GridEvent::AddRow => self.add_row(window, cx),
            GridEvent::Duplicate => self.duplicate(window, cx),
            GridEvent::Delete { delete, ticked: false } => self.delete_rows(*delete, window, cx),
            GridEvent::Delete { delete, .. } => self.delete_ticked(*delete, window, cx),
            GridEvent::Tick { row, range } => self.tick(*row, *range, window, cx),
            // The rows shown are about to be replaced.
            GridEvent::TickAll if self.next.is_some() || self.saving => {}
            GridEvent::TickAll => self.change_ticks(cx, |source| source.tick_all()),
            // Stopping takes the button for it.
            GridEvent::StopPicking if self.deleting.is_some() => {}
            GridEvent::StopPicking => self.stop_picking(cx),
            GridEvent::Open => {
                self.inspecting = true;
                cx.notify();
            }
            GridEvent::Selected => cx.notify(),
            GridEvent::Copied(result) => notify_copied(result, window, cx),
        }
    }

    // Editing

    /// Changes that would be lost if this was closed.
    pub fn is_unsaved(&self, cx: &App) -> bool {
        let grid = self.grid.read(cx);
        grid.source.edits.count() > 0 || grid.is_typing(cx) || self.deleting.is_some()
    }

    /// Opens a cell for editing, with `text` if that has to be corrected.
    fn edit_cell(
        &mut self,
        row: u64,
        col: usize,
        text: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(column) = self.table.columns.get(col).filter(|_| !self.saving) else { return };
        let source = &self.grid.read(cx).source;
        if source.state(row) == RowState::Deleted {
            struct Deleted;
            let note = Notification::info(
                "This row is marked to be deleted. Right-click it to keep it after all.",
            );
            return window.push_notification(note.id::<Deleted>(), cx);
        }
        if let Place::Landed(_) = source.place(row) {
            return;
        }
        let mut placeholder = SharedString::default();
        let mut value = match source.cell(row, col) {
            Cell::Loading | Cell::Missing => return,
            Cell::Null => {
                placeholder = "NULL".into();
                None
            }
            Cell::Unset(label) => {
                placeholder = label.to_string().into();
                None
            }
            Cell::Text(text) => Some(text.to_string()),
        };
        let is_unset = matches!(source.cell(row, col), Cell::Unset(_));
        if value.as_deref().is_some_and(is_abbreviated) {
            struct TooLong;
            let note = Notification::info(
                "This value is too long to edit here, because only its beginning is loaded.",
            );
            return window.push_notification(note.id::<TooLong>(), cx);
        }
        // Saving the replacement characters would destroy what they stand for.
        if value.as_deref().is_some_and(|text| sql::is_garbled(self.db.engine(), text)) {
            struct Garbled;
            let note = Notification::info(
                "This text contains bytes that are not valid text, which would be lost by \
                 editing it here. It can only be replaced with a query, or set to NULL.",
            );
            return window.push_notification(note.id::<Garbled>(), cx);
        }
        let mut choices: Vec<_> = match (column.kind, self.db.engine()) {
            (Kind::Bool, Engine::Postgres) => vec![Some("true".into()), Some("false".into())],
            _ => column.choices.iter().cloned().map(Some).collect(),
        };
        if !choices.is_empty() && column.nullable {
            choices.push(None);
        }
        if is_unset && !choices.is_empty() {
            // Starts with what the column gets by itself.
            let own = choices.iter().position(|c| c.as_deref() == Some(&*placeholder));
            value = choices[own.unwrap_or(0)].clone();
        }
        self.grid.update(cx, |grid, cx| {
            grid.edit((row, col), value, text, placeholder, choices, window, cx);
        });
    }

    /// Keeps a new value until it is saved, unless it can't be right.
    fn stage(
        &mut self,
        row: u64,
        col: usize,
        value: Option<String>,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        if self.saving {
            return Err("Your changes are being saved. Try again in a moment.".into());
        }
        let Some(column) = self.table.columns.get(col) else { return Ok(()) };
        let source = &self.grid.read(cx).source;
        let is_new = matches!(source.place(row), Place::Added(_));
        if is_new && value.is_none() && !column.nullable {
            // Nothing is filled in, so the database decides.
            self.change(cx, |source| source.revert(row, col));
            return Ok(());
        }
        if is_new || source.stored(row, col) != value.as_deref() {
            sql::check_value(self.db.engine(), column, value.as_deref())?;
        }
        self.change(cx, |source| source.stage(row, col, value));
        Ok(())
    }

    /// Changes what is not saved yet.
    fn change(&mut self, cx: &mut Context<Self>, change: impl FnOnce(&mut Pages)) {
        if self.saving {
            return;
        }
        self.save_error = None;
        self.saved = None;
        self.grid.update(cx, |grid, cx| {
            change(&mut grid.source);
            grid.trim_selection(cx);
            cx.notify();
        });
        cx.notify();
    }

    fn is_editable(&self, cx: &App) -> bool {
        self.grid.read(cx).nullable.is_some()
    }

    /// Whether rows can be added and deleted right now. A value that was
    /// refused has to be corrected first.
    fn can_change_rows(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let failed = self.save_error.take();
        self.finish_edit(cx);
        if let Some(error) = std::mem::replace(&mut self.save_error, failed) {
            window.push_notification(Notification::warning(error), cx);
            return false;
        }
        !self.saving && self.is_editable(cx) && self.mode == Mode::Data
    }

    /// Adds an empty row and starts to fill it in.
    pub fn add_row(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_change_rows(window, cx) {
            return;
        }
        self.change(cx, |source| source.edits.add(vec![NewRow::new()]));
        let grid = self.grid.read(cx);
        let row = grid.source.rows() - 1;
        let columns = &self.table.columns;
        let empty = grid.shown().find(|col| !columns[*col].auto && columns[*col].default.is_none());
        let first = empty.or_else(|| grid.shown().find(|col| !columns[*col].auto));
        let Some(col) = first.or_else(|| grid.shown().next()) else { return };
        self.grid.focus_handle(cx).focus(window, cx);
        self.grid.update(cx, |grid, cx| grid.go_to(row, col, cx));
        if first.is_some() {
            self.edit_cell(row, col, None, window, cx);
        }
    }

    /// Adds copies of the selected rows, without what has to be unique.
    fn duplicate(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_change_rows(window, cx) {
            return;
        }
        let grid = self.grid.read(cx);
        let Some(selection) = grid.selection() else { return };
        let columns = &self.table.columns;
        let only_key = columns.iter().filter(|c| c.primary.is_some()).count() == 1;
        let (mut copies, mut too_long) = (Vec::new(), None);
        for row in selection.rows() {
            let mut copy = NewRow::new();
            for (col, column) in columns.iter().enumerate() {
                let value = match grid.source.cell(row, col) {
                    Cell::Loading | Cell::Missing => return self.not_loaded(window, cx),
                    Cell::Unset(_) => continue,
                    Cell::Null => None,
                    Cell::Text(text) => Some(text.to_string()),
                };
                if column.auto || only_key && column.primary.is_some() {
                    continue;
                }
                let is_partial =
                    |text: &str| is_abbreviated(text) || sql::is_garbled(self.db.engine(), text);
                if value.as_deref().is_some_and(is_partial) {
                    too_long = Some(column.name.clone());
                    continue;
                }
                copy.insert(col, value);
            }
            copies.push(copy);
        }
        if let Some(name) = too_long {
            window.push_notification(
                Notification::warning(format!(
                    "“{name}” was left out, because it is too long or not valid text."
                )),
                cx,
            );
        }
        let (count, col) = (copies.len() as u64, selection.head().1);
        self.change(cx, |source| source.edits.add(copies));
        self.grid.focus_handle(cx).focus(window, cx);
        self.grid.update(cx, |grid, cx| {
            let rows = grid.source.rows();
            grid.go_to(rows - 1, col, cx);
            grid.go_to(rows - count, col, cx);
        });
    }

    /// Marks the selected rows to be deleted, or takes that back.
    fn delete_rows(&mut self, delete: bool, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_change_rows(window, cx) {
            return;
        }
        let Some(selection) = self.grid.read(cx).selection() else { return };
        let mut result = Ok(());
        self.change(cx, |source| result = source.delete(selection.rows(), delete));
        if result.is_err() {
            self.not_loaded(window, cx);
        }
        self.grid.focus_handle(cx).focus(window, cx);
    }

    fn not_loaded(&self, window: &mut Window, cx: &mut Context<Self>) {
        struct NotLoaded;
        let note = Notification::warning(
            "Part of the selection is not loaded yet. To delete many rows, select them \
             with the boxes on the left. The one at the top is for all rows.",
        );
        window.push_notification(note.id::<NotLoaded>(), cx);
    }

    // Ticking rows, to delete several at once

    fn change_ticks(&mut self, cx: &mut Context<Self>, change: impl FnOnce(&mut Pages)) {
        self.waiting = None;
        self.grid.update(cx, |grid, cx| {
            change(&mut grid.source);
            cx.notify();
        });
        cx.notify();
    }

    fn untick(&mut self, cx: &mut Context<Self>) {
        self.change_ticks(cx, |source| source.edits.ticks = Ticks::default());
    }

    /// Shows a box in front of every row.
    fn start_picking(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.finish_edit(cx);
        // For Esc and Delete.
        self.grid.focus_handle(cx).focus(window, cx);
        self.grid.update(cx, |grid, cx| {
            grid.picking = true;
            cx.notify();
        });
        cx.notify();
    }

    /// Hides the boxes in front of the rows.
    fn stop_picking(&mut self, cx: &mut Context<Self>) {
        self.grid.update(cx, |grid, _| grid.picking = false);
        self.untick(cx);
    }

    /// Ticks or unticks a row; with `range` ticks everything up to it as well.
    fn tick(&mut self, row: u64, range: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.next.is_some() || self.saving {
            return;
        }
        let source = &self.grid.read(cx).source;
        let Some(anchor) = source.edits.ticks.anchor.filter(|_| range) else {
            return self.change_ticks(cx, |source| {
                source.tick(row..row + 1, !source.is_ticked(row));
                source.edits.ticks.anchor = Some(row);
            });
        };
        let rows = anchor.min(row)..anchor.max(row) + 1;
        if source.missing(rows.clone()).next().is_some() && rows.end - rows.start > MAX_MARKED {
            struct TooMany;
            let note = Notification::warning(format!(
                "Up to {} rows can be selected like this. Filter the rows first, and then \
                 select all of them with the box at the top.",
                thousands(MAX_MARKED)
            ));
            return window.push_notification(note.id::<TooMany>(), cx);
        }
        self.change_ticks(cx, |source| source.edits.ticks.anchor = Some(row));
        self.wait_for(Waiting::Tick(rows), cx);
    }

    /// The rows that have to be loaded for what is waiting.
    fn waited_for(&self) -> Option<Range<u64>> {
        match self.waiting.as_ref()? {
            Waiting::Tick(rows) => Some(rows.clone()),
            Waiting::Delete(_) => Some(0..u64::MAX),
        }
    }

    fn wait_for(&mut self, waiting: Waiting, cx: &mut Context<Self>) {
        self.waiting = Some(waiting);
        self.finish_waiting(cx);
        self.load(cx);
        cx.notify();
    }

    fn finish_waiting(&mut self, cx: &mut Context<Self>) {
        let Some(rows) = self.waited_for().filter(|_| self.next.is_none()) else { return };
        if self.grid.read(cx).source.missing(rows).next().is_some() {
            return;
        }
        match self.waiting.take() {
            Some(Waiting::Tick(rows)) => self.change_ticks(cx, |source| source.tick(rows, true)),
            Some(Waiting::Delete(delete)) => {
                self.change(cx, |source| source.delete_ticked(delete));
                self.stop_picking(cx);
            }
            None => {}
        }
    }

    /// Marks the ticked rows to be deleted, or takes that back. Too many for
    /// that are deleted at once, after asking.
    fn delete_ticked(&mut self, delete: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.next.is_some() || !self.can_change_rows(window, cx) {
            return;
        }
        self.grid.focus_handle(cx).focus(window, cx);
        let source = &self.grid.read(cx).source;
        let (ticks, edits) = (&source.edits.ticks, &source.edits);
        if !ticks.all {
            self.change(cx, |source| source.delete_ticked(delete));
            return self.stop_picking(cx);
        }
        if !delete || source.exact.is_some_and(|rows| rows <= MAX_MARKED) {
            return self.wait_for(Waiting::Delete(delete), cx);
        }
        if edits.count() > 0 {
            struct Unsaved;
            let note = Notification::warning(
                "Save or discard your other changes first. Deleting this many rows can't wait \
                 for Save together with them.",
            );
            return window.push_notification(note.id::<Unsaved>(), cx);
        }
        let count = thousands(source.tick_count());
        let count = if source.exact.is_some() { count } else { format!("about {count}") };
        let matching = if self.is_filtered() { " that match the filter" } else { "" };
        let except = match ticks.rows.len() {
            0 => String::new(),
            1 => ", except the one you left out,".into(),
            n => format!(", except the {} you left out,", thousands(n as u64)),
        };
        let message = format!(
            "All rows in “{}”{matching}{except} will be permanently deleted. These are too many \
             to wait for Save, so it happens right away and cannot be undone.",
            self.table.name
        );
        let title = format!("Delete {count} rows?");
        let view = cx.entity();
        window.open_dialog(cx, move |dialog, _, cx| {
            let view = view.clone();
            dialog.title(title.clone()).w(px(420. * zoom(cx))).on_ok(|_, _, _| false).child(
                v_flex().pt_2().gap_4().child(div().text_sm().child(message.clone())).child(
                    h_flex()
                        .justify_end()
                        .gap_2()
                        .child(
                            Button::new("keep-rows")
                                .outline()
                                .label("Cancel")
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            Button::new("delete-all")
                                .danger()
                                .label(format!("Delete {count} rows"))
                                .on_click(move |_, window, cx| {
                                    window.close_dialog(cx);
                                    view.update(cx, |this, cx| this.delete_all(window, cx));
                                }),
                        ),
                ),
            )
        });
    }

    /// Deletes all rows that match the filters, apart from those without a tick.
    fn delete_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let source = &self.grid.read(cx).source;
        // Things may have changed while the question was open.
        if !source.edits.ticks.all || source.edits.count() > 0 || self.saving || self.next.is_some()
        {
            return;
        }
        let except: Vec<_> = source.edits.ticks.rows.values().cloned().collect();
        let cancel = CancellationToken::new();
        self.saving = true;
        self.save_error = None;
        self.saved = None;
        self.deleting = Some(cancel.clone());
        cx.notify();
        let task = db::spawn({
            let (db, table, filters) = (self.db.clone(), self.table.clone(), self.all_filters());
            async move { db.delete_all(&table, &filters, &except, &cancel).await }
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, window, cx| {
                this.saving = false;
                this.deleting = None;
                cx.notify();
                match result {
                    Ok(count) => {
                        let note = format!("Deleted {} rows", thousands(count));
                        window.push_notification(Notification::success(note), cx);
                        this.stop_picking(cx);
                        this.reload(None, false, cx);
                    }
                    Err(error) if error == db::CANCELLED => {
                        let note = Notification::info("Stopped. The rows were not deleted.");
                        window.push_notification(note, cx);
                    }
                    Err(error) => {
                        this.save_error = Some(error);
                        // It may have worked in part.
                        this.reload(None, true, cx);
                    }
                }
            })
            .ok();
        })
        .detach();
    }

    /// The buttons for the ticked rows, in place of the one for selected cells.
    fn render_ticked(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let source = &self.grid.read(cx).source;
        let (count, keep) = (source.tick_count(), source.ticked_are_deleted());
        let deleting = self.deleting.is_some();
        let busy = deleting || matches!(self.waiting, Some(Waiting::Delete(_)));
        let none = source.ticked() == Ticked::None;
        let rows = match (count, source.ticked()) {
            (_, Ticked::None) => "rows".into(),
            (1, _) => "1 row".into(),
            (n, Ticked::All) if source.exact.is_some() => format!("all {} rows", thousands(n)),
            (_, Ticked::All) => "all rows".into(),
            (n, _) => format!("{} rows", thousands(n)),
        };
        let button = Button::new("delete-ticked").small().loading(busy).disabled(self.saving || busy || none);
        let button = if keep {
            button.outline().icon(icon("undo-2")).label(format!("Keep {rows}"))
        } else {
            let label = if deleting { "Deleting…".into() } else { format!("Delete {rows}") };
            button.danger().icon(icon("trash")).label(label)
        };
        h_flex()
            .flex_none()
            .gap_1()
            .child(button.on_click(
                cx.listener(move |this, _, window, cx| this.delete_ticked(!keep, window, cx)),
            ))
            .child(
                Button::new("stop-picking")
                    .ghost()
                    .small()
                    .icon(icon("x"))
                    .tooltip(if deleting { "Stop deleting" } else { "Stop selecting (Esc)" })
                    .on_click(cx.listener(|this, _, _, cx| match &this.deleting {
                        Some(cancel) => cancel.cancel(),
                        None => this.stop_picking(cx),
                    })),
            )
    }

    /// Takes over what is still being typed.
    fn finish_edit(&mut self, cx: &mut Context<Self>) {
        let edit = self.grid.update(cx, |grid, cx| grid.take_edit(cx));
        if let Some((row, col, value)) = edit
            && let Err(error) = self.stage(row, col, value, cx)
        {
            self.save_error = Some(error);
        }
    }

    pub fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.save_error = None;
        self.finish_edit(cx);
        self.grid.focus_handle(cx).focus(window, cx);
        cx.notify();
        let grid = self.grid.read(cx);
        let edits = &grid.source.edits;
        let count = edits.count();
        if self.saving || self.save_error.is_some() || count == 0 {
            return;
        }
        let added = edits.added.clone();
        // Rows go to their place in the order, and the selected one is followed.
        let follow = grid.selection().and_then(|s| match grid.source.place(s.head().0) {
            Place::Added(ix) => Some(ix),
            _ => None,
        });
        let follow = follow.filter(|_| !self.is_filtered());
        let (keys, rows): (Vec<_>, Vec<_>) =
            edits.rows.iter().map(|(key, row)| (key.clone(), row.clone())).unzip();
        let moved = match &edits.identity {
            Identity::Key(key) => rows.iter().any(|r| r.changes.keys().any(|col| key.contains(col))),
            _ => false,
        };
        self.saving = true;
        let task = db::spawn({
            let (db, table, sort) = (self.db.clone(), self.table.clone(), self.sort.clone());
            async move {
                let saved = db.save_rows(&table, &rows, &added, sort.as_ref()).await?;
                let key = follow.and_then(|ix| saved.added.get(ix)?.clone());
                let after = match key {
                    Some(key) => db.rows_after(&table, sort.as_ref(), &key).await,
                    None => None,
                };
                Ok((saved, after))
            }
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                this.saving = false;
                cx.notify();
                let (saved, rows_after) = match result {
                    Ok(saved) => saved,
                    Err(error) => return this.save_error = Some(error),
                };
                let inserted = saved.added.len();
                // Without a key MySQL can't show what it made of the new values.
                let mut unknown = false;
                let (exact, deleted) = this.grid.update(cx, |grid, cx| {
                    let mut deleted = 0;
                    let rows = keys.iter().zip(saved.rows).zip(&saved.done);
                    for ((key, after), _) in rows.filter(|(_, done)| **done) {
                        let is_deleted = grid.source.edits.rows.get(key).is_some_and(|r| r.delete);
                        deleted += usize::from(is_deleted);
                        unknown |= after.is_none() && !is_deleted;
                        grid.source.settle(key, after);
                    }
                    let edits = &mut grid.source.edits;
                    // They can't be told apart from the others any more.
                    if edits.ticks.all && !edits.ticks.added.is_empty() {
                        edits.ticks = Ticks::default();
                    }
                    edits.ticks.added.clear();
                    edits.landed.extend(edits.added.drain(..inserted.min(edits.added.len())));
                    cx.notify();
                    (grid.source.exact, deleted)
                });
                match saved.failed {
                    None => this.saved = Some(count),
                    Some(error) => {
                        this.save_error = Some(format!(
                            "Tables of this kind can't take back what was done, so some changes \
                             are saved now. These here are not:\n{error}"
                        ));
                    }
                }
                this.saved_unseen = inserted > 0 && this.is_filtered();
                if inserted + deleted > 0 {
                    let total = exact.filter(|_| !this.is_filtered()).map(|exact| {
                        (exact + inserted as u64).saturating_sub(deleted as u64)
                    });
                    this.reload(total, true, cx);
                    if let Some(total) = total {
                        this.go_to = rows_after.and_then(|after| total.checked_sub(after + 1));
                        // Others may have added or deleted rows as well.
                        this.count(cx);
                    }
                    return;
                }
                // Pages are found by their keys, and those on their way may
                // still have the old values.
                if moved || unknown || this.next.is_some() || !this.in_flight.is_empty() {
                    this.reload(exact.filter(|_| !this.is_filtered()), true, cx);
                }
            })
            .ok();
        })
        .detach();
    }

    fn discard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        self.save_error = None;
        let had_edits = self.grid.update(cx, |grid, cx| {
            grid.cancel_edit(window, cx);
            let had_edits = grid.source.edits.count() > 0;
            grid.source.edits.clear();
            grid.trim_selection(cx);
            had_edits
        });
        if had_edits {
            // Someone else may have changed the rows in the meantime.
            self.reload(None, true, cx);
        }
        cx.notify();
    }

    fn render_changes(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let counts = self.grid.read(cx).source.edits.counts();
        let count: usize = counts.iter().sum();
        if count == 0 && self.save_error.is_none() {
            return None;
        }
        let theme = cx.theme();
        let label = changes_label(counts);
        Some(
            v_flex()
                .flex_none()
                .border_t_1()
                .border_color(theme.border)
                .bg(theme.yellow.opacity(0.08))
                .children(self.save_error.clone().map(|error| {
                    div().px_2().pt_2().child(
                        error_box(error, cx).when(count == 0, |this| {
                            this.child(
                                Button::new("dismiss").ghost().xsmall().icon(icon("x")).on_click(
                                    cx.listener(|this, _, _, cx| {
                                        this.save_error = None;
                                        cx.notify();
                                    }),
                                ),
                            )
                        }),
                    )
                }))
                .when(count == 0, |this| this.pb_2())
                .when(count > 0, |this| {
                    this.child(
                        h_flex()
                            .px_3()
                            .py(px(6.))
                            .gap_2()
                            .text_sm()
                            .child(icon("pencil").size_3p5().flex_none().text_color(theme.yellow))
                            .child(div().flex_1().min_w_0().truncate().child(label))
                            .child(
                                Button::new("discard-changes")
                                    .ghost()
                                    .small()
                                    .icon(icon("undo-2"))
                                    .label("Discard")
                                    .disabled(self.saving)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.discard(window, cx)
                                    })),
                            )
                            .child(
                                Button::new("save-changes")
                                    .primary()
                                    .small()
                                    .icon(icon("save"))
                                    .label(if self.saving { "Saving…" } else { "Save" })
                                    .loading(self.saving)
                                    .disabled(self.saving)
                                    .tooltip_with_action("Save to the database", &SaveChanges, None)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.save(window, cx)
                                    })),
                            ),
                    )
                }),
        )
    }

    // Filters

    fn is_filtered(&self) -> bool {
        self.typed.is_some() || !self.filters.is_empty()
    }

    fn all_filters(&self) -> Vec<Filter> {
        let typed = self.typed.iter().map(|(_, filter)| filter);
        typed.chain(&self.filters).cloned().collect()
    }

    /// Only rows that can be seen stay ticked, so none are deleted by surprise.
    fn filter_changed(&mut self, cx: &mut Context<Self>) {
        self.untick(cx);
        self.reload(None, false, cx);
    }

    /// Puts the text in the filter box into effect.
    fn apply_filter(&mut self, cx: &mut Context<Self>) {
        let text = self.filter_box.read(cx).value().to_string();
        let filter = Filter::parse(self.db.engine(), &self.table, &text);
        let typed = filter.map(|filter| (text, filter));
        if typed.is_some() || self.typed.is_some() {
            self.typed = typed;
            self.filter_changed(cx);
        }
    }

    /// Opens the suggestions for the word at the cursor. With `all`, also when
    /// there is no word yet.
    fn suggest(&mut self, all: bool, cx: &mut Context<Self>) {
        let input = self.filter_box.read(cx);
        let (text, cursor) = (input.value(), input.cursor());
        if !all && self.suggestions.as_ref().is_some_and(|s| s.text == text && s.cursor == cursor) {
            return;
        }
        let (range, items) = sql::suggest(self.db.engine(), &self.table, &text, cursor, all);
        self.suggestions = (!items.is_empty()).then(|| Suggestions {
            text,
            cursor,
            range,
            items,
            picked: None,
            scroll: ScrollHandle::new(),
        });
        cx.notify();
    }

    fn pick_suggestion(&mut self, down: bool, cx: &mut Context<Self>) {
        let Some(open) = &mut self.suggestions else { return };
        let last = open.items.len() - 1;
        let picked = match (open.picked, down) {
            (None, true) => 0,
            (None, false) => last,
            (Some(ix), true) => if ix == last { 0 } else { ix + 1 },
            (Some(ix), false) => ix.checked_sub(1).unwrap_or(last),
        };
        open.picked = Some(picked);
        open.scroll.scroll_to_item(picked);
        cx.notify();
    }

    fn accept_suggestion(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(open) = self.suggestions.take() else { return };
        let Some(item) = open.items.into_iter().nth(ix) else { return };
        self.filter_box.update(cx, |input, cx| {
            let mut insert = item.insert;
            if open.range.end == open.text.len() {
                insert.push(' ');
            }
            input.set_selected_range(open.range, cx);
            input.replace(insert, window, cx);
        });
        // An operator comes next.
        if item.type_name.is_some() {
            self.suggest(true, cx);
        }
        cx.notify();
    }

    fn clear_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.filter_box.update(cx, |input, cx| {
            input.set_value("", window, cx);
            input.focus(window, cx);
        });
        self.apply_filter(cx);
        cx.notify();
    }

    fn remove_filter(&mut self, ix: usize, cx: &mut Context<Self>) {
        self.filters.remove(ix);
        self.filter_changed(cx);
    }

    pub fn focus_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_mode(Mode::Data, cx);
        self.filter_box.update(cx, |input, cx| input.focus(window, cx));
    }

    // Structure

    fn load_structure(&mut self, cx: &mut Context<Self>) {
        let (db, table) = (self.db.clone(), self.table.clone());
        let task = db::spawn({
            let table = table.clone();
            async move { db.structure(&table).await }
        });
        cx.spawn(async move |this, cx| {
            let result = task.await.map(Arc::new);
            this.update(cx, |this, cx| {
                if Arc::ptr_eq(&this.table, &table) {
                    this.structure = Some(result);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn set_mode(&mut self, mode: Mode, cx: &mut Context<Self>) {
        self.mode = mode;
        if mode == Mode::Structure && !matches!(self.structure, Some(Ok(_))) {
            self.load_structure(cx);
        }
        cx.notify();
    }

    // Export

    fn export(&mut self, format: &'static str, window: &mut Window, cx: &mut Context<Self>) {
        let grid = self.grid.read(cx);
        let columns: Vec<_> = grid.shown().map(|col| grid.columns()[col].clone()).collect();
        let (engine, sort) = (self.db.engine(), self.sort.as_ref());
        if let Err(error) = sql::check_filters(engine, &self.all_filters()) {
            return window.push_notification(Notification::warning(error), cx);
        }
        let rows = export::Rows::Query {
            db: self.db.clone(),
            sql: sql::export(engine, &self.table, &columns, &self.all_filters(), sort),
            columns,
        };
        let cancel = CancellationToken::new();
        self.exporting = Some(cancel.clone());
        let name = export_name(&self.table.name, format);
        save_export(rows, name, cancel, window, cx, |this, cx| {
            this.exporting = None;
            cx.notify();
        });
        cx.notify();
    }

    // Rendering

    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let text = self.filter_box.read(cx).value();
        let applied = self.typed.as_ref().map_or("", |(text, _)| text);
        let (filtered, pending) = (self.typed.is_some(), text.as_ref() != applied);
        let shown = self.grid.read(cx).shown().count();
        let (some_hidden, none_shown) = (shown < self.table.columns.len(), shown == 0);

        h_flex()
            .h(em(44.))
            .flex_none()
            .px_2()
            .gap_2()
            .border_b_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .p(px(2.))
                    .gap(px(2.))
                    .rounded(theme.radius)
                    .bg(theme.muted)
                    .children([("Data", "rows-3", Mode::Data), ("Structure", "list-tree", Mode::Structure)].map(
                        |(label, glyph, mode)| {
                            Button::new(label)
                                .ghost()
                                .small()
                                .icon(icon(glyph))
                                .label(label)
                                .selected(self.mode == mode)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.set_mode(mode, cx);
                                }))
                        },
                    )),
            )
            .when(self.mode == Mode::Data, |this| {
                this.child(
                    h_flex()
                        .relative()
                        .capture_action(cx.listener(|this, _: &MoveDown, _, cx| {
                            if this.suggestions.is_none() {
                                this.suggest(true, cx);
                            } else {
                                this.pick_suggestion(true, cx);
                            }
                            cx.stop_propagation();
                        }))
                        .capture_action(cx.listener(|this, _: &MoveUp, _, cx| {
                            if this.suggestions.is_some() {
                                this.pick_suggestion(false, cx);
                                cx.stop_propagation();
                            }
                        }))
                        .capture_action(cx.listener(|this, _: &Escape, _, cx| {
                            if this.suggestions.take().is_some() {
                                cx.notify();
                                cx.stop_propagation();
                            }
                        }))
                        .capture_action(cx.listener(|this, _: &IndentInline, window, cx| {
                            if let Some(open) = &this.suggestions {
                                this.accept_suggestion(open.picked.unwrap_or(0), window, cx);
                                cx.stop_propagation();
                            }
                        }))
                        .capture_action(cx.listener(|this, _: &Enter, window, cx| {
                            if let Some(ix) = this.suggestions.as_ref().and_then(|s| s.picked) {
                                this.accept_suggestion(ix, window, cx);
                                cx.stop_propagation();
                            }
                        }))
                        .children(self.suggestions.as_ref().map(|s| self.render_suggestions(s, cx)))
                        .flex_1()
                        .min_w_0()
                        .max_w(em(640.))
                        .h(em(30.))
                        .rounded(theme.radius)
                        .border_1()
                        .border_color(if filtered { theme.primary } else { theme.border })
                        .pl_2()
                        .pr_1()
                        .child(icon("list-filter").size_4().flex_none().text_color(if filtered {
                            theme.primary
                        } else {
                            theme.muted_foreground
                        }))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(Input::new(&self.filter_box).small().appearance(false)),
                        )
                        .when(pending, |this| {
                            this.child(
                                Button::new("apply-filter")
                                    .ghost()
                                    .xsmall()
                                    .label("Enter ↵")
                                    .tooltip("Apply the filter")
                                    .on_click(cx.listener(|this, _, _, cx| this.apply_filter(cx))),
                            )
                        })
                        .when(filtered || !text.is_empty(), |this| {
                            this.child(
                                Button::new("clear-filter")
                                    .ghost()
                                    .xsmall()
                                    .icon(icon("x"))
                                    .tooltip("Clear the filter")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.clear_filter(window, cx)
                                    })),
                            )
                        }),
                )
            })
            .when(self.mode == Mode::Data, |this| this.child(self.render_columns(cx)))
            .when(self.mode == Mode::Data && self.is_editable(cx), |this| {
                let grid = self.grid.read(cx);
                let selected = grid.selection().is_some();
                let (picking, no_rows) = (grid.picking, grid.source.rows() == 0);
                this.child(
                    h_flex()
                        .flex_none()
                        .child(
                            Button::new("add-row")
                                .ghost()
                                .small()
                                .icon(icon("plus"))
                                .tooltip("Add a row (Insert)")
                                .disabled(self.saving)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.add_row(window, cx)
                                })),
                        )
                        .when(picking, |this| this.child(self.render_ticked(cx)))
                        .when(!picking, |this| {
                            this.child(
                                Button::new("delete-rows")
                                    .ghost()
                                    .small()
                                    .icon(icon("trash"))
                                    .tooltip("Delete the selected rows (Delete)")
                                    .disabled(self.saving || !selected)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.delete_rows(true, window, cx)
                                    })),
                            )
                            .child(
                                Button::new("pick-rows")
                                    .ghost()
                                    .small()
                                    .icon(icon("check"))
                                    .tooltip("Select several rows")
                                    .disabled(self.saving || no_rows)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.start_picking(window, cx)
                                    })),
                            )
                        }),
                )
            })
            // Takes only what the filter leaves over.
            .child(div().ml_auto())
            .when(self.mode == Mode::Data, |this| {
                let view = cx.entity();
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
                .child(match &self.exporting {
                    Some(_) => Button::new("cancel-export")
                        .ghost()
                        .small()
                        // A button with `loading` can't be clicked.
                        .icon(icon("square"))
                        .label("Cancel export")
                        .on_click(cx.listener(|this, _, _, _| {
                            if let Some(cancel) = &this.exporting {
                                cancel.cancel();
                            }
                        }))
                        .into_any_element(),
                    None => Button::new("export")
                        .ghost()
                        .small()
                        .icon(icon("download"))
                        .tooltip(if some_hidden {
                            "Export all matching rows, without the hidden columns"
                        } else {
                            "Export all matching rows"
                        })
                        .disabled(none_shown)
                        .dropdown_menu_with_anchor(gpui_kit::Anchor::TopRight, move |menu, _, _| {
                            let entry = |label: &'static str, glyph: &str, format: &'static str| {
                                let view = view.clone();
                                PopupMenuItem::new(label).icon(icon(glyph)).on_click(move |_, window, cx| {
                                    view.update(cx, |this, cx| this.export(format, window, cx))
                                })
                            };
                            menu.item(entry("Export as CSV", "file-spreadsheet", "csv"))
                                .item(entry("Export as JSON", "file-braces", "json"))
                        })
                        .into_any_element(),
                })
            })
    }

    fn render_suggestions(&self, open: &Suggestions, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let rows = open.items.iter().enumerate().map(|(ix, item)| {
            let picked = open.picked == Some(ix);
            h_flex()
                .id(("suggestion", ix))
                .h(em(ROW))
                .flex_none()
                .px_2()
                .gap_2()
                .text_sm()
                .rounded(theme.radius)
                .cursor_pointer()
                .when(picked, |this| this.bg(theme.accent).text_color(theme.accent_foreground))
                .hover(|this| this.bg(theme.accent))
                .child(match self.table.columns.iter().find(|c| c.name == item.label) {
                    Some(column) if item.type_name.is_some() => self.column_glyph(column, cx),
                    _ => field_icon("code", cx),
                })
                .child(div().min_w_0().truncate().child(item.label.clone()))
                .child(
                    div()
                        .flex_1()
                        .min_w(em(24.))
                        .truncate()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .children(item.type_name.clone()),
                )
                // The one that Tab takes.
                .when(ix == open.picked.unwrap_or(0), |this| {
                    this.child(
                        div()
                            .flex_none()
                            .px_1()
                            .rounded(theme.radius)
                            .border_1()
                            .border_color(theme.border)
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("Tab"),
                    )
                })
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.accept_suggestion(ix, window, cx);
                }))
        });
        deferred(
            v_flex()
                .id("suggestions")
                .absolute()
                .top(em(32.))
                .left_0()
                .w(em(300.))
                .max_w_full()
                .max_h(em(ROW * 10. + 10.))
                .p_1()
                .overflow_y_scroll()
                .track_scroll(&open.scroll)
                .occlude()
                .rounded(theme.radius)
                .border_1()
                .border_color(theme.border)
                .bg(theme.popover)
                .text_color(theme.popover_foreground)
                .shadow_lg()
                // Keeps the focus in the filter box.
                .capture_any_mouse_down(|_, window, _| window.prevent_default())
                .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                    this.suggestions = None;
                    cx.notify();
                }))
                .children(rows),
        )
        .with_priority(1)
    }

    /// The button that chooses which columns to show.
    fn render_columns(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let grid = self.grid.read(cx);
        let (shown, total) = (grid.shown().count(), grid.columns().len());
        let searchable = total > 8;
        let search = self.column_search.clone();
        let wanted = search.read(cx).value().trim().to_lowercase();
        let listed: Rc<[usize]> = (0..total)
            .filter(|col| {
                !searchable || grid.columns()[*col].name.to_lowercase().contains(&wanted)
            })
            .collect();
        let label = if shown == total {
            "Columns".to_string()
        } else {
            format!("{shown} of {total} columns")
        };
        let trigger = Button::new("columns")
            .ghost()
            .small()
            .icon(icon("columns-3"))
            .label(label)
            .when(shown < total, |this| this.text_color(cx.theme().primary))
            .dropdown_caret(true);
        let (grid, reset) = (self.grid.clone(), search.clone());
        Popover::new("columns-popover")
            .p_1()
            .trigger(trigger)
            .when(searchable, |this| this.track_focus(&search.focus_handle(cx)))
            .on_open_change(move |_, window, cx| {
                reset.update(cx, |input, cx| input.set_value("", window, cx));
            })
            .content(move |_, _, cx| {
                let theme = cx.theme();
                let (hover, radius) = (theme.accent, theme.radius);
                let (primary, muted) = (theme.primary, theme.muted_foreground);
                let tick = move |name: &str, on: bool| {
                    let color = if on { primary } else { muted };
                    icon(name).size_4().flex_none().text_color(color)
                };
                let row = move |id: ElementId| {
                    h_flex()
                        .id(id)
                        .h(em(ROW))
                        .w_full()
                        .px_2()
                        .gap_2()
                        .text_sm()
                        .rounded(radius)
                        .cursor_pointer()
                        .hover(move |this| this.bg(hover))
                };
                let all = grid.clone();
                let (rows, count) = (listed.clone(), listed.len());
                let items = grid.clone();
                v_flex()
                    .w(em(280.))
                    .when(searchable, |this| {
                        this.child(div().px_1().pt_1().pb_2().child(Input::new(&search).small()))
                    })
                    .child(
                        row("all-columns".into())
                            .child(match shown {
                                0 => tick("square", false),
                                n if n == total => tick("square-check", true),
                                _ => tick("square-minus", true),
                            })
                            .child("All columns")
                            .on_click(move |_, _, cx| {
                                all.update(cx, |grid, cx| grid.hide(|_| shown == total, cx))
                            }),
                    )
                    .child(div().h(px(1.)).my_1().bg(theme.border))
                    .when(count == 0, |this| {
                        this.child(
                            div().px_2().py_1().text_sm().text_color(muted).child("No such column"),
                        )
                    })
                    .child(
                        uniform_list("column-list", count, move |range, _, cx| {
                            let state = items.read(cx);
                            range
                                .map(|ix| {
                                    let col = rows[ix];
                                    let column = &state.columns()[col];
                                    let on = !state.is_hidden(col);
                                    let (toggle, only) = (items.clone(), items.clone());
                                    let group = SharedString::from(format!("column-{col}"));
                                    row(("column", col).into())
                                        .group(group.clone())
                                        .child(tick(if on { "square-check" } else { "square" }, on))
                                        .child(column_glyph(
                                            column.kind,
                                            state.keys.get(col) == Some(&true),
                                            state.is_link(col),
                                            cx.theme(),
                                        ))
                                        .child(
                                            div().min_w_0().truncate().child(column.name.clone()),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w(em(24.))
                                                .truncate()
                                                .text_xs()
                                                .text_color(muted)
                                                .child(column.type_name.clone()),
                                        )
                                        .child(
                                            div()
                                                .invisible()
                                                .group_hover(group, |this| this.visible())
                                                .child(
                                                    Button::new(("only", col))
                                                        .ghost()
                                                        .xsmall()
                                                        .label("Only")
                                                        .tooltip("Show only this column")
                                                        .on_click(move |_, _, cx| {
                                                            cx.stop_propagation();
                                                            only.update(cx, |grid, cx| {
                                                                grid.hide(|c| c != col, cx)
                                                            })
                                                        }),
                                                ),
                                        )
                                        .on_click(move |_, _, cx| {
                                            toggle.update(cx, |grid, cx| {
                                                let hidden: Vec<_> =
                                                    (0..total).map(|c| grid.is_hidden(c)).collect();
                                                grid.hide(|c| hidden[c] != (c == col), cx)
                                            })
                                        })
                                })
                                .collect::<Vec<_>>()
                        })
                        .h(em(ROW * count.min(12) as f32)),
                    )
            })
    }

    fn render_filters(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        h_flex()
            .flex_none()
            .flex_wrap()
            .px_3()
            .py_2()
            .gap_2()
            .border_b_1()
            .border_color(theme.border)
            .children(self.filters.iter().enumerate().map(|(ix, filter)| {
                h_flex()
                    .max_w(em(420.))
                    .pl_2()
                    .gap_1()
                    .rounded(theme.radius)
                    .bg(theme.primary.opacity(0.12))
                    .text_xs()
                    .child(icon("funnel").size_3().flex_none().text_color(theme.primary))
                    .child(div().min_w_0().truncate().child(filter.label()))
                    .child(
                        Button::new(("remove-filter", ix))
                            .ghost()
                            .xsmall()
                            .icon(icon("x"))
                            .tooltip("Remove filter")
                            .on_click(cx.listener(move |this, _, _, cx| this.remove_filter(ix, cx))),
                    )
            }))
            .when(self.filters.len() > 1, |this| {
                this.child(Button::new("clear-filters").ghost().xsmall().label("Clear all").on_click(
                    cx.listener(|this, _, _, cx| {
                        this.filters.clear();
                        this.filter_changed(cx);
                    }),
                ))
            })
    }

    fn render_data(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let grid = self.grid.read(cx);
        let (rows, settled) = (grid.source.rows(), self.next.is_none());
        let all_hidden = grid.shown().next().is_none() && !grid.columns().is_empty();
        let message = (rows == 0 && settled || all_hidden).then_some({
            if all_hidden {
                "All columns are hidden"
            } else if !self.is_filtered() { "This table is empty" } else { "No rows match the filters" }
        });
        let view = cx.entity();
        let data = div()
            .relative()
            .size_full()
            .child(self.grid.clone())
            .when_some(message, |this, message| {
                this.child(
                    empty_state(
                        if all_hidden {
                            "eye-off"
                        } else if self.is_filtered() {
                            "search-x"
                        } else {
                            "table-2"
                        },
                        message,
                        cx,
                    )
                        .absolute()
                        .inset_0()
                        .when(!all_hidden && !self.is_filtered() && self.is_editable(cx), |this| {
                            let view = view.clone();
                            this.child(
                                Button::new("first-row").outline().small().icon(icon("plus")).label("Add a row").on_click(
                                    move |_, window, cx| {
                                        view.update(cx, |this, cx| this.add_row(window, cx))
                                    },
                                ),
                            )
                        })
                        .when(all_hidden, |this| {
                            let grid = self.grid.clone();
                            this.child(
                                Button::new("show-columns").outline().small().icon(icon("eye")).label("Show all").on_click(
                                    move |_, _, cx| {
                                        grid.update(cx, |grid, cx| grid.hide(|_| false, cx))
                                    },
                                ),
                            )
                        }),
                )
            });
        if !self.inspecting {
            return data.into_any_element();
        }
        let close = move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
            view.update(cx, |this, cx| {
                this.inspecting = false;
                cx.notify();
            })
        };
        h_resizable("inspector-split")
            .child(resizable_panel().child(data))
            .child(
                resizable_panel()
                    .size(px(340. * zoom(cx)))
                    .size_range(px(220.)..px(900.))
                    .child(inspector::render(&self.grid, close, cx)),
            )
            .into_any_element()
    }

    fn column_glyph(&self, column: &Column, cx: &App) -> Icon {
        let position = self.table.columns.iter().position(|c| c.name == column.name);
        let link = position.is_some_and(|col| self.grid.read(cx).is_link(col));
        column_glyph(column.kind, column.primary.is_some(), link, cx.theme())
    }

    fn render_structure(&self, cx: &App) -> impl IntoElement {
        let theme = cx.theme();
        let mono = theme.mono_font_family.clone();
        let section = |glyph: &str, title: &'static str| {
            h_flex()
                .pt_5()
                .pb_2()
                .gap_2()
                .text_sm()
                .font_weight(FontWeight::SEMIBOLD)
                .child(icon(glyph).size_4().flex_none().text_color(theme.primary))
                .child(title)
        };
        let row = || {
            h_flex()
                .min_h(em(32.))
                .py_1()
                .gap_3()
                .border_b_1()
                .border_color(theme.table_row_border)
                .text_size(em(12.5))
        };
        let muted = theme.muted_foreground;
        let columns = self.table.columns.iter().map(|column| {
            row()
                .child(
                    h_flex()
                        .w(relative(0.3))
                        .gap_2()
                        .child(self.column_glyph(column, cx))
                        .child(div().truncate().font_weight(FontWeight::MEDIUM).child(column.name.clone())),
                )
                .child(
                    div()
                        .w(relative(0.28))
                        // The two fonts sit differently in a line.
                        .pt(px(1.))
                        .truncate()
                        .font_family(mono.clone())
                        .text_color(theme.primary)
                        .child(column.type_name.clone()),
                )
                .child(
                    div()
                        .w(em(80.))
                        .flex_none()
                        .text_color(muted)
                        .child(if column.nullable { "nullable" } else { "not null" }),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .pt(px(1.))
                        .truncate()
                        .font_family(mono.clone())
                        .text_color(muted)
                        .children(column.default.as_ref().map(|d| format!("= {d}"))),
                )
        });
        // Long lines are hard to follow from one side to the other.
        let content = v_flex().max_w(em(1100.)).px_5().pb_6().child(section("columns-3", "Columns")).children(columns);
        let content = match &self.structure {
            None => content,
            Some(Err(error)) => content.child(div().pt_5().child(error_box(error.clone(), cx))),
            Some(Ok(structure)) => content
                .when(!structure.indexes.is_empty(), |this| {
                    this.child(section("zap", "Indexes")).children(structure.indexes.iter().map(|index| {
                        row()
                            .child(
                                div()
                                    .w(relative(0.4))
                                    .truncate()
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(index.name.clone()),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .pt(px(1.))
                                    .truncate()
                                    .font_family(mono.clone())
                                    .child(index.columns.clone()),
                            )
                            .when(index.unique, |this| {
                                this.child(div().text_color(muted).child("unique"))
                            })
                    }))
                })
                .when(!structure.foreign_keys.is_empty(), |this| {
                    this.child(section("link-2", "Foreign keys")).children(structure.foreign_keys.iter().map(
                        |key| {
                            row()
                                .font_family(mono.clone())
                                .child(div().w(relative(0.4)).truncate().child(key.columns.clone()))
                                .child(icon("arrow-right").size_3().flex_none().text_color(muted))
                                .child(
                                    div().flex_1().min_w_0().truncate().child(key.references.clone()),
                                )
                        },
                    ))
                })
                .when_some(structure.ddl.clone(), |this, ddl| {
                    let copied = ddl.clone();
                    this.child(
                        h_flex().child(section("code", "Definition")).child(div().flex_1()).child(
                            Button::new("copy-ddl")
                                .ghost()
                                .xsmall()
                                .icon(icon("copy"))
                                .label("Copy")
                                .on_click(move |_, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(copied.clone()))
                                }),
                        ),
                    )
                    .child(
                        div()
                            .p_3()
                            .rounded(theme.radius)
                            .border_1()
                            .border_color(theme.border)
                            .bg(theme.sidebar)
                            .font_family(mono.clone())
                            .text_size(em(12.))
                            .child(ddl),
                    )
                }),
        };
        div().id("structure").size_full().overflow_y_scroll().child(content)
    }

    fn render_status(&self, cx: &App) -> impl IntoElement {
        let theme = cx.theme();
        let pages = match &self.next {
            Some(next) => next,
            None => &self.grid.read(cx).source,
        };
        let count = match (pages.exact, pages.base()) {
            (Some(1), _) => "1 row".to_string(),
            (Some(n), _) => format!("{} rows", thousands(n)),
            (None, 0) if self.error.is_some() => String::new(),
            (None, 0) => "Counting…".to_string(),
            (None, n) => format!("~{} rows", thousands(n)),
        };
        let grid = self.grid.read(cx);
        let selection = grid.selection().map(|s| {
            (s.rows(), s.cols().filter(|col| !grid.is_hidden(*col)).count())
        });
        let selection = selection.filter(|(r, cols)| (r.end - r.start) * *cols as u64 > 1);
        h_flex()
            .h(em(26.))
            .flex_none()
            .px_3()
            .gap_4()
            .border_t_1()
            .border_color(theme.border)
            .text_xs()
            .text_color(theme.muted_foreground)
            .when(!count.is_empty(), |this| this.child(icon_text("rows-3", count)))
            .when(self.mode == Mode::Data, |this| {
                this.children(selection.map(|(rows, cols)| {
                    let text = format!("{} × {} selected", thousands(rows.end - rows.start), cols);
                    icon_text("square-dashed", text)
                }))
            })
            .children(self.saved.map(|count| {
                let label = match count {
                    1 => "Saved 1 change".to_string(),
                    _ => format!("Saved {} changes", thousands(count as u64)),
                };
                let unseen = self.saved_unseen.then_some("New rows only show up if they match the filter");
                h_flex()
                    .gap_1()
                    .text_color(theme.green)
                    .child(icon("check").size_3())
                    .child(label)
                    .children(unseen.map(|note| {
                        div().pl_2().text_color(theme.muted_foreground).child(note)
                    }))
            }))
            .child(div().flex_1())
            .when(sql::read_only(self.db.engine(), &self.table).is_some(), |this| {
                let is_view = self.table.kind == TableKind::View;
                this.child(icon_text("lock", if is_view { "View, read-only" } else { "Read-only" }))
            })
            .children(self.elapsed.map(|elapsed| {
                icon_text("timer", format!("Fetched in {}", duration(elapsed)))
            }))
    }
}

fn keys(table: &Table) -> Vec<bool> {
    table.columns.iter().map(|column| column.primary.is_some()).collect()
}

/// What [`Edits::counts`] found, in words.
fn changes_label([added, deleted, changed]: [usize; 3]) -> String {
    let count = |n: usize, one: &str, more: &str| match n {
        0 => None,
        1 => Some(format!("1 {one}")),
        _ => Some(format!("{} {more}", thousands(n as u64))),
    };
    let parts = [
        count(added, "new row", "new rows"),
        count(deleted, "row to delete", "rows to delete"),
        count(changed, "changed cell", "changed cells"),
    ];
    let parts: Vec<_> = parts.into_iter().flatten().collect();
    format!("Not saved yet: {}", parts.join(", "))
}

/// Whether a page has fewer rows than it should.
fn is_short(page: u64, rows: u64, total: u64) -> bool {
    rows < total.saturating_sub(page * PAGE).min(PAGE)
}

/// Changes the pages of a grid. New rows are the last ones, so they move when
/// the number of the others changes.
fn change_rows<T>(grid: &mut Grid<Pages>, change: impl FnOnce(&mut Pages) -> T) -> T {
    let (from, has_new) = (grid.source.first_added(), !grid.source.edits.added.is_empty());
    let result = change(&mut grid.source);
    if has_new {
        grid.shift(from, grid.source.first_added());
    }
    result
}

/// Shows how to write a condition, with a column of this table.
fn filter_hint(db: &Database, table: &Table) -> String {
    // The hint has a single line.
    let mut columns = table.columns.iter().filter(|c| !c.name.contains(char::is_control));
    let first = columns.clone().next();
    match (columns.find(|c| c.kind.is_numeric()), first) {
        (Some(column), _) => {
            format!("Search, or a condition: {} > 100", sql::readable(db.engine(), &column.name))
        }
        (None, Some(column)) => {
            format!("Search, or a condition: {} = 'x'", sql::readable(db.engine(), &column.name))
        }
        (None, None) => "Search".into(),
    }
}

/// For [`Grid::nullable`].
fn nullable(db: &Database, table: &Table) -> Option<Vec<bool>> {
    sql::read_only(db.engine(), table)
        .is_none()
        .then(|| table.columns.iter().map(|c| c.nullable).collect())
}

fn metas(table: &Table) -> Vec<ColumnMeta> {
    table
        .columns
        .iter()
        .map(|c| ColumnMeta {
            name: c.name.clone(),
            type_name: c.type_name.clone(),
            kind: c.kind,
        })
        .collect()
}

pub fn notify_copied(result: &Result<String, String>, window: &mut Window, cx: &mut App) {
    struct Copied;
    let note = match result {
        Ok(message) => Notification::success(message.clone()),
        Err(message) => Notification::warning(message.clone()),
    };
    window.push_notification(note.id::<Copied>(), cx);
}

/// A file name for the rows of a table, which can have any name.
fn export_name(table: &str, format: &str) -> String {
    let odd = |c: char| c.is_control() || r#"/\:*?"<>|"#.contains(c);
    let clean: String = table.chars().map(|c| if odd(c) { '_' } else { c }).collect();
    // File systems allow 255 bytes.
    let end = clean.char_indices().map(|(ix, c)| ix + c.len_utf8()).take_while(|end| *end <= 200);
    format!("{}.{format}", &clean[..end.last().unwrap_or(0)])
}

/// `name` in `directory`, numbered when that file exists already.
fn unused_path(directory: &Path, name: &str) -> PathBuf {
    let (stem, extension) = name.rsplit_once('.').unwrap_or((name, "csv"));
    let numbered = (2..).map(|n| directory.join(format!("{stem} ({n}).{extension}")));
    std::iter::once(directory.join(name))
        .chain(numbered)
        .find(|path| !path.exists() && !export::unfinished(path, 1).exists())
        .unwrap()
}

/// Asks for a file name, writes the rows there and reports the outcome.
pub fn save_export<V: 'static>(
    rows: export::Rows,
    name: String,
    cancel: CancellationToken,
    window: &mut Window,
    cx: &mut Context<V>,
    finished: impl FnOnce(&mut V, &mut Context<V>) + 'static,
) {
    let home = std::env::home_dir().unwrap_or_default();
    let downloads = home.join("Downloads");
    let directory = if downloads.is_dir() { downloads } else { home };
    let prompt = cx.prompt_for_new_path(&directory, Some(&name));
    cx.spawn_in(window, async move |this, cx| {
        let path = match prompt.await {
            Ok(Ok(Some(path))) => Some(path),
            // Some Linux desktops have no file dialog service.
            Ok(Err(_)) => Some(unused_path(&directory, &name)),
            _ => None,
        };
        let outcome = match path {
            None => None,
            Some(path) => {
                let shown = path.display().to_string();
                let format = name.rsplit_once('.').map_or("csv", |(_, format)| format).to_string();
                let write = async move { export::write(rows, path, &format, cancel).await };
                let result = db::spawn(write).await;
                Some(result.map(|count| (count, shown)))
            }
        };
        this.update(cx, |this, cx| finished(this, cx)).ok();
        // Also when the tab was closed in the meantime.
        cx.update(|window, cx| {
            let note = match outcome {
                Some(Ok((count, path))) => {
                    Notification::success(match count {
                        1 => format!("Exported 1 row to {path}"),
                        _ => format!("Exported {} rows to {path}", thousands(count)),
                    })
                }
                Some(Err(error)) if error == db::CANCELLED => {
                    Notification::info("Export cancelled")
                }
                Some(Err(error)) => Notification::error(error).title("Export failed"),
                None => return,
            };
            window.push_notification(note, cx);
        })
        .ok();
    })
    .detach();
}

impl Render for TableView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = self.next.is_some() && self.error.is_none()
            || self.waiting.is_some()
            || self.deleting.is_some();
        v_flex()
            .size_full()
            .child(self.render_toolbar(cx))
            .when(self.mode == Mode::Data && !self.filters.is_empty(), |this| {
                this.child(self.render_filters(cx))
            })
            .when_some(self.error.clone(), |this, error| {
                this.child(
                    h_flex().flex_none().p_2().gap_2().child(error_box(error, cx).flex_1()).child(
                        Button::new("retry")
                            .outline()
                            .small()
                            .label("Try again")
                            .disabled(!self.in_flight.is_empty())
                            .on_click(cx.listener(|this, _, _, cx| this.reload(None, true, cx))),
                    ),
                )
            })
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .child(match self.mode {
                        Mode::Data => self.render_data(cx).into_any_element(),
                        Mode::Structure => self.render_structure(cx).into_any_element(),
                    })
                    .child(div().absolute().top_0().left_0().w_full().child(progress_line(busy, cx))),
            )
            .children(self.render_changes(cx))
            .child(self.render_status(cx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::prelude::v1::test;

    fn chunk(rows: u64) -> Chunk {
        let mut chunk = Chunk::new(1);
        for row in 0..rows {
            chunk.push(&row.to_string());
            chunk.end_row();
        }
        chunk
    }

    #[test]
    fn a_short_page_reveals_the_row_count() {
        let mut pages = Pages::new(None, None);
        pages.insert(0, chunk(PAGE), 0);
        assert_eq!(pages.rows(), PAGE + 1);
        assert_eq!(pages.cell(PAGE, 0), Cell::Loading);
        pages.insert(1, chunk(50), 0);
        assert_eq!(pages.rows(), PAGE + 50);
        assert_eq!(pages.cell(PAGE + 49, 0), Cell::Text("49"));

        assert!(!is_short(0, PAGE, 250) && !is_short(1, 50, 250) && !is_short(2, 0, 250));
        assert!(is_short(0, 199, 250) && is_short(1, 49, 250) && is_short(1, 0, 201));

        // An empty page past a wrong estimate says nothing about the end.
        let mut pages = Pages::new(None, Some(10_000));
        pages.insert(20, chunk(0), 20);
        assert_eq!(pages.exact, None);
        let mut pages = Pages::new(None, None);
        pages.insert(0, chunk(0), 0);
        assert_eq!(pages.exact, Some(0));
    }

    #[test]
    fn export_names_are_file_names() {
        assert_eq!(export_name("../a\\b\n\"c\".d", "csv"), ".._a_b__c_.d.csv");
        assert_eq!(export_name(&"é".repeat(300), "json"), format!("{}.json", "é".repeat(100)));
    }

    #[test]
    fn large_pages_are_dropped() {
        let mut large = Chunk::new(1);
        large.push(&"x".repeat(MAX_BYTES / 10));
        large.end_row();
        let mut pages = Pages::new(Some(PAGE * 100), None);
        for page in 0..20 {
            pages.insert(page, large.clone(), 15);
        }
        pages.trim(15);
        let mut kept: Vec<_> = pages.pages.keys().copied().collect();
        kept.sort();
        assert_eq!(kept, (11..20).collect::<Vec<_>>());
    }

    #[test]
    fn changes_stay_with_their_row() {
        let rows = |ids: &[&str]| {
            let mut chunk = Chunk::new(2);
            for id in ids {
                chunk.push(id);
                chunk.push_null();
                chunk.end_row();
            }
            chunk
        };
        let mut pages = Pages::new(None, None);
        pages.edits.identity = Identity::Key(vec![0]);
        pages.edits.width = 2;
        pages.insert(0, rows(&["a", "b"]), 0);
        pages.stage(1, 1, Some("new".into()));
        assert_eq!(pages.cell(1, 1), Cell::Text("new"));
        assert_eq!((pages.stored(1, 1), pages.is_edited(0, 1)), (None, false));
        // Another order.
        let mut next = Pages::new(None, None);
        next.edits = std::mem::take(&mut pages.edits);
        next.edits.loaded_again();
        next.insert(0, rows(&["c", "x", "b"]), 0);
        assert!(next.is_edited(2, 1) && !next.is_edited(1, 1));
        // The old value takes it back.
        next.stage(2, 1, None);
        assert_eq!(next.edits.count(), 0);
        assert!(next.edits.places.is_empty());
        next.stage(2, 1, Some("5 ".into()));
        let key = vec![Some("b".to_string())];
        next.settle(&key, Some(vec![Some("b".into()), Some("5".into())]));
        assert_eq!((next.edits.count(), next.stored(2, 1)), (0, Some("5")));
        assert_eq!(next.cell(1, 1), Cell::Null);
    }

    #[test]
    fn a_page_can_come_back_with_other_rows() {
        let rows = |ids: &[&str]| {
            let mut chunk = Chunk::new(1);
            for id in ids {
                chunk.push(id);
                chunk.end_row();
            }
            chunk
        };
        let mut pages = Pages::new(Some(3), None);
        pages.edits.identity = Identity::Key(vec![0]);
        pages.edits.width = 1;
        pages.insert(0, rows(&["a", "b", "c"]), 0);
        pages.stage(1, 0, Some("x".into()));
        assert_eq!(pages.delete(2..3, true), Ok(()));
        // It was dropped to save memory, and someone deleted the first row.
        pages.pages.remove(&0);
        pages.insert(0, rows(&["b", "c", "d"]), 0);
        assert_eq!([0, 1, 2].map(|row| pages.is_edited(row, 0)), [true, false, false]);
        let deleted = [0, 1, 2].map(|row| pages.state(row) == RowState::Deleted);
        assert_eq!(deleted, [false, true, false]);
    }

    #[test]
    fn new_rows_follow_the_others() {
        let mut pages = Pages::new(None, None);
        pages.edits.identity = Identity::Key(vec![0]);
        pages.edits.width = 1;
        pages.edits.unset = vec!["auto".into()];
        pages.insert(0, chunk(3), 0);
        pages.edits.added = vec![NewRow::new(), [(0, None)].into()];
        assert_eq!((pages.rows(), pages.base()), (5, 3));
        assert_eq!((pages.cell(3, 0), pages.cell(4, 0)), (Cell::Unset("auto"), Cell::Null));
        assert_eq!((pages.state(2), pages.state(3)), (RowState::Stored, RowState::New));
        pages.stage(3, 0, Some("7".into()));
        assert!(pages.is_edited(3, 0));
        pages.revert(3, 0);
        assert!(!pages.is_edited(3, 0));

        // Marks stored rows, but simply drops new ones.
        pages.stage(1, 0, Some("9".into()));
        assert_eq!(pages.delete(1..4, true), Ok(()));
        assert_eq!(pages.edits.counts(), [1, 2, 0]);
        assert_eq!((pages.state(0), pages.state(1)), (RowState::Stored, RowState::Deleted));
        assert_eq!(pages.cell(3, 0), Cell::Null);
        // The change is still there after that is taken back.
        assert_eq!(pages.delete(0..2, false), Ok(()));
        assert_eq!(pages.edits.counts(), [1, 1, 1]);
        assert_eq!(pages.cell(1, 0), Cell::Text("9"));
        // Once saved, they stay the same until the rows are loaded again.
        pages.settle(&vec![Some("2".to_string())], None);
        let edits = &mut pages.edits;
        edits.landed.append(&mut edits.added);
        assert_eq!((pages.state(2), pages.state(3)), (RowState::Deleted, RowState::Stored));
        assert_eq!((pages.rows(), pages.edits.counts()), (4, [0, 0, 1]));
        assert_eq!(pages.delete(2..3, true), Ok(()));
        assert_eq!(pages.edits.counts(), [0, 0, 1]);

        let mut pages = Pages::new(Some(1000), None);
        pages.insert(0, chunk(PAGE), 0);
        assert_eq!(pages.delete(0..PAGE + 1, true), Err(()));
        assert_eq!(pages.edits.count(), 0);
        assert_eq!(changes_label([1, 2, 0]), "Not saved yet: 1 new row, 2 rows to delete");
    }

    #[test]
    fn ticks_stay_with_their_row() {
        let mut pages = Pages::new(Some(5), None);
        pages.edits.identity = Identity::Key(vec![0]);
        pages.edits.width = 1;
        pages.insert(0, chunk(5), 0);
        pages.tick(1..3, true);
        assert_eq!((pages.ticked(), pages.tick_count()), (Ticked::Some, 2));
        // The same rows in another order.
        let mut turned = chunk(5);
        turned.reverse();
        pages.pages.clear();
        pages.edits.loaded_again();
        pages.insert(0, turned, 0);
        let ticked = |pages: &Pages| -> Vec<u64> {
            (0..pages.rows()).filter(|row| pages.is_ticked(*row)).collect()
        };
        assert_eq!(ticked(&pages), [2, 3]);
        pages.delete_ticked(true);
        assert_eq!((pages.ticked(), pages.edits.counts()), (Ticked::None, [0, 2, 0]));
        assert_eq!((pages.state(1), pages.state(2)), (RowState::Stored, RowState::Deleted));
        pages.tick(2..4, true);
        assert!(pages.ticked_are_deleted());
        pages.delete_ticked(false);
        assert_eq!(pages.edits.count(), 0);

        // All but one, and a new row that came later.
        pages.edits.add(vec![NewRow::new()]);
        pages.tick_all();
        assert_eq!((pages.ticked(), pages.tick_count()), (Ticked::All, 6));
        pages.edits.add(vec![NewRow::new()]);
        pages.tick(0..1, false);
        assert_eq!(ticked(&pages), [1, 2, 3, 4, 5]);
        assert_eq!((pages.ticked(), pages.tick_count()), (Ticked::Some, 5));
        // A new row above goes.
        assert_eq!(pages.delete(5..6, true), Ok(()));
        assert_eq!(ticked(&pages), [1, 2, 3, 4]);
        pages.delete_ticked(true);
        assert_eq!(pages.edits.counts(), [1, 4, 0]);
        assert_eq!(pages.state(0), RowState::Stored);
        pages.edits.clear();
        // One by one can become all, and the other way round.
        pages.tick(0..5, true);
        assert_eq!(pages.ticked(), Ticked::All);
        pages.tick_all();
        assert_eq!(pages.ticked(), Ticked::None);
        pages.tick_all();
        pages.tick(0..5, false);
        assert!(!pages.edits.ticks.all);

        let mut pages = Pages::new(Some(1000), None);
        pages.insert(1, chunk(PAGE), 0);
        assert_eq!(pages.missing(0..u64::MAX).collect::<Vec<_>>(), [0, 2, 3, 4]);
        assert_eq!(pages.missing(PAGE..PAGE + 5).count(), 0);
        pages.tick_all();
        assert!(pages.is_ticked(999));
    }

    #[test]
    fn keeps_pages_close_to_the_viewport() {
        let mut pages = Pages::new(Some(1 << 40), None);
        for page in 0..=MAX_PAGES as u64 {
            pages.insert(page, chunk(1), page);
        }
        assert_eq!(pages.pages.len(), MAX_PAGES);
        assert!(!pages.pages.contains_key(&0));
        assert_eq!(pages.anchor(3).unwrap().row, 3 * PAGE);
    }
}
