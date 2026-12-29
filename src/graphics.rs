//! Chooses how to draw on Linux, before anything is drawn.
//!
//! GPUI looks at every way to draw that is installed: the Vulkan drivers of all makes of
//! graphics cards, one that draws with the processor, and OpenGL. All of them stay in memory,
//! which can be more than the rest of the program. So only the Vulkan driver of the card
//! that the screen uses is offered to it. If the window can't be opened that way,
//! the program starts once more with all of them.
//!
//! Without a graphics card, Vulkan draws with the processor, and up to Mesa 23 (Ubuntu
//! 22.04, Debian 12) the window stays black that way. OpenGL works on all of them.

use std::path::{Path, PathBuf};

/// The variables with which a user chooses a Vulkan driver.
const VULKAN: [&str; 2] = ["VK_DRIVER_FILES", "VK_ICD_FILENAMES"];
/// The one that chooses an OpenGL driver.
const OPENGL: &str = "__EGL_VENDOR_LIBRARY_FILENAMES";
/// Others that say which graphics card or driver to use.
const CHOICES: [&str; 6] = [
    "GPUI_DEVICE_ID",
    "DRI_PRIME",
    "VK_LOADER_DRIVERS_SELECT",
    "VK_LOADER_DRIVERS_DISABLE",
    "VK_ADD_DRIVER_FILES",
    "__NV_PRIME_RENDER_OFFLOAD",
];
/// Set to offer every driver.
const ALL: &str = "SKIBIDI_ALL_DRIVERS";
/// Where drivers are listed.
const FOLDERS: [&str; 3] =
    ["/etc/vulkan/icd.d", "/usr/local/share/vulkan/icd.d", "/usr/share/vulkan/icd.d"];

/// Has to be called while there is only one thread. Returns whether drivers were left out
/// that might work when the chosen one doesn't.
pub fn choose() -> bool {
    let is_set = |name: &str| std::env::var_os(name).is_some();
    if VULKAN.into_iter().any(is_set) {
        return false;
    }
    if !has_graphics_card(Path::new("/dev"), Path::new("/sys")) {
        set(&VULKAN, "/none".as_ref());
        return false;
    }
    if [ALL, OPENGL].into_iter().chain(CHOICES).any(is_set) {
        return false;
    }
    let Some(files) = screen_driver().and_then(|driver| {
        driver_files(&driver, &FOLDERS.map(Path::new))
    }) else {
        return false;
    };
    let Ok(files) = std::env::join_paths(files) else { return false };
    set(&VULKAN, &files);
    set(&[OPENGL], "/none".as_ref());
    true
}

fn set(names: &[&str], value: &std::ffi::OsStr) {
    for name in names {
        // SAFETY: nothing else reads or writes the environment yet.
        unsafe { std::env::set_var(name, value) };
    }
}

/// Starts the program again with every driver. Only returns when that fails.
pub fn restart_with_all() -> std::io::Error {
    use std::os::unix::process::CommandExt;
    let program = match std::env::current_exe() {
        Ok(program) => program,
        Err(error) => return error,
    };
    let mut command = std::process::Command::new(program);
    command.args(std::env::args_os().skip(1)).env(ALL, "1").env_remove(OPENGL);
    for name in VULKAN {
        command.env_remove(name);
    }
    command.exec()
}

/// The kernel's driver for the graphics card that the X server draws with. GPUI prefers
/// the same card.
fn screen_driver() -> Option<String> {
    use std::os::{fd::AsRawFd, unix::fs::MetadataExt};
    use x11rb::{
        connection::{Connection, RequestConnection},
        protocol::dri3::{self, ConnectionExt},
    };
    let (connection, screen) = x11rb::connect(None).ok()?;
    let root = connection.setup().roots.get(screen)?.root;
    connection.extension_information(dri3::X11_EXTENSION_NAME).ok()??;
    let card = connection.dri3_open(root, 0).ok()?.reply().ok()?.device_fd;
    let device = std::fs::metadata(format!("/proc/self/fd/{}", card.as_raw_fd())).ok()?.rdev();
    let major = (device >> 8) & 0xfff | (device >> 32) & !0xfff;
    let minor = device & 0xff | (device >> 12) & 0xffff_ff00;
    let driver = std::fs::read_link(format!("/sys/dev/char/{major}:{minor}/device/driver")).ok()?;
    Some(driver.file_name()?.to_str()?.to_string())
}

