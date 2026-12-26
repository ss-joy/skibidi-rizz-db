//! Puts Skibidi Rizz DB into the applications menu of a Linux desktop. Entirely
//! optional: the executable works from anywhere.

#[cfg(target_os = "linux")]
mod linux {
    use std::path::PathBuf;

    const ICON: &str = include_str!("../assets/skibidi-rizz-db.svg");

    struct Paths {
        binary: PathBuf,
        entry: PathBuf,
        icon: PathBuf,
    }

    fn paths() -> Result<Paths, String> {
        let home = std::env::home_dir().ok_or("No home directory")?;
        let data = std::env::var_os("XDG_DATA_HOME")
            .filter(|dir| !dir.is_empty())
            .map_or_else(|| home.join(".local/share"), PathBuf::from);
        Ok(Paths {
            binary: home.join(".local/bin/skibidi-rizz-db"),
            entry: data.join("applications/skibidi-rizz-db.desktop"),
            icon: data.join("icons/hicolor/scalable/apps/skibidi-rizz-db.svg"),
        })
    }

    /// A path the way the `Exec` line of a menu entry needs it.
    fn quoted(path: &str) -> String {
        let mut quoted = String::from("\"");
        for c in path.chars() {
            match c {
                // Escaped once for the quotes, and once more for the file.
                '"' | '`' | '$' => quoted.extend(["\\\\", c.encode_utf8(&mut [0; 4])]),
                '\\' => quoted.push_str("\\\\\\\\"),
                '%' => quoted.push_str("%%"),
                _ => quoted.push(c),
            }
        }
        quoted + "\""
    }

    pub fn install() -> Result<String, String> {
        let paths = paths()?;
        let run = || -> std::io::Result<()> {
            for path in [&paths.binary, &paths.entry, &paths.icon] {
                std::fs::create_dir_all(path.parent().unwrap())?;
            }
            let current = std::env::current_exe()?;
            if std::fs::canonicalize(&paths.binary).ok() != std::fs::canonicalize(&current).ok() {
                // Renaming works even while an older copy is running.
                let temporary = paths.binary.with_extension("new");
                std::fs::copy(&current, &temporary)?;
                std::fs::rename(&temporary, &paths.binary)?;
            }
            std::fs::write(&paths.icon, ICON)?;
            std::fs::write(
                &paths.entry,
                format!(
                    "[Desktop Entry]\nType=Application\nName=Skibidi Rizz DB\nGenericName=Database Client\n\
                     Comment=Browse SQLite, PostgreSQL and MySQL databases\n\
                     Exec={} %f\nIcon=skibidi-rizz-db\nTerminal=false\nStartupWMClass=skibidi-rizz-db\n\
                     Categories=Development;Database;\n\
                     MimeType=application/vnd.sqlite3;application/x-sqlite3;\n",
                    quoted(&paths.binary.to_string_lossy())
                ),
            )
        };
        run().map_err(|e| format!("Could not install: {e}"))?;
        Ok(format!(
            "Skibidi Rizz DB is in your applications menu now (installed to {}).",
            paths.binary.display()
        ))
    }

    pub fn uninstall() -> Result<String, String> {
        let paths = paths()?;
        for path in [&paths.entry, &paths.icon, &paths.binary] {
            match std::fs::remove_file(path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    return Err(format!("Could not remove {}: {e}", path.display()));
                }
                _ => {}
            }
        }
        Ok("Skibidi Rizz DB was removed. Your saved connections are untouched.".into())
    }

    #[cfg(test)]
    #[test]
    fn quotes_the_path() {
        assert_eq!(quoted("/home/a b/app"), r#""/home/a b/app""#);
        assert_eq!(quoted(r#"/$a%"\"#), r#""/\\$a%%\\"\\\\""#);
    }
}

#[cfg(target_os = "linux")]
pub use linux::{install, uninstall};

#[cfg(not(target_os = "linux"))]
pub fn install() -> Result<String, String> {
    Err("--install is only needed on Linux".into())
}

#[cfg(not(target_os = "linux"))]
pub fn uninstall() -> Result<String, String> {
    install()
}
