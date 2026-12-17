//! References are immutable. Policy text belongs to the head, not the project contract.
use serde::{Deserialize, Serialize};

pub mod review;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct RuleRef {
    pub id: String,
    pub version: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(default, deny_unknown_fields)]
pub struct Applicability {
    pub includes: Vec<String>,
    pub excludes: Vec<String>,
    pub roles: Vec<String>,
    pub labels: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Proposal {
    pub scope: String,
    pub scope_ref: String,
    pub statement: String,
    #[serde(default)]
    pub applicability: Applicability,
    #[serde(default)]
    pub examples: Vec<String>,
    #[serde(default)]
    pub evidence_refs: Vec<String>,
    #[serde(default)]
    pub note_id: Option<String>,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub questions: Vec<String>,
    #[serde(default = "advisory")]
    pub severity: String,
    #[serde(default)]
    pub expected_contract_version: u64,
    #[serde(default)]
    pub previous: Option<RuleRef>,
    #[serde(default = "create")]
    pub action: String,
    #[serde(default)]
    pub reason: String,
}

fn advisory() -> String {
    "advisory".into()
}
fn create() -> String {
    "create".into()
}

/// The head-selected policy is derived configuration, never a role assignment.
pub const POLICY_CAPABILITY: &str = "principles_policy_v1";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct PolicyRule {
    pub reference: RuleRef,
    pub rule: Proposal,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Recall {
    pub obligation_id: String,
    pub reference: RuleRef,
    pub epoch: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub revision: i64,
    pub digest: String,
    pub rules: Vec<PolicyRule>,
    pub omitted: usize,
    pub pinned_overflow: bool,
    pub recalls: Vec<Recall>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum RecallOutcome {
    Applied,
    NotRelevant,
    Conflicts,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct RecallReceipt {
    pub obligation_id: String,
    pub principle_id: String,
    pub version: i64,
    pub epoch: i64,
    pub outcome: RecallOutcome,
    pub detail: String,
    pub evidence_refs: Vec<String>,
}

/// Workers with immutable, bounded git snapshots. Never infer support from
/// version strings, or ask an older worker to execute an arbitrary shell.
pub const SCAN_CAPABILITY: &str = "principles_scan_v1";
/// An explicit deny-all tool route; an empty route enables every tool.
pub const SCAN_NO_TOOLS: &str = "__principle_scan_no_tools__";

/// A user-configured, dedicated scan location. Not a live owner's checkout.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ScanPlace {
    pub project: String,
    pub worker: String,
    pub cwd: String,
    pub connection: String,
    pub model: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ScanArtifact {
    pub reference: String,
    pub revision: String,
    pub content_hash: String,
    pub status: String,
    pub reason: String,
    pub content: String,
    pub source: serde_json::Value,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ScanFinding {
    pub artifact: String,
    pub revision: String,
    pub content_hash: String,
    pub detail: String,
    /// Exact excerpts from the pinned artifact, not arbitrary URLs or paths.
    pub evidence: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ScanResult {
    pub run_id: String,
    pub principle: RuleRef,
    pub checked: Vec<String>,
    pub findings: Vec<ScanFinding>,
}
