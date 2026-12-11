//! Read-only facts about the machine for diagnostic exports: the distribution
//! and kernel, and the GPU adapters. Nothing here identifies the user.
//!
//! `windows_version` keeps the Windows function name because shared code calls
//! it; on Linux it describes the distribution and kernel.

use std::fs;
use std::path::Path;

/// E.g. `CachyOS Linux (kernel 7.3.8-1-cachyos)`.
pub fn windows_version() -> Option<String> {
    let os_release = fs::read_to_string("/etc/os-release")
        .or_else(|_| fs::read_to_string("/usr/lib/os-release"))
        .ok();
    let name = os_release
        .as_deref()
        .and_then(pretty_name)
        .unwrap_or_else(|| "Linux".into());
    let kernel = fs::read_to_string("/proc/sys/kernel/osrelease")
        .ok()
        .map(|k| k.trim().to_string())
        .filter(|k| !k.is_empty());
    Some(match kernel {
        Some(kernel) => format!("{name} (kernel {kernel})"),
        None => name,
    })
}

/// `PRETTY_NAME`, else `NAME` + `VERSION`, from os-release content.
fn pretty_name(content: &str) -> Option<String> {
    let get = |key: &str| {
        content.lines().find_map(|line| {
            let value = line.strip_prefix(key)?.strip_prefix('=')?;
            let value = value.trim().trim_matches(|c| c == '"' || c == '\'');
            (!value.is_empty()).then(|| value.to_string())
        })
    };
    get("PRETTY_NAME").or_else(|| {
        let name = get("NAME")?;
        Some(match get("VERSION") {
            Some(version) => format!("{name} {version}"),
            None => name,
        })
    })
}

/// Hardware GPU adapters as `name (driver)` where available.
pub fn gpu_adapters() -> Vec<String> {
    adapters_in(Path::new("/sys/class/drm"), &load_pci_ids())
}

fn adapters_in(drm: &Path, ids: &str) -> Vec<String> {
    let Ok(entries) = fs::read_dir(drm) else {
        return Vec::new();
    };
    let mut cards: Vec<_> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            // `card0`, not `card0-HDMI-A-1` connectors or `renderD128`.
            let number = name.strip_prefix("card")?;
            number
                .bytes()
                .all(|b| b.is_ascii_digit())
                .then(|| (number.parse::<u32>().unwrap_or(0), e.path()))
        })
        .collect();
    cards.sort();
    let mut adapters = Vec::new();
    for (_, card) in cards {
        let device = card.join("device");
        let (Some(vendor), Some(id)) = (hex(&device.join("vendor")), hex(&device.join("device")))
        else {
            continue;
        };
        let driver = fs::read_to_string(device.join("uevent"))
            .ok()
            .and_then(|u| {
                u.lines()
                    .find_map(|l| l.strip_prefix("DRIVER=").map(str::to_string))
            });
        let mut name =
            pci_name(ids, vendor, id).unwrap_or_else(|| format!("GPU {vendor:04x}:{id:04x}"));
        if let Some(driver) = driver {
            name = format!("{name} ({driver})");
        }
        if !adapters.contains(&name) {
            adapters.push(name);
        }
    }
    adapters
}

fn hex(path: &Path) -> Option<u16> {
    let text = fs::read_to_string(path).ok()?;
    u16::from_str_radix(text.trim().trim_start_matches("0x"), 16).ok()
}

fn load_pci_ids() -> String {
    ["/usr/share/hwdata/pci.ids", "/usr/share/misc/pci.ids"]
        .iter()
        .find_map(|p| fs::read_to_string(p).ok())
        .unwrap_or_default()
}

/// `Vendor Device` from pci.ids content, e.g. `Advanced Micro Devices, Inc.
/// [AMD/ATI] Navi 32 [...]`. Vendor falls back to a short built-in name.
fn pci_name(ids: &str, vendor: u16, device: u16) -> Option<String> {
    let vendor_key = format!("{vendor:04x}  ");
    let device_key = format!("\t{device:04x}  ");
    let mut in_vendor = false;
    let mut vendor_name = None;
    for line in ids.lines() {
        if !line.starts_with('\t') && !line.starts_with('#') {
            if in_vendor {
                break;
            }
            if let Some(name) = line.strip_prefix(&vendor_key) {
                in_vendor = true;
                vendor_name = Some(name.trim().to_string());
            }
        } else if in_vendor && let Some(name) = line.strip_prefix(&device_key) {
            let vendor_name = vendor_name.unwrap_or_default();
            return Some(format!("{} {}", short_vendor(&vendor_name), name.trim()));
        }
    }
    let _ = vendor_name;
    None
}

fn short_vendor(name: &str) -> &str {
    if name.contains("AMD") || name.contains("Advanced Micro") {
        "AMD"
    } else if name.contains("NVIDIA") {
        "NVIDIA"
    } else if name.contains("Intel") {
        "Intel"
    } else {
        name
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_os_release() {
        assert_eq!(
            pretty_name("NAME=\"Foo\"\nPRETTY_NAME=\"Foo Linux 1\"\n").as_deref(),
            Some("Foo Linux 1")
        );
        assert_eq!(
            pretty_name("NAME=Foo\nVERSION=\"2 (x)\"\n").as_deref(),
            Some("Foo 2 (x)")
        );
        assert_eq!(pretty_name("ID=foo\n"), None);
    }

    #[test]
    fn looks_up_pci_ids() {
        let ids = "# c\n1002  Advanced Micro Devices, Inc. [AMD/ATI]\n\t7480  Navi 33\n\t7481  Other\n10de  NVIDIA Corporation\n\t2204  GA102\n";
        assert_eq!(pci_name(ids, 0x1002, 0x7481).as_deref(), Some("AMD Other"));
        assert_eq!(
            pci_name(ids, 0x10de, 0x2204).as_deref(),
            Some("NVIDIA GA102")
        );
        assert_eq!(pci_name(ids, 0x10de, 0x7480), None);
    }

    #[test]
    fn reports_a_version() {
        let version = windows_version().expect("os-release readable");
        assert!(version.contains("kernel"), "{version}");
    }

    #[test]
    #[ignore = "needs a GPU exposed through /sys/class/drm"]
    fn lists_a_hardware_gpu() {
        let gpus = gpu_adapters();
        println!("{gpus:?}");
        assert!(!gpus.is_empty());
    }
}
