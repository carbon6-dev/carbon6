//! Versions point at the existing system collection history. The public version
//! doubles as a compare-and-set token and identifies exactly what a worker read.
use anyhow::Result;
use c6_api::{SkillDef, SkillProposal, SkillRestore};
use serde_json::{Value, json};
use sqlx::{Row, SqlitePool};

use crate::{bad_request, conflict, lists, sessions::SKILLS, settings_guard};

const CURRENT: &str = "SELECT r.id,r.fields,r.version,r.position,
    (SELECT max(id) FROM skill_versions WHERE record_id=r.id) AS token
    FROM records r WHERE r.realm=? AND r.collection='skills' ORDER BY r.position,r.created_at,r.id";

/// Add the immutable version before realm overlay and project materialization.
pub(crate) async fn runtime(pool: &SqlitePool, realm: &str) -> Result<Vec<Value>> {
    let mut result = Vec::new();
    for row in sqlx::query(CURRENT).bind(realm).fetch_all(pool).await? {
        let Ok(mut skill @ Value::Object(_)) = serde_json::from_str(row.get("fields")) else { continue };
        skill["version"] = json!(row.get::<Option<i64>, _>("token").unwrap_or_default());
        result.push(skill);
    }
    Ok(result)
}

pub async fn list(pool: &SqlitePool, realm: &str) -> Result<Vec<Value>> {
    let mut tx = pool.begin().await?;
    let mut skills = Vec::new();
    let since = c6_core::now_ms() - 30 * 86_400_000_i64;
    for row in sqlx::query(CURRENT).bind(realm).fetch_all(&mut *tx).await? {
        let id: &str = row.get("id");
        let mut history = Vec::new();
        for h in sqlx::query(
            "SELECT v.id,v.reason,h.fields,h.changed_by,h.changed_at FROM skill_versions v
             JOIN record_history h ON h.record_id=v.record_id AND h.version=v.revision
             WHERE v.record_id=? ORDER BY v.id DESC",
        )
        .bind(id)
        .fetch_all(&mut *tx)
        .await?
        {
            let session = crate::agent_ops::made_by(h.get("changed_by"));
            history.push(json!({
                "version":h.get::<i64,_>("id"), "skill":serde_json::from_str::<SkillDef>(h.get("fields"))?,
                "at":h.get::<i64,_>("changed_at"), "reason":h.get::<String,_>("reason"),
                "session":(!session.is_empty()).then_some(session), "by":h.get::<String,_>("changed_by")
            }));
        }
        let (uses, last): (i64, Option<i64>) = sqlx::query_as(
            "SELECT count(CASE WHEN l.at>=? THEN 1 END),max(l.at) FROM skill_versions v
             JOIN skill_loads l ON l.version=v.id WHERE v.record_id=?",
        )
        .bind(since)
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        skills.push(json!({"skill":serde_json::from_str::<SkillDef>(row.get("fields"))?,
            "version":row.get::<i64,_>("token"),"history":history,"uses_30d":uses,"last_used":last}));
    }
    tx.commit().await?;
    Ok(skills)
}

/// Apply one already-authorized edit. Keep the record id across renames and
/// scope changes. Recheck the token under the write lock, even after approval.
pub async fn apply(pool: &SqlitePool, realm: &str, by: &str, proposal: &SkillProposal) -> Result<i64> {
    apply_inner(pool, realm, by, proposal, false).await
}

// An unreadable sibling must not block every independent startup import.
pub(crate) async fn import(pool: &SqlitePool, realm: &str, by: &str, proposal: &SkillProposal) -> Result<i64> {
    apply_inner(pool, realm, by, proposal, true).await
}

async fn apply_inner(pool: &SqlitePool, realm: &str, by: &str, proposal: &SkillProposal, importing: bool) -> Result<i64> {
    let p = proposal;
    if p.reason.trim().is_empty() {
        return Err(bad_request("a skill change needs a reason"));
    }
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    settings_guard::check(&mut tx, realm, SKILLS).await?;
    let mut other = Vec::new();
    let mut target = None;
    let mut position = 0;
    for row in sqlx::query(CURRENT).bind(realm).fetch_all(&mut *tx).await? {
        let skill: SkillDef = match serde_json::from_str(row.get("fields")) {
            Ok(skill) => skill,
            Err(_) if importing => continue,
            Err(error) => return Err(error.into()),
        };
        position = position.max(row.get::<i64, _>("position") + 1);
        if p.expected_version > 0 && row.get::<Option<i64>, _>("token") == Some(p.expected_version) {
            if p.previous.as_ref().is_some_and(|s| s != &skill) || (p.remove && skill != p.skill) {
                return Err(conflict("the original skill does not match"));
            }
            target = Some((row.get::<String, _>("id"), row.get::<i64, _>("version") + 1));
        } else {
            other.push(skill);
        }
    }
    if target.is_none() && (p.expected_version != 0 || p.remove || p.previous.is_some()) {
        return Err(conflict("skill changed or removed; reload its current version"));
    }
    if !p.remove {
        other.push(p.skill.clone());
        crate::api::validate_skills(&other)?;
    }
    let fields = serde_json::to_value(&p.skill)?;
    let at = c6_core::now_ms();
    let (id, revision, op) = match target {
        Some((id, revision)) if p.remove => (id, revision, "delete"),
        Some((id, revision)) => {
            sqlx::query("UPDATE records SET fields=?,version=?,updated_by=?,updated_at=? WHERE id=?")
                .bind(fields.to_string())
                .bind(revision)
                .bind(by)
                .bind(at)
                .bind(&id)
                .execute(&mut *tx)
                .await?;
            (id, revision, "update")
        }
        None => {
            let id = uuid::Uuid::now_v7().to_string();
            sqlx::query(
                "INSERT INTO records(id,realm,collection,fields,created_by,updated_by,created_at,updated_at,position)
                         VALUES(?,?,'skills',?,?,?,?,?,?)",
            )
            .bind(&id)
            .bind(realm)
            .bind(fields.to_string())
            .bind(by)
            .bind(by)
            .bind(at)
            .bind(at)
            .bind(position)
            .execute(&mut *tx)
            .await?;
            (id, 1, "create")
        }
    };
    lists::history(&mut tx, &id, revision, op, &fields, by, at).await?;
    let version: i64 = sqlx::query_scalar("UPDATE skill_versions SET reason=? WHERE record_id=? AND revision=? RETURNING id")
        .bind(&p.reason)
        .bind(&id)
        .bind(revision)
        .fetch_one(&mut *tx)
        .await?;
    if p.remove {
        sqlx::query("DELETE FROM records WHERE id=?").bind(id).execute(&mut *tx).await?;
    }
    settings_guard::attributed(&mut tx, realm, SKILLS).await?;
    tx.commit().await?;
    Ok(version)
}

