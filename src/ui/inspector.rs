//! Side panel that shows every field of one row in full.

use super::{
    grid::{self, Cell, Grid, GridEvent, Source},
    column_glyph, em, empty_state, icon, thousands,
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
