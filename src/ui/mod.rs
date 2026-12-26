pub mod connect;
mod databases;
mod design;
pub mod export;
pub mod grid;
mod history;
mod import;
pub mod inspector;
pub mod query;
mod secrets;
pub mod shell;
pub mod table;
pub mod theme;
pub mod workspace;

use crate::db::Engine;
use gpui_kit::component::{ActiveTheme as _, Icon, h_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use std::{borrow::Cow, time::Duration};
pub use theme::{em, zoom};

/// The icon set plus the logos of the engines.
pub struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        let logo: &[u8] = match path {
            "engines/sqlite.svg" => include_bytes!("../../assets/engines/sqlite.svg"),
            "engines/postgres.svg" => include_bytes!("../../assets/engines/postgres.svg"),
            "engines/mysql.svg" => include_bytes!("../../assets/engines/mysql.svg"),
            _ => return gpui_kit::assets::AllAssets.load(path),
        };
        Ok(Some(Cow::Borrowed(logo)))
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        gpui_kit::assets::AllAssets.list(path)
    }
}

/// Any icon of the Lucide set by its name.
pub fn icon(name: &str) -> Icon {
    Icon::empty().path(format!("icons/{name}.svg"))
}

pub fn engine_color(engine: Engine) -> Hsla {
    match engine {
        Engine::Sqlite => rgb(0x38bdf8).into(),
        Engine::Postgres => rgb(0x818cf8).into(),
        Engine::Mysql => rgb(0xfb923c).into(),
    }
}

/// A rounded tile with the engine's logo.
pub fn engine_badge(engine: Engine, side: f32) -> Div {
    let color = engine_color(engine);
    let logo = match engine {
        Engine::Sqlite => "engines/sqlite.svg",
        Engine::Postgres => "engines/postgres.svg",
        Engine::Mysql => "engines/mysql.svg",
    };
    h_flex()
        .flex_none()
        .size(em(side))
        .justify_center()
        .rounded(em(side * 0.28))
        .bg(color.opacity(0.14))
        .child(svg().path(logo).size(em(side * 0.66)).text_color(color))
}

/// `1234567` as `1,234,567`.
pub fn thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (ix, digit) in digits.chars().enumerate() {
        if ix > 0 && (digits.len() - ix) % 3 == 0 {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// A name as it is shown in a list. Line breaks would cover the neighbors.
pub fn one_line(name: &str) -> String {
    name.replace(|c: char| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'), " ")
}

/// `1234567` as `1.2M`.
pub fn short_count(n: u64) -> String {
    let (value, unit) = match n {
        0..=999 => return n.to_string(),
        1_000..=999_999 => (n as f64 / 1e3, "K"),
        1_000_000..=999_999_999 => (n as f64 / 1e6, "M"),
        _ => (n as f64 / 1e9, "B"),
    };
    // Rounding down keeps 999,999 from turning into 1000K.
    let value = (value * 10.).floor() / 10.;
    if value >= 10. { format!("{}{unit}", value as u64) } else { format!("{value}{unit}") }
}

pub fn duration(elapsed: Duration) -> String {
    let ms = elapsed.as_secs_f64() * 1000.;
    match ms {
        ..10. => format!("{ms:.1} ms"),
        10. ..1000. => format!("{ms:.0} ms"),
        _ => format!("{:.2} s", ms / 1000.),
    }
}

/// How long ago something was, such as `5 min ago`.
pub fn ago(seconds: u64) -> String {
    const HOUR: u64 = 3600;
    const DAY: u64 = 24 * HOUR;
    let several = |n: u64, unit: &str| format!("{n} {unit}{} ago", if n == 1 { "" } else { "s" });
    match seconds {
        ..60 => "Just now".into(),
        60..HOUR => format!("{} min ago", seconds / 60),
        HOUR..DAY => several(seconds / HOUR, "hour"),
        _ => match seconds / DAY {
            days @ ..14 => several(days, "day"),
            days @ 14..61 => several(days / 7, "week"),
            days @ 61..730 => several(days / 30, "month"),
            days => several(days / 365, "year"),
        },
    }
}

/// An error message box that wraps long server messages.
pub fn error_box(message: impl Into<SharedString>, cx: &App) -> Div {
    let theme = cx.theme();
    h_flex()
        .items_start()
        .gap_2()
        .px_3()
        .py_2()
        .rounded(theme.radius)
        .border_1()
        .border_color(theme.red.opacity(0.3))
        .bg(theme.red.opacity(0.08))
        .text_sm()
        .text_color(theme.foreground)
        .child(icon("circle-alert").size_4().mt(px(2.)).flex_none().text_color(theme.red))
        .child(div().flex_1().min_w_0().child(message.into()))
}

/// A thin line that signals work in progress without moving the layout.
pub fn progress_line(active: bool, cx: &App) -> Div {
    let color = cx.theme().primary;
    div().h(px(2.)).w_full().flex_none().when(active, |this| {
        this.child(
            div().h_full().w(relative(0.3)).bg(color).rounded_full().with_animation(
                "progress",
                Animation::new(Duration::from_millis(900)).repeat().with_easing(ease_in_out),
                |bar, t| bar.ml(relative(t * 0.7)),
            ),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::prelude::v1::test;

    #[test]
    fn formats_numbers() {
        assert_eq!(thousands(0), "0");
        assert_eq!(thousands(999), "999");
        assert_eq!(thousands(1_234_567), "1,234,567");
        assert_eq!(one_line("a\r\nb\tc ü"), "a  b c ü");
        assert_eq!(short_count(999), "999");
        assert_eq!(short_count(1_500), "1.5K");
        assert_eq!(short_count(999_999), "999K");
        assert_eq!(short_count(5_000_000), "5M");
        assert_eq!(ago(59), "Just now");
        assert_eq!(ago(3599), "59 min ago");
        assert_eq!(ago(3600), "1 hour ago");
        assert_eq!(ago(47 * 3600), "1 day ago");
        assert_eq!(ago(20 * 24 * 3600), "2 weeks ago");
        assert_eq!(ago(800 * 24 * 3600), "2 years ago");
        assert_eq!(duration(Duration::from_micros(1500)), "1.5 ms");
        assert_eq!(duration(Duration::from_millis(1500)), "1.50 s");
    }
}
