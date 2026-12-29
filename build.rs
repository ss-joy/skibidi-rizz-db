//! Gives the program for Windows its icon and the details that the Explorer shows.

use std::{env, fs, path::Path};

const ICON: &str = "assets/skibidi-rizz-db.ico";

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={ICON}");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let icon = Path::new(env!("CARGO_MANIFEST_DIR")).join(ICON);
    let icon = icon.display().to_string().replace('\\', "/");
    let version = env!("CARGO_PKG_VERSION");
    let numbers = version.replace('.', ",");
    // GPUI shows the icon with the number 1 in the window as well.
    let resources = format!(
        r#"1 ICON "{icon}"
1 VERSIONINFO
FILEVERSION {numbers},0
PRODUCTVERSION {numbers},0
FILEOS 0x40004
FILETYPE 0x1
BEGIN
    BLOCK "StringFileInfo"
    BEGIN
        BLOCK "040904B0"
        BEGIN
            VALUE "FileDescription", "Skibidi Rizz DB"
            VALUE "ProductName", "Skibidi Rizz DB"
            VALUE "OriginalFilename", "skibidi-rizz-db.exe"
            VALUE "LegalCopyright", "MIT license"
            VALUE "FileVersion", "{version}"
            VALUE "ProductVersion", "{version}"
        END
    END
    BLOCK "VarFileInfo"
    BEGIN
        VALUE "Translation", 0x409, 1200
    END
END
"#
    );
    let path = Path::new(&env::var_os("OUT_DIR").unwrap()).join("details.rc");
    fs::write(&path, resources).unwrap();
    embed_resource::compile(&path, embed_resource::NONE).manifest_required().unwrap();
}
