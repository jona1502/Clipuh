//! Volume space as reported by the per-OS `disk` modules.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VolumeSpace {
    pub total_bytes: u64,
    /// Free bytes available to the calling user (respects quotas).
    pub free_bytes: u64,
}
