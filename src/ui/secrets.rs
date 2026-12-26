//! Passwords in the password store of the system: the Secret Service on
//! Linux (GNOME Keyring, KWallet), Keychain on a Mac, and the Credential
//! Manager on Windows.
//!
//! The settings only say that a password is there. Where there is no such
//! store, it can go into the settings file, but only when the user says so.

use crate::db::{ConnectionConfig, config::{Keep, Settings}};
use gpui_kit::component::{
    WindowExt as _,
    button::Button,
    notification::Notification,
};
use gpui_kit::*;

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
mod store {
    use super::*;
    use oo7::Keyring;

    type Result<T> = std::result::Result<T, oo7::Error>;

    async fn open() -> Result<Keyring> {
        let keyring = Keyring::new().await?;
        // Asks for the password of the keyring if it is locked.
        keyring.unlock().await?;
        Ok(keyring)
    }

    const NAME: &str = "skibidi-rizz-db";
    /// What the program was called at first. Passwords from then stay where they
    /// are until they change.
    const OLD_NAME: &str = "dbdb";

    fn attributes(name: &str, id: &str) -> Vec<(&'static str, String)> {
        vec![("application", name.into()), ("connection", id.into())]
    }

    pub async fn write(id: String, label: String, password: String) -> Result<()> {
        write_as(NAME, id, label, password).await
    }

    async fn write_as(name: &str, id: String, label: String, password: String) -> Result<()> {
        open().await?.create_item(&label, &attributes(name, &id), password.as_bytes(), true).await
    }

    pub async fn read(id: String) -> Result<Option<String>> {
        let keyring = open().await?;
        let mut items = keyring.search_items(&attributes(NAME, &id)).await?;
        if items.is_empty() {
            items = keyring.search_items(&attributes(OLD_NAME, &id)).await?;
        }
        let Some(item) = items.first() else { return Ok(None) };
        item.unlock().await?;
        let secret = item.secret().await?;
        Ok(Some(String::from_utf8_lossy(&secret).into_owned()))
    }

    pub async fn delete(id: String) -> Result<()> {
        let keyring = open().await?;
        keyring.delete(&attributes(NAME, &id)).await?;
        keyring.delete(&attributes(OLD_NAME, &id)).await
    }

    #[cfg(test)]
    pub async fn write_old(id: String, password: String) -> Result<()> {
        write_as(OLD_NAME, id, "dbdb: a".into(), password).await
    }

    pub fn start<T: Send + 'static>(
        work: impl Future<Output = Result<T>> + Send + 'static,
        cx: &App,
    ) -> Task<std::result::Result<T, String>> {
        cx.background_spawn(async move { work.await.map_err(|error| error.to_string()) })
    }
}

