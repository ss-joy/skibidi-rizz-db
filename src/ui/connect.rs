//! The start screen: saved connections and the connection form.

use super::{em, engine_badge, empty_state, engine_color, error_box, field_icon, icon, ssl_icon, secrets::{self, OnFailure}};
use crate::db::{
    self, ConnectionConfig, Database, Engine, Schema, SslMode,
    config::{Keep, Settings},
};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    h_flex,
    input::{Input, InputEvent, InputState},
    menu::{DropdownMenu as _, PopupMenuItem},
    notification::Notification,
    v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use std::sync::Arc;

pub struct Connected {
    pub db: Arc<Database>,
    pub schema: Arc<Schema>,
}

pub struct ConnectView {
    saved: Vec<ConnectionConfig>,
    /// Id of the saved connection in the form; empty for a new one.
    editing: String,
    engine: Engine,
    ssl: SslMode,
    save_password: bool,
    /// The password is in the settings file, and shall stay there.
    in_file: bool,
    url: Entity<InputState>,
    name: Entity<InputState>,
    path: Entity<InputState>,
    host: Entity<InputState>,
    port: Entity<InputState>,
    user: Entity<InputState>,
    password: Entity<InputState>,
    database: Entity<InputState>,
    /// Id of the connection being opened, or `Some("")` for the form.
    connecting: Option<String>,
    /// The connection used last, and the database that was open. Set while
    /// that is still to be opened again after the start.
    resume: Option<(ConnectionConfig, String)>,
    /// Tells an attempt that was given up from the current one.
    attempt: usize,
    error: Option<String>,
    _subscriptions: Vec<Subscription>,
}

const NOT_HERE: &str =
    "The password of this connection is not saved on this computer. Enter it once more.";
const NOT_READ: &str = "Your system's password store did not give out the password. \
    Enter it here, or try again.";

impl EventEmitter<Connected> for ConnectView {}

async fn open(config: ConnectionConfig) -> db::Result<(Arc<Database>, Arc<Schema>)> {
    let db = Database::connect(config).await?;
    let schema = db.schema().await?;
    Ok((db, Arc::new(schema)))
}

