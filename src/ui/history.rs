//! The list of statements that were run, to find one and use it again.

use super::{ago, duration, em, icon, thousands};
use crate::db::{
    self,
    history::{self, Entry, Place},
    sql,
};
use gpui_kit::component::{
    ActiveTheme as _, Selectable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Enter, Escape, Input, InputEvent, InputState, MoveDown, MovePageDown, MovePageUp, MoveUp},
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use std::{ops::Range, time::Duration};

/// How far Page Up and Page Down go.
const PAGE: isize = 6;
/// What is shown of a statement, which can be much longer.
const MAX_LINE: usize = 240;
const MAX_PREVIEW: usize = 4_000;

pub enum HistoryEvent {
    Close,
    /// Put the statement into a query tab, and run it there.
    Use { sql: String, run: bool },
}

pub struct HistoryView {
    place: Place,
    search: Entity<InputState>,
    /// `None` until they are read.
    entries: Option<Vec<Entry>>,
    /// Which entries match.
    shown: Vec<usize>,
    selected: usize,
    /// Also from other databases.
    everywhere: bool,
    /// Clearing was clicked once and has to be confirmed.
    clearing: bool,
    error: Option<String>,
    now: u64,
    scroll: UniformListScrollHandle,
    _subscription: Subscription,
}

impl EventEmitter<HistoryEvent> for HistoryView {}

impl HistoryView {
    pub fn new(place: Place, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search your queries…"));
        search.update(cx, |search, cx| search.focus(window, cx));
        let subscription = cx.subscribe(&search, |this, _, event, cx| {
            if matches!(event, InputEvent::Change) {
                this.filter(cx);
            }
        });
        let this = Self {
            place,
            search,
            entries: None,
            shown: Vec::new(),
            selected: 0,
            everywhere: false,
            clearing: false,
            error: None,
            now: history::now(),
            scroll: UniformListScrollHandle::new(),
            _subscription: subscription,
        };
        this.load(cx);
        this
    }

    fn load(&self, cx: &mut Context<Self>) {
        let task = cx.background_spawn(async { history::path().map(|path| history::load(&path)) });
        cx.spawn(async move |this, cx| {
            let loaded = task.await.unwrap_or_else(|| Ok(Vec::new()));
            this.update(cx, |this, cx| {
                match loaded {
                    Ok(entries) => this.entries = Some(entries),
                    Err(error) => {
                        this.entries = Some(Vec::new());
                        this.error = Some(error);
                    }
                }
                this.filter(cx);
            })
            .ok();
        })
        .detach();
    }

    /// Finds the entries that contain every word of the search.
    fn filter(&mut self, cx: &mut Context<Self>) {
        let search = self.search.read(cx).value().to_lowercase();
        let words: Vec<&str> = search.split_whitespace().collect();
        let entries = self.entries.iter().flatten().enumerate();
        self.shown = entries
            .filter(|(_, entry)| self.everywhere || entry.place == self.place)
            .filter(|(_, entry)| {
                words.is_empty() || {
                    let sql = entry.sql.to_lowercase();
                    words.iter().all(|word| sql.contains(word))
                }
            })
            .map(|(ix, _)| ix)
            .collect();
        self.clearing = false;
        self.select(0, cx);
    }

    fn select(&mut self, ix: usize, cx: &mut Context<Self>) {
        self.selected = ix.min(self.shown.len().saturating_sub(1));
        self.scroll.scroll_to_item(self.selected, ScrollStrategy::Nearest);
        cx.notify();
    }

    fn step(&mut self, by: isize, cx: &mut Context<Self>) {
        self.select(self.selected.saturating_add_signed(by), cx);
        cx.stop_propagation();
    }

    fn entry(&self, ix: usize) -> Option<&Entry> {
        self.entries.as_ref()?.get(*self.shown.get(ix)?)
    }

    /// Statements that change data, or were meant for another database, are
    /// only opened: running them again takes a second look.
    fn can_run(&self, entry: &Entry) -> bool {
        entry.place == self.place && sql::only_reads(entry.place.engine, &entry.sql)
    }

    fn take(&mut self, ix: usize, run: bool, cx: &mut Context<Self>) {
        let Some(entry) = self.entry(ix) else { return };
        let run = run && self.can_run(entry);
        cx.emit(HistoryEvent::Use { sql: entry.sql.clone(), run });
    }

    /// Changes the list and the file.
    fn change(
        &mut self,
        change: impl FnOnce(&std::path::Path) -> db::Result<()>,
        cx: &mut Context<Self>,
    ) -> bool {
        self.error = history::path().and_then(|path| change(&path).err());
        cx.notify();
        self.error.is_none()
    }

