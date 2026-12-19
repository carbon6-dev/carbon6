//! One-time conversion. Skill writes commit independently, so use their immutable
//! provenance to resume a partially completed upgrade before retiring any data.
use anyhow::Result;
use c6_api::{SkillDef, SkillProposal};
use serde::Deserialize;
use serde_json::json;
use sqlx::{Row, SqliteConnection, SqlitePool};

#[derive(Deserialize)]
struct Definition {
    id: String,
    name: String,
    #[serde(alias = "prompt")]
    playbook: String,
    #[serde(default)]
    roles: Vec<Role>,
    #[serde(default, alias = "project_id")]
    project: Option<String>,
    trigger_id: Option<String>,
    template: Option<String>,
    cron: Option<String>,
    enabled: Option<bool>,
}

#[derive(Deserialize)]
struct Role {
    name: String,
    #[serde(default = "one")]
    count: u32,
    #[serde(default)]
    prompt: String,
}

fn one() -> u32 {
    1
}

async fn convert(pool: &SqlitePool, realm: &str, record: &str, kind: &str, def: &Definition) -> Result<String> {
    let reason = format!("Converted {kind} record {record}");
    if let Some(name) = sqlx::query_scalar::<_, String>(
        "SELECT json_extract(r.fields,'$.name') FROM skill_versions v JOIN records r ON r.id=v.record_id
         WHERE r.realm=? AND r.collection='skills' AND r.created_by='orchestration-upgrade' AND v.revision=1 AND v.reason=?",
    )
    .bind(realm)
    .bind(&reason)
    .fetch_optional(pool)
    .await?
    {
        return Ok(name);
    }
    let mut body = format!(
        "{}\n\n## Roles\n\nAs lead, use Task to start subagents with the prompts below. Counts are defaults, not limits.",
        def.playbook
    );
    for role in &def.roles {
        body.push_str(&format!("\n\n### {} (default count: {})\n\n{}", role.name, role.count, role.prompt));
    }
    let applies_to: Vec<_> = def.project.iter().filter(|id| !id.is_empty()).map(|id| format!("project:{id}")).collect();
    // Even the old starter has spaces; skill names are single tokens of <=80 bytes.
    let base = def.name.trim().replace(|c: char| !c.is_alphanumeric() && !"_-:.".contains(c), "-");
    let base = if base.is_empty() { "converted" } else { &base };
    let existing: Vec<SkillDef> =
        crate::skills::runtime(pool, realm).await?.into_iter().filter_map(|v| serde_json::from_value(v).ok()).collect();
    let mut skill = SkillDef {
        name: base[..base.floor_char_boundary(80)].to_owned(),
        body,
        description: format!("Follow the {kind} playbook for {}.", def.name.split_whitespace().collect::<Vec<_>>().join(" ")),
        applies_to,
        enabled: true,
    };
    let mut suffix = 1;
    while existing.iter().any(|s| s.name == skill.name && s.applies_to == skill.applies_to) {
        suffix += 1;
        let tail = format!("-{suffix}");
        skill.name = format!("{}{tail}", &base[..base.floor_char_boundary(80 - tail.len())]);
    }
    let proposal = SkillProposal { skill, expected_version: 0, previous: None, remove: false, reason };
    crate::skills::import(pool, realm, "orchestration-upgrade", &proposal).await?;
    Ok(proposal.skill.name)
}

// No process engine shipped. Only consume reserved system definitions, never a
// user's collection named processes. A start trigger needs an input-taking template.
async fn retarget(db: &mut SqliteConnection, realm: &str, def: &Definition, skill: &str) -> Result<Option<String>> {
    let old =
        sqlx::query("SELECT template,event,input,action_params FROM triggers WHERE realm=? AND id=? AND action IN ('start','process')")
            .bind(realm)
            .bind(&def.trigger_id)
            .fetch_optional(&mut *db)
            .await?;
    let Some(template) = def.template.as_deref().or_else(|| old.as_ref().map(|r| r.get("template"))) else { return Ok(None) };
    let accepts_input: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM records WHERE realm=? AND collection='templates' AND json_extract(fields,'$.name')=?
         AND instr(json_extract(fields,'$.prompt'),'{{input}}')>0
         AND (? IS NULL OR EXISTS(SELECT 1 FROM json_each(fields,'$.labels') WHERE value='project:'||?)))",
    )
    .bind(realm)
    .bind(template)
    .bind(&def.project)
    .bind(&def.project)
    .fetch_one(&mut *db)
    .await?;
    if !accepts_input {
        return Ok(None);
    }
    let prompt = format!("Load and follow the skill {skill}.");
    if let (Some(row), Some(id)) = (old.as_ref(), &def.trigger_id) {
        let params: serde_json::Value = serde_json::from_str(row.get("action_params"))?;
        let input = match params.get("input") {
            Some(serde_json::Value::String(s)) if s.starts_with("$.") => format!("{{{{{s}}}}}"),
            Some(serde_json::Value::String(s)) => s.clone(),
            Some(_) => return Ok(None),
            None if row.get::<&str, _>("event") == "schedule" => row.get::<String, _>("input"),
            None => "{{$}}".to_owned(),
        };
        sqlx::query(
            "UPDATE triggers SET template=?, action='start', action_params=json_set(action_params,'$.input',?) WHERE realm=? AND id=?",
        )
        .bind(template)
        .bind(format!("{prompt}\n\n{input}"))
        .bind(realm)
        .bind(id)
        .execute(db)
        .await?;
        return Ok(Some(id.clone()));
    }
    let Some(cron) = def.cron.as_deref().filter(|s| crate::cron::Schedule::parse(s).is_ok()) else { return Ok(None) };
    if def.trigger_id.is_some() {
        return Ok(None);
    }
    let id = uuid::Uuid::now_v7().to_string();
    sqlx::query("INSERT INTO triggers(id,realm,name,template,event,cron,input,enabled,created_at) VALUES(?,?,?,?,'schedule',?,?,?,?)")
        .bind(&id)
        .bind(realm)
        .bind(&def.name)
        .bind(template)
        .bind(cron)
        .bind(prompt)
        .bind(def.enabled.unwrap_or(true))
        .bind(c6_core::now_ms())
        .execute(db)
        .await?;
    Ok(Some(id))
}