impl ConnectView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut input = |placeholder: &str, masked: bool| {
            let placeholder = placeholder.to_string();
            cx.new(|cx| InputState::new(window, cx).placeholder(placeholder).masked(masked))
        };
        let url = input("postgres://user:password@host/database", false);
        let name = input("Optional", false);
        let path = input("/path/to/database.db", false);
        let host = input("localhost", false);
        let port = input("5432", false);
        let user = input("postgres", false);
        let password = input("", true);
        let database = input("Optional", false);
        let mut subscriptions = vec![cx.subscribe_in(&url, window, Self::on_url)];
        for field in [&name, &path, &host, &port, &user, &password, &database] {
            subscriptions.push(cx.subscribe_in(field, window, |this, _, event, window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    this.submit(window, cx);
                }
            }));
        }
        let saved = Settings::load().connections;
        Self {
            saved,
            editing: String::new(),
            engine: Engine::Sqlite,
            ssl: SslMode::default(),
            save_password: true,
            in_file: false,
            url,
            name,
            path,
            host,
            port,
            user,
            password,
            database,
            connecting: None,
            resume: None,
            attempt: 0,
            error: Settings::take_problem(),
            _subscriptions: subscriptions,
        }
    }

    // The form

    fn on_url(
        &mut self,
        input: &Entity<InputState>,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            InputEvent::Change => {
                let text = input.read(cx).value();
                if text.contains("://")
                    && let Ok(mut config) = ConnectionConfig::parse(&text)
                {
                    // Everything that a URL does not tell stays as it is.
                    Settings::load().keep_encryption(&mut config);
                    config.id = self.editing.clone();
                    config.name = self.name.read(cx).value().to_string();
                    config.keep = self.saved(&config.id).map_or(Keep::No, |saved| saved.keep);
                    let (save_password, in_file) = (self.save_password, self.in_file);
                    self.fill(&config, window, cx);
                    (self.save_password, self.in_file) = (save_password, in_file);
                }
            }
            InputEvent::PressEnter { .. } => {
                let text = input.read(cx).value();
                if !text.contains("://")
                    && let Ok(config) = ConnectionConfig::parse(&text)
                {
                    self.fill(&config, window, cx);
                }
                self.submit(window, cx);
            }
            _ => {}
        }
    }

    /// Fills the form with another connection than the one in it.
    fn show(&mut self, config: &ConnectionConfig, window: &mut Window, cx: &mut Context<Self>) {
        self.url.update(cx, |input, cx| input.set_value("", window, cx));
        self.fill(config, window, cx);
    }

    fn fill(&mut self, config: &ConnectionConfig, window: &mut Window, cx: &mut Context<Self>) {
        self.editing = config.id.clone();
        self.engine = config.engine;
        self.ssl = config.ssl;
        self.save_password =
            config.id.is_empty() || !config.password.is_empty() || config.keep == Keep::Store;
        self.in_file = config.keep == Keep::File;
        let stored = config.keep == Keep::Store && config.password.is_empty();
        let hint = if stored { "Saved. Type to replace it." } else { "" };
        self.password.update(cx, |input, cx| input.set_placeholder(hint, window, cx));
        self.error = None;
        let port = if config.port == 0 { String::new() } else { config.port.to_string() };
        for (input, value) in [
            (&self.name, &config.name),
            (&self.path, &config.path),
            (&self.host, &config.host),
            (&self.port, &port),
            (&self.user, &config.user),
            (&self.password, &config.password),
            (&self.database, &config.database),
        ] {
            input.update(cx, |input, cx| input.set_value(value.clone(), window, cx));
        }
        self.update_placeholders(window, cx);
        cx.notify();
    }

    fn update_placeholders(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (port, user, url) = match self.engine {
            Engine::Mysql => ("3306", "root", "mysql://user:password@host/database"),
            _ => ("5432", "postgres", "postgres://user:password@host/database"),
        };
        self.url.update(cx, |input, cx| input.set_placeholder(url, window, cx));
        self.port.update(cx, |input, cx| input.set_placeholder(port, window, cx));
        self.user.update(cx, |input, cx| input.set_placeholder(user, window, cx));
    }

    fn config(&self, cx: &App) -> Result<ConnectionConfig, String> {
        let text = |input: &Entity<InputState>| input.read(cx).value().to_string();
        let server = self.engine != Engine::Sqlite;
        let port = text(&self.port);
        let port = match port.trim() {
            port if server && !port.is_empty() => {
                port.parse().map_err(|_| format!("“{port}” is not a valid port"))?
            }
            _ => 0,
        };
        let field = |input: &Entity<InputState>| if server { text(input) } else { String::new() };
        Ok(ConnectionConfig {
            id: self.editing.clone(),
            name: text(&self.name),
            engine: self.engine,
            path: if server { String::new() } else { text(&self.path) },
            host: field(&self.host),
            port,
            user: field(&self.user),
            password: field(&self.password),
            keep: match self.saved(&self.editing) {
                Some(saved) if saved.keep != Keep::File || self.in_file => saved.keep,
                _ => Keep::No,
            },
            database: field(&self.database).trim().to_string(),
            ssl: self.ssl,
        }
        .normalized())
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let url = self.url.read(cx).value();
        // The fields don't have anything from a URL with a mistake.
        let mistake = match self.engine != Engine::Sqlite && url.contains("://") {
            true => ConnectionConfig::parse(&url).err(),
            false => None,
        };
        match mistake.map_or_else(|| self.config(cx), Err) {
            Ok(config) => {
                let save_password = self.save_password;
                self.connect(config, true, save_password, window, cx);
            }
            Err(error) => {
                self.error = Some(error);
                cx.notify();
            }
        }
    }

    /// A saved connection the way it is now. Its password may just have been
    /// put into the password store.
    fn saved(&self, id: &str) -> Option<ConnectionConfig> {
        let is_same = |c: &ConnectionConfig| !id.is_empty() && c.id == id;
        Settings::load().connections.into_iter().find(is_same)
    }

    // Connecting

    /// Opens the database again that was open last.
    pub fn resume(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.resume = Settings::load().last_used();
        if let Some((config, _)) = self.resume.clone() {
            self.connect(config, false, false, window, cx);
        }
    }

    /// Connects and loads the schema. With `remember`, the connection is
    /// saved once it has worked.
    pub fn connect(
        &mut self,
        mut config: ConnectionConfig,
        remember: bool,
        save_password: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.connecting.is_some() {
            return;
        }
        if config.id.is_empty() && config.engine != Engine::Sqlite {
            let saved = Settings::load().connections.into_iter().find(|c| c.same_target(&config));
            if let Some(saved) = saved {
                config.complete_from(saved);
            }
        }
        self.attempt += 1;
        let attempt = self.attempt;
        self.connecting = Some(config.id.clone());
        self.error = None;
        cx.notify();
        let resume = self.resume.as_ref();
        let last = resume.filter(|(saved, last)| {
            saved.id == config.id && saved.same_target(&config) && *last != config.database
        });
        let last = last.map(|(_, last)| last.clone());
        let from_store = config.keep == Keep::Store
            && config.password.is_empty()
            && config.engine != Engine::Sqlite;
        let password = from_store.then(|| secrets::read(&config.id, cx));
        let work = {
            let (mut config, last) = (config.clone(), last.clone());
            async move {
                if let Some(password) = password {
                    config.password = match password.await {
                        Ok(Some(password)) => password,
                        Ok(None) => return Err(NOT_HERE.to_string()),
                        Err(error) => return Err(format!("{NOT_READ}\n{error}")),
                    };
                }
                if let Some(database) = last {
                    let config = ConnectionConfig { database, ..config.clone() };
                    match open(config).await {
                        // The database can be gone, but a server that does not
                        // answer won't do so the second time.
                        Err(error) if !error.contains("did not answer within") => {}
                        result => return result,
                    }
                }
                open(config).await
            }
        };
        let task = db::spawn(work);
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, window, cx| {
                if this.attempt != attempt {
                    return;
                }
                this.connecting = None;
                match result {
                    Ok((db, schema)) => {
                        secrets::move_old(window, cx);
                        this.resume = None;
                        if let Some(last) = last.filter(|last| *last != db.config.database) {
                            let note = format!("“{last}” could not be opened again.");
                            window.push_notification(Notification::info(note), cx);
                        }
                        let db = if remember {
                            this.remember(db, config.database.clone(), save_password, window, cx)
                        } else {
                            db
                        };
                        cx.emit(Connected { db, schema });
                    }
                    Err(error) => {
                        // Let the user fix the details right away.
                        if remember {
                            this.fill(&config, window, cx);
                            this.save_password = save_password;
                        } else {
                            this.show(&config, window, cx);
                        }
                        if error == NOT_HERE || error.starts_with(NOT_READ) {
                            this.password.update(cx, |input, cx| {
                                input.set_placeholder("", window, cx);
                                input.focus(window, cx);
                            });
                        }
                        this.error = Some(error);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Saves the connection and returns the database under its saved id.
    /// `database` is the one that the connection starts with.
    fn remember(
        &mut self,
        db: Arc<Database>,
        database: String,
        save_password: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Arc<Database> {
        let mut config = db.config.clone();
        let is_server = config.engine != Engine::Sqlite;
        let (mut old, mut to_file) = (None, false);
        // Without the form there is no way to say that it should be kept.
        let mut from_form = true;
        let result = Settings::update(|settings| {
            if config.id.is_empty()
                && let Some(same) = settings.connections.iter().find(|c| c.same_target(&config))
            {
                from_form = false;
                config.id = same.id.clone();
                if config.name.is_empty() {
                    config.name = same.name.clone();
                }
            }
            old = settings.connections.iter().find(|c| c.id == config.id).cloned();
            let mut stored = ConnectionConfig { database, ..config.clone() };
            stored.keep = Keep::No;
            stored.password.clear();
            if let Some(old) = &old
                && save_password
                && is_server
            {
                stored.keep = old.keep;
                to_file = old.keep == Keep::File && (config.keep == Keep::File || !from_form);
                match old.keep {
                    Keep::File if to_file && !config.password.is_empty() => {
                        stored.password = config.password.clone();
                    }
                    // Stays where it is until the store has it.
                    _ if old.password == config.password || config.password.is_empty() && !from_form => {
                        stored.password = old.password.clone();
                    }
                    Keep::File => stored.keep = Keep::No,
                    _ => {}
                }
            }
            config.keep = stored.keep;
            config.id = settings.remember(stored);
            self.saved = settings.connections.clone();
        });
        if let Err(error) = result {
            eprintln!("skibidi-rizz-db: {error}");
            let note = Notification::warning(error).title("The connection was not saved");
            window.push_notification(note, cx);
            return db.with_config(config);
        }
        let saves = save_password && is_server && !config.password.is_empty();
        if saves && !to_file {
            let is_new = old.is_none_or(|old| old.password != config.password);
            let on_failure = if is_new && from_form { OnFailure::Offer } else { OnFailure::Quiet };
            secrets::store(config.clone(), on_failure, window, cx);
        } else if config.keep != Keep::Store && old.is_some_and(|old| old.keep == Keep::Store) {
            secrets::forget(&config.id, window, cx);
        }
        db.with_config(config)
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        self.attempt += 1;
        self.connecting = None;
        cx.notify();
    }

    fn forget(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.connecting.as_deref() == Some(id) {
            self.cancel(cx);
        }
        if self.saved(id).is_some_and(|saved| saved.keep == Keep::Store) {
            secrets::forget(id, window, cx);
        }
        let result = Settings::update(|settings| {
            settings.connections.retain(|c| c.id != id);
            settings.drafts.remove(id);
            settings.tabs.remove(id);
            settings.last.take_if(|last| last.connection == id);
            self.saved = settings.connections.clone();
        });
        if let Err(error) = result {
            self.error = Some(error);
        }
        if self.editing == id {
            self.show(&ConnectionConfig::default(), window, cx);
        }
        cx.notify();
    }

    fn browse(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Open".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = paths.await;
            this.update_in(cx, |this, window, cx| match result {
                Ok(Ok(Some(paths))) => {
                    let Some(path) = paths.first() else { return };
                    let path = path.to_string_lossy().into_owned();
                    this.path.update(cx, |input, cx| input.set_value(path, window, cx));
                    this.submit(window, cx);
                }
                Ok(Err(error)) => {
                    this.error = Some(format!("Could not open the file dialog: {error}"));
                    cx.notify();
                }
                _ => {}
            })
            .ok();
        })
        .detach();
    }

    // Rendering

    fn render_saved(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let items = self.saved.iter().map(|config| {
            let id = config.id.clone();
            let group = SharedString::from(format!("saved-{id}"));
            let opening = self.connecting.as_deref() == Some(id.as_str());
            let (open, edit, forget) = (config.clone(), config.clone(), id.clone());
            h_flex()
                .id(group.clone())
                .relative()
                .group(group.clone())
                .px_3()
                .py_2()
                .gap_3()
                .rounded(theme.radius_lg)
                .cursor_pointer()
                .when(self.editing == id, |this| this.bg(theme.secondary))
                .hover(|this| this.bg(theme.secondary_hover))
                .on_click(cx.listener(move |this, _, window, cx| {
                    let open = this.saved(&open.id).unwrap_or_else(|| open.clone());
                    this.connect(open, false, false, window, cx)
                }))
                .child(engine_badge(config.engine, 34.))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .truncate()
                                .text_sm()
                                .font_weight(FontWeight::MEDIUM)
                                .child(config.display_name()),
                        )
                        .child(
                            div()
                                .truncate()
                                // The end of a path tells more than its start.
                                .when(config.engine == Engine::Sqlite, |this| {
                                    this.text_ellipsis_start()
                                })
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(if opening { "Connecting…".into() } else { config.summary() }),
                        ),
                )
                .child(
                    // On top, so that it takes no room from the text.
                    h_flex()
                        .absolute()
                        .right_2()
                        .rounded(theme.radius)
                        .bg(theme.secondary_hover)
                        .invisible()
                        .group_hover(group, |s| s.visible())
                        .child(
                            Button::new("edit")
                                .ghost()
                                .xsmall()
                                .icon(icon("pencil"))
                                .tooltip("Edit")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    let edit = this.saved(&edit.id).unwrap_or_else(|| edit.clone());
                                    this.show(&edit, window, cx);
                                })),
                        )
                        .child(
                            Button::new("forget")
                                .ghost()
                                .xsmall()
                                .icon(icon("trash"))
                                .tooltip("Remove from this list")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.forget(&forget, window, cx);
                                })),
                        ),
                )
        });
        v_flex()
            .w(em(330.))
            .flex_none()
            .h_full()
            .bg(theme.sidebar)
            .border_r_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .px_5()
                    .pt_5()
                    .pb_3()
                    .child(div().flex_1().text_sm().font_weight(FontWeight::SEMIBOLD).child("Connections"))
                    .when(!self.editing.is_empty(), |this| {
                        this.child(
                            Button::new("new")
                                .ghost()
                                .xsmall()
                                .icon(icon("plus"))
                                .label("New")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.show(&ConnectionConfig::default(), window, cx)
                                })),
                        )
                    }),
            )
            .child(if self.saved.is_empty() {
                empty_state("plug", "Connections you open are remembered here.", cx)
                    .flex_1()
                    .px_3()
                    .pb(em(60.))
                    .into_any_element()
            } else {
                v_flex()
                    .id("saved")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px_2()
                    .pb_3()
                    .gap(px(2.))
                    .children(items)
                    .into_any_element()
            })
    }

    fn render_form(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let field = |label: &'static str, input: AnyElement| {
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_1()
                .child(div().text_xs().text_color(muted).child(label))
                .child(input)
        };
        let text = |label: &'static str, glyph: &str, state: &Entity<InputState>| {
            let input = Input::new(state).aria_label(label).prefix(field_icon(glyph, cx));
            field(label, input.into_any_element())
        };
        let row = || h_flex().gap_3().items_end();
        let view = cx.entity();
        let ssl = self.ssl;
        let busy = self.connecting.is_some();

        v_flex()
            .w_full()
            .max_w(em(480.))
            .gap_4()
            .child(
                div()
                    .text_size(em(22.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(if self.editing.is_empty() { "Open a database" } else { "Edit connection" }),
            )
            .child(h_flex().flex_wrap().gap_2().children(Engine::ALL.map(|engine| {
                let selected = self.engine == engine;
                let color = engine_color(engine);
                h_flex()
                    .id(engine.label())
                    .flex_1()
                    .h(em(46.))
                    .px_3()
                    .gap_2()
                    .rounded(theme.radius_lg)
                    .border_1()
                    .border_color(if selected { color } else { theme.border })
                    .when(selected, |this| this.bg(color.opacity(0.07)))
                    .hover(|this| this.bg(color.opacity(0.07)))
                    .cursor_pointer()
                    .text_sm()
                    .font_weight(FontWeight::MEDIUM)
                    .child(engine_badge(engine, 24.))
                    .child(engine.label())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.engine = engine;
                        this.error = None;
                        this.update_placeholders(window, cx);
                        cx.notify();
                    }))
            })))
            .map(|this| {
                if self.engine == Engine::Sqlite {
                    this.child(
                        row().child(text("Database file", "file", &self.path)).child(
                            Button::new("browse")
                                .outline()
                                .icon(icon("folder-open"))
                                .label("Browse…")
                                .disabled(busy)
                                .on_click(cx.listener(|this, _, window, cx| this.browse(window, cx))),
                        ),
                    )
                } else {
                    this.child(field(
                        "Paste a connection URL, or fill in the fields",
                        Input::new(&self.url)
                            .aria_label("Connection URL")
                            .prefix(field_icon("link", cx))
                            .into_any_element(),
                    ))
                    .child(
                        row()
                            .child(text("Host", "server", &self.host))
                            .child(text("Port", "ethernet-port", &self.port).flex_none().w(em(104.))),
                    )
                    .child(row().child(text("User", "user", &self.user)).child(field(
                        "Password",
                        Input::new(&self.password)
                            .mask_toggle()
                            .aria_label("Password")
                            .prefix(field_icon("key-round", cx))
                            .into_any_element(),
                    )))
                    .child(
                        row().child(text("Database", "database", &self.database)).child(
                            field(
                                "Encryption",
                                Button::new("ssl")
                                    .outline()
                                    .accessibility_label(ssl.label())
                                    .child(
                                        h_flex()
                                            .gap_2()
                                            .child(field_icon(ssl_icon(ssl), cx))
                                            .child(ssl.label()),
                                    )
                                    .dropdown_caret(true)
                                    .dropdown_menu(move |mut menu, _, _| {
                                        for mode in SslMode::ALL {
                                            let view = view.clone();
                                            menu = menu.item(
                                                PopupMenuItem::new(mode.label())
                                                    .checked(mode == ssl)
                                                    .on_click(move |_, _, cx| {
                                                        view.update(cx, |this, cx| {
                                                            this.ssl = mode;
                                                            cx.notify();
                                                        })
                                                    }),
                                            );
                                        }
                                        menu
                                    })
                                    .into_any_element(),
                            )
                            .flex_none()
                            .w(em(136.)),
                        ),
                    )
                }
            })
            .child(text("Name", "tag", &self.name))
            .when(self.engine != Engine::Sqlite, |this| {
                this.child(
                    Checkbox::new("save-password")
                        .label("Remember password")
                        .tooltip("Kept in your system's password store")
                        .checked(self.save_password)
                        .on_change(cx.listener(|this, checked, _, cx| {
                            this.save_password = *checked;
                            cx.notify();
                        })),
                )
                .when(self.in_file && self.save_password, |this| {
                    this.child(
                        h_flex()
                            .gap_2()
                            .text_xs()
                            .text_color(muted)
                            .child("Kept unencrypted in the settings file.")
                            .child(
                                Button::new("use-store")
                                    .outline()
                                    .xsmall()
                                    .label("Use the password store")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.in_file = false;
                                        cx.notify();
                                    })),
                            ),
                    )
                })
            })
            .when_some(self.error.clone(), |this, error| this.child(error_box(error, cx)))
            .child(
                h_flex()
                    .pt_1()
                    .gap_2()
                    .child(
                        Button::new("connect")
                            .primary()
                            .icon(icon("plug"))
                            .label(if busy { "Connecting…" } else { "Connect" })
                            .loading(busy)
                            .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx))),
                    )
                    .when(busy, |this| {
                        this.child(
                            Button::new("cancel")
                                .ghost()
                                .label("Cancel")
                                .on_click(cx.listener(|this, _, _, cx| this.cancel(cx))),
                        )
                    }),
            )
    }
}

impl Render for ConnectView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        h_flex()
            .size_full()
            .items_start()
            .child(self.render_saved(cx))
            .child(
                div().id("form").flex_1().h_full().min_w_0().overflow_y_scroll().child(
                    h_flex().min_h_full().justify_center().p_8().child(self.render_form(cx)),
                ),
            )
            .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                if let Some(path) = paths.paths().first() {
                    let config = ConnectionConfig::sqlite(path.to_string_lossy());
                    this.show(&config, window, cx);
                    this.submit(window, cx);
                }
            }))
    }
}
