//! Prompt-first topology data in the existing realm system collection. Record
//! history supplies revision counters; there is no separate version store or
//! workflow runtime.
use std::sync::Arc;

use axum::{
    Extension, Json, Router,
    extract::{Path, Query, State},
    routing,
};
use c6_api::topology::{Role, Topology, TopologyQuery};
use c6_core::now_ms;

use crate::api::ApiResult;
use crate::realms::Caller;
use crate::{HeadState, bad_request, conflict, forbidden, not_found};

pub const COLLECTION: &str = "topologies";
const STARTER: &str = include_str!("topologies/supervised.json");
// Frozen baselines for exact migration matching and preserving migration history.
// Their historical "build leases" wording is intentional; the current starter
// describes direct execution without leases.
const ORIGINAL_STARTER: &str = include_str!("topologies/supervised-v1.json");
const SECOND_STARTER: &str = include_str!("topologies/supervised-v2.json");
const THIRD_STARTER: &str = include_str!("topologies/supervised-v3.json");
const FOURTH_STARTER: &str = include_str!("topologies/supervised-v4.json");

fn starter(source: &str, revision: u64) -> anyhow::Result<Topology> {
    let mut topology: Topology = serde_json::from_str(source)?;
    topology.revision = revision;
    topology.validate().map_err(anyhow::Error::msg)?;
    Ok(topology)
}

/// Insert once, never replace user edits. The existing records/history store
/// supplies persistence; system collections reject generic agent writes.
pub async fn seed(st: &HeadState, realm: &str) -> anyhow::Result<()> {
    if !crate::realms::exists(st, realm).await? {
        return Err(not_found("no realm"));
    }
    let topology = starter(STARTER, 1)?;
    let mut tx = st.store.pool.begin_with("BEGIN IMMEDIATE").await?;
    let current: Option<(String, String, i64, String, String)> = sqlx::query_as(
        "SELECT id, fields, version, created_by, updated_by FROM records WHERE realm=? AND collection=? AND json_extract(fields, '$.id')=?",
    )
    .bind(realm)
    .bind(COLLECTION)
    .bind(&topology.id)
    .fetch_optional(&mut *tx)
    .await?;
    let mut changed = false;
    if let Some((id, fields, version, created_by, updated_by)) = current {
        if matches!(version, 1..=4) && created_by == "system" && updated_by == "system" {
            // User edits, even ones that restored the original text, must
            // remain untouched. Compare the entire record to its frozen seed.
            let current: Topology = serde_json::from_str(&fields)?;
            let revision = u64::try_from(version)?;
            let second = starter(SECOND_STARTER, 2)?;
            let third_revision = if revision == 1 && current == starter(ORIGINAL_STARTER, 1)? {
                // Preserve the existing revision-2 migration and its history.
                update_seed(&mut tx, &id, &second).await?;
                update_seed(&mut tx, &id, &starter(THIRD_STARTER, 3)?).await?;
                Some(3)
            } else if (revision == 1 && current == starter(SECOND_STARTER, 1)?) || (revision == 2 && current == second) {
                update_seed(&mut tx, &id, &starter(THIRD_STARTER, revision + 1)?).await?;
                Some(revision + 1)
            } else if current == starter(THIRD_STARTER, revision)? {
                // Realms first seeded with a newer playbook have fewer
                // history entries. Preserve their actual record revisions.
                Some(revision)
            } else {
                None
            };
            let fourth_revision = if let Some(third_revision) = third_revision {
                update_seed(&mut tx, &id, &starter(FOURTH_STARTER, third_revision + 1)?).await?;
                Some(third_revision + 1)
            } else if current == starter(FOURTH_STARTER, revision)? {
                Some(revision)
            } else {
                None
            };
            if let Some(fourth_revision) = fourth_revision {
                update_seed(&mut tx, &id, &starter(STARTER, fourth_revision + 1)?).await?;
                changed = true;
            }
        }
    } else {
        insert(&mut tx, realm, &topology, "system").await?;
        changed = true;
    }
    tx.commit().await?;
    if changed {
        publish_seed_refresh(st);
    }
    Ok(())
}

