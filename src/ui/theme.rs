//! Fonts, the text size and the two color themes.

use crate::db::config::Settings;
use gpui_kit::component::{Theme, ThemeMode, ThemeSet};
use gpui_kit::*;
use std::{borrow::Cow, ops::RangeInclusive, rc::Rc, time::Duration};

pub fn init(settings: &Settings, cx: &mut App) {
    let percent = settings.text_size.unwrap_or(100).clamp(*ZOOM.start(), *ZOOM.end());
    cx.set_global(Zoom { percent, save: None });
    let fonts: [&'static [u8]; 5] = [
        include_bytes!("../../assets/fonts/Inter-Regular.ttf"),
        include_bytes!("../../assets/fonts/Inter-Medium.ttf"),
        include_bytes!("../../assets/fonts/Inter-SemiBold.ttf"),
        include_bytes!("../../assets/fonts/JetBrainsMono-Regular.ttf"),
        include_bytes!("../../assets/fonts/JetBrainsMono-Medium.ttf"),
    ];
    if let Err(error) = cx.text_system().add_fonts(fonts.map(Cow::Borrowed).to_vec()) {
        eprintln!("skibidi-rizz-db: could not load the bundled fonts: {error}");
    }
    let set: ThemeSet = serde_json::from_str(include_str!("../../assets/themes.json"))
        .expect("the bundled themes are valid");
    Theme::update(cx, |theme| {
        // Clear of the toolbar buttons, the status bar and the one with Save.
        theme.notification.placement = gpui_kit::Anchor::BottomRight;
        theme.notification.margins.bottom = px(78.);
        theme.notification.width = px(320.);
        for config in set.themes {
            let config = Rc::new(config);
            if config.mode == ThemeMode::Dark {
                theme.dark_theme = config;
            } else {
                theme.light_theme = config;
            }
        }
    });
    set_light(settings.light, cx);
}

pub fn set_light(light: bool, cx: &mut App) {
    Theme::change(if light { ThemeMode::Light } else { ThemeMode::Dark }, None, cx);
    apply_zoom(cx);
}

// Text size

/// The size of normal text, which is also what `rems` count in.
const TEXT_SIZE: f32 = 14.;
/// The size of text in the SQL editor.
const CODE_SIZE: f32 = 13.;
const ZOOM: RangeInclusive<u32> = 50..=200;
const ZOOM_STEP: u32 = 10;

struct Zoom {
    percent: u32,
    /// Waits for the last of several steps.
    save: Option<Task<()>>,
}

impl Global for Zoom {}

/// The text size, where 1 is normal. Everything else grows along.
pub fn zoom(cx: &App) -> f32 {
    zoom_percent(cx) as f32 / 100.
}

pub fn zoom_percent(cx: &App) -> u32 {
    cx.try_global::<Zoom>().map_or(100, |zoom| zoom.percent)
}

/// A length in pixels at the normal text size.
pub fn em(pixels: f32) -> Rems {
    rems(pixels / TEXT_SIZE)
}

fn apply_zoom(cx: &mut App) {
    let size = px(TEXT_SIZE * zoom(cx));
    Theme::update(cx, |theme| {
        theme.font_size = size;
        theme.mono_font_size = size * (CODE_SIZE / TEXT_SIZE);
    });
    cx.refresh_windows();
}

fn stepped(percent: u32, larger: bool) -> u32 {
    let next = if larger { percent + ZOOM_STEP } else { percent.saturating_sub(ZOOM_STEP) };
    next.clamp(*ZOOM.start(), *ZOOM.end())
}

pub fn step_zoom(larger: bool, cx: &mut App) {
    set_zoom(stepped(zoom_percent(cx), larger), cx);
}

pub fn set_zoom(percent: u32, cx: &mut App) {
    if percent == zoom_percent(cx) {
        return;
    }
    let save = cx.spawn(async move |cx| {
        cx.background_executor().timer(Duration::from_millis(600)).await;
        cx.update(save_zoom);
    });
    cx.set_global(Zoom { percent, save: Some(save) });
    apply_zoom(cx);
}

/// Writes a changed text size to the settings.
pub fn save_zoom(cx: &mut App) {
    if !cx.has_global::<Zoom>() || cx.global_mut::<Zoom>().save.take().is_none() {
        return;
    }
    let percent = zoom_percent(cx);
    Settings::update_later(move |settings| settings.text_size = Some(percent));
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::prelude::v1::test;

    #[test]
    fn text_size_stays_in_range() {
        assert_eq!(stepped(100, true), 110);
        assert_eq!(stepped(100, false), 90);
        assert_eq!(stepped(200, true), 200);
        assert_eq!(stepped(50, false), 50);
        assert_eq!(stepped(0, false), 50);
    }
}