/// The files that list the Vulkan drivers for a driver of the kernel.
fn driver_files(driver: &str, folders: &[&Path]) -> Option<Vec<PathBuf>> {
    let names: &[&str] = match driver {
        "amdgpu" => &["radeon_icd"],
        // The second one is for processors up to about 2014.
        "i915" => &["intel_icd", "intel_hasvk_icd"],
        "xe" => &["intel_icd"],
        "nvidia" => &["nvidia_icd"],
        _ => return None,
    };
    let endings = [".json".to_string(), format!(".{}.json", std::env::consts::ARCH)];
    let files: Vec<_> = folders
        .iter()
        .flat_map(|folder| names.iter().map(move |name| (folder, name)))
        .flat_map(|(folder, name)| endings.iter().map(move |end| folder.join(format!("{name}{end}"))))
        .filter(|file| file.is_file())
        .collect();
    (!files.is_empty()).then_some(files)
}

fn has_graphics_card(dev: &Path, sys: &Path) -> bool {
    // NVIDIA's own driver, and Windows' for Linux programs.
    if dev.join("nvidia0").exists() || dev.join("dxg").exists() {
        return true;
    }
    let Ok(nodes) = std::fs::read_dir(dev.join("dri")) else { return false };
    nodes.flatten().map(|node| node.file_name()).any(|node| {
        if !node.to_string_lossy().starts_with("renderD") {
            return false;
        }
        let driver = std::fs::read_link(sys.join("class/drm").join(&node).join("device/driver"));
        let driver = driver.ok().and_then(|path| Some(path.file_name()?.to_str()?.to_string()));
        // Those of virtual machines. An unknown one is taken for a card.
        !matches!(
            driver.as_deref(),
            Some("vmwgfx" | "vboxvideo" | "virtio_gpu" | "virtio-pci" | "qxl" | "vgem" | "vkms")
        )
    })
}

#[cfg(test)]
#[test]
fn finds_graphics_cards() {
    use std::{fs, os::unix::fs::symlink};
    let dir = std::env::temp_dir().join(format!("skibidi-graphics-{}", std::process::id()));
    let (dev, sys) = (dir.join("dev"), dir.join("sys"));
    let node = |name: &str, driver: &str| {
        fs::write(dev.join("dri").join(name), "").unwrap();
        let device = sys.join("class/drm").join(name).join("device");
        fs::create_dir_all(&device).unwrap();
        symlink(format!("../bus/{driver}"), device.join("driver")).unwrap();
    };
    fs::create_dir_all(&dev).unwrap();
    assert!(!has_graphics_card(&dev, &sys));
    fs::create_dir(dev.join("dri")).unwrap();
    // Can show pictures, but not draw them.
    node("card0", "i915");
    assert!(!has_graphics_card(&dev, &sys));
    node("renderD128", "vmwgfx");
    assert!(!has_graphics_card(&dev, &sys));
    node("renderD129", "amdgpu");
    assert!(has_graphics_card(&dev, &sys));
    fs::remove_dir_all(dev.join("dri")).unwrap();
    fs::write(dev.join("nvidia0"), "").unwrap();
    assert!(has_graphics_card(&dev, &sys));
    fs::remove_dir_all(dir).unwrap();
}

#[cfg(test)]
#[test]
fn finds_driver_files() {
    let dir = std::env::temp_dir().join(format!("skibidi-drivers-{}", std::process::id()));
    let (etc, usr) = (dir.join("etc"), dir.join("usr"));
    std::fs::create_dir_all(&usr).unwrap();
    let ours = format!("intel_hasvk_icd.{}.json", std::env::consts::ARCH);
    for name in ["radeon_icd.json", "intel_icd.json", "intel_icd.other.json", "lvp_icd.json", &ours] {
        std::fs::write(usr.join(name), "").unwrap();
    }
    let find = |driver| driver_files(driver, &[&etc, &usr]);
    assert_eq!(find("amdgpu"), Some(vec![usr.join("radeon_icd.json")]));
    assert_eq!(find("i915"), Some(vec![usr.join("intel_icd.json"), usr.join(&ours)]));
    // Not installed, and not known.
    assert_eq!(find("nvidia"), None);
    assert_eq!(find("nouveau"), None);
    std::fs::remove_dir_all(dir).unwrap();
}
