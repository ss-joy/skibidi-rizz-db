//! Chooses how to draw on a Linux computer without a graphics card.
//!
//! Vulkan then draws with the processor, and up to Mesa 23 (Ubuntu 22.04,
//! Debian 12) the window stays black that way. OpenGL works on all of them.

use std::path::Path;

/// The variables with which a user chooses a Vulkan driver.
const VULKAN: [&str; 2] = ["VK_DRIVER_FILES", "VK_ICD_FILENAMES"];

/// Has to be called while there is only one thread.
pub fn choose() {
    if VULKAN.iter().any(|name| std::env::var_os(name).is_some())
        || has_graphics_card(Path::new("/dev"), Path::new("/sys"))
    {
        return;
    }
    for name in VULKAN {
        // SAFETY: nothing else reads or writes the environment yet.
        unsafe { std::env::set_var(name, "/none") };
    }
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
