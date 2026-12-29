//! Side panel that shows every field of one row in full.

use super::{
    grid::{self, Cell, Grid, GridEvent, Source},
    column_glyph, em, empty_state, icon, one_line, thousands,
};
use crate::db::{Kind, rows::{is_abbreviated, pretty_json}};
use gpui_kit::component::{
    ActiveTheme as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

/// Longer values are cut for display; copying still takes all of it.
const MAX_SHOWN: usize = 20_000;

/// Values with more lines than this can be folded.
const FOLDABLE_LINES: usize = 4;

/// Values with more lines than this are folded until they are opened.
const FOLDED_LINES: usize = 15;

/// About as many characters fit on a line at the normal width of the panel.
const LINE_CHARS: usize = 40;

pub fn render<S: Source>(
    grid: &Entity<Grid<S>>,
    close: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    cx: &App,
) -> impl IntoElement {
    let theme = cx.theme();
    let state = grid.read(cx);
    let row = state.selection().map(|s| s.head().0);
    let fields: Vec<_> = row
        .into_iter()
        .flat_map(|row| {
            state.columns().iter().enumerate().map(move |(col, column)| (row, col, column))
        })
        .map(|(row, col, column)| {
            let cell = state.source.cell(row, col);
            let value = match cell {
                Cell::Text(text) => Some(text.to_string()),
                _ => None,
            };
            let shown = match (&cell, &value) {
                (Cell::Loading, _) => "Loading…".to_string(),
                (Cell::Unset(label), _) => label.to_string(),
                (_, None) => "NULL".to_string(),
                (_, Some(text)) => pretty(text, column.kind),
            };
            let empty = value.as_ref().is_some_and(|v| v.is_empty());
            let is_null = value.is_none();
            let lines = if is_null { 1 } else { line_count(&shown) };
            // `None` when the value is too short to be folded.
            let folded = (lines > FOLDABLE_LINES)
                .then(|| state.folded(col).unwrap_or(lines > FOLDED_LINES));
            let shown = match folded {
                Some(true) => {
                    let start: String = shown.chars().take(400).collect();
                    // Without the indentation, which would only leave gaps.
                    one_line(&start.split_whitespace().collect::<Vec<_>>().join(" "))
                }
                _ => shown,
            };
            let group = SharedString::from(format!("field-{col}"));
            v_flex()
                .group(group.clone())
                .px_3()
                .py_2()
                .gap_1()
                .border_b_1()
                .border_color(theme.table_row_border)
                .child(
                    h_flex()
                        .h_5()
                        .gap_2()
                        .text_xs()
                        .child(
                            h_flex()
                                .id(("fold", col))
                                .flex_1()
                                .min_w_0()
                                .h_full()
                                .gap_2()
                                .child(column_glyph(
                                    column.kind,
                                    state.keys.get(col) == Some(&true),
                                    state.is_link(col),
                                    theme,
                                ))
                                .child(
                                    div()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme.muted_foreground)
                                        .child(column.name.clone()),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_color(theme.muted_foreground.opacity(0.6))
                                        .child(column.type_name.clone()),
                                )
                                .when_some(folded, |this, folded| {
                                    let grid = grid.clone();
                                    let chevron =
                                        if folded { "chevron-right" } else { "chevron-down" };
                                    this.cursor_pointer()
                                        .child(
                                            div()
                                                .flex_none()
                                                .text_color(theme.muted_foreground.opacity(0.6))
                                                .child(format!("{} lines", thousands(lines as u64))),
                                        )
                                        .child(
                                            icon(chevron)
                                                .size_3p5()
                                                .flex_none()
                                                .text_color(theme.muted_foreground),
                                        )
                                        .on_click(move |_, _, cx| {
                                            grid.update(cx, |grid, cx| grid.fold(col, !folded, cx))
                                        })
                                }),
                        )
                        .when_some(state.jump_from(row, col), |this, jump| {
                            let grid = grid.clone();
                            this.child(
                                Button::new(("open-related", col))
                                    .ghost()
                                    .xsmall()
                                    .icon(icon("arrow-up-right"))
                                    .tooltip(format!("Open row in {}", state.jumps[jump].label))
                                    .on_click(move |_, _, cx| {
                                        grid.update(cx, |_, cx| {
                                            cx.emit(GridEvent::Follow { row, jump })
                                        })
                                    }),
                            )
                        })
                        .when_some(value, |this, value| {
                            let grid = grid.clone();
                            this.child(
                                div().invisible().group_hover(group, |s| s.visible()).child(
                                    Button::new(("copy", col))
                                        .ghost()
                                        .xsmall()
                                        .icon(icon("copy"))
                                        .tooltip("Copy value")
                                        .on_click(move |_, _, cx| {
                                            let copied = grid::copy_text(value.clone(), cx);
                                            let problem = copied.err().or_else(|| {
                                                is_abbreviated(&value).then(|| grid::CUT.into())
                                            });
                                            if let Some(problem) = problem {
                                                grid.update(cx, |_, cx| {
                                                    cx.emit(GridEvent::Copied(Err(problem)))
                                                })
                                            }
                                        }),
                                ),
                            )
                        }),
                )
                .child(
                    div()
                        .font_family(theme.mono_font_family.clone())
                        .text_size(em(12.5))
                        .when(folded == Some(true), |this| this.truncate())
                        .when(is_null || empty, |this| {
                            this.text_color(theme.muted_foreground.opacity(0.6))
                        })
                        .child(if empty { "(empty)".to_string() } else { shown }),
                )
        })
        .collect();
    // The rows of other tables that refer to this one.
    let related: Vec<_> = row
        .into_iter()
        .flat_map(|row| state.jumps.iter().enumerate().map(move |(ix, jump)| (row, ix, jump)))
        .filter(|(row, _, jump)| jump.incoming && state.can_follow(*row, jump))
        .map(|(row, ix, jump)| {
            let grid = grid.clone();
            Button::new(("related", ix))
                .ghost()
                .small()
                .icon(icon("arrow-up-right"))
                .label(jump.label.clone())
                .on_click(move |_, _, cx| {
                    grid.update(cx, |_, cx| cx.emit(GridEvent::Follow { row, jump: ix }))
                })
        })
        .collect();
    v_flex()
        .size_full()
        .bg(theme.sidebar)
        .child(
            h_flex()
                .h(em(34.))
                .flex_none()
                .pl_3()
                .pr_1()
                .border_b_1()
                .border_color(theme.border)
                .gap_2()
                .text_sm()
                .child(icon("rows-3").size_3p5().flex_none().text_color(theme.primary))
                .child(div().flex_1().font_weight(FontWeight::MEDIUM).child(match row {
                    Some(row) => format!("Row {}", thousands(row + 1)),
                    None => "Row details".to_string(),
                }))
                .child(
                    Button::new("close-inspector")
                        .ghost()
                        .xsmall()
                        .icon(icon("x"))
                        .tooltip("Close")
                        .on_click(close),
                ),
        )
        .child(if fields.is_empty() {
            empty_state("mouse-pointer-click", "Select a row to see all of its fields.", cx)
                .flex_1()
                .into_any_element()
        } else {
            v_flex()
                .id("fields")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .children(fields)
                .when(!related.is_empty(), |this| {
                    this.child(
                        v_flex()
                            .px_3()
                            .py_2()
                            .gap_1()
                            .items_start()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.muted_foreground)
                                    .child("Rows in other tables"),
                            )
                            .children(related),
                    )
                })
                .into_any_element()
        })
}

