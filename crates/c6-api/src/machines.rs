//! Machine telemetry shared by workers, head and browser.
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

const GIB: u64 = 1024 * 1024 * 1024;

/// Free-space thresholds shared by head Machines and the worker guardian.
/// Zero disables the corresponding threshold independently.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DiskWarningThresholds {
    pub percent: f64,
    pub bytes: u64,
}

impl Default for DiskWarningThresholds {
    fn default() -> Self {
        Self { percent: Self::DEFAULT_PERCENT, bytes: Self::DEFAULT_BYTES }
    }
}

impl DiskWarningThresholds {
    pub const DEFAULT_PERCENT: f64 = 15.0;
    pub const DEFAULT_BYTES: u64 = 30 * GIB;

    /// A measured or projected free-space value below either enabled threshold.
    pub fn warning(self, total: u64, available: u64) -> bool {
        total > 0 && (available < self.bytes || (self.percent > 0.0 && free_percent(total, available) < self.percent))
    }

    /// An active warning clears only once every enabled threshold has its
    /// recovery margin: two percentage points and two GiB, respectively.
    pub fn recovered(self, total: u64, available: u64) -> bool {
        total > 0
            && (self.percent == 0.0 || free_percent(total, available) >= self.percent + 2.0)
            && (self.bytes == 0 || self.bytes.checked_add(2 * GIB).is_some_and(|minimum| available >= minimum))
    }
}