    fn remove(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(entry) = self.entry(ix).cloned() else { return };
        if self.change(|path| history::remove(path, &entry), cx) {
            if let Some(entries) = &mut self.entries {
                entries.remove(self.shown[ix]);
            }
            let selected = self.selected;
            self.filter(cx);
            self.select(selected, cx);
        }
    }

    fn clear(&mut self, cx: &mut Context<Self>) {
        let place = (!self.everywhere).then(|| self.place.clone());
        if self.change(|path| history::clear(path, place.as_ref()), cx) {
            if let Some(entries) = &mut self.entries {
                entries.retain(|entry| place.as_ref().is_some_and(|place| entry.place != *place));
            }
            self.filter(cx);
        }
    }

    // Rendering

    fn render_rows(&self, range: Range<usize>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let theme = cx.theme();
        range
            .filter_map(|ix| Some((ix, self.entry(ix)?)))
            .map(|(ix, entry)| {
                let selected = ix == self.selected;
                let group = SharedString::from(format!("history-{ix}"));
                let runs = self.can_run(entry);
                let result = if entry.failed {
                    div().min_w_0().truncate().text_color(theme.red).child(one_line(&entry.result))
                } else {
                    let time = duration(Duration::from_secs_f64(entry.ms.max(0.) / 1000.));
                    div().flex_none().child(format!("{} · {time}", entry.result))
                };
                let row = h_flex()
                    .id(("history", ix))
                    .group(group.clone())
                    .size_full()
                    .px_2()
                    .gap_2()
                    .rounded(theme.radius)
                    .cursor_pointer()
                    .when(selected, |this| this.bg(theme.accent))
                    .child(if entry.failed {
                        icon("circle-x").size_4().flex_none().text_color(theme.red)
                    } else {
                        icon("circle-check").size_4().flex_none().text_color(theme.green.opacity(0.8))
                    })
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap(px(2.))
                            .child(
                                div()
                                    .truncate()
                                    .font_family(theme.mono_font_family.clone())
                                    .text_size(em(12.5))
                                    .child(one_line(&entry.sql)),
                            )
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(div().flex_none().child(ago(self.now.saturating_sub(entry.at))))
                                    .child("·")
                                    .child(result)
                                    .when(self.everywhere, |this| {
                                        this.child("·").child(
                                            div().min_w_0().truncate().child(entry.place.label()),
                                        )
                                    }),
                            ),
                    )
                    .child(
                        h_flex()
                            .flex_none()
                            .gap_1()
                            .when(!selected, |this| {
                                this.invisible().group_hover(group, |this| this.visible())
                            })
                            .when(runs, |this| {
                                this.child(
                                    Button::new(("history-run", ix))
                                        .ghost()
                                        .xsmall()
                                        .icon(icon("play"))
                                        .tooltip("Run again")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.take(ix, true, cx);
                                        })),
                                )
                            })
                            .child(
                                Button::new(("history-remove", ix))
                                    .ghost()
                                    .xsmall()
                                    .icon(icon("x"))
                                    .tooltip("Remove from the history")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.remove(ix, cx);
                                    })),
                            ),
                    )
                    .on_mouse_move(cx.listener(move |this, _, _, cx| {
                        if this.selected != ix {
                            this.selected = ix;
                            cx.notify();
                        }
                    }))
                    .on_click(cx.listener(move |this, _, _, cx| this.take(ix, false, cx)));
                div().w_full().h(em(48.)).px_2().child(row).into_any_element()
            })
            .collect()
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let scope = |id: &'static str, label: &'static str, everywhere: bool| {
            Button::new(id)
                .ghost()
                .xsmall()
                .label(label)
                .selected(self.everywhere == everywhere)
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.everywhere = everywhere;
                    this.filter(cx);
                    this.search.update(cx, |search, cx| search.focus(window, cx));
                }))
        };
        h_flex()
            .flex_none()
            .h(em(46.))
            .px_3()
            .gap_2()
            .border_b_1()
            .border_color(theme.border)
            .child(icon("search").size_4().flex_none().text_color(theme.muted_foreground))
            .child(div().flex_1().min_w_0().child(Input::new(&self.search).appearance(false)))
            .child(scope("history-here", "This database", false))
            .child(scope("history-everywhere", "All databases", true))
    }

    fn render_footer(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let command = if cfg!(target_os = "macos") { "⌘ Enter" } else { "Ctrl+Enter" };
        let entry = self.entry(self.selected);
        let hint = |keys: &'static str, text: &'static str| {
            h_flex().gap_1().child(div().text_color(theme.foreground).child(keys)).child(text)
        };
        let any = self.entries.iter().flatten().any(|e| self.everywhere || e.place == self.place);
        let count = self.shown.len();
        h_flex()
            .flex_none()
            .h(em(36.))
            .px_3()
            .gap_4()
            .border_t_1()
            .border_color(theme.border)
            .text_xs()
            .text_color(theme.muted_foreground)
            .when(entry.is_some(), |this| this.child(hint("Enter", "open")))
            .when(entry.is_some_and(|entry| self.can_run(entry)), |this| {
                this.child(hint(command, "run again"))
            })
            .child(div().flex_1())
            .child(match count {
                1 => "1 query".to_string(),
                _ => format!("{} queries", thousands(count as u64)),
            })
            .when(any, |this| {
                let button = Button::new("history-clear").xsmall();
                this.child(if self.clearing {
                    let label = if self.everywhere {
                        "Forget the queries of all databases?"
                    } else {
                        "Forget all queries of this database?"
                    };
                    button.danger().label(label).on_click(cx.listener(|this, _, _, cx| this.clear(cx)))
                } else {
                    button.ghost().icon(icon("eraser")).label("Clear").on_click(cx.listener(|this, _, _, cx| {
                        this.clearing = true;
                        cx.notify();
                    }))
                })
            })
    }
}

