//! The data grid.
//!
//! Rows are painted straight to the scene instead of being built from
//! elements, and the scroll position is an `f64`. GPUI's pixels are `f32`,
//! which cannot address single rows any more after a few hundred thousand.

use super::{column_icon, em, export, icon, thousands, zoom};
use crate::db::{ColumnMeta, Kind, Table, config::Position, rows::{is_abbreviated, pretty_json}};
use gpui_kit::component::{
    ActiveTheme as _, Icon, IconName, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{
        Enter, Escape, IndentInline, Input, InputEvent, InputState, OutdentInline, Textarea,
        TextareaState,
    },
    menu::{ContextMenuExt as _, PopupMenu, PopupMenuItem},
    tooltip::Tooltip,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use std::{collections::HashMap, ops::Range, rc::Rc, sync::Arc, time::Instant};

actions!(grid, [NextCell, PreviousCell]);

const HEADER_HEIGHT: f32 = 34.;
pub const ROW_HEIGHT: f32 = 27.;
const FONT_SIZE: f32 = 12.5;
const CELL_PADDING: f32 = 10.;
const SCROLLBAR: f32 = 12.;
const MIN_THUMB: f32 = 36.;
const MIN_COLUMN: f32 = 48.;
const MAX_AUTO_COLUMN: f32 = 380.;
const RESIZE_REACH: f32 = 5.;
/// Longer cell text is cut before it reaches the text shaper.
const MAX_CELL_CHARS: usize = 400;
/// The icon of a column and the space behind it.
const HEADER_ICON: f32 = 13.;
const ICON_GAP: f32 = 6.;
/// Longer text is edited in a box with several lines.
const MAX_INLINE_CHARS: usize = 100;
/// Height of a value in the list of choices.
const CHOICE: f32 = 28.;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Cell<'a> {
    /// Still on its way from the server.
    Loading,
    /// The row does not exist.
    Missing,
    Null,
    /// A field of a new row that was not filled in, with what it will get.
    Unset(&'a str),
    Text(&'a str),
}

/// What is about to happen to a row.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RowState {
    Stored,
    New,
    Deleted,
}

/// How many rows have a tick in the box in front of them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Ticked {
    None,
    Some,
    All,
}

/// Where a grid gets its cells from. Called while painting, so it has to
/// answer from memory.
pub trait Source: 'static {
    fn rows(&self) -> u64;
    fn cell(&self, row: u64, col: usize) -> Cell<'_>;
    /// Whether the cell shows a new value that is not saved yet.
    fn is_edited(&self, _row: u64, _col: usize) -> bool {
        false
    }
    fn state(&self, _row: u64) -> RowState {
        RowState::Stored
    }
    fn is_ticked(&self, _row: u64) -> bool {
        false
    }
    fn ticked(&self) -> Ticked {
        Ticked::None
    }
    fn tick_count(&self) -> u64 {
        0
    }
}

/// A way from a row to those that belong to it in another table.
#[derive(Clone, Debug)]
pub struct Jump {
    /// The columns whose values are looked up.
    pub cols: Vec<usize>,
    pub table: Arc<Table>,
    /// The columns of the other table that have the same values.
    pub columns: Vec<String>,
    /// The other table refers to this one.
    pub incoming: bool,
    /// The other table, and what tells it from the other ways.
    pub label: String,
}