fn pretty(text: &str, kind: Kind) -> String {
    let looks_like_json = kind == Kind::Json || text.starts_with(['{', '[']);
    let formatted = (looks_like_json && text.len() <= MAX_SHOWN)
        .then(|| pretty_json(text))
        .flatten()
        .unwrap_or_else(|| text.to_string());
    match formatted.char_indices().nth(MAX_SHOWN) {
        Some((end, _)) => format!("{}…", &formatted[..end]),
        None => formatted,
    }
}

/// About how many lines a value takes up, with those too long for the panel wrapped.
fn line_count(text: &str) -> usize {
    text.lines().map(|line| line.chars().count().div_ceil(LINE_CHARS).max(1)).sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::prelude::v1::test;

    #[test]
    fn counts_lines() {
        assert_eq!(line_count(""), 0);
        assert_eq!(line_count("short"), 1);
        assert_eq!(line_count("a\n\nb"), 3);
        // Long text without any line break is just as much to scroll past.
        assert_eq!(line_count(&"ü".repeat(LINE_CHARS)), 1);
        assert_eq!(line_count(&"ü".repeat(LINE_CHARS * 20 + 1)), 21);
        assert_eq!(line_count(&pretty(r#"{"a":[1,2],"b":{}}"#, Kind::Json)), 7);
    }
}