/// The beginning of a text without its line breaks.
fn one_line(text: &str) -> String {
    let mut line = String::new();
    for word in text.split_whitespace() {
        if !line.is_empty() {
            line.push(' ');
        }
        line.extend(word.chars().take(MAX_LINE));
        if line.len() > MAX_LINE {
            line.push('…');
            break;
        }
    }
    line
}

fn preview(text: &str) -> String {
    match text.char_indices().nth(MAX_PREVIEW) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_string(),
    }
    .replace('\t', "    ")
}

impl Render for HistoryView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let header = self.render_header(cx).into_any_element();
        let footer = self.render_footer(cx).into_any_element();
        let theme = cx.theme();
        let list = if self.shown.is_empty() {
            let message = if self.entries.is_none() {
                div()
            } else if !self.search.read(cx).value().trim().is_empty() {
                super::empty_state("search-x", "No query matches.", cx)
            } else {
                super::empty_state("clock", "Queries you run will show up here.", cx)
            };
            message.flex_1().min_h_0().into_any_element()
        } else {
            let rows = cx.processor(|this, range, _, cx| this.render_rows(range, cx));
            uniform_list("history", self.shown.len(), rows)
                .track_scroll(&self.scroll)
                .flex_1()
                .min_h_0()
                .my_2()
                .into_any_element()
        };
        let sql = self.entry(self.selected).map(|entry| preview(&entry.sql));
        div()
            .absolute()
            .inset_0()
            .occlude()
            .flex()
            .flex_col()
            .items_center()
            .pt(em(56.))
            .pb(em(24.))
            .bg(theme.overlay)
            .on_mouse_down(MouseButton::Left, cx.listener(|_, _, _, cx| cx.emit(HistoryEvent::Close)))
            .capture_action(cx.listener(|this, _: &MoveDown, _, cx| this.step(1, cx)))
            .capture_action(cx.listener(|this, _: &MoveUp, _, cx| this.step(-1, cx)))
            .capture_action(cx.listener(|this, _: &MovePageDown, _, cx| this.step(PAGE, cx)))
            .capture_action(cx.listener(|this, _: &MovePageUp, _, cx| this.step(-PAGE, cx)))
            .capture_action(cx.listener(|this, action: &Enter, _, cx| {
                this.take(this.selected, action.secondary, cx);
                cx.stop_propagation();
            }))
            .capture_action(cx.listener(|_, _: &Escape, _, cx| {
                cx.emit(HistoryEvent::Close);
                cx.stop_propagation();
            }))
            .child(
                v_flex()
                    .w(em(760.))
                    .max_w(relative(0.94))
                    .h(em(620.))
                    .min_h_0()
                    .rounded(theme.radius_lg)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.popover)
                    .shadow_lg()
                    .overflow_hidden()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(header)
                    .children(self.error.clone().map(|error| {
                        div().flex_none().p_2().child(super::error_box(error, cx))
                    }))
                    .child(list)
                    .children(sql.map(|sql| {
                        div()
                            .id(("history-preview", self.shown[self.selected]))
                            .flex_none()
                            .h(em(140.))
                            .px_4()
                            .py_2()
                            .overflow_y_scroll()
                            .border_t_1()
                            .border_color(theme.border)
                            .bg(theme.background)
                            .font_family(theme.mono_font_family.clone())
                            .text_size(em(12.5))
                            .child(sql)
                    }))
                    .child(footer),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::prelude::v1::test;

    #[test]
    fn shortens_statements() {
        assert_eq!(one_line("select\n\t1,  2 "), "select 1, 2");
        let long = one_line(&"ä".repeat(10_000));
        assert_eq!(long.chars().count(), MAX_LINE + 1);
        assert_eq!(preview("a\n\tb"), "a\n    b");
        assert_eq!(preview(&"ä".repeat(10_000)).chars().count(), MAX_PREVIEW + 1);
    }
}