fn free_percent(total: u64, available: u64) -> f64 {
    available as f64 / total as f64 * 100.0
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct MachineSample {
    /// Sampler-local timestamp on transport; head inventory/history normalize
    /// accepted observations to head receipt time.
    pub at_ms: i64,
    pub cpu_percent: f64,
    pub cpu_count: usize,
    pub load: [f64; 3],
    pub memory_used: u64,
    pub memory_available: u64,
    pub memory_total: u64,
    pub swap_used: u64,
    pub swap_total: u64,
    pub oom_kills: Option<u64>,
    #[serde(default)]
    pub pressure: BTreeMap<String, String>,
    #[serde(default)]
    pub disks: Vec<MachineDisk>,
    #[serde(default)]
    pub sessions: Vec<MachineSessionUsage>,
    /// Worker-local RSS bytes by process group. Summed RSS can count shared
    /// pages more than once; this is not proportional set size (PSS).
    #[serde(skip)]
    pub process_groups: BTreeMap<i32, u64>,
    /// Worker-local attribution only; process names never enter machine telemetry.
    #[serde(skip)]
    pub owned_processes: Vec<OwnedProcess>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct OwnedProcess {
    pub session_id: String,
    pub pid: u32,
    pub name: String,
    pub rss: u64,
    pub cpu_percent: f64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct MachineDisk {
    pub mount: String,
    pub filesystem: String,
    pub total: u64,
    pub available: u64,
    pub used: u64,
    pub inodes_used: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct MachineSessionUsage {
    pub session_id: String,
    /// Percent of one logical CPU; a multithreaded session may exceed 100.
    pub cpu_percent: f64,
    pub rss: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct MachineFolderUsage {
    pub path: String,
    pub bytes: u64,
    pub modified_ms: Option<i64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct MachineDiskScan {
    pub at_ms: i64,
    pub entries: usize,
    /// A limit was reached or some paths could not be read.
    pub partial: bool,
    /// Largest directories, in descending byte order. Sizes include descendants.
    pub folders: Vec<MachineFolderUsage>,
    /// Recognized Rust build directories. Unlike `folders`, these include
    /// attribution and are not restricted to the largest generic directories.
    #[serde(default)]
    pub build_folders: Vec<MachineBuildFolder>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct MachineBuildFolder {
    pub path: String,
    pub bytes: u64,
    pub modified_ms: Option<i64>,
    /// Most recent recorded use or observed descendant modification. This is
    /// not filesystem atime (which is commonly disabled).
    pub last_used_ms: Option<i64>,
    pub carbon6_owned: bool,
    pub active: bool,
    /// Only set when every attributed session has archived; the latest archive
    /// starts the grace period for shared build directories.
    pub archived_at_ms: Option<i64>,
    #[serde(default)]
    pub session_ids: Vec<String>,
    #[serde(default)]
    pub repositories: Vec<String>,
    /// An incremental subdirectory can be explicitly removed independently.
    pub incremental: bool,
    /// Proven Cargo markers, not a generic directory or a path-only hint.
    /// Older workers omit this; omission never authorizes a removal card.
    #[serde(default)]
    pub cargo_target: bool,
    /// Size or attribution could not be fully determined; never auto-cleaned.
    pub partial: bool,
}

// Inventory and history contracts (head-owned).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct Machine {
    pub id: String,
    pub name: String,
    pub hostname: String,
    pub role: String,
    pub version: Option<String>,
    pub online: bool,
    /// Effective sampling interval in seconds, including the minimum of one
    /// second. Older heads omit this field and sampled every fifteen seconds.
    #[serde(default = "default_sample_secs")]
    pub sample_secs: u64,
    pub last_sample: Option<MachineSample>,
    pub warnings: Vec<String>,
    pub worker: Option<crate::Worker>,
    pub head: Option<HeadMachineInfo>,
    /// Active guardian episodes, console-only (mounts and links are private).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub guardian: Vec<MachineGuardian>,
    /// Latest self-update activity, console-only (detail can contain local paths).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update: Option<crate::MachineUpdate>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(default)]
pub struct MachineGuardian {
    pub id: String,
    pub since_ms: crate::UnixMs,
    pub mount: String,
    pub available: Option<u64>,
    pub asked: Vec<String>,
    pub owner_links: BTreeMap<String, String>,
    pub card_id: Option<i64>,
}

fn default_sample_secs() -> u64 {
    15
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct HeadMachineInfo {
    pub uptime_secs: u64,
    pub data_dir: String,
    /// Filesystem holding the head's database, matched by device where possible.
    #[serde(default)]
    pub data_disk: Option<MachineDisk>,
    pub databases: Vec<MachineDatabase>,
    pub connected_workers: usize,
    pub update: serde_json::Value,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct MachineDatabase {
    pub name: String,
    pub bytes: u64,
}

/// Machine history uses peak envelopes for compacted/response-limited points:
/// maxima of CPU/used memory, minima of available memory/disk, and the latest
/// contributing timestamp. Envelope fields need not have occurred together.
/// Pressure strings are the latest raw observation, not a pressure peak. OOM
/// counters retain a bucket maximum, so reboot/reset boundaries and precise
/// kill timing cannot be reconstructed from coarse history. Session envelopes
/// are capped to the top 512 CPU peaks; disk envelopes to the 128 fullest disks.
/// Accepted observation timestamps are head receipt times, not worker clocks.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct MachineSamplesQuery {
    /// Inclusive start; defaults to the last 24 hours (or shorter retention).
    pub from_ms: Option<i64>,
    /// Inclusive end; defaults to the head's current time.
    pub to_ms: Option<i64>,
    /// Defaults to 480; capped at 2000. Zero is invalid.
    pub limit: Option<usize>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sample_ignores_legacy_build_lease_data() {
        let sample = MachineSample {
            at_ms: 100,
            cpu_percent: 32.0,
            sessions: vec![MachineSessionUsage { session_id: "active".into(), ..Default::default() }],
            ..Default::default()
        };
        let current = serde_json::to_value(&sample).unwrap();
        assert!(current.get("build_slots").is_none());
        assert!(current.get("build_leases").is_none());
        let mut legacy = current.clone();
        legacy["build_slots"] = serde_json::json!(4);
        legacy["build_leases"] = serde_json::json!([{
            "session_id": "legacy", "command": "compile-widget", "namespace": "/work/target",
            "since_ms": 42, "queued": true, "position": 1
        }]);

        let decoded: MachineSample = serde_json::from_value(legacy).unwrap();
        assert_eq!(decoded, sample);
        assert_eq!(serde_json::to_value(decoded).unwrap(), current);
    }

    #[test]
    fn inventory_sampling_interval_defaults_for_older_heads_and_roundtrips() {
        let value = serde_json::json!({
            "id": "head", "name": "Head", "hostname": "host", "role": "head",
            "version": null, "online": true, "last_sample": null, "warnings": [],
            "worker": null, "head": null
        });
        let mut machine: Machine = serde_json::from_value(value).unwrap();
        assert_eq!(machine.sample_secs, 15);
        machine.sample_secs = 120;
        let decoded: Machine = serde_json::from_value(serde_json::to_value(&machine).unwrap()).unwrap();
        assert_eq!(decoded.sample_secs, 120);
    }
}