fn publish_seed_refresh(st: &HeadState) {
    if let Some(st) = st.arc() {
        // Refresh itself can read and seed the catalog. Publish out of band,
        // once per committed mutation, without re-entering the read inline.
        tokio::spawn(async move {
            if let Err(error) = crate::sessions::refresh_specs(&st, None).await {
                tracing::warn!("refreshing session configuration after seeding topologies: {error:#}");
            }
        });
    }
}

async fn update_seed(tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>, id: &str, topology: &Topology) -> anyhow::Result<()> {
    let fields = serde_json::to_string(topology)?;
    let version = i64::try_from(topology.revision)?;
    let at = now_ms();
    sqlx::query("UPDATE records SET fields=?, version=?, updated_by='system', updated_at=? WHERE id=?")
        .bind(&fields)
        .bind(version)
        .bind(at)
        .bind(id)
        .execute(&mut **tx)
        .await?;
    sqlx::query("INSERT INTO record_history (record_id,version,op,fields,changed_by,changed_at) VALUES (?,?,'update',?,'system',?)")
        .bind(id)
        .bind(version)
        .bind(fields)
        .bind(at)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

async fn insert(tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>, realm: &str, topology: &Topology, by: &str) -> anyhow::Result<()> {
    let id = uuid::Uuid::now_v7().to_string();
    let fields = serde_json::to_string(topology)?;
    let at = now_ms();
    sqlx::query("INSERT INTO records (id, realm, collection, fields, version, created_by, updated_by, created_at, updated_at) VALUES (?, ?, ?, ?, 1, ?, ?, ?, ?)")
        .bind(&id).bind(realm).bind(COLLECTION).bind(&fields).bind(by).bind(by).bind(at).bind(at).execute(&mut **tx).await?;
    sqlx::query("INSERT INTO record_history (record_id, version, op, fields, changed_by, changed_at) VALUES (?, 1, 'create', ?, ?, ?)")
        .bind(id)
        .bind(fields)
        .bind(by)
        .bind(at)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub async fn get(st: &HeadState, realm: &str, id: &str) -> anyhow::Result<Topology> {
    seed(st, realm).await?;
    let data: Option<(String, i64)> =
        sqlx::query_as("SELECT fields, version FROM records WHERE realm=? AND collection=? AND json_extract(fields, '$.id')=?")
            .bind(realm)
            .bind(COLLECTION)
            .bind(id)
            .fetch_optional(&st.store.pool)
            .await?;
    let (fields, revision) = data.ok_or_else(|| not_found("no topology in this realm"))?;
    let mut topology: Topology = serde_json::from_str(&fields)?;
    topology.revision = revision.try_into()?;
    Ok(topology)
}

pub async fn list(st: &HeadState, realm: &str) -> anyhow::Result<Vec<Topology>> {
    seed(st, realm).await?;
    let rows: Vec<(String, i64)> =
        sqlx::query_as("SELECT fields, version FROM records WHERE realm=? AND collection=? ORDER BY created_at, id")
            .bind(realm)
            .bind(COLLECTION)
            .fetch_all(&st.store.pool)
            .await?;
    rows.into_iter()
        .map(|(fields, revision)| {
            let mut topology: Topology = serde_json::from_str(&fields)?;
            topology.revision = revision.try_into()?;
            Ok(topology)
        })
        .collect()
}

/// Human-only edits retain the generic record's history and stable identity.
pub async fn save(st: &HeadState, realm: &str, id: Option<&str>, topology: &Topology, caller: &Caller) -> anyhow::Result<Topology> {
    save_inner(st, realm, id, topology, caller, None).await
}

/// Acceptance uses exactly the human edit path. Tagging the original card and
/// recording the edit share a transaction, so a crash cannot lose attribution.
pub(crate) async fn accept_proposal(
    st: &HeadState,
    realm: &str,
    topology: &Topology,
    caller: &Caller,
    decision: i64,
) -> anyhow::Result<Topology> {
    save_inner(st, realm, Some(&topology.id), topology, caller, Some(decision)).await
}

async fn save_inner(
    st: &HeadState,
    realm: &str,
    id: Option<&str>,
    topology: &Topology,
    caller: &Caller,
    decision: Option<i64>,
) -> anyhow::Result<Topology> {
    if !caller.sees(realm) || (!caller.human_origin(st.auth.required) && !crate::authority::acting("topologies")) {
        return Err(forbidden("only the user may edit topology playbooks"));
    }
    if !crate::realms::exists(st, realm).await? {
        return Err(not_found("no realm"));
    }
    topology.validate().map_err(bad_request)?;
    let mut topology = topology.clone();
    let by = crate::agent_ops::by("you");
    let mut tx = st.store.pool.begin_with("BEGIN IMMEDIATE").await?;
    if let Some(id) = id {
        topology.id = id.to_owned();
        let current: Option<(String, i64)> =
            sqlx::query_as("SELECT id, version FROM records WHERE realm=? AND collection=? AND json_extract(fields, '$.id')=?")
                .bind(realm)
                .bind(COLLECTION)
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?;
        let (record, version) = current.ok_or_else(|| not_found("no topology in this realm"))?;
        if topology.revision != u64::try_from(version)? {
            return Err(conflict("the topology changed; reload it before saving your edit"));
        }
        topology.revision = (version + 1).try_into()?;
        let fields = serde_json::to_string(&topology)?;
        let at = now_ms();
        sqlx::query("UPDATE records SET fields=?,version=?,updated_by=?,updated_at=? WHERE id=?")
            .bind(&fields)
            .bind(version + 1)
            .bind(&by)
            .bind(at)
            .bind(&record)
            .execute(&mut *tx)
            .await?;
        sqlx::query("INSERT INTO record_history (record_id,version,op,fields,changed_by,changed_at) VALUES (?,?,'update',?,?,?)")
            .bind(record)
            .bind(version + 1)
            .bind(fields)
            .bind(&by)
            .bind(at)
            .execute(&mut *tx)
            .await?;
    } else {
        topology.id = uuid::Uuid::now_v7().to_string();
        topology.revision = 1;
        insert(&mut tx, realm, &topology, &by).await?;
    }
    if let Some(decision) = decision {
        let changed = sqlx::query("UPDATE decisions SET context=json_set(context,'$.topology_proposal.applied_revision',?), updated_at=? WHERE id=? AND realm=? AND state IN ('open','snoozed') AND json_extract(context,'$.topology_proposal.applied_revision') IS NULL")
            .bind(topology.revision as i64).bind(now_ms()).bind(decision).bind(realm).execute(&mut *tx).await?.rows_affected();
        if changed != 1 {
            return Err(conflict("this topology proposal has already been applied or closed"));
        }
    }
    tx.commit().await?;
    crate::sessions::refresh_specs(st, None).await?;
    st.registry.bump();
    Ok(topology)
}

/// The wrapper is editable; the playbook and role instructions are realm data.
pub async fn render_lead(st: &HeadState, realm: &str, topology: &Topology) -> String {
    let roles = topology
        .roles
        .iter()
        .map(|role| {
            let count = if role.count == 0 { "optional, on demand; no default instance".into() } else { format!("× {}", role.count) };
            format!("- {} {count}: {}\n  Permissions: {}", role.name, role.prompt, permissions(role))
        })
        .collect::<Vec<_>>()
        .join("\n");
    crate::prompts::get(st, "topology.lead", realm)
        .await
        .replace("{{name}}", &topology.name)
        .replace("{{playbook}}", &topology.playbook)
        .replace("{{roles}}", &roles)
}

pub async fn render_role(st: &HeadState, realm: &str, role: &Role) -> String {
    crate::prompts::get(st, "topology.role", realm)
        .await
        .replace("{{role}}", &role.name)
        .replace("{{prompt}}", &role.prompt)
        .replace("{{capabilities}}", &permissions(role))
}

fn permissions(role: &Role) -> String {
    let c = &role.capabilities;
    format!("may_build={}, may_push={}, read_only={}, own_worktree={}", c.may_build, c.may_push, c.read_only, c.own_worktree)
}

async fn realm(st: &HeadState, caller: &Caller, query: &TopologyQuery) -> anyhow::Result<String> {
    let realm = caller.realm_for_new(Some(&query.realm))?;
    if !crate::realms::exists(st, &realm).await? {
        return Err(not_found("no realm"));
    }
    Ok(realm)
}

pub fn routes() -> Router<Arc<HeadState>> {
    Router::new()
        .route("/api/v1/topologies", routing::get(get_list).post(create))
        .route("/api/v1/topologies/{id}", routing::get(get_one).put(edit))
        .route("/api/v1/topologies/{id}/proposals", routing::get(get_proposals))
}

async fn get_proposals(
    State(st): State<Arc<HeadState>>,
    Extension(caller): Extension<Caller>,
    Query(query): Query<TopologyQuery>,
    Path(id): Path<String>,
) -> ApiResult<Json<Vec<c6_api::Decision>>> {
    let realm = realm(&st, &caller, &query).await?;
    get(&st, &realm, &id).await?;
    Ok(Json(crate::throughput::proposals(&st, &realm, &id).await?))
}

async fn get_list(
    State(st): State<Arc<HeadState>>,
    Extension(caller): Extension<Caller>,
    Query(query): Query<TopologyQuery>,
) -> ApiResult<Json<Vec<Topology>>> {
    let realm = realm(&st, &caller, &query).await?;
    Ok(Json(list(&st, &realm).await?))
}

async fn get_one(
    State(st): State<Arc<HeadState>>,
    Extension(caller): Extension<Caller>,
    Query(query): Query<TopologyQuery>,
    Path(id): Path<String>,
) -> ApiResult<Json<Topology>> {
    let realm = realm(&st, &caller, &query).await?;
    Ok(Json(get(&st, &realm, &id).await?))
}

async fn create(
    State(st): State<Arc<HeadState>>,
    Extension(caller): Extension<Caller>,
    Query(query): Query<TopologyQuery>,
    Json(topology): Json<Topology>,
) -> ApiResult<Json<Topology>> {
    let realm = realm(&st, &caller, &query).await?;
    Ok(Json(save(&st, &realm, None, &topology, &caller).await?))
}

async fn edit(
    State(st): State<Arc<HeadState>>,
    Extension(caller): Extension<Caller>,
    Query(query): Query<TopologyQuery>,
    Path(id): Path<String>,
    Json(topology): Json<Topology>,
) -> ApiResult<Json<Topology>> {
    let realm = realm(&st, &caller, &query).await?;
    seed(&st, &realm).await?;
    Ok(Json(save(&st, &realm, Some(&id), &topology, &caller).await?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::realms::HOME;

    #[tokio::test]
    async fn frozen_system_starters_migrate_once_with_exact_history() {
        let original = starter(ORIGINAL_STARTER, 1).unwrap();
        let second = starter(SECOND_STARTER, 2).unwrap();
        let third = starter(THIRD_STARTER, 3).unwrap();
        let fourth = starter(FOURTH_STARTER, 4).unwrap();
        let fifth = starter(STARTER, 5).unwrap();
        assert!(!original.role("lead").unwrap().capabilities.may_push);
        assert!(second.role("lead").unwrap().capabilities.may_push);
        assert_ne!(third.playbook, second.playbook);
        for already_at_second in [false, true] {
            let (_dir, head, _mock, _work) = crate::work::tests::routing_fixture().await;
            let st = &head.state;
            let mut tx = st.store.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
            insert(&mut tx, HOME, &original, "system").await.unwrap();
            let record: String = sqlx::query_scalar("SELECT id FROM records WHERE realm=? AND collection='topologies'")
                .bind(HOME)
                .fetch_one(&mut *tx)
                .await
                .unwrap();
            if already_at_second {
                update_seed(&mut tx, &record, &second).await.unwrap();
            }
            tx.commit().await.unwrap();
            seed(st, HOME).await.unwrap();
            seed(st, HOME).await.unwrap();
            assert_eq!(get(st, HOME, &original.id).await.unwrap(), fifth);
            let history: Vec<(i64, String, String)> =
                sqlx::query_as("SELECT version, changed_by, fields FROM record_history WHERE record_id=? ORDER BY version")
                    .bind(record)
                    .fetch_all(&st.store.pool)
                    .await
                    .unwrap();
            assert_eq!(history.len(), 5);
            for ((version, by, fields), expected) in history.into_iter().zip([&original, &second, &third, &fourth, &fifth]) {
                assert_eq!(version, expected.revision as i64);
                assert_eq!(by, "system");
                assert_eq!(&serde_json::from_str::<Topology>(&fields).unwrap(), expected);
            }
        }
    }

    #[tokio::test]
    async fn freshly_seeded_second_starter_upgrades_once_without_rewriting_history() {
        let (_dir, head, _mock, _work) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let second = starter(SECOND_STARTER, 1).unwrap();
        let mut tx = st.store.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
        insert(&mut tx, HOME, &second, "system").await.unwrap();
        tx.commit().await.unwrap();
        let third = starter(THIRD_STARTER, 2).unwrap();
        let fourth = starter(FOURTH_STARTER, 3).unwrap();
        let current = starter(STARTER, 4).unwrap();
        assert_eq!(get(st, HOME, &second.id).await.unwrap(), current);
        assert_eq!(get(st, HOME, &second.id).await.unwrap(), current);
        let history: Vec<String> = sqlx::query_scalar(
            "SELECT h.fields FROM record_history h JOIN records r ON r.id=h.record_id WHERE r.realm=? AND r.collection='topologies' ORDER BY h.version",
        )
        .bind(HOME)
        .fetch_all(&st.store.pool)
        .await
        .unwrap();
        assert_eq!(history.len(), 4);
        assert_eq!(serde_json::from_str::<Topology>(&history[0]).unwrap(), second);
        assert_eq!(serde_json::from_str::<Topology>(&history[1]).unwrap(), third);
        assert_eq!(serde_json::from_str::<Topology>(&history[2]).unwrap(), fourth);
        assert_eq!(serde_json::from_str::<Topology>(&history[3]).unwrap(), current);
    }

    #[tokio::test]
    async fn frozen_third_starter_migrates_once_at_each_historical_record_revision() {
        for history in [vec![THIRD_STARTER], vec![SECOND_STARTER, THIRD_STARTER], vec![ORIGINAL_STARTER, SECOND_STARTER, THIRD_STARTER]] {
            let (_dir, head, _mock, _work) = crate::work::tests::routing_fixture().await;
            let st = &head.state;
            let mut expected: Vec<_> = history.iter().enumerate().map(|(i, source)| starter(source, i as u64 + 1).unwrap()).collect();
            let mut tx = st.store.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
            insert(&mut tx, HOME, &expected[0], "system").await.unwrap();
            let record: String = sqlx::query_scalar("SELECT id FROM records WHERE realm=? AND collection='topologies'")
                .bind(HOME)
                .fetch_one(&mut *tx)
                .await
                .unwrap();
            for old in &expected[1..] {
                update_seed(&mut tx, &record, old).await.unwrap();
            }
            tx.commit().await.unwrap();

            let third = expected.last().unwrap();
            let fourth = starter(FOURTH_STARTER, third.revision + 1).unwrap();
            let fifth = starter(STARTER, fourth.revision + 1).unwrap();
            assert_eq!(third.role("implementer"), fourth.role("implementer"));
            assert_eq!(get(st, HOME, &third.id).await.unwrap(), fifth);
            assert_eq!(get(st, HOME, &third.id).await.unwrap(), fifth);
            expected.push(fourth);
            expected.push(fifth);
            let rows: Vec<String> = sqlx::query_scalar("SELECT fields FROM record_history WHERE record_id=? ORDER BY version")
                .bind(record)
                .fetch_all(&st.store.pool)
                .await
                .unwrap();
            let actual: Vec<Topology> = rows.iter().map(|fields| serde_json::from_str(fields).unwrap()).collect();
            assert_eq!(actual, expected);
        }
    }

    #[tokio::test]
    async fn frozen_fourth_starter_upgrades_once_and_leaves_edits_untouched() {
        for revision in 1..=4 {
            for (edited_text, edited_by_user) in [(false, false), (true, false), (false, true)] {
                let (_dir, head, _mock, _work) = crate::work::tests::routing_fixture().await;
                let st = &head.state;
                let mut fourth = starter(FOURTH_STARTER, revision).unwrap();
                if edited_text {
                    fourth.playbook.push_str(" Inspect the widget.");
                }
                let mut tx = st.store.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
                let mut historical = fourth.clone();
                historical.revision = 1;
                insert(&mut tx, HOME, &historical, "system").await.unwrap();
                let record: String = sqlx::query_scalar("SELECT id FROM records WHERE realm=? AND collection='topologies'")
                    .bind(HOME)
                    .fetch_one(&mut *tx)
                    .await
                    .unwrap();
                for version in 2..=revision {
                    historical.revision = version;
                    update_seed(&mut tx, &record, &historical).await.unwrap();
                }
                if edited_by_user {
                    sqlx::query("UPDATE records SET updated_by='you' WHERE realm=? AND collection='topologies'")
                        .bind(HOME)
                        .execute(&mut *tx)
                        .await
                        .unwrap();
                }
                tx.commit().await.unwrap();
                let expected = if edited_text || edited_by_user { fourth } else { starter(STARTER, revision + 1).unwrap() };
                assert_eq!(get(st, HOME, &expected.id).await.unwrap(), expected);
                assert_eq!(get(st, HOME, &expected.id).await.unwrap(), expected);
            }
        }
    }

    #[tokio::test]
    async fn lead_playbook_lists_optional_evidence_reviewer_without_a_default_instance() {
        let (_dir, head, _mock, _work) = crate::work::tests::routing_fixture().await;
        let topology = starter(STARTER, 1).unwrap();
        let reviewer = topology.role("evidence_reviewer").unwrap();
        assert_eq!(reviewer.count, 0);
        assert!(reviewer.capabilities.read_only);
        assert!(!reviewer.capabilities.may_build && !reviewer.capabilities.may_push);
        let lead = render_lead(&head.state, HOME, &topology).await;
        assert!(lead.contains("evidence_reviewer optional, on demand; no default instance"));
        assert!(lead.contains("Skip it for routine fixes"));
        for verdict in ["supported in scope", "contradicted", "invalid setup", "unscored"] {
            assert!(reviewer.prompt.contains(verdict));
        }
    }

    #[tokio::test]
    async fn later_starter_migrations_require_both_exact_frozen_content_and_system_ownership() {
        for (source, revision, edited_text, edited_by_user) in [
            (SECOND_STARTER, 2, true, false),
            (SECOND_STARTER, 2, false, true),
            (THIRD_STARTER, 3, true, false),
            (THIRD_STARTER, 3, false, true),
        ] {
            let (_dir, head, _mock, _work) = crate::work::tests::routing_fixture().await;
            let st = &head.state;
            let mut expected = starter(source, revision).unwrap();
            if edited_text {
                expected.roles.iter_mut().find(|role| role.name == "integrator").unwrap().prompt = "Check the widget fit.".into();
            }
            // Reproduce a persisted pre-upgrade record, including a user's
            // edit/restoration, before invoking any endpoint that seeds it.
            let mut tx = st.store.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
            insert(&mut tx, HOME, &starter(ORIGINAL_STARTER, 1).unwrap(), "system").await.unwrap();
            let record: String = sqlx::query_scalar("SELECT id FROM records WHERE realm=? AND collection='topologies'")
                .bind(HOME)
                .fetch_one(&mut *tx)
                .await
                .unwrap();
            if revision == 3 {
                update_seed(&mut tx, &record, &starter(SECOND_STARTER, 2).unwrap()).await.unwrap();
            }
            update_seed(&mut tx, &record, &expected).await.unwrap();
            if edited_by_user {
                sqlx::query("UPDATE records SET updated_by='you' WHERE id=?").bind(&record).execute(&mut *tx).await.unwrap();
            }
            tx.commit().await.unwrap();
            assert_eq!(get(st, HOME, &expected.id).await.unwrap(), expected);
        }
    }

    #[tokio::test]
    async fn original_starter_with_user_edit_or_restored_text_is_not_migrated() {
        let (_dir, head, _mock, _work) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let original = starter(ORIGINAL_STARTER, 1).unwrap();
        let mut tx = st.store.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
        let mut edited = original.clone();
        edited.playbook = "Review widget changes before integration.".into();
        insert(&mut tx, HOME, &edited, "system").await.unwrap();
        tx.commit().await.unwrap();
        seed(st, HOME).await.unwrap();
        assert_eq!(get(st, HOME, &edited.id).await.unwrap(), edited);
        let caller = Caller { browser: true, ..Caller::in_realm(HOME) };
        let restored = save(st, HOME, Some(&original.id), &original, &caller).await.unwrap();
        seed(st, HOME).await.unwrap();
        assert_eq!(get(st, HOME, &original.id).await.unwrap(), restored);
        assert!(!restored.roles.iter().find(|r| r.name == "lead").unwrap().capabilities.may_push);
    }

    #[tokio::test]
    async fn seed_keeps_edits_and_generic_history_and_checks_human_origin() {
        let (_dir, head, _mock, _work) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let caller = Caller { browser: true, ..Caller::in_realm(HOME) };
        let first = list(st, HOME).await.unwrap();
        assert_eq!(first.len(), 1);
        let mut topology = first[0].clone();
        topology.playbook = "Review the widget batches.".into();
        assert_eq!(topology.revision, 1);
        assert!(save(st, HOME, Some(&topology.id), &topology, &Caller::in_realm(HOME)).await.is_err());
        let mut stale = topology.clone();
        stale.revision = 900;
        assert!(save(st, HOME, Some(&stale.id), &stale, &caller).await.is_err());
        topology = save(st, HOME, Some(&topology.id), &topology, &caller).await.unwrap();
        assert_eq!(topology.revision, 2);
        stale.revision = 1;
        assert!(save(st, HOME, Some(&stale.id), &stale, &caller).await.unwrap_err().to_string().contains("reload"));
        seed(st, HOME).await.unwrap();
        seed(st, HOME).await.unwrap();
        assert_eq!(list(st, HOME).await.unwrap(), [topology.clone()]);
        assert_eq!(get(st, HOME, &topology.id).await.unwrap().revision, 2);
        let revisions: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM record_history WHERE record_id=(SELECT id FROM records WHERE realm=? AND collection='topologies')",
        )
        .bind(HOME)
        .fetch_one(&st.store.pool)
        .await
        .unwrap();
        assert_eq!(revisions, 2);
        assert!(get(st, "unavailable", &topology.id).await.is_err());
        let rendered = render_lead(st, HOME, &topology).await;
        assert!(rendered.contains(&topology.playbook));
        assert!(rendered.contains("implementer × 3"));
    }
}
