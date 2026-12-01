//! User-adopted pipelines and the head's evidence ledger.
use serde::{Deserialize, Serialize};

use crate::UnixMs;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Gate {
    CommandPassed { name: String },
    CiGreen { capability: String },
    ApprovedByUser,
    ReviewClean,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct StageRole {
    pub template: String,
    pub may_build: bool,
    pub serial: bool,
    pub concurrency_limit: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Stage {
    pub name: String,
    pub role: StageRole,
    pub exit_gate: Vec<Gate>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum FailureClass {
    Source,
    Flake,
    Environment,
    Cache,
    Capacity,
    #[default]
    Unknown,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct FailureRule {
    /// Exact exit code, if specified; combined with the literal pattern.
    pub exit_code: Option<i32>,
    /// Case-insensitive literal output fragment. No regex or model inference.
    pub pattern: String,
    pub class: FailureClass,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Line {
    pub name: String,
    pub stages: Vec<Stage>,
    #[serde(default)]
    pub failure_rules: Vec<FailureRule>,
}

/// A copyable suggestion, not an installed or active pipeline. It names no
/// commands or capabilities; the user specializes gates before adopting it.
pub fn starter() -> Line {
    Line {
        name: "starter".into(),
        stages: ["design", "implement", "integrate", "review", "validate", "release"]
            .into_iter()
            .map(|name| Stage {
                name: name.into(),
                role: StageRole {
                    template: name.into(),
                    may_build: matches!(name, "integrate" | "validate"),
                    serial: matches!(name, "integrate" | "release"),
                    concurrency_limit: 1,
                },
                exit_gate: vec![Gate::ApprovedByUser],
            })
            .collect(),
        failure_rules: Vec::new(),
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Enroll {
    pub work: String,
    pub line: String,
    pub owner_session: String,
    #[serde(default)]
    pub priority: i32,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct AssignOwner {
    pub work: String,
    pub owner_session: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct CommandEvidence {
    pub call_id: String,
    pub command: String,
    pub start: Option<UnixMs>,
    pub end: Option<UnixMs>,
    pub exit_code: Option<i32>,
    pub log: String,
    pub failure: Option<FailureClass>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct Timings {
    pub queue_ms: Option<i64>,
    pub run_ms: Option<i64>,
    pub review_interaction_ms: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct CapabilityReceipt {
    pub run_id: String,
    pub name: String,
    pub result: crate::project_contract::CapabilityResult,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct StageRun {
    pub id: String,
    pub work: String,
    pub project: String,
    pub line: String,
    pub contract_version: u64,
    pub stage: usize,
    #[serde(default)]
    pub stage_name: String,
    pub owner_session: String,
    pub branch: Option<String>,
    pub commit: Option<String>,
    pub tree: Option<String>,
    pub commands: Vec<CommandEvidence>,
    pub evidence: Vec<String>,
    #[serde(default)]
    pub capabilities: Vec<CapabilityReceipt>,
    /// queued, running, returned, passed (or complete for the final stage).
    pub outcome: String,
    pub failures: Vec<String>,
    #[serde(default)]
    pub failure_class: Option<FailureClass>,
    #[serde(default)]
    pub last_return_notice: Option<String>,
    pub timings: Timings,
    pub arrived_at: UnixMs,
    pub started_at: Option<UnixMs>,
    pub ended_at: Option<UnixMs>,
    pub priority: i32,
    pub approval: Option<i64>,
    pub approved: bool,
    /// Events before admission cannot satisfy a gate.
    pub after_seq: u64,
    #[serde(default)]
    pub observed_seq: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct LineCard {
    pub work: String,
    pub title: String,
    pub run: String,
    pub owner_session: String,
    pub stage_ms: i64,
    pub last_outcome: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct LineColumn {
    pub line: String,
    pub stage: String,
    pub cards: Vec<LineCard>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct LineView {
    pub columns: Vec<LineColumn>,
    pub ledger: Vec<StageRun>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct WorkLineState {
    pub current: Option<StageRun>,
    pub history: Vec<StageRun>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timings_ignore_legacy_lease_wait() {
        let timings: Timings = serde_json::from_value(serde_json::json!({
            "queue_ms": 10, "lease_wait_ms": 20, "run_ms": 30, "review_interaction_ms": null
        }))
        .unwrap();
        assert_eq!(timings.queue_ms, Some(10));
        assert_eq!(timings.run_ms, Some(30));
        assert_eq!(timings.review_interaction_ms, None);
        assert!(serde_json::to_value(timings).unwrap().get("lease_wait_ms").is_none());
    }
}
