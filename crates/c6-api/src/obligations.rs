//! Evidence-derived status, not authority to retry or cancel work.
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ListQuery {
    #[serde(default)]
    pub history: bool,
    #[serde(default)]
    pub unknown: bool,
    pub cursor: Option<String>,
    pub limit: Option<u32>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Abandon {
    pub expected_revision: i64,
    pub reason: String,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct Counts {
    pub pending: u64,
    pub stuck: u64,
    #[serde(default)]
    pub unknown: u64,
    #[serde(default)]
    pub finished: u64,
    pub needs_user: u64,
    pub escalations: u64,
    pub retries: u64,
    pub abandoned: u64,
    pub started_samples: u64,
    pub start_latency_ms: u64,
    pub receipt_samples: u64,
    pub receipt_latency_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct Reference {
    pub kind: String,
    pub id: String,
    pub version: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct Item {
    pub child_session: Option<String>,
    #[serde(default)]
    pub next_step: String,
    pub id: String,
    pub kind: String,
    pub owner: Option<String>,
    pub owner_role: Option<String>,
    pub waiter_type: String,
    pub waiter: Option<String>,
    pub stage: String,
    pub outcome: Option<String>,
    pub state_since: i64,
    pub age_ms: i64,
    pub due_at: Option<i64>,
    pub stuck: bool,
    pub needs_user: bool,
    /// Classified evidence gap, never raw transport/provider error text.
    pub blocker: Option<String>,
    pub episode: i64,
    pub revision: i64,
    pub refs: Vec<Reference>,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct Page {
    pub observed_at: i64,
    pub counts: Counts,
    #[serde(default)]
    pub children: std::collections::BTreeMap<String, Counts>,
    pub items: Vec<Item>,
    pub next_cursor: Option<String>,
    pub latest_snapshot: Option<String>,
}