pub(crate) async fn run(pool: &SqlitePool) -> Result<()> {
    if sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM settings WHERE key='orchestration_upgrade' AND value='true')")
        .fetch_one(pool)
        .await?
    {
        return Ok(());
    }
    let mut converted = Vec::new();
    let mut lines = Vec::new();
    let mut retired = Vec::new();
    for row in sqlx::query(
        "SELECT r.* FROM records r LEFT JOIN collections c ON c.realm=r.realm AND c.name=r.collection
         WHERE r.collection IN ('topologies','processes') AND coalesce(c.system,1)=1 ORDER BY r.realm,r.id",
    )
    .fetch_all(pool)
    .await?
    {
        let realm: String = row.get("realm");
        let record: String = row.get("id");
        let kind = if row.get::<&str, _>("collection") == "topologies" { "topology" } else { "process" };
        let result: Result<_> = async {
            let def: Definition = serde_json::from_str(row.try_get("fields")?)?;
            let skill = convert(pool, &realm, &record, kind, &def).await?;
            Ok((def, skill))
        }
        .await;
        match result {
            Ok((def, skill)) => converted.push((realm, kind, def, skill)),
            Err(error) => lines.push(format!("{realm}: skipped {kind} {record}: {error:#}")),
        }
        retired.push(record);
    }
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    for (realm, kind, def, skill) in converted {
        let mut line = format!("{realm}: {kind} {} ({}) → skill {skill}", def.name, def.id);
        if kind == "process" {
            match retarget(&mut tx, &realm, &def, &skill).await {
                Ok(Some(id)) => line.push_str(&format!(", trigger {id}")),
                Ok(None) => line.push_str(", trigger needs setup"),
                Err(error) => line.push_str(&format!(", skipped trigger {}: {error:#}", def.id)),
            }
        }
        lines.push(line);
    }
    for record in retired {
        sqlx::query("DELETE FROM record_history WHERE record_id=?").bind(&record).execute(&mut *tx).await?;
        sqlx::query("DELETE FROM records WHERE id=?").bind(record).execute(&mut *tx).await?;
    }
    sqlx::query("DELETE FROM collections WHERE name IN ('topologies','processes') AND system=1").execute(&mut *tx).await?;
    // Otherwise a customized built-in is picked up as a user-defined watcher.
    sqlx::query(
        "UPDATE settings SET value=(SELECT json_group_array(json(w.value)) FROM json_each(settings.value) w
         WHERE json_extract(w.value,'$.name') IS NOT 'throughput') WHERE key='watchers' AND json_type(value)='array'",
    )
    .execute(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM settings WHERE key LIKE 'throughput.settings.generation:%'").execute(&mut *tx).await?;
    sqlx::query("DELETE FROM records WHERE collection='prompts' AND json_extract(fields,'$.name') LIKE 'topology.%'")
        .execute(&mut *tx)
        .await?;
    for row in
        sqlx::query("DELETE FROM decisions WHERE source LIKE 'topology-throughput%' AND state IN ('open','snoozed') RETURNING id,title")
            .fetch_all(&mut *tx)
            .await?
    {
        lines.push(format!("Dropped throughput proposal #{}: {}", row.get::<i64, _>("id"), row.get::<&str, _>("title")));
    }
    for (table, predicate) in
        [("records", "collection='projects'"), ("record_history", "record_id IN (SELECT id FROM records WHERE collection='projects')")]
    {
        // Table and predicate are literals from the fixed list above, not data.
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE {table} SET fields=json_set(fields,'$.contract_history',
            (SELECT json_group_array(json_remove(value,'$.content.default_topology')) FROM json_each(fields,'$.contract_history')))
            WHERE {predicate} AND fields LIKE '%default_topology%' AND json_valid(fields) AND json_type(fields,'$.contract_history')='array'
            AND NOT EXISTS (SELECT 1 FROM json_each(fields,'$.contract_history') WHERE type!='object')"
        )))
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query("UPDATE decisions SET context=json_remove(context,'$.contract_change.contract.default_topology') WHERE json_type(context,'$.contract_change.contract.default_topology') IS NOT NULL").execute(&mut *tx).await?;
    if sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='project_capability_runs')")
        .fetch_one(&mut *tx)
        .await?
    {
        sqlx::query("UPDATE project_capability_runs SET contract=json_remove(contract,'$.content.default_topology') WHERE contract LIKE '%default_topology%'").execute(&mut *tx).await?;
    }
    for table in ["topology_batches", "topology_cycles", "session_topology_pins"] {
        let n: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT count(*) FROM {table}"))).fetch_one(&mut *tx).await?;
        if n > 0 {
            lines.push(format!("Dropped {n} {table} rows"));
        }
        sqlx::query(sqlx::AssertSqlSafe(format!("DROP TABLE {table}"))).execute(&mut *tx).await?;
    }
    sqlx::query("ALTER TABLE sessions DROP COLUMN topology_models").execute(&mut *tx).await?;
    if !lines.is_empty() {
        sqlx::query("INSERT INTO settings(key,value) VALUES('orchestration_upgrade_notice',?)")
            .bind(json!(lines.join("\n")).to_string())
            .execute(&mut *tx)
            .await?;
    }
    sqlx::query("INSERT OR REPLACE INTO settings(key,value) VALUES('orchestration_upgrade','true')").execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(())
}

