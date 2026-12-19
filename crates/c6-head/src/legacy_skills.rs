//! One-time upgrade. The normal writers commit individually, so every source
//! has a stable import key. Retire sources after processing all convertible items.
use crate::{lists, memory, notify, skills, store::Store};
use anyhow::{Context, Result};
use c6_api::{Memory, MemoryDetails, SkillDef, SkillProposal};
use serde_json::Value;
use std::fmt::Write;

pub(crate) async fn migrate(store: &Store, notifier: &notify::Notifier) -> Result<()> {
    if store.setting("legacy_skills_v1").await?.as_deref() == Some("done") {
        return Ok(());
    }
    let pool = &store.pool;
    let mut report = Vec::new();
    let existing: Vec<(String, String)> = sqlx::query_as("SELECT id,fields FROM records WHERE collection='skills'").fetch_all(pool).await?;
    for (id, raw) in existing {
        if let Err(error) = serde_json::from_str::<SkillDef>(&raw) {
            report.push(format!("skipped skill {id}: {error}"));
        }
    }
    let rows: Vec<(String, String, String)> = sqlx::query_as("SELECT realm,id,fields FROM records WHERE collection='projects' AND CASE WHEN json_valid(fields) THEN json_type(fields,'$.contract_history') IS NOT NULL ELSE 1 END ORDER BY id")
        .fetch_all(pool).await?;
    let mut converted = Vec::new();
    for (realm, id, raw) in rows {
        let result: Result<Value> = async {
            let fields = serde_json::from_str(&raw)?;
            project(store, &realm, &id, &fields, &mut report).await?;
            Ok(fields)
        }
        .await;
        match result {
            Ok(fields) => converted.push((id, raw, fields)),
            Err(error) => report.push(format!("skipped project {id}: {error:#}")),
        }
    }
    // The watcher wrote one finding per appended entry. Keep the documents
    // as ordinary notes; never parse or discard edits the user made to them.
    let entries: Vec<(i64, String, String, Option<String>)> = sqlx::query_as(
        "SELECT f.id,f.realm,f.text,s.key FROM watcher_findings f LEFT JOIN watcher_state s
         ON s.watcher='consistency' AND s.realm=f.realm AND s.key LIKE 'ledger:%' AND f.ref='doc:'||s.memory
         WHERE f.kind='ledger' AND f.watcher='consistency' ORDER BY f.id",
    )
    .fetch_all(pool)
    .await?;
    for (id, realm, entry, key) in entries {
        let Some(target) = key.as_deref().and_then(|k| k.strip_prefix("ledger:")) else {
            report.push(format!("{realm}: ledger entry {id} needs manual assignment (missing document mapping)"));
            continue;
        };
        let scope = if target == realm { String::new() } else { format!("project:{target}") };
        match decision(store, &realm, &scope, &format!("ledger:{id}"), &entry, false).await {
            Ok(()) => report.push(format!("{realm}/{target}: ledger entry {id} → memory")),
            Err(error) => report.push(format!("skipped ledger {id}: {error:#}")),
        }
    }
    let workflows: Vec<(String, String, String)> =
        sqlx::query_as("SELECT realm,id,fields FROM records WHERE collection='workflows' ORDER BY id").fetch_all(pool).await?;
    let mut disable = Vec::new();
    let mut retarget = Vec::new();
    for (realm, id, raw) in workflows {
        let result: Result<()> = async {
        let w: Value = serde_json::from_str(&raw)?;
        let name = w["name"].as_str().context("missing workflow name")?;
        let def = SkillDef {
            name: name.into(),
            description: text(&w["description"]).into(),
            body: workflow(&w),
            enabled: w["enabled"] != false,
            applies_to: vec![],
        };
        let imported = skill(store, &realm, &format!("workflow:{id}"), def).await?;
        report.push(format!("{realm}: workflow {name} → {imported}"));
        // Start actions require a template, not a session prompt. A real
        // template always won the old name lookup, including app templates.
        let template = items(&w["steps"]).map(|s| text(&s["template"]).trim()).find(|s| !s.is_empty());
        let triggers: Vec<(String, String, String, String)> =
            sqlx::query_as("SELECT id,name,realm,CAST(coalesce(json_extract(action_params,'$.input'),input) AS TEXT)
                FROM triggers WHERE action='start' AND template=?1 AND (realm=?2 OR (?2='root' AND NOT EXISTS (
                    SELECT 1 FROM records r WHERE r.realm=triggers.realm AND r.collection='workflows' AND json_valid(r.fields) AND json_extract(r.fields,'$.name')=?1)))")
                .bind(name)
                .bind(&realm)
                .fetch_all(pool)
                .await?;
        for (tid, title, target, original) in triggers {
            if lists::effective(pool, "templates", &target).await?.iter().any(|t| t["name"] == name) {
                continue;
            }
            if let Some(template) = template {
                let mut input = format!("Follow the skill {imported}.");
                if !original.is_empty() {
                    input.push('\n');
                    input.push_str(&original);
                }
                retarget.push((tid, template.to_owned(), input));
            } else {
                report.push(format!("{target}: disabled trigger {title}; choose a template that follows the skill for {name}"));
                disable.push(tid);
            }
        }
        Ok(())
        }.await;
        if let Err(error) = result {
            report.push(format!("skipped workflow {id}: {error:#}"));
        }
    }
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    for (tid, template, input) in retarget {
        sqlx::query("UPDATE triggers SET template=?, action='start', action_params=json_set(action_params,'$.input',?) WHERE id=?")
            .bind(template)
            .bind(input)
            .bind(tid)
            .execute(&mut *tx)
            .await?;
    }
    for tid in disable {
        sqlx::query("UPDATE triggers SET enabled=0 WHERE id=?").bind(tid).execute(&mut *tx).await?;
    }
    let now = c6_core::now_ms();
    sqlx::query(
        "UPDATE trigger_runs SET outcome='stopped',finished_at=? WHERE finished_at IS NULL AND run_id IN (SELECT id FROM workflow_runs)",
    )
    .bind(now)
    .execute(&mut *tx)
    .await?;
    sqlx::query("UPDATE decisions SET state='withdrawn',note='Retired during skill migration',updated_at=? WHERE state IN ('open','snoozed') AND (ref LIKE 'workflow:%' OR ref LIKE 'line:%' OR ref LIKE 'contract:%')")
        .bind(now).execute(&mut *tx).await?;
    for (id, raw, mut fields) in converted {
        let Some(object) = fields.as_object_mut() else { continue };
        object.remove("contract_history");
        let revision: i64 = sqlx::query_scalar(
            "UPDATE records SET fields=?,version=version+1,updated_at=?,updated_by='upgrade' WHERE id=? AND fields=? RETURNING version",
        )
        .bind(fields.to_string())
        .bind(now)
        .bind(&id)
        .bind(raw)
        .fetch_one(&mut *tx)
        .await?;
        lists::history(&mut tx, &id, revision, "update", &fields, "upgrade", now).await?;
    }
    for table in ["line_runs", "project_capability_runs", "workflow_runs"] {
        // Identifiers come only from this fixed migration-owned table list.
        let count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT count(*) FROM {table}"))).fetch_one(&mut *tx).await?;
        if count != 0 {
            report.push(format!("{count} {table} execution records not migrated"));
        }
        sqlx::query(sqlx::AssertSqlSafe(format!("DROP TABLE {table}"))).execute(&mut *tx).await?;
    }
    for statement in [
        "DELETE FROM records WHERE collection='workflows' OR (collection='prompts' AND json_extract(fields,'$.name') IN ('project.capability','project.capability_runner','project.capability_caller_context','watch.consistency'))",
        "DELETE FROM collections WHERE name='workflows' AND system=1",
        "DELETE FROM settings WHERE key IN ('capability_dedupe_seconds','workflows')",
        "UPDATE settings SET value='done' WHERE key='legacy_skills_v1'",
    ] {
        sqlx::query(statement).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    if !report.is_empty() {
        notifier.send(notify::Note {
            event: "notice",
            title: "Converted project guidance and workflows".into(),
            message: report.join("\n"),
            priority: "normal",
            ..Default::default()
        });
    }
    Ok(())
}

fn items(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

#[cfg(test)]
#[tokio::test]
async fn conversion_can_resume_after_partial_import() -> Result<()> {
    use serde_json::json;
    let dir = tempfile::tempdir()?;
    let store = Store::open(&dir.path().join("head.db")).await?;
    let notifier = notify::Notifier::default();
    let fields = json!({"title":"Widget","contract_history":[{"content":{
        "lines":[{"value":{"name":"test","stages":[{"name":"Build","exit_gate":[{"kind":"command_passed","name":"check"}]},{"name":"Ship","exit_gate":[{"kind":"approved_by_user"}]}]}}],
        "capabilities":[{"value":{"name":"review","description":"Review changes","location":{"kind":"template","name":"reader"}}}],
        "decisions":[{"value":"Use SQLite"},{"value":"[binding] Never deploy without consent"}]
    }}]});
    for (id, collection, data) in [
        ("p", "projects", fields.clone()),
        ("bad", "workflows", json!({})),
        (
            "w",
            "workflows",
            json!({"name":"release","steps":[{"kind":"approve"},{"kind":"run","template":"builder"},{"kind":"run","template":"publisher"}]}),
        ),
        ("x", "workflows", json!({"name":"alerts","steps":[{"kind":"notify","message":"done"}]})),
    ] {
        sqlx::query("INSERT INTO records(id,realm,collection,fields,created_by,updated_by,created_at,updated_at) VALUES(?,'home',?,?,'you','you',0,0)")
                .bind(id).bind(collection).bind(data.to_string()).execute(&store.pool).await?;
    }
    sqlx::query(
        "INSERT INTO triggers(id,name,realm,event,template,input,created_at) VALUES
            ('a','Ship','home','schedule','release','stable',0), ('b','Tell','home','schedule','alerts','',0)",
    )
    .execute(&store.pool)
    .await?;
    project(&store, "home", "p", &fields, &mut Vec::new()).await?;
    migrate(&store, &notifier).await?;
    migrate(&store, &notifier).await?;
    let skills = skills::runtime(&store.pool, "home").await?;
    let triggers: Vec<(String, bool, Option<String>)> =
        sqlx::query_as("SELECT template,enabled,json_extract(action_params,'$.input') FROM triggers WHERE id IN ('a','b') ORDER BY id")
            .fetch_all(&store.pool)
            .await?;
    assert_eq!(triggers, vec![("builder".into(), true, Some("Follow the skill release.\nstable".into())), ("alerts".into(), false, None)]);
    assert_eq!(skills.len(), 4);
    assert_eq!(skills[0]["name"], "Widget pipeline");
    assert_eq!(skills[0]["applies_to"], json!(["project:p"]));
    let body = text(&skills[0]["body"]);
    assert!(body.find("Build").unwrap() < body.find("Ship").unwrap());
    assert_eq!(body.matches("- [ ]").count(), 2);
    assert!(text(&skills[1]["body"]).contains("Task on template reader"));
    assert!(text(&skills[2]["body"]).contains("explicit approval"));
    let notes: Vec<String> =
        sqlx::query_scalar("SELECT fields FROM records WHERE collection='memory' AND json_extract(fields,'$.scope')='project:p'")
            .fetch_all(&store.pool)
            .await?;
    assert_eq!(notes.len(), 2);
    assert!(notes.iter().any(|s| s.contains("Use SQLite")));
    assert!(notes.iter().any(|s| s.contains("Never deploy") && s.contains("\"rule\":true")));
    assert_eq!(notifier.sent_count(), 1);
    assert!(notifier.next_message().contains("skipped workflow bad: missing workflow name"));
    assert_eq!(store.setting("legacy_skills_v1").await?.as_deref(), Some("done"));
    Ok(())
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

fn pipeline(line: &Value, policy: &Value) -> String {
    let mut body = format!("Follow the {} pipeline in order. Complete each checklist before proceeding.\n", text(&line["name"]));
    for (i, stage) in items(&line["stages"]).enumerate() {
        let _ = writeln!(body, "\n{}. {} — role: {}", i + 1, text(&stage["name"]), stage["role"]);
        for gate in items(&stage["exit_gate"]) {
            let condition = match text(&gate["kind"]) {
                "command_passed" => {
                    let name = text(&gate["name"]);
                    let command = items(&policy["validation"]).find(|v| v["value"]["name"] == name);
                    match command {
                        Some(v) => format!("{name} passed: {}", v["value"]),
                        None => format!("Command {name} passed"),
                    }
                }
                "ci_green" => format!("CI is green ({})", text(&gate["capability"])),
                "approved_by_user" => "The user approved this stage".into(),
                "review_clean" => "Review is clean".into(),
                _ => gate.to_string(),
            };
            let _ = writeln!(body, "   - [ ] {condition}");
        }
    }
    for rule in items(&line["failure_rules"]) {
        let _ = writeln!(body, "Failure classification: {rule}");
    }
    body
}

fn workflow(w: &Value) -> String {
    let mut body = String::from(
        "Follow these steps in order. Substitute {{input}} and prior {{steps.id.output}}. Skip steps whose conditions are false. Stop on failure unless continue_on_failure is true.\n",
    );
    for (i, step) in items(&w["steps"]).enumerate() {
        let action = match text(&step["kind"]) {
            "run" => "Run with Task on the specified template and wait for its output",
            "approve" => "Ask the user and wait for explicit approval before continuing",
            "notify" => "Notify the user",
            _ => "Check this step with the user",
        };
        let _ = writeln!(body, "{}. {action}: {step}", i + 1);
    }
    body
}

async fn skill(store: &Store, realm: &str, source: &str, mut skill: SkillDef) -> Result<String> {
    let by = format!("upgrade:legacy:{source}");
    let existing = sqlx::query_as::<_, (String, String)>("SELECT created_by,fields FROM records WHERE realm=? AND collection='skills'")
        .bind(realm)
        .fetch_all(&store.pool)
        .await?;
    let mut taken = Vec::new();
    for (author, raw) in existing {
        let Ok(other) = serde_json::from_str::<SkillDef>(&raw) else { continue };
        if author == by {
            return Ok(other.name);
        }
        if other.applies_to == skill.applies_to {
            taken.push(other.name);
        }
    }
    let mut base: String = skill.name.trim().chars().map(|c| if c.is_alphanumeric() || " _-:.".contains(c) { c } else { '-' }).collect();
    if base.is_empty() {
        base.push_str("Imported skill");
    }
    let mut i = 1;
    loop {
        let suffix = if i == 1 { String::new() } else { format!("-{i}") };
        let mut name = base.clone();
        while name.len() + suffix.len() > 80 {
            name.pop();
        }
        skill.name = format!("{}{suffix}", name.trim_end());
        if !taken.contains(&skill.name) {
            break;
        }
        i += 1;
    }
    let p = SkillProposal { skill, expected_version: 0, previous: None, remove: false, reason: format!("Imported from {source}") };
    skills::import(&store.pool, realm, &by, &p).await?;
    Ok(p.skill.name)
}

async fn decision(store: &Store, realm: &str, scope: &str, source: &str, entry: &str, binding: bool) -> Result<()> {
    if binding || entry.to_ascii_lowercase().starts_with("[binding]") || entry.to_ascii_lowercase().starts_with("binding:") {
        memory::import_rule(
            store,
            realm,
            scope,
            "Binding decision",
            entry,
            entry,
            "Accepted project decision",
            "Follow this decision in scope",
            source,
        )
        .await?;
    } else {
        let note = Memory {
            id: uuid::Uuid::now_v7().simple().to_string(),
            scope: scope.into(),
            text: entry.into(),
            details: MemoryDetails {
                kind: "project".into(),
                name: "Project decision".into(),
                description: entry.chars().take(150).collect(),
                ..Default::default()
            },
            ..Default::default()
        };
        memory::import_note(store, realm, note, source).await?;
    }
    Ok(())
}

async fn project(store: &Store, realm: &str, id: &str, fields: &Value, report: &mut Vec<String>) -> Result<()> {
    anyhow::ensure!(fields["contract_history"].is_array(), "invalid contract history");
    let Some(current) = items(&fields["contract_history"]).last() else { return Ok(()) };
    let c = &current["content"];
    let scope = format!("project:{id}");
    let title = fields["title"].as_str().unwrap_or(id);
    let scoped = |name, description, body| SkillDef { name, description, body, enabled: true, applies_to: vec![scope.clone()] };
    for (i, item) in items(&c["lines"]).enumerate() {
        let line = &item["value"];
        let def = scoped(
            format!("{title} pipeline"),
            format!("When running {} for {title}", text(&line["name"])),
            pipeline(line, &c["build_policy"]),
        );
        match skill(store, realm, &format!("{id}:line:{i}"), def).await {
            Ok(name) => report.push(format!("{realm}/{title}: pipeline → {name}")),
            Err(error) => report.push(format!("skipped line {id}:{i}: {error:#}")),
        }
    }
    for (i, item) in items(&c["capabilities"]).enumerate() {
        let cap = &item["value"];
        let location = &cap["location"];
        let hint = match text(&location["kind"]) {
            "template" => format!("Run it with Task on template {}.", text(&location["name"])),
            _ => format!("Use worker {} in {}.", text(&location["worker"]), text(&location["folder"])),
        };
        let mut when = text(&cap["description"]).to_owned();
        for phrase in items(&cap["trigger_phrases"]).chain(items(&cap["command_patterns"])) {
            let _ = write!(when, " / {}", text(phrase));
        }
        let body = format!(
            "{}\n{}\n{hint}\nInputs: {}\nExpected result: {}",
            text(&cap["description"]),
            text(&cap["procedure"]),
            cap["inputs"],
            cap["result_schema"]
        );
        let def = scoped(text(&cap["name"]).into(), when, body);
        match skill(store, realm, &format!("{id}:capability:{i}"), def).await {
            Ok(name) => report.push(format!("{realm}/{title}: capability → {name}")),
            Err(error) => report.push(format!("skipped capability {id}:{i}: {error:#}")),
        }
    }
    let mut count = 0;
    for (i, item) in items(&c["decisions"]).enumerate() {
        let value = &item["value"];
        let Some(entry) = value.as_str().or_else(|| value["text"].as_str()) else {
            report.push(format!("skipped decision {id}:{i}: missing decision text"));
            continue;
        };
        match decision(store, realm, &scope, &format!("contract:{id}:{i}"), entry, item["binding"] == true || value["binding"] == true)
            .await
        {
            Ok(()) => count += 1,
            Err(error) => report.push(format!("skipped decision {id}:{i}: {error:#}")),
        }
    }
    if count > 0 {
        report.push(format!("{realm}/{title}: {count} decisions → memory"));
    }
    for key in ["principles", "default_topology", "integration", "architecture_rules", "build_policy"] {
        if items(&c[key]).next().is_some()
            || c[key].is_string()
            || c[key].as_object().is_some_and(|o| o.values().any(|v| items(v).next().is_some()))
        {
            report.push(format!("{realm}/{title}: {key} not migrated as policy"));
        }
    }
    Ok(())
}
