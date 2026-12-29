#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

// GPUI's macros refer to the crate by this name.
extern crate gpui_kit as gpui;

mod db;
#[cfg(target_os = "linux")]
mod graphics;
mod install;
mod ui;

use db::{ConnectionConfig, config::Settings};
use gpui_kit::component::input::ShowCompletions;
use gpui_kit::component::TitleBar;
use gpui_kit::*;
use ui::{grid, query, shell, table, workspace};

const USAGE: &str = "\
Skibidi Rizz DB – a fast database client for SQLite, PostgreSQL and MySQL

Usage:
  skibidi-rizz-db                Open the database that was used last
  skibidi-rizz-db FILE           Open a SQLite database
  skibidi-rizz-db URL            Open postgres://… or mysql://…
  skibidi-rizz-db --install      Add it to the applications menu (Linux)
  skibidi-rizz-db --uninstall    Remove it again
  skibidi-rizz-db --version";

fn main() {
    let argument = std::env::args_os().nth(1).map(|argument| {
        argument.into_string().unwrap_or_else(|argument| {
            fail(&format!("The name {} is not valid UTF-8", argument.display()))
        })
    });
    let mut open = None;
    match argument.as_deref() {
        None => {}
        Some("-h" | "--help") => return println!("{USAGE}"),
        Some("-V" | "--version") => return println!("skibidi-rizz-db {}", env!("CARGO_PKG_VERSION")),
        Some(flag @ ("--install" | "--uninstall")) => {
            let result = if flag == "--install" { install::install() } else { install::uninstall() };
            match result {
                Ok(message) => return println!("{message}"),
                Err(error) => fail(&error),
            }
        }
        Some(flag) if flag.starts_with("--") => fail(&format!("Unknown option {flag}\n\n{USAGE}")),
        Some(target) => match ConnectionConfig::parse(target) {
            Ok(config) => open = Some(config.normalized()),
            Err(error) => fail(&error),
        },
    }

    // Without one, GPUI would run on forever without a window.
    if cfg!(any(target_os = "linux", target_os = "freebsd"))
        && std::env::var_os("DISPLAY").is_none_or(|display| display.is_empty())
    {
        fail("Skibidi Rizz DB needs a desktop, but DISPLAY is not set. On Wayland, XWayland has to be installed.");
    }

    #[cfg(target_os = "linux")]
    let left_out_drivers = graphics::choose();
    Settings::move_old_folder();
    gpui_kit::application().with_assets(ui::Assets).run(move |cx| {
        gpui_kit::init(cx);
        ui::theme::init(&Settings::load(), cx);
        bind_keys(cx);
        cx.on_action(|_: &shell::Quit, cx| shell::quit(cx));
        cx.on_action(|_: &shell::LargerText, cx| ui::theme::step_zoom(true, cx));
        cx.on_action(|_: &shell::SmallerText, cx| ui::theme::step_zoom(false, cx));
        cx.on_action(|_: &shell::ResetText, cx| ui::theme::set_zoom(100, cx));
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::centered(None, size(px(1360.), px(860.)), cx)),
            window_min_size: Some(size(px(760.), px(480.))),
            app_id: Some("skibidi-rizz-db".into()),
            ..TitleBar::window_options()
        };
        let window = gpui_kit::open_window(options, cx, move |window, cx| {
            cx.new(|cx| shell::Shell::new(open, window, cx))
        });
        cx.spawn(async move |_| {
            if let Err(error) = window.await {
                #[cfg(target_os = "linux")]
                if left_out_drivers {
                    eprintln!("skibidi-rizz-db: trying the other graphics drivers: {error}");
                    let error = graphics::restart_with_all();
                    eprintln!("skibidi-rizz-db: could not start again: {error}");
                }
                fail(&format!(
                    "Skibidi Rizz DB could not open a window. It needs a driver for Vulkan or OpenGL.\n{error}"
                ));
            }
        })
        .detach();
        cx.activate(true);
    });
}

fn fail(message: &str) -> ! {
    eprintln!("{message}");
    std::process::exit(1)
}

/// A shortcut with the platform's main modifier key.
macro_rules! command {
    ($key:literal) => {
        if cfg!(target_os = "macos") { concat!("cmd-", $key) } else { concat!("ctrl-", $key) }
    };
}

/// ⌘ H hides the program on a Mac.
const HISTORY: &str = if cfg!(target_os = "macos") { "cmd-y" } else { "ctrl-h" };

fn bind_keys(cx: &mut App) {
    let workspace = Some("Workspace");
    cx.bind_keys([
        KeyBinding::new(command!("q"), shell::Quit, None),
        KeyBinding::new(command!("="), shell::LargerText, None),
        KeyBinding::new(command!("+"), shell::LargerText, None),
        KeyBinding::new(command!("-"), shell::SmallerText, None),
        KeyBinding::new(command!("0"), shell::ResetText, None),
        // The number pad.
        KeyBinding::new(command!("add"), shell::LargerText, None),
        KeyBinding::new(command!("subtract"), shell::SmallerText, None),
        KeyBinding::new(command!("t"), workspace::NewQuery, workspace),
        KeyBinding::new(command!("w"), workspace::CloseTab, workspace),
        KeyBinding::new("ctrl-tab", workspace::NextTab, workspace),
        KeyBinding::new("ctrl-shift-tab", workspace::PreviousTab, workspace),
        KeyBinding::new("f5", workspace::Refresh, workspace),
        KeyBinding::new(command!("r"), workspace::Refresh, workspace),
        KeyBinding::new(command!("p"), workspace::OpenPalette, workspace),
        KeyBinding::new(command!("shift-f"), workspace::FindTable, workspace),
        KeyBinding::new(command!("f"), workspace::FilterRows, workspace),
        KeyBinding::new(HISTORY, workspace::ShowHistory, workspace),
        // Text boxes use the same keys for replacing.
        KeyBinding::new(HISTORY, workspace::ShowHistory, Some("Workspace > Input")),
        KeyBinding::new("ctrl-space", ShowCompletions, Some("QueryView > Input")),
        KeyBinding::new("tab", grid::NextCell, Some("Grid")),
        KeyBinding::new("shift-tab", grid::PreviousCell, Some("Grid")),
        KeyBinding::new(command!("s"), table::SaveChanges, workspace),
        KeyBinding::new(command!("enter"), query::RunStatement, Some("QueryView > Input")),
        KeyBinding::new(command!("shift-enter"), query::RunAll, Some("QueryView > Input")),
        KeyBinding::new(command!("enter"), query::RunStatement, Some("QueryView")),
        KeyBinding::new("f5", query::RunStatement, Some("QueryView")),
    ]);
}
