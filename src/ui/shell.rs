//! The window: title bar plus either the start screen or a workspace.

use super::{
    connect::{ConnectView, Connected},
    databases, em, engine_badge, icon, theme,
    workspace::{Workspace, WorkspaceEvent},
};
use crate::db::{ConnectionConfig, config::Settings};
use gpui_kit::component::{
    ActiveTheme as _, Sizable as _, TitleBar,
    button::{Button, ButtonVariants as _},
    h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use std::rc::{Rc, Weak};

actions!(shell, [Quit, LargerText, SmallerText, ResetText]);

enum Screen {
    Connect(Entity<ConnectView>),
    Workspace(Entity<Workspace>),
}

/// The window, for shortcuts that work anywhere in the program.
struct Current(AnyWindowHandle, WeakEntity<Shell>);

impl Global for Current {}

/// Ends the program, but not without asking when that loses changes.
pub fn quit(cx: &mut App) {
    // The window is in use while it handles a shortcut.
    cx.defer(|cx| {
        let Some(Current(window, shell)) = cx.try_global::<Current>() else { return cx.quit() };
        let (window, shell) = (*window, shell.clone());
        let asked = window.update(cx, |_, window, cx| {
            shell.update(cx, |shell, cx| shell.leave(window, cx, |_, _, cx| cx.quit()))
        });
        if !matches!(asked, Ok(Ok(()))) {
            cx.quit();
        }
    });
}

pub struct Shell {
    screen: Screen,
    /// Wheel motion with Ctrl held that did not add up to a step yet.
    wheel: f32,
    /// Alive as long as the question about unsaved changes is open.
    asked: Weak<()>,
    _subscription: Subscription,
}

impl Shell {
    pub fn new(
        open: Option<ConnectionConfig>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        window.set_window_title("Skibidi Rizz DB");
        let (connect, subscription) = Self::connect_view(window, cx);
        connect.update(cx, |connect, cx| match open {
            Some(config) => connect.connect(config, true, true, window, cx),
            None => connect.resume(window, cx),
        });
        cx.on_app_quit(|this, cx| {
            this.save(cx);
            theme::save_zoom(cx);
            Settings::flush();
            async {}
        })
        .detach();
        cx.set_global(Current(window.window_handle(), cx.weak_entity()));
        window.on_window_should_close(cx, |_, cx| {
            quit(cx);
            false
        });
        Self { screen: Screen::Connect(connect), wheel: 0., asked: Weak::new(), _subscription: subscription }
    }

    /// Does something that closes all tables.
    fn leave(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        proceed: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) {
        let unsaved = match &self.screen {
            Screen::Workspace(workspace) => workspace.read(cx).unsaved(cx),
            Screen::Connect(_) => Vec::new(),
        };
        if unsaved.is_empty() {
            return proceed(self, window, cx);
        }
        if self.asked.strong_count() > 0 {
            return;
        }
        let open = Rc::new(());
        self.asked = Rc::downgrade(&open);
        let shell = cx.entity();
        databases::ask_discard(&unsaved, window, cx, move |window, cx| {
            let _ = &open;
            shell.update(cx, |shell, cx| proceed(shell, window, cx))
        });
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        if let Screen::Workspace(workspace) = &self.screen {
            workspace.update(cx, |workspace, cx| workspace.save_now(cx));
        }
    }

    fn connect_view(
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (Entity<ConnectView>, Subscription) {
        let view = cx.new(|cx| ConnectView::new(window, cx));
        let subscription =
            cx.subscribe_in(&view, window, |this, _, event: &Connected, window, cx| {
                let (db, schema) = (event.db.clone(), event.schema.clone());
                window.set_window_title(&format!("{} – Skibidi Rizz DB", db.config.display_name()));
                let workspace = cx.new(|cx| Workspace::new(db, schema, window, cx));
                this._subscription =
                    cx.subscribe_in(&workspace, window, |this, _, event, window, cx| match event {
                        WorkspaceEvent::Disconnect => this.leave(window, cx, Self::disconnect),
                        WorkspaceEvent::ToggleTheme => this.toggle_theme(cx),
                    });
                this.screen = Screen::Workspace(workspace);
                cx.notify();
            });
        (view, subscription)
    }

    fn disconnect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.save(cx);
        window.set_window_title("Skibidi Rizz DB");
        let (view, subscription) = Self::connect_view(window, cx);
        self.screen = Screen::Connect(view);
        self._subscription = subscription;
        cx.notify();
    }

    fn toggle_theme(&mut self, cx: &mut Context<Self>) {
        let light = cx.theme().is_dark();
        theme::set_light(light, cx);
        Settings::update_later(move |settings| settings.light = light);
        cx.notify();
    }

    /// Ctrl and the mouse wheel change the text size.
    fn wheel(&mut self, delta: ScrollDelta, cx: &mut Context<Self>) {
        let delta = match delta {
            ScrollDelta::Lines(lines) => lines.y,
            // Touchpads report many small movements.
            ScrollDelta::Pixels(pixels) => f32::from(pixels.y) / 40.,
        };
        if delta * self.wheel < 0. {
            self.wheel = 0.;
        }
        self.wheel += delta;
        if self.wheel.abs() >= 0.99 {
            theme::step_zoom(self.wheel > 0., cx);
            self.wheel = 0.;
        }
    }

    fn render_title(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let name = match &self.screen {
            Screen::Connect(_) => h_flex()
                .gap_2()
                .child(icon("database-zap").size_4().text_color(theme.primary))
                .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).child("Skibidi Rizz DB")),
            Screen::Workspace(workspace) => {
                let db = workspace.read(cx).db();
                h_flex()
                    .gap_2()
                    .min_w_0()
                    .child(
                        Button::new("home")
                            .ghost()
                            .small()
                            .icon(icon("house"))
                            .tooltip("All connections")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.leave(window, cx, Self::disconnect)
                            })),
                    )
                    .child(div().w(px(1.)).h_4().flex_none().bg(theme.border))
                    .child(engine_badge(db.engine(), 20.))
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .truncate()
                            .child(db.config.display_name()),
                    )
                    .child(
                        div()
                            .text_xs()
                            .truncate()
                            .text_color(theme.muted_foreground)
                            .child(db.version.clone()),
                    )
            }
        };
        let theme_icon = if theme.is_dark() { "sun" } else { "moon" };
        let zoom = theme::zoom_percent(cx);
        TitleBar::new().on_close_window(|_, _, cx| quit(cx)).h(em(34.)).child(name).child(
            h_flex()
                .pr_1()
                .gap_1()
                .when(zoom != 100, |this| {
                    this.child(
                        Button::new("zoom")
                            .ghost()
                            .xsmall()
                            .label(format!("{zoom}%"))
                            .tooltip("Back to the normal text size")
                            .on_click(|_, _, cx| theme::set_zoom(100, cx)),
                    )
                })
                .child(
                    Button::new("theme")
                        .ghost()
                        .xsmall()
                        .icon(icon(theme_icon))
                        .tooltip("Switch between light and dark")
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_theme(cx))),
                ),
        )
    }
}

impl Render for Shell {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let shell = cx.entity();
        v_flex()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .font_family(theme.font_family.clone())
            .child(
                // Ahead of everything that would scroll.
                canvas(
                    |_, _, _| {},
                    move |_, _, window, _| {
                        window.on_mouse_event(move |event: &ScrollEvent, phase, _, cx| {
                            if phase == DispatchPhase::Capture && event.modifiers.secondary(cx) {
                                shell.update(cx, |shell, cx| shell.wheel(event.delta, cx));
                                cx.stop_propagation();
                            }
                        })
                    },
                )
                .absolute()
                .size_0(),
            )
            .child(self.render_title(cx))
            .child(div().flex_1().min_h_0().child(match &self.screen {
                Screen::Connect(view) => view.clone().into_any_element(),
                Screen::Workspace(view) => view.clone().into_any_element(),
            }))
    }
}