#[derive(Clone, Debug)]
pub enum GridEvent {
    /// Other rows became visible.
    Visible,
    /// The header of a column was clicked.
    Sort(usize),
    /// Set the sort order of a column.
    SortBy { col: usize, descending: bool },
    Selected,
    /// The row was opened with Space, or a cell that can't be edited with a
    /// double click or Enter.
    Open,
    /// The user wants to change this cell.
    Edit(u64, usize),
    /// A cell got a new value. With `retry` the user is still at it, and can
    /// correct a value that is not accepted.
    Edited { row: u64, col: usize, value: Option<String>, retry: bool },
    /// Show the rows in another table that belong to this one, by the position
    /// in [`Grid::jumps`].
    Follow { row: u64, jump: usize },
    /// Take back the unsaved change of a cell.
    Revert(u64, usize),
    AddRow,
    /// Add copies of the selected rows.
    Duplicate,
    /// Delete the selected or the ticked rows, or keep them after all.
    Delete { delete: bool, ticked: bool },
    /// The box in front of a row was clicked. With `range` everything since
    /// the last one gets a tick as well.
    Tick { row: u64, range: bool },
    /// Tick all rows, or none when they all are ticked.
    TickAll,
    /// Stop picking rows, and forget the ticks.
    StopPicking,
    /// Show only rows with this value, or without it.
    Filter { col: usize, value: Option<String>, exclude: bool },
    /// Start a condition on this column.
    Condition(usize),
    Copied(Result<String, String>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selection {
    anchor: (u64, usize),
    head: (u64, usize),
}

impl Selection {
    pub fn rows(&self) -> Range<u64> {
        self.anchor.0.min(self.head.0)..self.anchor.0.max(self.head.0) + 1
    }

    pub fn cols(&self) -> Range<usize> {
        self.anchor.1.min(self.head.1)..self.anchor.1.max(self.head.1) + 1
    }

    pub fn head(&self) -> (u64, usize) {
        self.head
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Hit {
    Header(usize),
    Resize(usize),
    Cell(u64, usize),
    /// The arrow in a cell that refers to another table.
    Jump(u64, usize),
    Gutter(u64),
    /// The box in front of a row.
    Tick(u64),
    TickAll,
    VerticalBar,
    HorizontalBar,
    Nothing,
}

#[derive(Clone, Copy, Debug)]
enum Drag {
    Select,
    Resize { col: usize, start_x: f32, start_width: f32 },
    /// Distance between the pointer and the start of the thumb.
    VerticalBar(f32),
    HorizontalBar(f32),
}

/// How a cell is being edited.
enum Field {
    Line(Entity<InputState>),
    /// Text with line breaks, or a lot of it.
    Lines(Entity<TextareaState>),
    /// One of the values that are allowed, where `None` is NULL.
    Choice { items: Vec<Option<String>>, picked: usize, scroll: ScrollHandle },
}

struct Editor {
    row: u64,
    col: usize,
    field: Field,
    /// The text at the start. Nothing changes as long as it is the same.
    before: String,
    _subscription: Option<Subscription>,
}

pub struct Grid<S: Source> {
    pub source: S,
    /// Set when cells can be edited: for each column whether it can be NULL.
    pub nullable: Option<Vec<bool>>,
    /// Columns of the primary key, which get their own icon.
    pub keys: Vec<bool>,
    editor: Option<Editor>,
    columns: Rc<[ColumnMeta]>,
    widths: Vec<f32>,
    /// Columns that are left out, by their position in `columns`.
    hidden: Vec<bool>,
    /// Columns whose long values were folded or unfolded by hand in the row details.
    /// By name, so that it stays for other rows and when the columns are loaded again.
    folded: HashMap<String, bool>,
    sort: Option<(usize, bool)>,
    /// Offers "filter by this value" and hiding columns in the context menu.
    pub filterable: bool,
    pub jumps: Vec<Jump>,
    /// Rows are being picked: each has a box in front of it.
    pub picking: bool,
    /// Goes up when other rows take the places of those shown.
    pub generation: usize,
    scroll_x: f32,
    scroll_y: f64,
    target_y: f64,
    last_frame: Option<Instant>,
    selection: Option<Selection>,
    hover: Hit,
    drag: Option<Drag>,
    bounds: Bounds<Pixels>,
    /// The text size, where 1 is normal.
    zoom: f32,
    char_width: f32,
    visible: Range<u64>,
    focus: FocusHandle,
}

impl<S: Source> EventEmitter<GridEvent> for Grid<S> {}

impl<S: Source> Focusable for Grid<S> {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

fn f(pixels: Pixels) -> f32 {
    f32::from(pixels)
}

fn rect(x: f32, y: f32, w: f32, h: f32) -> Bounds<Pixels> {
    Bounds::new(point(px(x), px(y)), size(px(w), px(h)))
}

/// Makes a value fit on one line of at most `max` characters.
fn one_line(text: &str, max: usize) -> SharedString {
    let max = max.clamp(1, MAX_CELL_CHARS);
    if text.len() <= max && !text.bytes().any(|b| b < 0x20) {
        return SharedString::new(text);
    }
    let mut out = String::with_capacity(text.len().min(max * 4) + 4);
    for (ix, c) in text.chars().enumerate() {
        if ix == max {
            out.pop();
            out.push('…');
            break;
        }
        out.push(match c {
            '\n' => '↵',
            c if c.is_control() => ' ',
            c => c,
        });
    }
    out.into()
}

impl<S: Source> Grid<S> {
    pub fn new(source: S, columns: Vec<ColumnMeta>, cx: &mut Context<Self>) -> Self {
        let mut this = Self {
            source,
            nullable: None,
            keys: Vec::new(),
            editor: None,
            columns: Rc::from([]),
            widths: Vec::new(),
            hidden: Vec::new(),
            folded: HashMap::new(),
            sort: None,
            filterable: false,
            picking: false,
            generation: 0,
            jumps: Vec::new(),
            scroll_x: 0.,
            scroll_y: 0.,
            target_y: 0.,
            last_frame: None,
            selection: None,
            hover: Hit::Nothing,
            drag: None,
            bounds: Bounds::default(),
            zoom: zoom(cx),
            char_width: 7.5 * zoom(cx),
            visible: 0..0,
            focus: cx.focus_handle(),
        };
        this.set_columns(columns);
        this
    }

    /// Columns that were hidden before stay hidden.
    pub fn set_columns(&mut self, columns: Vec<ColumnMeta>) {
        let was_hidden = |name: &str| {
            self.columns.iter().zip(&self.hidden).any(|(c, hidden)| *hidden && c.name == name)
        };
        self.hidden = columns.iter().map(|c| was_hidden(&c.name)).collect();
        self.columns = columns.into();
        self.widths = (0..self.columns.len()).map(|col| self.header_width(col)).collect();
        self.selection = None;
        self.editor = None;
        self.scroll_x = 0.;
    }

    pub fn columns(&self) -> &Rc<[ColumnMeta]> {
        &self.columns
    }

    /// Positions of the columns that are not hidden.
    pub fn shown(&self) -> impl Iterator<Item = usize> + '_ {
        (0..self.columns.len()).filter(|col| !self.hidden[*col])
    }

    pub fn is_hidden(&self, col: usize) -> bool {
        self.hidden[col]
    }

    /// Whether the row details were told to fold the column, or not to.
    pub fn folded(&self, col: usize) -> Option<bool> {
        self.folded.get(&*self.columns[col].name).copied()
    }

    pub fn fold(&mut self, col: usize, folded: bool, cx: &mut Context<Self>) {
        // The columns can be others by the time of the click.
        if let Some(column) = self.columns.get(col) {
            self.folded.insert(column.name.to_string(), folded);
            cx.notify();
        }
    }

    /// Decides for every column whether it is hidden.
    pub fn hide(&mut self, hidden: impl Fn(usize) -> bool, cx: &mut Context<Self>) {
        self.leave_editor(false, cx);
        self.hidden = (0..self.columns.len()).map(hidden).collect();
        // A selection has to start and end at cells that can be seen.
        if self.selection.is_some_and(|s| self.hidden[s.anchor.1] || self.hidden[s.head.1]) {
            self.selection = None;
        }
        self.hover = Hit::Nothing;
        cx.emit(GridEvent::Selected);
        cx.notify();
    }

    pub fn set_sort(&mut self, sort: Option<(usize, bool)>) {
        self.sort = sort;
    }

    pub fn selection(&self) -> Option<Selection> {
        self.selection
    }

    pub fn clear_selection(&mut self) {
        self.selection = None;
    }

    /// What to go back to with [`Self::set_position`].
    pub fn position(&self) -> Position {
        let name = |col: usize| self.columns[col].name.clone();
        let mut x = 0.;
        let left = self.shown().find(|col| {
            x += self.widths[*col];
            x > self.scroll_x + 0.5
        });
        Position {
            top: (self.target_y / f64::from(self.row_height())).round() as u64,
            // Empty as long as nothing was scrolled.
            left: left.filter(|_| self.scroll_x > 0.).map(name).unwrap_or_default(),
            cell: self.selection.map(|s| (s.head.0, name(s.head.1))),
        }
    }

    /// Whether nothing was selected or scrolled yet.
    pub fn is_untouched(&self) -> bool {
        self.selection.is_none() && self.target_y == 0. && self.scroll_x == 0.
    }

    /// Goes back to where the user was. The rows have to be there.
    pub fn set_position(&mut self, position: &Position, cx: &mut Context<Self>) {
        let find = |name: &str| self.shown().find(|col| self.columns[*col].name == name);
        let cell = position.cell.as_ref().and_then(|(row, name)| Some((*row, find(name)?)));
        if let Some(left) = find(&position.left) {
            self.scroll_x = self.shown().take_while(|c| *c < left).map(|c| self.widths[c]).sum();
        }
        self.target_y = position.top as f64 * f64::from(self.row_height());
        self.scroll_y = self.target_y;
        if let Some(cell) = cell.filter(|(row, _)| *row < self.source.rows()) {
            self.select(cell, false, cx);
        }
        cx.notify();
    }

    pub fn scroll_to_top(&mut self) {
        self.scroll_y = 0.;
        self.target_y = 0.;
    }

    /// The rows that began at `from` begin at `to` now. Whatever belongs to
    /// one of them goes along.
    pub fn shift(&mut self, from: u64, to: u64) {
        if from == to {
            return;
        }
        let moved = |row: &mut u64| {
            if *row >= from {
                *row = *row - from + to;
            }
        };
        let distance = (to as f64 - from as f64) * f64::from(self.row_height());
        if let Some(selection) = &mut self.selection {
            if selection.head.0 >= from {
                self.scroll_y += distance;
                self.target_y += distance;
            }
            moved(&mut selection.anchor.0);
            moved(&mut selection.head.0);
        }
        if let Some(editor) = &mut self.editor {
            moved(&mut editor.row);
        }
    }

    /// Has to be called when there are fewer rows than before.
    pub fn trim_selection(&mut self, cx: &mut Context<Self>) {
        let rows = self.source.rows();
        if self.selection.is_some_and(|s| s.rows().end > rows) {
            self.selection = self.selection.filter(|_| rows > 0).map(|s| {
                let at = (rows - 1, s.head.1);
                Selection { anchor: at, head: at }
            });
            cx.emit(GridEvent::Selected);
            cx.notify();
        }
    }

    /// Selects one cell and scrolls to it.
    pub fn go_to(&mut self, row: u64, col: usize, cx: &mut Context<Self>) {
        self.select((row, col), false, cx);
        self.reveal((row, col));
        cx.notify();
    }

    /// Rows on screen, or about to be while a scroll animation runs.
    pub fn visible_rows(&self) -> Range<u64> {
        self.visible.clone()
    }

    // Column widths

    fn header_width(&self, col: usize) -> f32 {
        let column = &self.columns[col];
        let chars = column.name.chars().count() + column.type_name.chars().count().min(14) + 1;
        (chars as f32 * self.char_width + 2. * (CELL_PADDING * self.zoom) + (18. + HEADER_ICON + ICON_GAP) * self.zoom).clamp(MIN_COLUMN * self.zoom, MAX_AUTO_COLUMN * self.zoom)
    }

    fn fitted_width(&self, col: usize, rows: Range<u64>, max: f32) -> f32 {
        let longest = rows
            .map(|row| match self.source.cell(row, col) {
                Cell::Text(text) | Cell::Unset(text) => text.chars().take(MAX_CELL_CHARS).count(),
                Cell::Null => 4,
                _ => 0,
            })
            .max()
            .unwrap_or(0);
        let content = longest as f32 * self.char_width + 2. * (CELL_PADDING * self.zoom) + 2.;
        content.max(self.header_width(col)).clamp(MIN_COLUMN * self.zoom, max)
    }

    /// Sizes every column by its first rows, with some room because later
    /// values tend to be longer, such as higher numbers.
    pub fn fit_columns(&mut self) {
        let rows = 0..self.source.rows().min(100);
        let (room, max) = (4. * self.char_width, MAX_AUTO_COLUMN * self.zoom);
        self.widths = (0..self.columns.len())
            .map(|col| {
                let header = self.header_width(col);
                let fitted = self.fitted_width(col, rows.clone(), max);
                if fitted > header { (fitted + room).min(max) } else { header }
            })
            .collect();
    }

    // Geometry

    /// Whole pixels keep the lines between rows sharp.
    fn row_height(&self) -> f32 {
        (ROW_HEIGHT * self.zoom).round()
    }

    fn header_height(&self) -> f32 {
        (HEADER_HEIGHT * self.zoom).round()
    }

    /// Follows the text size. The same rows and columns stay in view.
    fn set_zoom(&mut self, zoom: f32) {
        if self.zoom == zoom {
            return;
        }
        let (row_height, ratio) = (self.row_height(), zoom / self.zoom);
        self.zoom = zoom;
        self.widths.iter_mut().for_each(|width| *width *= ratio);
        self.scroll_x *= ratio;
        let ratio = f64::from(self.row_height()) / f64::from(row_height);
        self.scroll_y *= ratio;
        self.target_y *= ratio;
    }

    fn gutter(&self) -> f32 {
        let digits = self.source.rows().max(1).ilog10() + 1;
        self.tick_width() + digits.max(3) as f32 * self.char_width + 20. * self.zoom
    }

    /// Whether rows are being picked, which takes rows that can be changed.
    fn is_picking(&self) -> bool {
        self.picking && self.nullable.is_some()
    }

    /// Room for the boxes in front of the rows.
    fn tick_width(&self) -> f32 {
        if self.is_picking() { 26. * self.zoom } else { 0. }
    }

    fn body(&self) -> Bounds<Pixels> {
        let gutter = self.gutter();
        rect(
            f(self.bounds.left()) + gutter,
            f(self.bounds.top()) + self.header_height(),
            (f(self.bounds.size.width) - gutter).max(0.),
            (f(self.bounds.size.height) - self.header_height()).max(0.),
        )
    }

    fn content_width(&self) -> f32 {
        self.shown().map(|col| self.widths[col]).sum::<f32>() + SCROLLBAR
    }

    fn content_height(&self) -> f64 {
        self.source.rows() as f64 * f64::from(self.row_height()) + f64::from(SCROLLBAR)
    }

    fn max_scroll(&self) -> (f32, f64) {
        let body = self.body();
        (
            (self.content_width() - f(body.size.width)).max(0.),
            (self.content_height() - f64::from(f(body.size.height))).max(0.),
        )
    }

    fn clamp_scroll(&mut self) {
        let (x, y) = self.max_scroll();
        self.scroll_x = self.scroll_x.clamp(0., x);
        self.scroll_y = self.scroll_y.clamp(0., y);
        self.target_y = self.target_y.clamp(0., y);
    }

    fn vertical_thumb(&self) -> Option<Bounds<Pixels>> {
        let (_, max) = self.max_scroll();
        if max <= 0. {
            return None;
        }
        let body = self.body();
        let track = f(body.size.height);
        let length = (track * (f64::from(track) / self.content_height()) as f32).max(MIN_THUMB);
        let y = (track - length) * (self.scroll_y / max) as f32;
        Some(rect(f(body.right()) - SCROLLBAR, f(body.top()) + y, SCROLLBAR, length))
    }

    fn horizontal_thumb(&self) -> Option<Bounds<Pixels>> {
        let (max, _) = self.max_scroll();
        if max <= 0. {
            return None;
        }
        let body = self.body();
        let track = f(body.size.width) - SCROLLBAR;
        let length = (track * track / self.content_width()).max(MIN_THUMB);
        let x = (track - length) * self.scroll_x / max;
        Some(rect(f(body.left()) + x, f(body.bottom()) - SCROLLBAR, length, SCROLLBAR))
    }

    fn hit(&self, position: Point<Pixels>) -> Hit {
        if !self.bounds.contains(&position) {
            return Hit::Nothing;
        }
        let body = self.body();
        let (x, y) = (f(position.x), f(position.y));
        let in_header = y < f(body.top());
        if !in_header {
            if self.vertical_thumb().is_some() && x >= f(body.right()) - SCROLLBAR {
                return Hit::VerticalBar;
            }
            if self.horizontal_thumb().is_some()
                && y >= f(body.bottom()) - SCROLLBAR
                && x >= f(body.left())
            {
                return Hit::HorizontalBar;
            }
        }
        let row = ((self.scroll_y + f64::from(y - f(body.top()))) / f64::from(self.row_height())) as u64;
        if x < f(body.left()) {
            let in_box = x < f(self.bounds.left()) + self.tick_width();
            return match in_header {
                true if in_box && self.source.rows() > 0 => Hit::TickAll,
                false if row < self.source.rows() => {
                    if in_box { Hit::Tick(row) } else { Hit::Gutter(row) }
                }
                _ => Hit::Nothing,
            };
        }
        let mut edge = f(body.left()) - self.scroll_x;
        for col in self.shown() {
            edge += self.widths[col];
            if in_header && (x - edge).abs() <= RESIZE_REACH {
                return Hit::Resize(col);
            }
            if x < edge {
                return match in_header {
                    true => Hit::Header(col),
                    false if row < self.source.rows() => {
                        let arrow = self.arrow(row, col, edge - self.widths[col]);
                        match arrow.is_some_and(|area| area.contains(&position)) {
                            true => Hit::Jump(row, col),
                            false => Hit::Cell(row, col),
                        }
                    }
                    false => Hit::Nothing,
                };
            }
        }
        Hit::Nothing
    }

    // Related rows

    /// Whether the row has values to look for.
    pub fn can_follow(&self, row: u64, jump: &Jump) -> bool {
        jump.cols
            .iter()
            .all(|col| matches!(self.source.cell(row, *col), Cell::Text(text) if !is_abbreviated(text)))
    }

    /// Whether the column refers to another table.
    pub fn is_link(&self, col: usize) -> bool {
        self.jumps.iter().any(|jump| !jump.incoming && jump.cols.contains(&col))
    }

    /// Where a cell leads to.
    pub fn jump_from(&self, row: u64, col: usize) -> Option<usize> {
        let leads = |jump: &Jump| !jump.incoming && jump.cols.contains(&col);
        self.jumps.iter().position(|jump| leads(jump) && self.can_follow(row, jump))
    }

    /// The button in a cell that starts at `x`, opposite to the text.
    fn arrow(&self, row: u64, col: usize, x: f32) -> Option<Bounds<Pixels>> {
        self.jump_from(row, col)?;
        let side = 20. * self.zoom;
        let y = f(self.body().top())
            + (row as f64 * f64::from(self.row_height()) - self.scroll_y).round() as f32;
        let gap = 3. * self.zoom;
        let x = match self.columns[col].kind.is_numeric() {
            true => x + gap,
            false => x + self.widths[col] - side - gap,
        };
        Some(rect(x.round(), (y + (self.row_height() - 1. - side) / 2.).round(), side, side))
    }

    fn follow(&mut self, (row, col): (u64, usize), cx: &mut Context<Self>) {
        if let Some(jump) = self.jump_from(row, col) {
            cx.emit(GridEvent::Follow { row, jump });
        }
    }

    // Input

    fn select(&mut self, head: (u64, usize), extend: bool, cx: &mut Context<Self>) {
        let anchor = match self.selection {
            Some(selection) if extend => selection.anchor,
            _ => head,
        };
        let selection = Some(Selection { anchor, head });
        if self.selection != selection {
            self.selection = selection;
            cx.emit(GridEvent::Selected);
            cx.notify();
        }
    }

    /// The first and the last column shown.
    fn ends(&self) -> Option<(usize, usize)> {
        Some((self.shown().next()?, self.shown().last()?))
    }

    fn select_row(&mut self, row: u64, extend: bool, cx: &mut Context<Self>) {
        let anchor = match self.selection {
            Some(selection) if extend => selection.anchor.0,
            _ => row,
        };
        let Some((first, last)) = self.ends() else { return };
        self.selection = Some(Selection { anchor: (anchor, first), head: (row, last) });
        cx.emit(GridEvent::Selected);
        cx.notify();
    }

    fn mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.leave_editor(false, cx);
        self.focus.focus(window, cx);
        let extend = event.modifiers.shift;
        let (x, y) = (f(event.position.x), f(event.position.y));
        match self.hit(event.position) {
            Hit::Jump(row, col) => {
                self.select((row, col), false, cx);
                self.follow((row, col), cx);
            }
            Hit::Cell(row, col)
                if event.modifiers.secondary(cx) && self.jump_from(row, col).is_some() =>
            {
                self.select((row, col), false, cx);
                self.follow((row, col), cx);
            }
            Hit::Cell(row, col) => {
                self.select((row, col), extend, cx);
                if event.click_count == 2 {
                    self.open_cell(cx);
                } else {
                    self.drag = Some(Drag::Select);
                }
            }
            Hit::Tick(row) => cx.emit(GridEvent::Tick { row, range: extend }),
            // While rows are being picked, the number is as good as the box.
            Hit::Gutter(row) if self.is_picking() => {
                cx.emit(GridEvent::Tick { row, range: extend })
            }
            Hit::Gutter(row) => self.select_row(row, extend, cx),
            Hit::TickAll => cx.emit(GridEvent::TickAll),
            Hit::Header(col) => cx.emit(GridEvent::Sort(col)),
            Hit::Resize(col) if event.click_count == 2 => {
                let rows = self.visible.start.saturating_sub(200)..self.visible.end + 200;
                self.widths[col] = self.fitted_width(col, rows, 1600. * self.zoom);
            }
            Hit::Resize(col) => {
                self.drag =
                    Some(Drag::Resize { col, start_x: x, start_width: self.widths[col] });
            }
            Hit::VerticalBar => {
                let Some(thumb) = self.vertical_thumb() else { return };
                // A click on the track centers the thumb on the pointer.
                let grab = if thumb.contains(&event.position) {
                    y - f(thumb.top())
                } else {
                    f(thumb.size.height) / 2.
                };
                self.drag = Some(Drag::VerticalBar(grab));
                self.dragged(event.position, cx);
            }
            Hit::HorizontalBar => {
                let Some(thumb) = self.horizontal_thumb() else { return };
                let grab = if thumb.contains(&event.position) {
                    x - f(thumb.left())
                } else {
                    f(thumb.size.width) / 2.
                };
                self.drag = Some(Drag::HorizontalBar(grab));
                self.dragged(event.position, cx);
            }
            Hit::Nothing => {}
        }
        cx.notify();
    }

    fn dragged(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        let Some(drag) = self.drag else { return };
        let body = self.body();
        let (max_x, max_y) = self.max_scroll();
        let (x, y) = (f(position.x), f(position.y));
        match drag {
            Drag::Resize { col, start_x, start_width } => {
                self.widths[col] = (start_width + x - start_x).max(MIN_COLUMN * self.zoom);
            }
            Drag::VerticalBar(grab) => {
                let Some(thumb) = self.vertical_thumb() else { return };
                let track = f(body.size.height) - f(thumb.size.height);
                let ratio = ((y - grab - f(body.top())) / track.max(1.)).clamp(0., 1.);
                self.scroll_y = f64::from(ratio) * max_y;
                self.target_y = self.scroll_y;
            }
            Drag::HorizontalBar(grab) => {
                let Some(thumb) = self.horizontal_thumb() else { return };
                let track = f(body.size.width) - SCROLLBAR - f(thumb.size.width);
                let ratio = ((x - grab - f(body.left())) / track.max(1.)).clamp(0., 1.);
                self.scroll_x = ratio * max_x;
            }
            Drag::Select => {
                // Keep selecting while the pointer is outside, and scroll along.
                let rows = self.source.rows();
                let Some((_, mut col)) = self.ends().filter(|_| rows > 0) else { return };
                if y < f(body.top()) {
                    self.target_y -= f64::from(self.row_height());
                } else if y > f(body.bottom()) {
                    self.target_y += f64::from(self.row_height());
                }
                let offset = (self.scroll_y + f64::from(y - f(body.top()))).max(0.);
                let row = ((offset / f64::from(self.row_height())) as u64).min(rows - 1);
                let mut edge = f(body.left()) - self.scroll_x;
                for ix in self.shown() {
                    edge += self.widths[ix];
                    if x < edge {
                        col = ix;
                        break;
                    }
                }
                self.clamp_scroll();
                self.select((row, col), true, cx);
            }
        }
        cx.notify();
    }

    fn scrolled(&mut self, event: &ScrollEvent, cx: &mut Context<Self>) {
        self.leave_editor(false, cx);
        let precise = matches!(event.delta, ScrollDelta::Pixels(_));
        let mut delta = event.delta.pixel_delta(px(self.row_height()));
        if event.modifiers.shift && delta.x == px(0.) {
            delta = point(delta.y, px(0.));
        }
        self.scroll_x -= f(delta.x);
        self.target_y -= f64::from(f(delta.y));
        self.clamp_scroll();
        if precise {
            // Touchpads already deliver smooth motion.
            self.scroll_y = self.target_y;
        }
        self.hover = Hit::Nothing;
        cx.notify();
    }

    fn move_selection(&mut self, rows: i64, cols: isize, extend: bool, cx: &mut Context<Self>) {
        let count = self.source.rows();
        let shown: Vec<_> = self.shown().collect();
        if count == 0 || shown.is_empty() {
            return;
        }
        let head = match self.selection {
            Some(selection) => {
                let at = shown.partition_point(|col| *col < selection.head.1);
                (
                    selection.head.0.saturating_add_signed(rows).min(count - 1),
                    shown[at.saturating_add_signed(cols).min(shown.len() - 1)],
                )
            }
            // To an end of the table, or else to what can be seen.
            None if rows.unsigned_abs() >= count => {
                (if rows < 0 { 0 } else { count - 1 }, shown[0])
            }
            None => (self.visible.start.min(count - 1), shown[0]),
        };
        self.select(head, extend, cx);
        self.reveal(head);
        cx.notify();
    }

    fn reveal(&mut self, (row, col): (u64, usize)) {
        let body = self.body();
        let height = f64::from(f(body.size.height) - SCROLLBAR);
        let top = row as f64 * f64::from(self.row_height());
        if top < self.target_y {
            self.target_y = top;
        } else if top + f64::from(self.row_height()) > self.target_y + height {
            self.target_y = top + f64::from(self.row_height()) - height;
        }
        // Following a held-down key with an animation would lag behind it.
        self.scroll_y = self.target_y;
        let left = self.shown().take_while(|c| *c < col).map(|c| self.widths[c]).sum::<f32>();
        let width = f(body.size.width) - SCROLLBAR;
        if left < self.scroll_x {
            self.scroll_x = left;
        } else if left + self.widths[col] > self.scroll_x + width {
            self.scroll_x = (left + self.widths[col] - width).min(left);
        }
        self.clamp_scroll();
    }

    // Editing

    /// Starts to edit the current cell, or shows its row when that can't be.
    fn open_cell(&mut self, cx: &mut Context<Self>) {
        match self.selection {
            Some(Selection { head: (row, col), .. }) if self.nullable.is_some() => {
                cx.emit(GridEvent::Edit(row, col));
            }
            _ => cx.emit(GridEvent::Open),
        }
    }

    /// Opens a cell for editing. `value` is what it holds, and `text` what the
    /// user typed before, if that has to be corrected. `placeholder` shows as
    /// long as there is no text. With `choices` one of
    /// them is picked instead of typed.
    #[allow(clippy::too_many_arguments)]
    pub fn edit(
        &mut self,
        (row, col): (u64, usize),
        value: Option<String>,
        text: Option<String>,
        placeholder: SharedString,
        mut choices: Vec<Option<String>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.selection = Some(Selection { anchor: (row, col), head: (row, col) });
        self.reveal((row, col));
        cx.emit(GridEvent::Selected);
        cx.notify();
        let mut subscription = None;
        let before = value.clone().unwrap_or_default();
        let field = if choices.is_empty() {
            let text = text.unwrap_or_else(|| before.clone());
            // A single line can't hold control characters.
            if text.chars().count() > MAX_INLINE_CHARS || text.contains(char::is_control) {
                let (field, blur) = Self::lines(text, None, window, cx);
                subscription = Some(blur);
                field
            } else {
                let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
                input.update(cx, |input, cx| {
                    let end = text.len();
                    input.set_value(text, window, cx);
                    input.set_selected_range(0..end, cx);
                    input.focus(window, cx);
                });
                subscription = Some(cx.subscribe_in(&input, window, |this, input, event, window, cx| {
                    // Another program coming to the front leaves the focus here.
                    if matches!(event, InputEvent::Blur) && !input.focus_handle(cx).is_focused(window) {
                        this.leave_editor(false, cx);
                    }
                }));
                Field::Line(input)
            }
        } else {
            // Values from before the choices were limited.
            let picked = choices.iter().position(|c| *c == value).unwrap_or_else(|| {
                choices.insert(0, value);
                0
            });
            self.focus.focus(window, cx);
            let scroll = ScrollHandle::new();
            scroll.scroll_to_item(picked);
            Field::Choice { items: choices, picked, scroll }
        };
        self.editor = Some(Editor { row, col, field, before, _subscription: subscription });
    }

    fn lines(
        text: String,
        cursor: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (Field, Subscription) {
        let input = cx.new(|cx| TextareaState::new(window, cx));
        input.update(cx, |input, cx| {
            let cursor = cursor.unwrap_or(text.len());
            input.set_value(text, window, cx);
            input.set_selected_range(cursor..cursor, cx);
            input.focus(window, cx);
        });
        let blur = cx.subscribe_in(&input, window, |this, input, event, window, cx| {
            if matches!(event, InputEvent::Blur) && !input.focus_handle(cx).is_focused(window) {
                this.leave_editor(false, cx);
            }
        });
        (Field::Lines(input), blur)
    }

    /// Shift+Enter turns a single line into several.
    fn add_line(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = &self.editor else { return };
        let Field::Line(input) = &editor.field else { return };
        let input = input.read(cx);
        let (mut text, range) = (input.value().to_string(), input.selected_range());
        let cursor = range.start + 1;
        text.replace_range(range, "\n");
        let (field, blur) = Self::lines(text, Some(cursor), window, cx);
        if let Some(editor) = &mut self.editor {
            editor.field = field;
            editor._subscription = Some(blur);
        }
        cx.notify();
    }

    fn typed(editor: &Editor, cx: &App) -> Option<String> {
        match &editor.field {
            Field::Line(input) => Some(input.read(cx).value().to_string()),
            Field::Lines(input) => Some(input.read(cx).value().to_string()),
            Field::Choice { .. } => None,
        }
    }

    /// Whether text was typed that no event has told about yet.
    pub fn is_typing(&self, cx: &App) -> bool {
        self.editor
            .as_ref()
            .is_some_and(|editor| Self::typed(editor, cx).is_some_and(|text| text != editor.before))
    }

    /// Closes the editor and returns the cell with its new value, if it got one.
    pub fn take_edit(&mut self, cx: &mut Context<Self>) -> Option<(u64, usize, Option<String>)> {
        let editor = self.editor.take()?;
        cx.notify();
        let text = Self::typed(&editor, cx).filter(|text| *text != editor.before)?;
        // Only text can be empty. An empty number or date is none at all.
        let holds_text = matches!(self.columns[editor.col].kind, Kind::Text | Kind::Other);
        let value = Some(text).filter(|text| holds_text || !text.is_empty());
        Some((editor.row, editor.col, value))
    }

    /// Closes the editor and keeps what was typed.
    fn leave_editor(&mut self, retry: bool, cx: &mut Context<Self>) {
        if let Some((row, col, value)) = self.take_edit(cx) {
            cx.emit(GridEvent::Edited { row, col, value, retry });
        }
    }

    pub fn cancel_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.editor.take().is_some() {
            self.focus.focus(window, cx);
            cx.notify();
        }
    }

    /// Keeps what was typed and goes on with the grid, or the cell `step`
    /// columns further.
    fn accept_edit(&mut self, step: isize, window: &mut Window, cx: &mut Context<Self>) {
        self.leave_editor(true, cx);
        self.focus.focus(window, cx);
        if step != 0 {
            let before = self.selection;
            self.move_selection(0, step, false, cx);
            if self.selection != before {
                self.open_cell(cx);
            }
        }
    }

    fn choose(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(editor) = self.editor.take() else { return };
        let Field::Choice { mut items, .. } = editor.field else { return };
        let value = items.swap_remove(ix);
        cx.emit(GridEvent::Edited { row: editor.row, col: editor.col, value, retry: true });
        cx.notify();
    }

    /// Takes the marked value of an open list and goes on with the next cell.
    /// Otherwise Tab keeps its usual meaning.
    fn choose_and_step(&mut self, step: isize, window: &mut Window, cx: &mut Context<Self>) {
        match &self.editor {
            Some(Editor { field: Field::Choice { picked, .. }, .. }) => {
                self.choose(*picked, cx);
                self.accept_edit(step, window, cx);
            }
            _ => cx.propagate(),
        }
    }

    /// Keys while a value is picked from a list.
    fn choice_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let Some(Editor { field: Field::Choice { items, picked, scroll }, .. }) = &mut self.editor
        else {
            return;
        };
        let last = items.len() - 1;
        let key = event.keystroke.key.as_str();
        match key {
            "down" => *picked = if *picked == last { 0 } else { *picked + 1 },
            "up" => *picked = picked.checked_sub(1).unwrap_or(last),
            "home" => *picked = 0,
            "end" => *picked = last,
            "enter" | "space" => {
                let ix = *picked;
                self.choose(ix, cx);
                return cx.stop_propagation();
            }
            "escape" => {
                self.editor = None;
                cx.notify();
                return cx.stop_propagation();
            }
            // The next value that starts with this letter.
            _ if key.chars().count() == 1 && !event.keystroke.modifiers.modified() => {
                let starts = |ix: &usize| {
                    let name = items[*ix].as_deref().unwrap_or("null");
                    name.to_lowercase().starts_with(key)
                };
                let Some(next) = (*picked + 1..items.len()).chain(0..=*picked).find(starts) else {
                    return;
                };
                *picked = next;
            }
            _ => return,
        }
        scroll.scroll_to_item(*picked);
        cx.notify();
        cx.stop_propagation();
    }

    /// The open editor with its place, which is only known after the layout.
    fn render_editor(&self, grid: &Entity<Self>, cx: &App) -> Option<(AnyElement, Bounds<Pixels>)> {
        let editor = self.editor.as_ref()?;
        if !self.visible.contains(&editor.row) || self.hidden[editor.col] {
            return None;
        }
        let theme = cx.theme();
        let body = self.body();
        let before = self.shown().take_while(|c| *c < editor.col).map(|c| self.widths[c]).sum::<f32>();
        let (left, right) = (f(body.left()), f(body.right()));
        let x = left + before - self.scroll_x;
        let y = f(body.top())
            + (editor.row as f64 * f64::from(self.row_height()) - self.scroll_y).round() as f32;
        let zoom = self.zoom;
        // A box wider or higher than its cell stays inside of the grid.
        let place = |width: f32, height: f32, y: f32| {
            let width = width.min(right - left);
            let x = x.min(right - width).max(left);
            let y = y.min(f(body.bottom()) - height).max(f(body.top()));
            rect(x, y, width, height)
        };
        let base = div()
            .size_full()
            .occlude()
            .bg(theme.popover)
            .text_color(theme.popover_foreground)
            .border_color(theme.primary)
            .font_family(theme.mono_font_family.clone())
            .text_size(em(FONT_SIZE))
            .capture_action({
                let grid = grid.clone();
                move |_: &Escape, window, cx| {
                    grid.update(cx, |grid, cx| grid.cancel_edit(window, cx));
                    cx.stop_propagation();
                }
            });
        let (element, bounds) = match &editor.field {
            Field::Line(input) => {
                let (enter, next, previous) = (grid.clone(), grid.clone(), grid.clone());
                let element = base
                    .flex()
                    .items_center()
                    .border_2()
                    .rounded(px(3.))
                    .capture_action(move |action: &Enter, window, cx| {
                        enter.update(cx, |grid, cx| match action.shift {
                            true => grid.add_line(window, cx),
                            false => grid.accept_edit(0, window, cx),
                        });
                        cx.stop_propagation();
                    })
                    .capture_action(move |_: &IndentInline, window, cx| {
                        next.update(cx, |grid, cx| grid.accept_edit(1, window, cx));
                        cx.stop_propagation();
                    })
                    .capture_action(move |_: &OutdentInline, window, cx| {
                        previous.update(cx, |grid, cx| grid.accept_edit(-1, window, cx));
                        cx.stop_propagation();
                    })
                    .child(
                        div().flex_1().min_w_0().child(Input::new(input).small().appearance(false)),
                    );
                let width = self.widths[editor.col].max(180. * zoom);
                (element, place(width, self.row_height() + 3., y - 2.))
            }
            Field::Lines(input) => {
                let (enter, keep, cancel) = (grid.clone(), grid.clone(), grid.clone());
                let element = base
                    .flex()
                    .flex_col()
                    .border_2()
                    .rounded(theme.radius)
                    .shadow_lg()
                    .capture_action(move |action: &Enter, window, cx| {
                        if action.secondary {
                            enter.update(cx, |grid, cx| grid.accept_edit(0, window, cx));
                            cx.stop_propagation();
                        }
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .child(Textarea::new(input).h(relative(1.)).appearance(false)),
                    )
                    .child(
                        h_flex()
                            .flex_none()
                            .p_1()
                            .gap_1()
                            .justify_end()
                            .border_t_1()
                            .border_color(theme.border)
                            .font_family(theme.font_family.clone())
                            .child(Button::new("cancel-edit").ghost().xsmall().label("Cancel").on_click(
                                move |_, window, cx| {
                                    cancel.update(cx, |grid, cx| grid.cancel_edit(window, cx))
                                },
                            ))
                            .child(
                                Button::new("keep-edit")
                                    .primary()
                                    .xsmall()
                                    .label(if cfg!(target_os = "macos") {
                                        "Done  ⌘↵"
                                    } else {
                                        "Done  Ctrl+↵"
                                    })
                                    .on_click(move |_, window, cx| {
                                        keep.update(cx, |grid, cx| grid.accept_edit(0, window, cx))
                                    }),
                            ),
                    );
                let width = self.widths[editor.col].max(460. * zoom);
                (element, place(width, 220. * zoom, y - 2.))
            }
            Field::Choice { items, picked, scroll } => {
                let rows = items.iter().enumerate().map(|(ix, item)| {
                    let grid = grid.clone();
                    let is_null = item.is_none();
                    let current = ix == *picked;
                    h_flex()
                        .id(("choice", ix))
                        .h(em(CHOICE))
                        .flex_none()
                        .px_2()
                        .rounded(theme.radius)
                        .cursor_pointer()
                        .when(current, |this| this.bg(theme.accent))
                        .hover(|this| this.bg(theme.accent))
                        .when(is_null, |this| this.text_color(theme.muted_foreground))
                        .child(div().min_w_0().truncate().child(match item.as_deref() {
                            None => "NULL".to_string(),
                            Some("") => "(empty)".to_string(),
                            Some(text) => text.to_string(),
                        }))
                        .on_click(move |_, _, cx| grid.update(cx, |grid, cx| grid.choose(ix, cx)))
                });
                let element = base
                    .id("choices")
                    .flex()
                    .flex_col()
                    .p_1()
                    .border_1()
                    .border_color(theme.border)
                    .rounded(theme.radius)
                    .shadow_lg()
                    .overflow_y_scroll()
                    .track_scroll(scroll)
                    // The keys go to the grid.
                    .capture_any_mouse_down(|_, window, _| window.prevent_default())
                    .children(rows);
                let height = items.len().min(8) as f32 * CHOICE * zoom + 10. * zoom;
                let below = y + self.row_height();
                let fits = below + height <= f(body.bottom()) || y - height < f(body.top());
                let y = if fits { below } else { y - height };
                let width = self.widths[editor.col].max(160. * zoom);
                return Some((element.into_any_element(), place(width, height, y)));
            }
        };
        Some((element.into_any_element(), bounds))
    }

    fn key_down(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        match &self.editor {
            Some(Editor { field: Field::Choice { .. }, .. }) => {
                return self.choice_key(event, cx);
            }
            // The keys belong to the text field.
            Some(_) => return,
            None => {}
        }
        let modifiers = event.keystroke.modifiers;
        let (shift, command) = (modifiers.shift, modifiers.secondary(cx));
        if modifiers.alt {
            return;
        }
        let page = (f(self.body().size.height) / self.row_height()).max(2.) as i64 - 1;
        const ALL_ROWS: i64 = i64::MAX;
        const ALL_COLS: isize = isize::MAX;
        match event.keystroke.key.as_str() {
            "up" => self.move_selection(if command { -ALL_ROWS } else { -1 }, 0, shift, cx),
            "down" => self.move_selection(if command { ALL_ROWS } else { 1 }, 0, shift, cx),
            "left" => self.move_selection(0, if command { -ALL_COLS } else { -1 }, shift, cx),
            "right" => self.move_selection(0, if command { ALL_COLS } else { 1 }, shift, cx),
            "pageup" => self.move_selection(-page, 0, shift, cx),
            "pagedown" => self.move_selection(page, 0, shift, cx),
            "home" if command => self.move_selection(-ALL_ROWS, 0, shift, cx),
            "end" if command => self.move_selection(ALL_ROWS, 0, shift, cx),
            "home" => self.move_selection(0, -ALL_COLS, shift, cx),
            "end" => self.move_selection(0, ALL_COLS, shift, cx),
            "enter" | "f2" if !command => self.open_cell(cx),
            "enter" if command => {
                if let Some(selection) = self.selection {
                    self.follow(selection.head, cx);
                }
            }
            "space" if !command => cx.emit(GridEvent::Open),
            "delete" if !command && !shift && self.nullable.is_some() => {
                // Only what has a tick, not the cell that happens to be selected.
                let ticked = self.is_picking();
                if !ticked || self.source.ticked() != Ticked::None {
                    cx.emit(GridEvent::Delete { delete: true, ticked })
                }
            }
            "insert" if !command && !shift && self.nullable.is_some() => cx.emit(GridEvent::AddRow),
            "escape" if self.is_picking() => cx.emit(GridEvent::StopPicking),
            "escape" if self.selection.is_some() => {
                self.selection = None;
                cx.emit(GridEvent::Selected);
                cx.notify();
            }
            "a" if command && self.source.rows() > 0 => {
                let Some((first, last)) = self.ends() else { return };
                self.selection = Some(Selection {
                    anchor: (0, first),
                    head: (self.source.rows() - 1, last),
                });
                cx.emit(GridEvent::Selected);
                cx.notify();
            }
            "c" if command => self.copy(shift, cx),
            _ => return,
        }
        cx.stop_propagation();
    }

    // Copying

    fn copy(&mut self, headers: bool, cx: &mut Context<Self>) {
        let Some(selection) = self.selection else { return };
        let rows = selection.rows();
        let cols: Vec<_> = selection.cols().filter(|col| !self.hidden[*col]).collect();
        let single = rows.end - rows.start == 1 && cols.len() == 1 && !headers;
        let mut out = String::new();
        let mut cut = false;
        if headers {
            let names: Vec<_> = cols.iter().map(|c| tsv(&self.columns[*c].name)).collect();
            out += &names.join("\t");
            out.push('\n');
        }
        for row in rows.clone() {
            for (ix, col) in cols.iter().copied().enumerate() {
                if ix > 0 {
                    out.push('\t');
                }
                let cell = self.source.cell(row, col);
                cut |= matches!(cell, Cell::Text(text) if is_abbreviated(text));
                match cell {
                    Cell::Loading => {
                        cx.emit(GridEvent::Copied(Err(
                            "Part of the selection is not loaded. Use Export for large copies."
                                .into(),
                        )));
                        return;
                    }
                    Cell::Text(text) if single => out += text,
                    Cell::Text(text) => out += &tsv(text),
                    Cell::Null | Cell::Missing | Cell::Unset(_) => {}
                }
            }
            if row + 1 < rows.end {
                out.push('\n');
            }
            if out.len() > MAX_COPY {
                break;
            }
        }
        if let Err(error) = copy_text(out, cx) {
            return cx.emit(GridEvent::Copied(Err(error)));
        }
        let (count, width) = (rows.end - rows.start, cols.len());
        let message = if single {
            "Copied cell".to_string()
        } else {
            format!("Copied {count} × {width} cells")
        };
        cx.emit(GridEvent::Copied(if cut { Err(CUT.into()) } else { Ok(message) }));
    }

    /// The shown fields of a row as a JSON object with numbers, booleans and nested JSON intact.
    pub fn row_json(&self, row: u64) -> Option<String> {
        let mut out = b"{".to_vec();
        let shown: Vec<_> = self.shown().collect();
        let names = export::unique_names(shown.iter().map(|col| &*self.columns[*col].name));
        for (col, name) in shown.into_iter().zip(names) {
            let cell = self.source.cell(row, col);
            match cell {
                Cell::Loading | Cell::Missing => return None,
                Cell::Unset(_) => continue,
                Cell::Null | Cell::Text(_) => {}
            }
            if out.len() > 1 {
                out.push(b',');
            }
            serde_json::to_writer(&mut out, &name).ok()?;
            out.push(b':');
            match cell {
                Cell::Text(text) => {
                    export::write_json(&mut out, self.columns[col].kind, text).ok()?
                }
                _ => out.extend(b"null"),
            }
        }
        out.push(b'}');
        pretty_json(std::str::from_utf8(&out).ok()?)
    }

    fn menu(
        &mut self,
        menu: PopupMenu,
        position: Point<Pixels>,
        cx: &mut Context<Self>,
    ) -> PopupMenu {
        let grid = cx.entity();
        let item = |label: SharedString,
                    glyph: Icon,
                    action: Rc<dyn Fn(&mut Self, &mut Context<Self>)>| {
            let grid = grid.clone();
            PopupMenuItem::new(label).icon(glyph).on_click(move |_, _, cx| {
                grid.update(cx, |grid, cx| action(grid, cx));
            })
        };
        let sorting = |menu: PopupMenu, col: usize| {
            menu.item(item(
                "Sort ascending".into(),
                icon("arrow-up-narrow-wide"),
                Rc::new(move |_, cx| cx.emit(GridEvent::SortBy { col, descending: false })),
            ))
            .item(item(
                "Sort descending".into(),
                icon("arrow-down-wide-narrow"),
                Rc::new(move |_, cx| cx.emit(GridEvent::SortBy { col, descending: true })),
            ))
        };
        self.leave_editor(false, cx);
        let (row, col) = match self.hit(position) {
            Hit::Header(col) | Hit::Resize(col) => {
                let menu = sorting(menu, col);
                if !self.filterable {
                    return menu;
                }
                let only = item(
                    "Show only this column".into(),
                    IconName::Eye.into(),
                    Rc::new(move |grid, cx| grid.hide(|c| c != col, cx)),
                );
                let hide = item(
                    "Hide column".into(),
                    IconName::EyeOff.into(),
                    Rc::new(move |grid, cx| {
                        let hidden = grid.hidden.clone();
                        grid.hide(|c| hidden[c] || c == col, cx)
                    }),
                );
                let filter = item(
                    "Filter by this column…".into(),
                    icon("funnel"),
                    Rc::new(move |_, cx| cx.emit(GridEvent::Condition(col))),
                );
                let menu = menu.separator().item(filter).separator().item(only).item(hide);
                return if self.hidden.contains(&true) {
                    menu.item(item(
                        "Show all columns".into(),
                        IconName::Eye.into(),
                        Rc::new(|grid, cx| grid.hide(|_| false, cx)),
                    ))
                } else {
                    menu
                };
            }
            Hit::Cell(row, col) | Hit::Jump(row, col) => {
                let inside = self
                    .selection
                    .is_some_and(|s| s.rows().contains(&row) && s.cols().contains(&col));
                if !inside {
                    self.select((row, col), false, cx);
                }
                (row, col)
            }
            Hit::Gutter(row) | Hit::Tick(row) => {
                let Some((first, _)) = self.ends() else { return menu };
                self.select_row(row, false, cx);
                (row, first)
            }
            _ => return menu,
        };
        // The menu is about this row, so nothing may happen to the one that
        // takes its place while the menu is open.
        let generation = self.generation;
        let item = |label: SharedString,
                    glyph: Icon,
                    action: Rc<dyn Fn(&mut Self, &mut Context<Self>)>| {
            item(label, glyph, Rc::new(move |grid: &mut Self, cx: &mut Context<Self>| {
                if grid.generation == generation {
                    action(grid, cx);
                }
            }))
        };
        let mut menu = menu;
        let ways = |own: bool| {
            let fits = move |jump: &Jump| match own {
                true => !jump.incoming && jump.cols.contains(&col),
                false => jump.incoming,
            };
            let ways = self.jumps.iter().enumerate().filter(move |(_, jump)| fits(jump));
            ways.filter(|(_, jump)| self.can_follow(row, jump)).map(move |(jump, way)| {
                let label = match own {
                    true => format!("Open row in {}", way.label),
                    false => format!("Show rows in {}", way.label),
                };
                (SharedString::from(label), jump)
            })
        };
        let entry = |grid: &Entity<Self>, label: SharedString, jump: usize| {
            let grid = grid.clone();
            PopupMenuItem::new(label).icon(icon("arrow-up-right")).on_click(move |_, _, cx| {
                grid.update(cx, |grid, cx| {
                    if grid.generation == generation {
                        cx.emit(GridEvent::Follow { row, jump });
                    }
                });
            })
        };
        let (own, incoming): (Vec<_>, Vec<_>) = (ways(true).collect(), ways(false).collect());
        let any = !own.is_empty() || (1..=4).contains(&incoming.len());
        for (label, jump) in own {
            menu = menu.item(entry(&grid, label, jump));
        }
        // A long list goes to the end.
        let (first, last) = match incoming.len() {
            ..=4 => (incoming, Vec::new()),
            _ => (Vec::new(), incoming),
        };
        for (label, jump) in first {
            menu = menu.item(entry(&grid, label, jump));
        }
        if any {
            menu = menu.separator();
        }
        let loaded = !matches!(self.source.cell(row, col), Cell::Loading | Cell::Missing);
        if let Some(nullable) = self.nullable.as_ref().filter(|_| loaded) {
            let cell = self.source.cell(row, col);
            let (is_null, is_unset) = (cell == Cell::Null, matches!(cell, Cell::Unset(_)));
            let state = self.source.state(row);
            let editable = state != RowState::Deleted;
            if editable {
                menu = menu.item(item(
                    "Edit".into(),
                    icon("pencil"),
                    Rc::new(move |_, cx| cx.emit(GridEvent::Edit(row, col))),
                ));
            }
            let set = |label: &'static str, name: &str, value: Option<String>| {
                let action = Rc::new(move |_: &mut Self, cx: &mut Context<Self>| {
                    cx.emit(GridEvent::Edited { row, col, value: value.clone(), retry: false });
                });
                item(label.into(), icon(name), action)
            };
            if editable && nullable[col] && !is_null {
                menu = menu.item(set("Set to NULL", "ban", None));
            }
            if editable && (is_null || is_unset) && self.columns[col].kind == Kind::Text {
                menu = menu.item(set("Set to empty text", "text-cursor", Some(String::new())));
            }
            if editable && self.source.is_edited(row, col) {
                let undo = Rc::new(move |_: &mut Self, cx: &mut Context<Self>| {
                    cx.emit(GridEvent::Revert(row, col));
                });
                menu = menu.item(item("Undo change".into(), icon("undo-2"), undo));
            }
            if editable {
                menu = menu.separator();
            }
            let count = self.selection.map_or(1, |s| s.rows().end - s.rows().start);
            let rows = |count: u64| match count {
                1 => "row".to_string(),
                _ => format!("{} rows", thousands(count)),
            };
            let copies = rows(count);
            // On a ticked row it is about all of them.
            let ticked = self.source.is_ticked(row);
            let count = if ticked { self.source.tick_count() } else { count };
            let rows = rows(count);
            let event = |label: String, name: &str, event: GridEvent| {
                item(label.into(), icon(name), Rc::new(move |_, cx| cx.emit(event.clone())))
            };
            menu = menu.item(event(format!("Duplicate {copies}"), "copy-plus", GridEvent::Duplicate));
            menu = menu.item(match state {
                RowState::Deleted => {
                    event(format!("Don't delete {rows}"), "undo-2", GridEvent::Delete { delete: false, ticked })
                }
                RowState::New if count == 1 => {
                    event("Remove new row".into(), "trash", GridEvent::Delete { delete: true, ticked })
                }
                _ => event(format!("Delete {rows}"), "trash", GridEvent::Delete { delete: true, ticked }),
            });
            menu = menu.separator();
        }
        let mut menu = menu
            .item(item("Copy".into(), IconName::Copy.into(), Rc::new(|grid, cx| grid.copy(false, cx))))
            .item(item(
                "Copy with headers".into(),
                icon("table-properties"),
                Rc::new(|grid, cx| grid.copy(true, cx)),
            ))
            .item(item(
                "Copy row as JSON".into(),
                icon("braces"),
                Rc::new(move |grid, cx| {
                    let Some(text) = grid.row_json(row) else { return };
                    if let Err(error) = copy_text(text, cx) {
                        return cx.emit(GridEvent::Copied(Err(error)));
                    }
                    let cut = grid.shown().any(|col| {
                        matches!(grid.source.cell(row, col), Cell::Text(text) if is_abbreviated(text))
                    });
                    let copied = Ok("Copied row as JSON".into());
                    cx.emit(GridEvent::Copied(if cut { Err(CUT.into()) } else { copied }));
                }),
            ))
            .separator();
        let value = match self.source.cell(row, col) {
            // Only the beginning of these is loaded, which would match nothing.
            Cell::Text(text) if is_abbreviated(text) => None,
            Cell::Text(text) => Some(Some(text.to_string())),
            Cell::Null => Some(None),
            _ => None,
        };
        if let (true, Some(value)) = (self.filterable, value) {
            let shown = match &value {
                Some(text) => one_line(text, 24),
                None => "NULL".into(),
            };
            for (verb, glyph, exclude) in
                [("Only", icon("funnel"), false), ("Without", icon("funnel-x"), true)]
            {
                let value = value.clone();
                menu = menu.item(item(
                    format!("{verb} “{shown}”").into(),
                    glyph,
                    Rc::new(move |_, cx| {
                        cx.emit(GridEvent::Filter { col, value: value.clone(), exclude })
                    }),
                ));
            }
            menu = menu.separator();
        }
        menu = sorting(menu, col);
        if !last.is_empty() {
            menu = menu.separator().scrollable(true);
        }
        for (label, jump) in last {
            menu = menu.item(entry(&grid, label, jump));
        }
        menu
    }

    // Painting

    /// Advances the scroll animation and works out which rows are visible.
    fn prepaint(&mut self, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        let shrunk = f(self.bounds.size.height) - f(bounds.size.height);
        self.bounds = bounds;
        self.set_zoom(zoom(cx));
        if shrunk > 0. && let Some(Selection { head: (row, _), .. }) = self.selection {
            // A bar that opens below the grid must not cover the current row.
            let bottom = (row + 1) as f64 * f64::from(self.row_height()) - self.target_y;
            let height = f64::from(f(self.body().size.height) - SCROLLBAR);
            if bottom > height && bottom <= height + f64::from(shrunk) + 1. {
                self.target_y += bottom - height;
                self.scroll_y = self.target_y;
            }
        }
        let font = font(cx.theme().mono_font_family.clone());
        let id = window.text_system().resolve_font(&font);
        if let Ok(advance) = window.text_system().advance(id, px(FONT_SIZE * self.zoom), '0') {
            self.char_width = f(advance.width);
        }
        self.clamp_scroll();
        let distance = self.target_y - self.scroll_y;
        if distance.abs() < 0.5 {
            self.scroll_y = self.target_y;
            self.last_frame = None;
        } else {
            let now = Instant::now();
            let elapsed = self.last_frame.map_or(1. / 60., |last| (now - last).as_secs_f64());
            self.last_frame = Some(now);
            self.scroll_y += distance * (1. - (-elapsed.min(0.1) * 24.).exp());
            window.request_animation_frame();
        }
        let height = f64::from(self.row_height());
        let first = (self.scroll_y / height) as u64;
        let last = ((self.scroll_y + f64::from(f(self.body().size.height))) / height).ceil() as u64;
        let rows = self.source.rows();
        let visible = first.min(rows)..last.min(rows);
        if visible != self.visible {
            self.visible = visible;
            cx.emit(GridEvent::Visible);
        }
    }

    fn paint(&mut self, hitbox: &Hitbox, window: &mut Window, cx: &mut Context<Self>) {
        let theme = cx.theme();
        let (zoom, padding) = (self.zoom, CELL_PADDING * self.zoom);
        let (row_height, header_height) = (self.row_height(), self.header_height());
        let (foreground, muted, border) = (theme.foreground, theme.muted_foreground, theme.border);
        let (accent, danger, green) = (theme.primary, theme.red, theme.green);
        let (background, header) = (theme.table, theme.table_head);
        let (header_text, on_accent) = (theme.table_head_foreground, theme.primary_foreground);
        let (hover_color, row_line) = (theme.table_hover, theme.table_row_border);
        let edited = theme.yellow.opacity(0.22);
        let (added, deleted) = (theme.green.opacity(0.1), theme.red.opacity(0.1));
        let thumb_color = theme.scrollbar_thumb;
        let thumb_hover = theme.scrollbar_thumb_hover;
        let mono = font(theme.mono_font_family.clone());
        let ui = Font { weight: FontWeight::MEDIUM, ..font(theme.font_family.clone()) };
        let focused = self.focus.is_focused(window);

        let styled = |text: SharedString,
                      font: &Font,
                      size: f32,
                      color: Hsla,
                      strike: bool,
                      window: &Window| {
            let run = TextRun {
                len: text.len(),
                font: font.clone(),
                color,
                background_color: None,
                underline: None,
                strikethrough: strike
                    .then_some(StrikethroughStyle { thickness: px(1.), color: Some(danger) }),
            };
            window.text_system().shape_line(text, px(size), &[run], None)
        };
        let line = |text: SharedString, font: &Font, size: f32, color: Hsla, window: &Window| {
            styled(text, font, size, color, false, window)
        };
        let clip = |window: &mut Window, bounds, paint: &mut dyn FnMut(&mut Window)| {
            window.with_content_mask(Some(ContentMask { bounds }), |window| paint(window));
        };

        let bounds = self.bounds;
        let body = self.body();
        let (left, top) = (f(bounds.left()), f(bounds.top()));
        let (body_left, body_top) = (f(body.left()), f(body.top()));
        let (right, bottom) = (f(bounds.right()), f(bounds.bottom()));
        window.paint_quad(fill(bounds, background));

        // Columns on screen.
        let mut columns = Vec::new();
        let mut x = body_left - self.scroll_x;
        for col in self.shown() {
            let width = self.widths[col];
            if x < right && x + width > body_left {
                columns.push((col, x, width));
            }
            x += width;
        }
        let content_right = x.min(right);
        // Row numbers look like the header, down to the last row.
        let gutter = body_left - left;
        let rows_end = f64::from(body_top) + self.source.rows() as f64 * f64::from(row_height)
            - self.scroll_y;
        let gutter_height = rows_end.min(f64::from(bottom)) as f32 - body_top;
        window.paint_quad(fill(rect(left, body_top, gutter, gutter_height), header));

        let tick_width = self.tick_width();
        // A box in the middle of a line that starts at `y`.
        let tick_box = |y: f32, height: f32, ticked: Ticked, hovered: bool, window: &mut Window| {
            let side = (14. * zoom).round();
            let (x, y) = ((left + 9. * zoom).round(), (y + (height - side) / 2.).round());
            let area = rect(x, y, side, side);
            if ticked == Ticked::None {
                let color = if hovered { accent } else { muted.opacity(0.6) };
                window.paint_quad(
                    outline(area, color, BorderStyle::Solid).corner_radii(px(3. * zoom)),
                );
                return;
            }
            window.paint_quad(fill(area, accent).corner_radii(px(3. * zoom)));
            let mark: &[(f32, f32)] = match ticked {
                Ticked::All => &[(0.24, 0.52), (0.43, 0.7), (0.77, 0.32)],
                _ => &[(0.25, 0.5), (0.75, 0.5)],
            };
            let mut path = PathBuilder::stroke(px(1.8 * zoom));
            for (ix, (dx, dy)) in mark.iter().enumerate() {
                let at = point(px(x + dx * side), px(y + dy * side));
                if ix == 0 { path.move_to(at) } else { path.line_to(at) }
            }
            if let Ok(path) = path.build() {
                window.paint_path(path, on_accent);
            }
        };

        let selection = self.selection;
        let current = selection.map(|s| s.head);
        let hover_row = match (self.drag, self.hover) {
            (None, Hit::Cell(row, _) | Hit::Jump(row, _) | Hit::Gutter(row) | Hit::Tick(row)) => Some(row),
            _ => None,
        };
        let below_header = rect(left, body_top, right - left, bottom - body_top);
        clip(window, below_header, &mut |window| {
            for row in self.visible.clone() {
                let y = body_top
                    + (row as f64 * f64::from(row_height) - self.scroll_y).round() as f32;
                let selected = selection.is_some_and(|s| s.rows().contains(&row));
                let state = self.source.state(row);
                if state != RowState::Stored {
                    let color = if state == RowState::New { added } else { deleted };
                    window.paint_quad(fill(rect(left, y, content_right - left, row_height), color));
                }
                let ticked = self.source.is_ticked(row);
                if selected || ticked {
                    let color = accent.opacity(if ticked { 0.16 } else { 0.07 });
                    window.paint_quad(fill(rect(left, y, content_right - left, row_height), color));
                } else if hover_row == Some(row) {
                    let area = rect(body_left, y, content_right - body_left, row_height);
                    window.paint_quad(fill(area, hover_color));
                    let area = rect(left, y, gutter, row_height);
                    window.paint_quad(fill(area, foreground.opacity(0.05)));
                }
                if tick_width > 0. {
                    let state = if ticked { Ticked::All } else { Ticked::None };
                    tick_box(y, row_height, state, self.hover == Hit::Tick(row), window);
                }
                window.paint_quad(fill(
                    rect(left, y + row_height - 1., content_right - left, 1.),
                    row_line,
                ));

                let (number, color) = match state {
                    RowState::New => ("+".into(), green),
                    RowState::Deleted => ("−".into(), danger),
                    RowState::Stored => (
                        SharedString::from((row + 1).to_string()),
                        if selected { foreground } else { header_text.opacity(0.6) },
                    ),
                };
                let shaped = line(number, &mono, 11. * zoom, color, window);
                let _ = shaped.paint(
                    point(px(body_left - padding) - shaped.width, px(y)),
                    px(row_height),
                    TextAlign::Left,
                    None,
                    window,
                    cx,
                );
            }
            clip(window, body, &mut |window| {
                for row in self.visible.clone() {
                    let y = body_top
                        + (row as f64 * f64::from(row_height) - self.scroll_y).round() as f32;
                    let state = self.source.state(row);
                    let strike = state == RowState::Deleted;
                    for &(col, x, width) in &columns {
                        let in_selection = selection
                            .is_some_and(|s| s.rows().contains(&row) && s.cols().contains(&col));
                        let cell = rect(x, y, width, row_height - 1.);
                        if state == RowState::Stored && self.source.is_edited(row, col) {
                            window.paint_quad(fill(cell, edited));
                        }
                        if in_selection {
                            window.paint_quad(fill(cell, accent.opacity(0.13)));
                        }
                        let kind = self.columns[col].kind;
                        let fits = ((width - 2. * padding) / self.char_width + 0.05) as usize;
                        let shaped = match self.source.cell(row, col) {
                            Cell::Missing => continue,
                            Cell::Loading => {
                                // Varied widths look like text at a glance.
                                let share = 0.35 + ((row * 7 + col as u64 * 13) % 5) as f32 * 0.1;
                                let bar = rect(
                                    x + padding,
                                    y + row_height / 2. - 4.,
                                    (width - 2. * padding) * share,
                                    7.,
                                );
                                window.paint_quad(fill(bar, muted.opacity(0.13)).corner_radii(px(3.)));
                                continue;
                            }
                            Cell::Null => {
                                line("NULL".into(), &mono, 11. * zoom, muted.opacity(0.55), window)
                            }
                            Cell::Unset(label) => {
                                let text = one_line(label, fits);
                                line(text, &mono, 11. * zoom, muted.opacity(0.55), window)
                            }
                            Cell::Text(text) => {
                                let color = match kind {
                                    Kind::Bool if text == "true" => green,
                                    Kind::Bool => danger,
                                    Kind::Json | Kind::Binary | Kind::Uuid => {
                                        foreground.opacity(0.7)
                                    }
                                    _ => foreground,
                                };
                                let color = if strike { color.opacity(0.6) } else { color };
                                let text = one_line(text, fits);
                                styled(text, &mono, FONT_SIZE * zoom, color, strike, window)
                            }
                        };
                        let text_x = if kind.is_numeric() {
                            px(x + width - padding) - shaped.width
                        } else {
                            px(x + padding)
                        };
                        let origin = point(text_x.max(px(x + padding)), px(y));
                        clip(window, cell, &mut |window| {
                            let _ = shaped.paint(
                                origin,
                                px(row_height),
                                TextAlign::Left,
                                None,
                                window,
                                cx,
                            );
                        });
                    }
                }
                // The way to the row that a cell refers to.
                if let (None, None, Hit::Cell(row, col) | Hit::Jump(row, col)) =
                    (self.drag, &self.editor, self.hover)
                    && self.visible.contains(&row)
                    && let Some(&(_, x, _)) = columns.iter().find(|c| c.0 == col)
                    && let Some(area) = self.arrow(row, col, x)
                {
                    let hovered = matches!(self.hover, Hit::Jump(..));
                    let corners = px(4. * zoom);
                    // Hides text that is in the way.
                    window.paint_quad(fill(area, background).corner_radii(corners));
                    let tint = accent.opacity(if hovered { 0.3 } else { 0.14 });
                    window.paint_quad(fill(area, tint).corner_radii(corners));
                    let at = |x: f32, y: f32| {
                        area.origin + point(area.size.width * x, area.size.height * y)
                    };
                    let mut path = PathBuilder::stroke(px(1.5 * zoom));
                    path.move_to(at(0.33, 0.67));
                    path.line_to(at(0.67, 0.33));
                    path.move_to(at(0.4, 0.33));
                    path.line_to(at(0.67, 0.33));
                    path.line_to(at(0.67, 0.6));
                    if let Ok(path) = path.build() {
                        window.paint_path(path, accent);
                    }
                }
                // Column separators.
                let rows_bottom = body_top
                    + (self.content_height() - f64::from(SCROLLBAR) - self.scroll_y) as f32;
                for &(_, x, width) in &columns {
                    let height = rows_bottom.min(bottom) - body_top;
                    window.paint_quad(fill(rect(x + width - 1., body_top, 1., height), row_line));
                }
                if let Some((row, col)) = current
                    && self.visible.contains(&row)
                    && let Some(&(_, x, width)) = columns.iter().find(|c| c.0 == col)
                {
                    let y = body_top
                        + (row as f64 * f64::from(row_height) - self.scroll_y).round() as f32;
                    let color = if focused { accent } else { accent.opacity(0.45) };
                    window.paint_quad(
                        outline(
                            rect(x - 1., y - 1., width + 1., row_height + 1.),
                            color,
                            BorderStyle::Solid,
                        )
                        .border_widths(px(1.5))
                        .corner_radii(px(3.)),
                    );
                }
            });
        });

        // Header.
        let area = rect(left, top, right - left, header_height);
        window.paint_quad(fill(area, header));
        if tick_width > 0. && self.source.rows() > 0 {
            let ticked = self.source.ticked();
            tick_box(top, header_height, ticked, self.hover == Hit::TickAll, window);
        }
        clip(window, rect(body_left, top, right - body_left, header_height), &mut |window| {
            for &(col, x, width) in &columns {
                let column = &self.columns[col];
                let hovered = self.drag.is_none() && self.hover == Hit::Header(col);
                let sorted = self.sort.filter(|(ix, _)| *ix == col);
                if hovered {
                    window.paint_quad(fill(rect(x, top, width, header_height), foreground.opacity(0.05)));
                }
                let color = if sorted.is_some() { accent } else { header_text };
                let name = line(one_line(&column.name, 100), &ui, 12.5 * zoom, color, window);
                let type_name = one_line(&column.type_name, 24);
                let type_name = line(type_name, &mono, 10.5 * zoom, muted.opacity(0.75), window);
                let arrow = sorted.map(|(_, descending)| {
                    let arrow = if descending { "↓" } else { "↑" };
                    line(arrow.into(), &ui, 12.5 * zoom, accent, window)
                });
                let arrow_width = arrow.as_ref().map_or(0., |arrow| 5. + f(arrow.width));
                let room = width - 2. * padding - f(name.width) - arrow_width;
                // The name is more important than the icon.
                let icon_width = (HEADER_ICON + ICON_GAP) * zoom;
                let icon_width = if icon_width <= room + padding / 2. { icon_width } else { 0. };
                let room = room - icon_width;
                // Shown only when all of it fits.
                let type_width = Some(7. + f(type_name.width)).filter(|w| *w <= room + padding / 2.);
                // Above numbers, which are on the right.
                let shift = match column.kind.is_numeric() {
                    true => (room - type_width.unwrap_or(0.)).max(0.),
                    false => 0.,
                };
                let name_left = x + padding + shift + icon_width;
                let mut end = name_left + f(name.width);
                let inner = rect(x, top, width - padding / 2., header_height);
                clip(window, inner, &mut |window| {
                    if icon_width > 0. {
                        let key = self.keys.get(col) == Some(&true);
                        let link = self.is_link(col);
                        let (name, color) = column_icon(column.kind, key, link, cx.theme());
                        let side = (HEADER_ICON * zoom).round();
                        let icon_top = top + ((header_height - side) / 2.).round();
                        let bounds = rect((x + padding + shift).round(), icon_top, side, side);
                        let path = format!("icons/{name}.svg").into();
                        let unit = TransformationMatrix::unit();
                        let _ = window.paint_svg(bounds, path, None, unit, color, cx);
                    }
                    let origin = point(px(name_left), px(top));
                    let _ = name.paint(origin, px(header_height), TextAlign::Left, None, window, cx);
                    if let Some(arrow) = &arrow {
                        let origin = point(px(end + 5.), px(top));
                        end += 5. + f(arrow.width);
                        let _ = arrow.paint(
                            origin,
                            px(header_height),
                            TextAlign::Left,
                            None,
                            window,
                            cx,
                        );
                    }
                    if type_width.is_some() {
                        let origin = point(px(end + 7.), px(top + 0.5));
                        let _ = type_name.paint(
                            origin,
                            px(header_height),
                            TextAlign::Left,
                            None,
                            window,
                            cx,
                        );
                    }
                });
                let resizing = matches!(self.drag, Some(Drag::Resize { col: c, .. }) if c == col)
                    || (self.drag.is_none() && self.hover == Hit::Resize(col));
                let (color, thickness) = if resizing { (accent, 2.) } else { (border, 1.) };
                let inset = if resizing { 0. } else { 9. };
                window.paint_quad(fill(
                    rect(
                        x + width - thickness,
                        top + inset,
                        thickness,
                        header_height - 2. * inset,
                    ),
                    color,
                ));
            }
        });
        window.paint_quad(fill(rect(left, body_top - 1., right - left, 1.), border));
        let height = body_top + gutter_height - top;
        window.paint_quad(fill(rect(body_left - 1., top, 1., height), border));

        // Scrollbars.
        for (thumb, vertical) in
            [(self.vertical_thumb(), true), (self.horizontal_thumb(), false)]
        {
            let Some(thumb) = thumb else { continue };
            let active = match (self.drag, vertical) {
                (Some(Drag::VerticalBar(_)), true) | (Some(Drag::HorizontalBar(_)), false) => true,
                (None, true) => self.hover == Hit::VerticalBar,
                (None, false) => self.hover == Hit::HorizontalBar,
                _ => false,
            };
            let color = if active { thumb_hover } else { thumb_color };
            let thickness = if active { 8. } else { 6. };
            let inset = (SCROLLBAR - thickness) / 2.;
            let (x, y) = (f(thumb.left()), f(thumb.top()));
            let (w, h) = (f(thumb.size.width), f(thumb.size.height));
            let shape = if vertical {
                rect(x + inset, y + 2., thickness, h - 4.)
            } else {
                rect(x + 2., y + inset, w - 4., thickness)
            };
            window.paint_quad(fill(shape, color).corner_radii(px(thickness / 2.)));
        }

        let resizing = matches!(self.drag, Some(Drag::Resize { .. }));
        if resizing || (self.drag.is_none() && matches!(self.hover, Hit::Resize(_))) {
            window.set_cursor_style(CursorStyle::ResizeLeftRight, hitbox);
        }

        if self.drag.is_none() && matches!(self.hover, Hit::Tick(_) | Hit::TickAll | Hit::Jump(..)) {
            window.set_cursor_style(CursorStyle::PointingHand, hitbox);
        }

        // Drags continue outside of the grid.
        if self.drag.is_some() {
            let grid = cx.entity();
            window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
                if phase == DispatchPhase::Capture {
                    grid.update(cx, |grid, cx| {
                        if event.pressed_button == Some(MouseButton::Left) {
                            grid.dragged(event.position, cx);
                        } else {
                            grid.drag = None;
                            cx.notify();
                        }
                    });
                }
            });
            let grid = cx.entity();
            window.on_mouse_event(move |_: &MouseUpEvent, phase, _, cx| {
                if phase == DispatchPhase::Capture {
                    grid.update(cx, |grid, cx| {
                        grid.drag = None;
                        cx.notify();
                    });
                }
            });
        }
    }
}

