//! Prompt-first arrangements: instructions and permissions, not a workflow engine.
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Topology {
    /// Stable id within the owning realm; assigned on create.
    pub id: String,
    /// Realm record version. Zero identifies older snapshots without a revision.
    #[serde(default)]
    pub revision: u64,
    /// Display name.
    pub name: String,
    /// Free-text task kind, for example development.
    pub kind: String,
    /// Whether the topology enables Keep going by default for its lead.
    #[serde(default = "default_autonomous")]
    pub autonomous: bool,
    /// Lead instructions for planning, batching, review and returning findings.
    pub playbook: String,
    /// Responsibilities and permissions. A role named lead is the session itself.
    pub roles: Vec<Role>,
}

fn default_autonomous() -> bool {
    true
}

pub type RoleModels = std::collections::BTreeMap<String, crate::SubagentModelChoice>;

/// Capability for interpreting the session-local part of a topology snapshot.
pub const ROLE_MODELS_CAPABILITY: &str = "topology_role_models_v1";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Role {
    /// Unique name; Task's role argument refers to this name.
    pub name: String,
    /// Default number of instances for the lead to plan around, not a cap.
    /// Zero means optional, on demand: do not plan a standing instance.
    /// Each explicit Task launches one child, subject to the existing subagent limits.
    pub count: u32,
    /// Editable instructions given to this role.
    pub prompt: String,
    /// Permissions enforced independently of the prompt.
    pub capabilities: RoleCapabilities,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(default, deny_unknown_fields)]
pub struct RoleCapabilities {
    /// May run commands classified as builds and record integration builds and results.
    pub may_build: bool,
    /// May push, subject to the project's approval policy.
    pub may_push: bool,
    /// Must not modify source or external systems.
    pub read_only: bool,
    /// Start this role in a worktree using the existing subagent worktree option.
    pub own_worktree: bool,
}

impl Topology {
    pub fn validate(&self) -> Result<(), String> {
        if self.name.trim().is_empty() || self.kind.trim().is_empty() || self.playbook.trim().is_empty() || self.roles.is_empty() {
            return Err("a topology needs a name, kind, playbook and roles".into());
        }
        let mut names = std::collections::BTreeSet::new();
        for role in &self.roles {
            if role.name.trim().is_empty() || !names.insert(role.name.trim()) || role.prompt.trim().is_empty() {
                return Err("roles need unique nonempty names and prompts".into());
            }
            if role.name != role.name.trim() || (role.name == "lead" && role.count != 1) {
                return Err("role names have no surrounding whitespace; the lead has count one".into());
            }
            if role.capabilities.read_only && (role.capabilities.may_build || role.capabilities.may_push) {
                return Err("a read-only role cannot build or push".into());
            }
        }
        Ok(())
    }

    pub fn role(&self, name: &str) -> Option<&Role> {
        self.roles.iter().find(|r| r.name == name)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(default, deny_unknown_fields)]
pub struct TopologyQuery {
    /// Realm to read or edit; a scoped caller cannot leave its realm.
    pub realm: String,
}

/// State is a durable board annotation, not an automatically executed pipeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum BatchState {
    Writing,
    Submitted,
    ChangesRequested,
    Accepted,
    Integrating,
    Green,
    Red,
}

