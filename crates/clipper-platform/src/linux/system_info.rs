//! Read-only facts about the machine for diagnostic exports. Nothing here
//! identifies the user.
// TODO(linux): /etc/os-release plus the kernel, GPUs from /sys or DRM.

/// The operating system release, e.g. `CachyOS (Linux 7.3)`; `None` when unknown.
pub fn os_version() -> Option<String> {
    None
}

/// Hardware GPU adapters as `name (driver version)` where available.
pub fn gpu_adapters() -> Vec<String> {
    Vec::new()
}