pub async fn restore(pool: &SqlitePool, realm: &str, by: &str, p: &SkillRestore) -> Result<i64> {
    let fields: String = sqlx::query_scalar(
        "SELECT h.fields FROM skill_versions v JOIN skill_versions current ON current.record_id=v.record_id
         JOIN record_history h ON h.record_id=v.record_id AND h.version=v.revision
         JOIN records r ON r.id=v.record_id WHERE r.realm=? AND r.collection='skills' AND v.id=? AND current.id=?",
    )
    .bind(realm)
    .bind(p.version)
    .bind(p.expected_version)
    .fetch_optional(pool)
    .await?
    .ok_or_else(|| bad_request("versions must belong to the same skill in this realm"))?;
    let proposal = SkillProposal {
        skill: serde_json::from_str(&fields)?,
        previous: None,
        reason: p.reason.clone(),
        expected_version: p.expected_version,
        remove: false,
    };
    apply(pool, realm, by, &proposal).await
}

pub(crate) async fn record(tx: &mut sqlx::SqliteConnection, session: &str, seq: u64, at: i64, r: &c6_proto::ToolResult) -> Result<()> {
    if r.is_error || !matches!(r.tool.as_str(), "Skill" | "load_skill" | "mcp__carbon6__load_skill" | "mcp__carbon6__Skill") {
        return Ok(());
    }
    let Some(heading) = r.output.lines().next().and_then(|s| s.strip_prefix("# Skill: ")) else { return Ok(()) };
    let (name, version) = heading
        .strip_suffix(')')
        .and_then(|s| s.rsplit_once(" (version "))
        .and_then(|(name, v)| Some((name, v.parse::<i64>().ok()?)))
        .unwrap_or((heading, 0));
    sqlx::query("INSERT OR IGNORE INTO skill_loads(session_id,seq,name,version,at) VALUES(?,?,?,?,?)")
        .bind(session)
        .bind(seq as i64)
        .bind(name)
        .bind(version)
        .bind(at)
        .execute(tx)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn versions_restore_and_load_tracking_are_realm_scoped_and_replay_safe() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = crate::store::Store::open(&dir.path().join("head.db")).await?;
        let pool = &store.pool;
        let mut proposal = SkillProposal {
            skill: serde_json::from_value(json!({"name":"review", "body":"Read the diff", "enabled":true}))?,
            reason: "Initial instructions".into(),
            expected_version: 0,
            previous: None,
            remove: false,
        };
        let first = apply(pool, "home", "you", &proposal).await?;
        let original = proposal.skill.clone();
        proposal.expected_version = first;
        proposal.previous = Some(original.clone());
        proposal.skill.body = "Read the diff and tests".into();
        let second = apply(pool, "home", "you", &proposal).await?;
        assert!(apply(pool, "home", "you", &proposal).await.is_err(), "stale edit rejected");
        let restore = SkillRestore { version: first, expected_version: second, reason: "Restore original".into() };
        assert!(self::restore(pool, "other", "you", &restore).await.is_err());
        let third = self::restore(pool, "home", "you", &restore).await?;
        assert!(third > second);
        assert!(self::restore(pool, "home", "you", &restore).await.is_err());
        let result = c6_proto::ToolResult {
            tool: "mcp__carbon6__load_skill".into(),
            output: format!("# Skill: review (version {third})\n\nRead the diff"),
            ..Default::default()
        };
        let at = c6_core::now_ms();
        let mut tx = pool.begin().await?;
        record(&mut tx, "session", 1, at, &result).await?;
        record(&mut tx, "session", 1, at, &result).await?;
        record(&mut tx, "session", 2, at, &c6_proto::ToolResult { is_error: true, ..result }).await?;
        tx.commit().await?;
        let listed = list(pool, "home").await?;
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0]["skill"], serde_json::to_value(original)?);
        assert_eq!(listed[0]["version"], third);
        assert_eq!(listed[0]["history"].as_array().unwrap().len(), 3);
        assert_eq!(listed[0]["uses_30d"], 1);
        assert!(list(pool, "other").await?.is_empty());
        Ok(())
    }
}
