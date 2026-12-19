//! Upgrade 117. Imports commit separately by source key; retirement and pending
//! drafts share one transaction. No sessions have started when this runs.
use super::*;
use crate::{notify, store::Store};

pub(crate) async fn migrate(store: &Store, notifier: &notify::Notifier) -> anyhow::Result<()> {
    let pending: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM settings WHERE key='upgrade.0117.rules' AND value='pending')")
        .fetch_one(&store.pool)
        .await?;
    if !pending {
        return Ok(());
    }
    let rows = sqlx::query("SELECT p.*, d.state AS decision_state FROM principles p LEFT JOIN decisions d ON d.id=p.card AND d.realm=p.realm ORDER BY p.realm,p.id,p.version DESC")
        .fetch_all(&store.pool).await?;
    let mut report = Vec::new();
    let mut drafts = Vec::new();
    let mut latest = std::collections::HashSet::new();
    for row in rows {
        let key = row.try_get::<&str, _>("id").unwrap_or("?");
        let result: anyhow::Result<()> = async {
            let realm: &str = row.try_get("realm")?;
            let id: &str = row.try_get("id")?;
            let version: i64 = row.try_get("version")?;
            let source = format!("principle:{id}:v{version}");
            let state: &str = row.try_get("state")?;
            let newest = state != "proposed" && latest.insert((realm.to_owned(), id.to_owned()));
            let proposed =
                state == "proposed" && matches!(row.try_get::<Option<&str>, _>("decision_state")?, None | Some("open" | "snoozed"));
            if !(state == "active" || state == "refined" && newest && row.try_get::<Option<&str>, _>("successor")?.is_none() || proposed) {
                report.push(format!("{realm}: skipped {source} ({state})"));
                return Ok(());
            }
            let rule: Value = serde_json::from_str(row.try_get("payload")?)?;
            let statement = rule["statement"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| anyhow::anyhow!("missing statement for {source}"))?;
            let target: &str = row.try_get("scope_ref")?;
            let scope = match row.try_get::<&str, _>("scope")? {
                "all_agents" => String::new(),
                "project" | "carbon6" => format!("project:{target}"),
                "session" => format!("session:{target}"),
                "work" => format!("work:{target}"),
                other => anyhow::bail!("unknown scope {other} for {source}"),
            };
            let name: String =
                statement.split_whitespace().collect::<Vec<_>>().join(" ").chars().filter(|c| !c.is_control()).take(60).collect();
            let name = if name.is_empty() { source.clone() } else { name };
            let description =
                format!("{} rule from decision #{}", rule["severity"].as_str().unwrap_or("advisory"), row.try_get::<i64, _>("card")?);
            let mut why = format!("{source}, proposed by {}", row.try_get::<String, _>("proposer")?);
            if let Some(by) = row.try_get::<Option<String>, _>("accepter")? {
                why.push_str(&format!(", accepted by {by}"));
            }
            for key in ["reason", "correction", "provenance", "note_id", "evidence_refs", "previous", "action"] {
                if !rule[key].is_null() && rule[key] != "" && rule[key] != json!([]) {
                    why.push_str(&format!("; {key}: {}", rule[key]));
                }
            }
            let mut apply =
                if rule["applicability"].is_null() { "Throughout this scope".to_owned() } else { rule["applicability"].to_string() };
            for key in ["examples", "questions"] {
                if rule[key].as_array().is_some_and(|a| !a.is_empty()) {
                    apply.push_str(&format!("; {key}: {}", rule[key]));
                }
            }
            // A statement beginning with Why: or Apply: is still the correction.
            let text = if statement.lines().map(str::trim).all(|s| s.is_empty() || s.starts_with("Why:") || s.starts_with("Apply:")) {
                format!("Rule: {statement}")
            } else {
                statement.to_owned()
            };
            if proposed {
                let note = api::Memory {
                    scope,
                    text: format!("{text}\nWhy: {why}\nApply: {apply}"),
                    details: api::MemoryDetails { kind: "feedback".into(), rule: true, name, description, ..Default::default() },
                    ..Default::default()
                };
                drafts.push((realm.to_owned(), source, note));
            } else {
                let note = import_rule(store, realm, &scope, &name, &description, &text, &why, &apply, &source).await?;
                report.push(format!("{realm}: {name} → {note}"));
            }
            Ok(())
        }
        .await;
        if let Err(error) = result {
            report.push(format!("skipped principle {key}: {error:#}"));
        }
    }
    let mut tx = store.pool.begin_with("BEGIN IMMEDIATE").await?;
    for (realm, source, note) in drafts {
        let id = uuid::Uuid::now_v7().simple().to_string();
        sqlx::query("INSERT INTO memory_proposals(id,realm,source,note,created_at) VALUES(?,?,?,?,?)")
            .bind(&id)
            .bind(&realm)
            .bind(source)
            .bind(serde_json::to_string(&note)?)
            .bind(now_ms())
            .execute(&mut *tx)
            .await?;
        report.push(format!("{realm}: {} → pending proposal {id}", note.details.name));
    }
    // ContractContent rejects unknown fields. Strip obsolete references from
    // all embedded revisions, retaining their versions and provenance.
    let projects: Vec<(String, String)> =
        sqlx::query_as("SELECT id,fields FROM records WHERE collection='projects' AND fields LIKE '%\"principles\"%'")
            .fetch_all(&mut *tx)
            .await?;
    for (id, raw) in projects {
        let mut fields: Value = match serde_json::from_str(&raw) {
            Ok(fields) => fields,
            Err(error) => {
                report.push(format!("skipped project {id}: {error}"));
                continue;
            }
        };
        if let Some(history) = fields["contract_history"].as_array_mut() {
            for contract in history {
                if let Some(content) = contract["content"].as_object_mut() {
                    content.remove("principles");
                }
            }
            sqlx::query("UPDATE records SET fields=? WHERE id=? AND collection='projects'")
                .bind(fields.to_string())
                .bind(id)
                .execute(&mut *tx)
                .await?;
        }
    }
    for statement in [
        "UPDATE decisions SET state='closed',snooze_until=NULL,note='Replaced by memory rules',updated_at=updated_at+1 WHERE state IN ('open','snoozed') AND (kind='principle_proposal' OR ref GLOB 'principle:*' OR ref GLOB 'principle-conflict:*' OR ref GLOB 'task:principle-scan:*')",
        "UPDATE sessions SET archived=1 WHERE id IN (SELECT session_id FROM principle_scan_sessions)",
        "DELETE FROM settings WHERE key='principles' OR key GLOB 'principles@*'",
        "DELETE FROM records WHERE collection='prompts' AND json_extract(fields,'$.name') IN ('principle.active_recall','principle.recall','principle.self_check','principle.conflict_check')",
        "UPDATE records SET fields=json_remove(json_set(fields,'$.archived_at',updated_at),'$.principle_id') WHERE collection='memory' AND json_extract(fields,'$.principle_id') IS NOT NULL",
        "DROP TABLE principle_receipts",
        "DROP TABLE principle_deliveries",
        "DELETE FROM obligations WHERE kind IN ('principle_recall','principle_scan')",
        "DROP TABLE principle_scan_findings",
        "DROP TABLE principle_scan_sessions",
        "DROP TABLE principle_scans",
        "DROP TABLE principle_review_baselines",
        "DROP TABLE principle_self_checks",
        "DROP TABLE principle_history",
        "DROP TABLE principles",
        "UPDATE settings SET value='done' WHERE key='upgrade.0117.rules'",
    ] {
        sqlx::query(statement).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    if !report.is_empty() {
        notifier.send(notify::Note {
            event: "notice",
            title: "Principles moved to memory".into(),
            priority: "normal",
            message: report.join("\n"),
            ..Default::default()
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn imports_latest_versions_and_pending_drafts_before_retirement() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("head.db")).await.unwrap();
        let pool = &store.pool;
        let notifier = notify::Notifier::default();
        for (card, (id, version, state, scope)) in [
            ("a", 1, "refined", "project"),
            ("a", 2, "active", "project"),
            ("b", 1, "refined", "session"),
            ("c", 1, "active", "all_agents"),
            ("d", 1, "retired", "work"),
            ("e", 1, "superseded", "project"),
            ("f", 1, "proposed", "work"),
            ("g", 1, "active", "carbon6"),
        ]
        .into_iter()
        .enumerate()
        {
            sqlx::query("INSERT INTO principles(realm,id,version,state,scope,scope_ref,payload,card,proposer) VALUES('home',?,?,?,?,'target',?,?,'you')")
                .bind(id).bind(version).bind(state).bind(scope)
                .bind(json!({"statement":format!("Follow {id} v{version}"),"reason":"previous incident","applicability":{"roles":["reviewer"]}}).to_string())
                .bind(card as i64).execute(pool).await.unwrap();
        }
        sqlx::query("INSERT INTO principles(realm,id,version,state,scope,scope_ref,payload,card,proposer) VALUES('home','bad',1,'active','all_agents','','{}',99,'you')")
            .execute(pool).await.unwrap();
        // Simulate a crash after one accepted import, before the final transaction.
        let first =
            import_rule(&store, "home", "project:target", "Edited", "Kept", "Edited", "Reason", "Always", "principle:a:v2").await.unwrap();
        migrate(&store, &notifier).await.unwrap();
        migrate(&store, &notifier).await.unwrap();
        let notes:Vec<(String,String,String)> = sqlx::query_as("SELECT r.id,json_extract(fields,'$.scope'),json_extract(fields,'$.text') FROM memory_imports i JOIN records r ON i.note_id=r.id ORDER BY i.provenance").fetch_all(pool).await.unwrap();
        assert_eq!(notes.len(), 4);
        assert_eq!(notes[0].0, first);
        assert!(notes[0].2.starts_with("Edited"));
        assert_eq!(notes[1].1, "session:target");
        assert!(notes[1].2.contains("previous incident") && notes[1].2.contains("reviewer"));
        assert_eq!(notes[2].1, "");
        assert_eq!(notes[3].1, "project:target");
        let drafts: Vec<String> =
            sqlx::query_scalar("SELECT json_extract(note,'$.scope') FROM memory_proposals").fetch_all(pool).await.unwrap();
        assert_eq!(drafts, ["work:target"]);
        let tables: i64 = sqlx::query_scalar("SELECT count(*) FROM sqlite_master WHERE type='table' AND name GLOB 'principle*'")
            .fetch_one(pool)
            .await
            .unwrap();
        assert_eq!(tables, 0);
        assert_eq!(notifier.sent_count(), 1);
        assert!(notifier.next_message().contains("skipped principle bad: missing statement"));
        assert_eq!(store.setting("upgrade.0117.rules").await.unwrap().as_deref(), Some("done"));
    }
}