/// On X11 the clipboard stops working for good after more than 16 MB.
const MAX_COPY: usize = 15 << 20;

/// Copies a text, unless it is too long for that.
pub fn copy_text(text: String, cx: &mut App) -> Result<(), String> {
    if text.len() > MAX_COPY {
        return Err("This is too much to copy: more than 15 MB. Use Export instead.".into());
    }
    // Many programs take this character for the end of the text.
    let text = if text.contains('\0') { text.replace('\0', "") } else { text };
    cx.write_to_clipboard(ClipboardItem::new_string(text));
    Ok(())
}

/// Said when a long binary value was copied.
pub const CUT: &str = "Copied, but only the beginning of long binary values. \
     Export the table to get all of them.";

/// Quotes a value the way spreadsheets expect it on the clipboard.
fn tsv(text: &str) -> String {
    if text.contains(['\t', '\n', '\r', '"']) {
        format!("\"{}\"", text.replace('"', "\"\""))
    } else {
        text.to_string()
    }
}

impl<S: Source> Render for Grid<S> {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (prepaint, paint) = (cx.entity(), cx.entity());
        let menu = cx.entity();
        // The box is painted, this only explains it.
        let boxes = self.tick_width();
        let all = (boxes > 0. && self.source.rows() > 0).then(|| {
            div()
                .id("tick-all")
                .absolute()
                .top_0()
                .left_0()
                .w(px(boxes))
                .h(px(self.header_height()))
                .tooltip(|window, cx| Tooltip::new("Select all rows").build(window, cx))
        });
        let arrow = match self.hover {
            Hit::Jump(row, col) if self.drag.is_none() => self.jump_from(row, col).and_then(|jump| {
                let before = self.shown().take_while(|c| *c != col).map(|c| self.widths[c]);
                let x = f(self.body().left()) - self.scroll_x + before.sum::<f32>();
                let area = self.arrow(row, col, x)?;
                let text = SharedString::from(format!("Open row in {}", self.jumps[jump].label));
                let id = SharedString::from(format!("jump-{row}-{col}"));
                Some(
                    div()
                        .id(id)
                        .absolute()
                        .left(area.left() - self.bounds.left())
                        .top(area.top() - self.bounds.top())
                        .size(area.size.width)
                        .tooltip(move |window, cx| Tooltip::new(text.clone()).build(window, cx)),
                )
            }),
            _ => None,
        };
        div()
            .id("grid")
            .key_context("Grid")
            .track_focus(&self.focus)
            .size_full()
            .overflow_hidden()
            .on_mouse_down(MouseButton::Left, cx.listener(Self::mouse_down))
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                let hover = this.hit(event.position);
                if this.drag.is_none() && hover != this.hover {
                    this.hover = hover;
                    cx.notify();
                }
            }))
            .on_hover(cx.listener(|this, inside: &bool, _, cx| {
                if !inside {
                    this.hover = Hit::Nothing;
                    cx.notify();
                }
            }))
            .on_scroll(cx.listener(|this, event, _, cx| this.scrolled(event, cx)))
            .on_key_down(cx.listener(Self::key_down))
            .on_action(cx.listener(|this, _: &NextCell, window, cx| {
                this.choose_and_step(1, window, cx)
            }))
            .on_action(cx.listener(|this, _: &PreviousCell, window, cx| {
                this.choose_and_step(-1, window, cx)
            }))
            .child(
                canvas(
                    move |bounds, window, cx| {
                        prepaint.update(cx, |grid, cx| grid.prepaint(bounds, window, cx));
                        let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
                        let editor = prepaint.read(cx).render_editor(&prepaint, cx);
                        let editor = editor.map(|(mut element, bounds)| {
                            let space = bounds.size.map(AvailableSpace::Definite);
                            element.prepaint_as_root(bounds.origin, space, window, cx);
                            element
                        });
                        (hitbox, editor)
                    },
                    move |_, (hitbox, editor), window, cx| {
                        paint.update(cx, |grid, cx| grid.paint(&hitbox, window, cx));
                        if let Some(mut editor) = editor {
                            editor.paint(window, cx);
                        }
                    },
                )
                .size_full(),
            )
            .children(all)
            .children(arrow)
            .context_menu(move |popup, window, cx| {
                let position = window.mouse_position();
                menu.update(cx, |grid, cx| grid.menu(popup, position, cx))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::prelude::v1::test;

    #[test]
    fn text_is_cut_to_one_line() {
        assert_eq!(&*one_line("short", 10), "short");
        assert_eq!(&*one_line("a\nb\tc", 10), "a↵b c");
        assert_eq!(&*one_line("abcdefgh", 4), "abc…");
        assert_eq!(&*one_line("ünïcödé", 7), "ünïcödé");
        assert_eq!(&*one_line("", 3), "");
    }

    #[test]
    fn clipboard_cells_are_quoted() {
        assert_eq!(tsv("a b"), "a b");
        assert_eq!(tsv("a\t\"b\""), "\"a\t\"\"b\"\"\"");
    }
}