/// Whether a manual state change is allowed. Review must be recorded before
/// integration; green and red are terminal (findings are separate).
pub fn allowed_batch_transition(from: BatchState, to: BatchState) -> bool {
    use BatchState::*;
    matches!(
        (from, to),
        (Writing, Submitted)
            | (Submitted, Accepted | ChangesRequested)
            | (ChangesRequested, Writing)
            | (Accepted, Integrating)
            | (Integrating, Green | Red)
    )
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct BatchChange {
    /// State after this change.
    pub state: BatchState,
    /// Explanation of the hand-off or result.
    pub note: String,
    /// Durable command, commit or log references; prose is not proof of success.
    pub evidence: Vec<String>,
    /// Head-assigned millisecond timestamp.
    pub at: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct BatchFinding {
    /// Finding sent to the batch owner.
    pub note: String,
    /// Supporting durable references.
    pub evidence: Vec<String>,
    /// Head-assigned millisecond timestamp.
    pub at: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Batch {
    /// Durable identity and owning lead session.
    pub id: String,
    pub lead: String,
    /// Topology in the creating session's applied snapshot; absent for old batches.
    #[serde(default)]
    pub topology_id: Option<String>,
    /// Generic record version of that snapshot; absent if its version was not recorded.
    #[serde(default)]
    pub topology_revision: Option<u64>,
    /// Integration cycle taking this batch; absent until a cycle is planned.
    #[serde(default)]
    pub cycle: Option<String>,
    /// Human-readable batch title.
    pub title: String,
    /// Responsible subagent session; findings are delivered here.
    pub owner: String,
    /// Optional branch and exact submitted commits.
    pub branch: Option<String>,
    pub commits: Vec<String>,
    /// Latest board state, explanation and evidence.
    pub state: BatchState,
    pub note: String,
    pub evidence: Vec<String>,
    /// Creation/latest change times in milliseconds.
    pub created_at: i64,
    pub updated_at: i64,
    /// Append-only state-change history and findings.
    pub history: Vec<BatchChange>,
    pub findings: Vec<BatchFinding>,
}

pub type BatchDurations = std::collections::BTreeMap<BatchState, u64>;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct BatchDetail {
    pub batch: Batch,
    pub as_of: i64,
    /// Time per visited nonterminal state, including current elapsed time.
    pub duration_ms_by_state: BatchDurations,
    /// Each submission (including resubmission) opens a review round.
    pub review_rounds: u64,
    pub changes_requested_rounds: u64,
    pub green: bool,
    pub red: bool,
    pub findings_count: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct TopologyBatchStats {
    pub topology_id: String,
    pub topology_revision: u64,
    pub realm: String,
    pub as_of: i64,
    pub batches: usize,
    pub finished_batches: usize,
    pub green_batches: usize,
    pub red_batches: usize,
    pub first_pass_green_batches: usize,
    /// First-pass green divided by finished batches, null if none finished.
    pub first_pass_green_rate: Option<f64>,
    /// Mean number of recorded review rounds and change requests per batch.
    pub review_rounds_per_batch: Option<f64>,
    pub changes_requested_rounds_per_batch: Option<f64>,
    /// Median cumulative time among finished batches that visited each state.
    pub median_duration_ms_by_state: std::collections::BTreeMap<BatchState, f64>,
    /// Sum of each board's union of accepted waits for this revision.
    pub accepted_wait_board_ms: u64,
    /// Accepted wait with no batch on that board marked integrating.
    pub accepted_wait_without_integration_board_ms: u64,
    #[serde(default)]
    pub cycles: u64,
    #[serde(default)]
    pub builds_per_cycle: Option<f64>,
    #[serde(default)]
    pub batches_per_cycle: Option<f64>,
    /// Mean accepted-to-cycle wait, including batches still awaiting a cycle.
    #[serde(default)]
    pub accepted_wait_for_cycle_ms: Option<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum BuildKind {
    Red,
    Green,
    Gate,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct CycleBuildPlan {
    pub name: String,
    pub kind: BuildKind,
    /// Batches applied together for this invocation.
    pub batches: Vec<String>,
    #[serde(default)]
    pub tests: Vec<String>,
    pub command: String,
    /// Only a rebuild excluding these previously applied batches is exempt
    /// from the throughput watcher's two-build budget.
    #[serde(default)]
    pub dropped_batches: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct CycleBuild {
    pub name: String,
    pub kind: BuildKind,
    pub batches: Vec<String>,
    pub tests: Vec<String>,
    pub command: String,
    pub dropped_batches: Vec<String>,
    pub started_at: Option<i64>,
    pub ended_at: Option<i64>,
    pub exit: Option<i32>,
    pub evidence: Vec<String>,
}

impl From<CycleBuildPlan> for CycleBuild {
    fn from(plan: CycleBuildPlan) -> Self {
        Self {
            name: plan.name,
            kind: plan.kind,
            batches: plan.batches,
            tests: plan.tests,
            command: plan.command,
            dropped_batches: plan.dropped_batches,
            started_at: None,
            ended_at: None,
            exit: None,
            evidence: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct BatchCycle {
    pub id: String,
    pub lead: String,
    pub topology_id: String,
    pub topology_revision: u64,
    pub integrator: String,
    pub batches: Vec<String>,
    pub builds: Vec<CycleBuild>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum BatchAction {
    CycleCreate {
        batches: Vec<String>,
        builds: Vec<CycleBuildPlan>,
    },
    /// Append a revised plan, retaining the original builds and their evidence.
    BuildPlan {
        cycle: String,
        builds: Vec<CycleBuildPlan>,
    },
    BuildStart {
        cycle: String,
        build: String,
    },
    BuildFinish {
        cycle: String,
        build: String,
        exit: i32,
        #[serde(default)]
        evidence: Vec<String>,
    },
    Create {
        title: String,
        owner: String,
        branch: Option<String>,
        #[serde(default)]
        commits: Vec<String>,
    },
    Set {
        batch: String,
        state: BatchState,
        note: String,
        #[serde(default)]
        evidence: Vec<String>,
    },
    Finding {
        batch: String,
        note: String,
        #[serde(default)]
        evidence: Vec<String>,
    },
    Get {
        batch: String,
    },
    List,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch_transition_table_is_exhaustive() {
        use BatchState::*;
        let table: &[(BatchState, &[BatchState])] = &[
            (Writing, &[Submitted]),
            (Submitted, &[Accepted, ChangesRequested]),
            (ChangesRequested, &[Writing]),
            (Accepted, &[Integrating]),
            (Integrating, &[Green, Red]),
            (Green, &[]),
            (Red, &[]),
        ];
        for (from, allowed) in table {
            for (to, _) in table {
                assert_eq!(allowed_batch_transition(*from, *to), allowed.contains(to), "{from:?} -> {to:?}");
            }
        }
    }

    fn sample() -> Topology {
        Topology {
            id: "widget".into(),
            revision: 1,
            name: "Widget".into(),
            kind: "development".into(),
            autonomous: true,
            playbook: "Review complete batches.".into(),
            roles: vec![Role {
                name: "lead".into(),
                count: 1,
                prompt: "Review architecture and duplication.".into(),
                capabilities: RoleCapabilities::default(),
            }],
        }
    }

    #[test]
    fn topology_validation_and_unknown_fields() {
        let t = sample();
        t.validate().unwrap();
        let mut bad = t.clone();
        bad.roles.push(bad.roles[0].clone());
        assert!(bad.validate().is_err());
        let mut bad = t.clone();
        bad.roles[0].count = 0;
        assert!(bad.validate().is_err());
        let mut bad = t.clone();
        bad.roles[0].prompt.clear();
        assert!(bad.validate().is_err());
        let mut bad = t.clone();
        bad.roles[0].capabilities.read_only = true;
        bad.roles[0].capabilities.may_push = true;
        assert!(bad.validate().is_err());
        let mut value = serde_json::to_value(t).unwrap();
        value["routing"] = serde_json::json!({});
        assert!(serde_json::from_value::<Topology>(value).is_err());
    }

    #[test]
    fn optional_roles_validate_and_older_topologies_still_parse() {
        let mut topology = sample();
        topology.roles.push(Role {
            name: "evidence_reviewer".into(),
            count: 0,
            prompt: "Review the evidence on demand.".into(),
            capabilities: RoleCapabilities { read_only: true, ..Default::default() },
        });
        topology.validate().unwrap();
        assert_eq!(topology.role("evidence_reviewer").unwrap().count, 0);
        let old: Topology = serde_json::from_str(
            r#"{"id":"widget","name":"Widget","kind":"development","playbook":"Review changes.","roles":[{"name":"lead","count":1,"prompt":"Plan.","capabilities":{}}]}"#,
        )
        .unwrap();
        old.validate().unwrap();
        assert_eq!(old.roles.len(), 1);
    }

    #[test]
    fn old_contract_and_default_round_trip() {
        let mut contract: crate::project_contract::ContractContent = serde_json::from_str("{}").unwrap();
        assert!(contract.default_topology.is_none());
        contract.default_topology = Some("widget".into());
        assert_eq!(
            serde_json::from_str::<crate::project_contract::ContractContent>(&serde_json::to_string(&contract).unwrap()).unwrap(),
            contract
        );
    }
}