type Outcome<T> = Task<Result<T, String>>;

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn write(config: &ConnectionConfig, cx: &App) -> Outcome<()> {
    let label = format!("Skibidi Rizz DB: {}", config.summary());
    store::start(store::write(config.id.clone(), label, config.password.clone()), cx)
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
pub fn read(id: &str, cx: &App) -> Outcome<Option<String>> {
    store::start(store::read(id.into()), cx)
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn delete(id: &str, cx: &App) -> Outcome<()> {
    store::start(store::delete(id.into()), cx)
}

#[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
fn address(id: &str) -> String {
    format!("skibidi-rizz-db/{id}")
}

#[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
fn write(config: &ConnectionConfig, cx: &App) -> Outcome<()> {
    let task = cx.write_credentials(&address(&config.id), "skibidi-rizz-db", config.password.as_bytes());
    cx.background_spawn(async move { task.await.map_err(|error| error.to_string()) })
}

#[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
pub fn read(id: &str, cx: &App) -> Outcome<Option<String>> {
    let task = cx.read_credentials(&address(id));
    cx.background_spawn(async move {
        let found = task.await.map_err(|error| error.to_string())?;
        Ok(found.map(|(_, password)| String::from_utf8_lossy(&password).into_owned()))
    })
}

#[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
fn delete(id: &str, cx: &App) -> Outcome<()> {
    let task = cx.delete_credentials(&address(id));
    cx.background_spawn(async move { task.await.map_err(|error| error.to_string()) })
}

/// What to do when the password can't be put away.
#[derive(Clone, Copy, PartialEq)]
pub enum OnFailure {
    /// Offers to keep it in the settings file.
    Offer,
    /// It is where it was, so it can be tried again another time.
    Quiet,
}

/// Puts the password of a saved connection into the store. The settings file
/// only gives up its copy once the store has returned the same password.
async fn put_away(config: &ConnectionConfig, cx: &mut AsyncWindowContext) -> Result<(), String> {
    cx.update(|_, cx| write(config, cx)).map_err(|e| e.to_string())?.await?;
    let found = cx.update(|_, cx| read(&config.id, cx)).map_err(|e| e.to_string())?.await?;
    if found.as_ref() != Some(&config.password) {
        return Err("It did not return the password that was saved".into());
    }
    let mut exists = false;
    Settings::update(|settings| {
        if let Some(saved) = settings.connections.iter_mut().find(|c| c.id == config.id) {
            exists = true;
            saved.keep = Keep::Store;
            saved.password.clear();
        }
    })?;
    if !exists {
        // Removed from the list in the meantime.
        cx.update(|_, cx| delete(&config.id, cx)).map_err(|e| e.to_string())?.await?;
    }
    Ok(())
}

pub fn store(config: ConnectionConfig, on_failure: OnFailure, window: &mut Window, cx: &mut App) {
    window
        .spawn(cx, async move |cx| {
            if let Err(error) = put_away(&config, cx).await {
                eprintln!("skibidi-rizz-db: the password was not saved: {error}");
                if on_failure == OnFailure::Offer {
                    cx.update(|window, cx| offer_file(config, window, cx)).ok();
                }
            }
        })
        .detach();
}

/// Puts away the passwords that older versions kept in the settings file.
pub fn move_old(window: &mut Window, cx: &mut App) {
    let old = |c: &ConnectionConfig| c.keep == Keep::No && !c.password.is_empty();
    let old: Vec<_> = Settings::load().connections.into_iter().filter(old).collect();
    if old.is_empty() {
        return;
    }
    window
        .spawn(cx, async move |cx| {
            let mut moved = 0;
            for config in &old {
                if let Err(error) = put_away(config, cx).await {
                    // The next one would fail as well, or ask once more.
                    eprintln!("skibidi-rizz-db: saved passwords stay in the settings file: {error}");
                    break;
                }
                moved += 1;
            }
            if moved > 0 {
                let text = match moved {
                    1 => "A saved password was moved to your system's password store.".to_string(),
                    n => format!("{n} saved passwords were moved to your system's password store."),
                };
                cx.update(|window, cx| window.push_notification(Notification::info(text), cx)).ok();
            }
        })
        .detach();
}

fn offer_file(config: ConnectionConfig, window: &mut Window, cx: &mut App) {
    let text = "Your system has no password store, or it is locked. Keep it unencrypted in \
                the settings file?";
    let note = Notification::warning(text).title("Password not saved").action(
        move |_, _, cx| {
            let config = config.clone();
            Button::new("keep-in-file").outline().label("Keep").on_click(cx.listener(
                move |note, _, window, cx| {
                    let result = Settings::update(|settings| {
                        let saved = settings.connections.iter_mut().find(|c| c.id == config.id);
                        if let Some(saved) = saved {
                            saved.keep = Keep::File;
                            saved.password = config.password.clone();
                        }
                    });
                    note.dismiss(window, cx);
                    if let Err(error) = result {
                        window.push_notification(Notification::error(error), cx);
                    }
                },
            ))
        },
    );
    window.push_notification(note, cx);
}

/// Removes a password that is no longer needed.
pub fn forget(id: &str, window: &mut Window, cx: &mut App) {
    let task = delete(id, cx);
    window
        .spawn(cx, async move |cx| {
            if let Err(error) = task.await {
                let note = Notification::warning(error)
                    .title("The password is still in your system's password store");
                cx.update(|window, cx| window.push_notification(note, cx)).ok();
            }
        })
        .detach();
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::store::*;
    use core::prelude::v1::test;

    /// Only with a private session bus, never with the keyring of a person.
    #[test]
    fn keeps_passwords() {
        if std::env::var("SKIBIDI_TEST_KEYRING").is_err() {
            return;
        }
        futures::executor::block_on(async {
            let id = format!("test-{}", std::process::id());
            let write = async |id: &str, label: &str, password: &str| {
                super::store::write(id.into(), label.into(), password.into()).await.unwrap()
            };
            assert_eq!(read(id.clone()).await.unwrap(), None);
            write(&id, "a", "pä'ss \\ 😀").await;
            write("another", "a", "other").await;
            assert_eq!(read(id.clone()).await.unwrap().unwrap(), "pä'ss \\ 😀");
            // Replaces the old one, also under another label.
            write(&id, "b", "new").await;
            assert_eq!(read(id.clone()).await.unwrap().unwrap(), "new");
            delete(id.clone()).await.unwrap();
            assert_eq!(read(id.clone()).await.unwrap(), None);
            delete(id).await.unwrap();
            assert_eq!(read("another".into()).await.unwrap().unwrap(), "other");
            delete("another".into()).await.unwrap();

            // One from when the program was called dbdb.
            let id = format!("old-{}", std::process::id());
            write_old(id.clone(), "old".into()).await.unwrap();
            assert_eq!(read(id.clone()).await.unwrap().unwrap(), "old");
            write(&id, "a", "new").await;
            assert_eq!(read(id.clone()).await.unwrap().unwrap(), "new");
            delete(id.clone()).await.unwrap();
            assert_eq!(read(id).await.unwrap(), None);
        });
    }
}