pub(crate) async fn notify(st: &crate::HeadState) -> Result<()> {
    if let Some(message) =
        sqlx::query_scalar::<_, String>("DELETE FROM settings WHERE key='orchestration_upgrade_notice' RETURNING json_extract(value,'$')")
            .fetch_optional(st.store.pool())
            .await?
    {
        st.notifier.send(crate::notify::Note {
            event: "notice",
            title: "Orchestration upgraded to skills".into(),
            message,
            priority: "normal",
            ..Default::default()
        });
    }
    Ok(())
}

#[cfg(test)]
#[tokio::test]
async fn resumes_conversion_and_retires_sources_once() -> Result<()> {
    let pool = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1).connect("sqlite::memory:").await?;
    crate::store::MIGRATOR.run(&pool).await?;
    for (id, collection, fields) in [
        (
            "a",
            "topologies",
            json!({"id":"review","name":"Review work","playbook":"Check the diff.","roles":[{"name":"reader","count":2,"prompt":"Find defects."}]}),
        ),
        (
            "b",
            "processes",
            json!({"id":"daily","name":"triage","playbook":"Check failures.","project":"p","template":"daily","trigger_id":"schedule"}),
        ),
        ("t", "templates", json!({"name":"daily","labels":["project:p"],"prompt":"{{input}}"})),
        ("p", "projects", json!({"contract_history":[{"content":{"default_topology":"review","lines":[]}}]})),
        ("z", "topologies", json!({})),
    ] {
        sqlx::query("INSERT INTO records(id,realm,collection,fields,created_by,updated_by,created_at,updated_at) VALUES(?,'home',?,?,'you','you',1,1)")
            .bind(id).bind(collection).bind(fields.to_string()).execute(&pool).await?;
    }
    sqlx::query("INSERT INTO triggers(id,name,realm,event,cron,template,created_at) VALUES('schedule','daily','home','schedule','0 9 * * *','daily',1)").execute(&pool).await?;
    run(&pool).await?;
    run(&pool).await?;
    let notice: String = sqlx::query_scalar("SELECT value FROM settings WHERE key='orchestration_upgrade_notice'").fetch_one(&pool).await?;
    assert!(notice.contains("skipped topology z:"));
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT value FROM settings WHERE key='orchestration_upgrade'").fetch_one(&pool).await?,
        "true"
    );
    let skills = crate::skills::runtime(&pool, "home").await?;
    assert_eq!(skills.len(), 2);
    assert_eq!(skills[0]["name"], "Review-work");
    let body = skills[0]["body"].as_str().unwrap();
    for part in ["Check the diff.", "## Roles", "reader", "default count: 2", "Find defects."] {
        assert!(body.contains(part));
    }
    assert_eq!(skills[1]["applies_to"], json!(["project:p"]));
    let input: String =
        sqlx::query_scalar("SELECT json_extract(action_params,'$.input') FROM triggers WHERE id='schedule'").fetch_one(&pool).await?;
    assert!(input.contains("follow the skill triage"));
    let project: String = sqlx::query_scalar("SELECT fields FROM records WHERE id='p'").fetch_one(&pool).await?;
    assert_eq!(serde_json::from_str::<serde_json::Value>(&project)?, json!({"contract_history":[{"content":{"lines":[]}}]}));
    assert_eq!(sqlx::query_scalar::<_, i64>("SELECT count(*) FROM sqlite_master WHERE name='topology_batches'").fetch_one(&pool).await?, 0);
    Ok(())
}
