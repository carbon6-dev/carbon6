//! Durable head state (SQLite via sqlx).

use std::path::Path;
use std::str::FromStr;

use c6_core::WorkerId;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions};
use sqlx::{FromRow, Row};

/// Default session lists show conversations, not their side chats or Task agents.
macro_rules! user_session_sql {
    () => {
        "parent_id IS NULL"
    };
}
pub(crate) use user_session_sql;

/// Walk a conversation tree without crossing a corrupt legacy realm link.
// Unary + keeps realm equality but excludes sessions_realm from index selection.
macro_rules! same_realm_tree_sql {
    () => {
        "WITH RECURSIVE tree(id, realm) AS (SELECT id, realm FROM sessions WHERE id = ? \
             UNION SELECT s.id, s.realm FROM sessions s JOIN tree ON s.parent_id = tree.id AND +s.realm = tree.realm) "
    };
}

/// Both single-session routing and batched recovery use the same move gate.
macro_rules! without_active_session_move {
    () => {
        "NOT EXISTS(SELECT 1 FROM session_moves m WHERE m.session_id = s.id AND m.state NOT IN ('done', 'failed'))"
    };
}

#[derive(Clone)]
pub struct Store {
    pub(crate) pool: SqlitePool,
    pub(crate) incognito: crate::incognito::Live,
    pub(crate) auth_cache: std::sync::Arc<crate::brief_cache::BriefCache<crate::auth::CachedAuth>>,
    pub(crate) realm_cache: std::sync::Arc<crate::brief_cache::BriefCache<bool>>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct InputOrigin {
    pub human: bool,
    pub task_card: i32,
}

#[derive(Clone, Debug, FromRow)]
pub struct WorkerRow {
    pub id: String,
    pub name: String,
    pub hostname: String,
    pub os: String,
    pub arch: String,
    pub version: Option<String>,
    pub cert_serial: String,
    pub enrolled_at: i64,
    pub last_seen: Option<i64>,
    pub revoked_at: Option<i64>,
    /// "worker" or "memex"; empty until it first attaches.
    pub role: String,
    /// The realms it is available to (JSON array; empty: all).
    pub realms: String,
    /// Your labels for it (JSON array).
    pub labels: String,
}

impl WorkerRow {
    pub fn worker_id(&self) -> Option<WorkerId> {
        self.id.parse().ok()
    }
}

pub struct NewWorker<'a> {
    pub id: WorkerId,
    pub name: &'a str,
    pub hostname: &'a str,
    pub os: &'a str,
    pub arch: &'a str,
    pub version: &'a str,
    pub cert_serial: &'a str,
}

tokio::task_local! {
    /// The realm a Settings request is for (`?realm=`): its lists are read
    /// and written there instead of where each list lives by default.
    pub static SETTINGS_REALM: String;
}

/// The head database's migrations.
pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations");

/// What upgrades of the head database check, and which migrations may
/// remove rows (docs/os.md §13).
pub const UPGRADES: c6_core::upgrade::Plan = c6_core::upgrade::Plan {
    checks: &[
        c6_core::upgrade::Check {
            version: 45,
            name: "every secret keeps its name and value",
            before: "SELECT count(*) || ':' || coalesce(group_concat(name || '=' || hex(value), '|'), '') \
                     FROM (SELECT * FROM before.secrets ORDER BY name)",
            after: "SELECT count(*) || ':' || coalesce(group_concat(name || '=' || hex(value), '|'), '') \
                    FROM (SELECT * FROM secrets ORDER BY name)",
        },
        c6_core::upgrade::Check {
            version: 42,
            name: "every install keeps its id, package, version, realm and state, named after its package",
            before: "SELECT count(*) || ':' || coalesce(group_concat(id || '=' || package || '@' || version || ' in ' || realm || ' ' || state, '|'), '') \
                     FROM (SELECT * FROM before.installs ORDER BY id)",
            after: "SELECT count(*) || ':' || coalesce(group_concat(id || '=' || package || '@' || version || ' in ' || realm || ' ' || state, '|'), '') \
                    FROM (SELECT * FROM installs WHERE name = package ORDER BY id)",
        },
        c6_core::upgrade::Check {
            version: 42,
            name: "the collections installed apps brought are theirs",
            before: "SELECT count(*) FROM before.collections c WHERE c.system = 0 AND EXISTS (SELECT 1 FROM before.installs i \
                     WHERE i.realm = c.realm AND i.state = 'installed' AND EXISTS (SELECT 1 FROM json_each(json_extract(i.installed, '$.contents.collections')) x \
                     WHERE json_extract(x.value, '$.name') = c.name))",
            after: "SELECT count(*) FROM collections WHERE owner != ''",
        },
        c6_core::upgrade::Check {
            version: 28,
            name: "every session has a realm",
            before: "SELECT count(*) FROM before.sessions",
            after: "SELECT count(*) FROM sessions WHERE realm IN ('home', 'root')",
        },
        c6_core::upgrade::Check {
            version: 28,
            name: "the assistant's conversations are in root",
            before: "SELECT count(*) FROM before.sessions WHERE worker_id IN (SELECT id FROM before.workers WHERE role = 'head')",
            after: "SELECT count(*) FROM sessions WHERE realm = 'root'",
        },
        c6_core::upgrade::Check {
            version: 28,
            name: "memory notes, action items, automations and secrets are in home",
            before: "SELECT (SELECT count(*) FROM before.memories) + (SELECT count(*) FROM before.todos) + (SELECT count(*) FROM before.automations) + (SELECT count(*) FROM before.secrets)",
            after: "SELECT (SELECT count(*) FROM memories WHERE realm = 'home') + (SELECT count(*) FROM todos WHERE realm = 'home') + (SELECT count(*) FROM automations WHERE realm = 'home') + (SELECT count(*) FROM secrets WHERE realm = 'home')",
        },
        c6_core::upgrade::Check {
            version: 28,
            name: "usage totals are unchanged",
            before: "SELECT coalesce(sum(input + output + cache_read + cache_write), 0) FROM before.usage",
            after: "SELECT coalesce(sum(input + output + cache_read + cache_write), 0) FROM usage",
        },
        c6_core::upgrade::Check {
            version: 28,
            name: "API tokens still reach every realm",
            before: "SELECT count(*) FROM before.api_tokens",
            after: "SELECT count(*) FROM api_tokens WHERE realm IS NULL",
        },
        c6_core::upgrade::Check {
            version: 30,
            name: "every entry of every settings list is a record",
            before: "SELECT coalesce(sum((SELECT count(*) FROM json_each(s.value) j WHERE j.type = 'object')), 0) FROM before.settings s \
                     WHERE s.key IN ('skills', 'agents', 'commands', 'hooks', 'mcp_servers', 'templates', 'workflows', 'policies', 'routes', \
                     'prices', 'budgets', 'channels', 'hosts', 'memex_folders', 'memex_scopes') AND json_valid(s.value) AND json_type(s.value) = 'array'",
            after: "SELECT count(*) FROM records WHERE created_by = 'upgrade'",
        },
        c6_core::upgrade::Check {
            version: 30,
            name: "each list's entries are unchanged and in order",
            before: "SELECT coalesce(group_concat(v, '|'), '') FROM (SELECT s.key || ':' || j.key || ':' || j.value AS v FROM before.settings s, json_each(s.value) j \
                     WHERE s.key IN ('skills', 'agents', 'commands', 'hooks', 'mcp_servers', 'templates', 'workflows', 'policies', 'routes', \
                     'prices', 'budgets', 'channels', 'hosts', 'memex_folders', 'memex_scopes') AND json_valid(s.value) AND json_type(s.value) = 'array' \
                     AND j.type = 'object' ORDER BY s.key, j.key)",
            after: "SELECT coalesce(group_concat(v, '|'), '') FROM (SELECT collection || ':' || position || ':' || fields AS v FROM records \
                    WHERE created_by = 'upgrade' ORDER BY collection, position)",
        },
        c6_core::upgrade::Check {
            version: 30,
            name: "every memory note is a record, unchanged",
            before: "SELECT count(*) || ':' || coalesce(group_concat(id || '=' || scope || '/' || text, '|'), '') FROM (SELECT * FROM before.memories ORDER BY id)",
            after: "SELECT count(*) || ':' || coalesce(group_concat(id || '=' || json_extract(fields, '$.scope') || '/' || json_extract(fields, '$.text'), '|'), '') \
                    FROM (SELECT * FROM records WHERE collection = 'memory' ORDER BY id)",
        },
        c6_core::upgrade::Check {
            version: 31,
            name: "every action item is a decision with its id, title and context",
            before: "SELECT count(*) || ':' || coalesce(group_concat(id || '=' || title || '/' || context, '|'), '') FROM (SELECT * FROM before.todos ORDER BY id)",
            after: "SELECT count(*) || ':' || coalesce(group_concat(id || '=' || title || '/' || context, '|'), '') FROM (SELECT * FROM decisions ORDER BY id)",
        },
        c6_core::upgrade::Check {
            version: 31,
            name: "done action items are answered decisions",
            before: "SELECT count(*) FROM before.todos WHERE state = 'done'",
            after: "SELECT count(*) FROM decisions WHERE state = 'answered'",
        },
        c6_core::upgrade::Check {
            version: 39,
            name: "every installed app is a package and an install of it, in its realm",
            before: "SELECT count(*) || ':' || coalesce(group_concat(app || '@' || version || ' in ' || realm || ' ' || state, '|'), '') FROM (SELECT * FROM before.apps ORDER BY realm)",
            after: "SELECT count(*) || ':' || coalesce(group_concat(i.package || '@' || i.version || ' in ' || i.realm || ' ' || i.state, '|'), '') \
                    FROM (SELECT * FROM installs ORDER BY realm) i JOIN packages p ON p.digest = i.digest",
        },
        c6_core::upgrade::Check {
            version: 36,
            name: "each host's latest check is a point of host_up and host_check_ms",
            before: "SELECT count(*) || ':' || coalesce(group_concat(name || '=' || ok || '/' || latency_ms || '@' || at, '|'), '') FROM (SELECT * FROM before.host_checks ORDER BY name)",
            after: "SELECT count(*) || ':' || coalesce(group_concat(json_extract(u.dims, '$.host') || '=' || CAST(u.value AS INTEGER) || '/' || CAST(l.value AS INTEGER) || '@' || u.ts, '|'), '') \
                    FROM (SELECT * FROM points WHERE series = 'host_up' ORDER BY json_extract(dims, '$.host')) u \
                    JOIN points l ON l.series = 'host_check_ms' AND l.dims = u.dims AND l.ts = u.ts",
        },
        c6_core::upgrade::Check {
            version: 35,
            name: "every automation is a trigger, with its id, name, schedule and webhook token",
            before: "SELECT count(*) || ':' || coalesce(group_concat(id || '=' || name || '/' || trigger || '/' || cron || '/' || token_hash || '/' || template, '|'), '') \
                     FROM (SELECT * FROM before.automations ORDER BY id)",
            after: "SELECT count(*) || ':' || coalesce(group_concat(id || '=' || name || '/' || event || '/' || cron || '/' || token_hash || '/' || template, '|'), '') \
                    FROM (SELECT * FROM triggers WHERE action = 'start' ORDER BY id)",
        },
        c6_core::upgrade::Check {
            version: 35,
            name: "every automation run is a trigger run",
            before: "SELECT count(*) || ':' || coalesce(group_concat(run_id || '=' || automation_id || '/' || outcome, '|'), '') FROM (SELECT * FROM before.automation_runs ORDER BY run_id)",
            after: "SELECT count(*) || ':' || coalesce(group_concat(run_id || '=' || trigger_id || '/' || outcome, '|'), '') FROM (SELECT * FROM trigger_runs ORDER BY run_id)",
        },
        c6_core::upgrade::Check {
            version: 34,
            name: "commons exists, and every realm reads it",
            before: "SELECT 'yes'",
            after: "SELECT CASE WHEN EXISTS (SELECT 1 FROM realms WHERE id = 'commons') \
                    AND NOT EXISTS (SELECT 1 FROM realms WHERE reads_commons != 1) THEN 'yes' ELSE 'no' END",
        },
        c6_core::upgrade::Check {
            version: 30,
            name: "the original settings are kept",
            before: "SELECT count(*) FROM before.settings WHERE key IN ('skills', 'agents', 'commands', 'hooks', 'mcp_servers', 'templates', 'workflows', \
                     'policies', 'routes', 'prices', 'budgets', 'channels', 'hosts', 'memex_folders', 'memex_scopes')",
            after: "SELECT count(*) FROM legacy_settings",
        },
    ],
    allow: &[
        // The lists moved into records (kept in legacy_settings).
        c6_core::upgrade::Allow { version: 30, table: "settings" },
        // Memory notes moved into records (kept as legacy_memories).
        c6_core::upgrade::Allow { version: 30, table: "memories" },
        // Apps became packages and installs.
        c6_core::upgrade::Allow { version: 39, table: "apps" },
        // Automations became triggers (the same tables, renamed).
        c6_core::upgrade::Allow { version: 35, table: "automations" },
        c6_core::upgrade::Allow { version: 35, table: "automation_runs" },
        // Action items became decisions (the same table, renamed).
        c6_core::upgrade::Allow { version: 31, table: "todos" },
        // Follow-through was removed (its tables and settings).
        c6_core::upgrade::Allow { version: 27, table: "tracker_observations" },
        c6_core::upgrade::Allow { version: 27, table: "trackers" },
        c6_core::upgrade::Allow { version: 27, table: "suggestions" },
        c6_core::upgrade::Allow { version: 27, table: "settings" },
    ],
};

/// Runs the head database's upgrade on a copy (`c6h upgrade --check`).
pub async fn check_upgrade(path: &Path) -> anyhow::Result<c6_core::upgrade::Report> {
    let opts = SqliteConnectOptions::from_str("sqlite:")?.journal_mode(SqliteJournalMode::Wal).foreign_keys(true);
    c6_core::upgrade::check(path, opts, &MIGRATOR, &UPGRADES).await
}

/// Settings each realm may set for itself; where it hasn't, root's applies
/// (docs/realms-ux.md §9). A realm's own is kept as `<key>@<realm>`.
pub const PER_REALM: &[&str] = &[
    "memory",
    crate::incognito::IDLE_ERASE_SETTING,
    crate::project_contract::CAPABILITY_DEDUPE_SECONDS,
    "principles",
    "session_suggestions",
    "web_search",
    "assistant",
    "subagent_limits",
    "claude_code_tools",
    "brief",
    "work",
    "docs",
    "attention_seen",
    crate::decision_clarity::SETTING,
    "decision_backfill_enabled",
    "decision_backfill_batch_size",
    "decision_backfill_model_call_cap",
    "decision_stale_days",
];

/// How many backups of each database upgrades keep (docs/os.md §13).
const KEEP_BACKUPS: &str = "upgrade_backups_keep";

fn parse_keep(v: &str) -> usize {
    v.trim().parse::<usize>().map_or(c6_core::upgrade::KEEP_BACKUPS, |n| n.max(1))
}

/// The setting in a database not yet opened (and maybe not yet upgraded):
/// the default when there's none or it can't be read.
async fn peek_keep_backups(path: &Path) -> usize {
    if !path.exists() {
        return c6_core::upgrade::KEEP_BACKUPS;
    }
    let read = async {
        let opts = SqliteConnectOptions::from_str("sqlite:")?.filename(path).read_only(true);
        let mut c = <sqlx::SqliteConnection as sqlx::Connection>::connect_with(&opts).await?;
        let v: Option<String> =
            sqlx::query_scalar("SELECT value FROM settings WHERE key = ?").bind(KEEP_BACKUPS).fetch_optional(&mut c).await?;
        sqlx::Connection::close(c).await?;
        anyhow::Ok(v)
    };
    read.await.ok().flatten().as_deref().map_or(c6_core::upgrade::KEEP_BACKUPS, parse_keep)
}

/// Removes older backups of every database in the head's folder (its own,
/// the knowledge store's, each realm's), keeping the newest `keep`.
pub fn prune_backups(data_dir: &Path, keep: usize) {
    let knowledge = data_dir.join("knowledge");
    let mut dbs = vec![data_dir.join("c6h.db"), knowledge.join("memex.db")];
    if let Ok(realms) = std::fs::read_dir(knowledge.join("realms")) {
        dbs.extend(realms.flatten().map(|r| r.path().join("memex.db")));
    }
    for db in dbs {
        if let Err(e) = c6_core::upgrade::prune_backups(&db, keep) {
            tracing::warn!(database = %db.display(), error = %format!("{e:#}"), "removing older backups failed");
        }
    }
}

fn own_key(key: &str, realm: &str) -> String {
    format!("{key}@{realm}")
}

/// The per-realm setting that says what new sessions start with (its
/// `catchup` and `fold`, beside suggestions' `enabled`).
const SESSION_VIEW_DEFAULTS: &str = "session_suggestions";

/// Where a session keeps how it shows itself to you (no table of its own).
fn session_view_key(id: &str) -> String {
    format!("session_view:{id}")
}

/// The realm a Settings request is for (none: root's).
fn request_realm() -> Option<String> {
    SETTINGS_REALM.try_with(Clone::clone).ok().filter(|r| r != crate::realms::ROOT)
}

impl Store {
    /// The database (for tests that set up what an earlier version left).
    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    pub async fn open(path: &Path) -> anyhow::Result<Self> {
        Ok(Self::open_reporting(path).await?.0)
    }

    /// Opens the database, upgrading it first if needed, with the upgrade's
    /// report (`None` when nothing needed doing).
    pub async fn open_reporting(path: &Path) -> anyhow::Result<(Self, Option<c6_core::upgrade::Report>)> {
        // Every database in the head's folder keeps as many backups as it
        // says, read before this one's upgrade removes any.
        if let Some(dir) = path.parent() {
            c6_core::upgrade::keep_backups(dir, peek_keep_backups(path).await);
            // The head checkpoints the databases in its folder itself
            // (docs/backups.md §3).
            c6_core::wal::manual_under(dir);
        }
        let opts = SqliteConnectOptions::from_str("sqlite:")?
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .busy_timeout(std::time::Duration::from_secs(30))
            .foreign_keys(true);
        let (pool, report) = c6_core::upgrade::open(path, opts, SqlitePoolOptions::new().max_connections(8), &MIGRATOR, &UPGRADES).await?;
        backfill_notice_holds(&pool).await?;
        reconcile_local_reports(&pool).await?;
        crate::obligations::backfill(&pool, c6_core::now_ms()).await?;
        crate::obligations::legacy::cleanup(&pool, c6_core::now_ms()).await?;
        crate::lists::ensure(&pool).await?;
        crate::prompts::seed(&pool).await?;
        crate::claims::seed(&pool).await?;
        crate::packages::fix_legacy(&pool).await?;
        Ok((Self { pool, incognito: Default::default(), auth_cache: Default::default(), realm_cache: Default::default() }, report))
    }

    /// Earlier upgrades of this database, newest first.
    pub async fn upgrades(&self) -> anyhow::Result<Vec<c6_core::upgrade::Report>> {
        c6_core::upgrade::reports(&self.pool).await
    }

    /// How many backups of each database upgrades keep.
    pub async fn keep_backups(&self) -> anyhow::Result<usize> {
        Ok(self.raw_setting(KEEP_BACKUPS).await?.as_deref().map_or(c6_core::upgrade::KEEP_BACKUPS, parse_keep))
    }

    /// Sets it for every database in this database's folder.
    pub async fn set_keep_backups(&self, keep: usize) -> anyhow::Result<()> {
        let keep = keep.max(1);
        self.set_setting(KEEP_BACKUPS, &keep.to_string()).await?;
        if let Some(dir) = self.pool.connect_options().get_filename().parent() {
            c6_core::upgrade::keep_backups(dir, keep);
        }
        Ok(())
    }

    pub async fn create_enrollment(&self, secret_hash: &str, name: Option<&str>, now: i64, expires_at: i64) -> anyhow::Result<()> {
        sqlx::query("INSERT INTO enrollments (secret_hash, name, created_at, expires_at) VALUES (?, ?, ?, ?)")
            .bind(secret_hash)
            .bind(name)
            .bind(now)
            .bind(expires_at)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Atomically marks an enrollment used. Returns its requested name
    /// (`Some(None)` if it had none) or `None` if it is unknown, used or expired.
    pub async fn consume_enrollment(&self, secret_hash: &str, now: i64) -> anyhow::Result<Option<Option<String>>> {
        let row =
            sqlx::query("UPDATE enrollments SET used_at = ? WHERE secret_hash = ? AND used_at IS NULL AND expires_at > ? RETURNING name")
                .bind(now)
                .bind(secret_hash)
                .bind(now)
                .fetch_optional(&self.pool)
                .await?;
        Ok(row.map(|r| r.get::<Option<String>, _>("name")))
    }

    pub async fn insert_worker(&self, w: &NewWorker<'_>, secret_hash: &str, now: i64) -> anyhow::Result<()> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        sqlx::query(
            "INSERT INTO workers (id, name, hostname, os, arch, version, cert_serial, enrolled_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(w.id.to_string())
        .bind(w.name)
        .bind(w.hostname)
        .bind(w.os)
        .bind(w.arch)
        .bind(w.version)
        .bind(w.cert_serial)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        sqlx::query("UPDATE enrollments SET worker_id = ? WHERE secret_hash = ?")
            .bind(w.id.to_string())
            .bind(secret_hash)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn worker(&self, id: WorkerId) -> anyhow::Result<Option<WorkerRow>> {
        Ok(sqlx::query_as("SELECT * FROM workers WHERE id = ?").bind(id.to_string()).fetch_optional(&self.pool).await?)
    }

    pub async fn workers(&self) -> anyhow::Result<Vec<WorkerRow>> {
        // Not the head's own (it runs the assistant's conversations).
        Ok(sqlx::query_as("SELECT * FROM workers WHERE role != 'head' ORDER BY name, id").fetch_all(&self.pool).await?)
    }

    /// Records facts from a worker's `Hello`.
    pub async fn set_worker_role(&self, id: WorkerId, role: &str) -> anyhow::Result<()> {
        sqlx::query("UPDATE workers SET role = ? WHERE id = ?").bind(role).bind(id.to_string()).execute(&self.pool).await?;
        Ok(())
    }

    pub async fn worker_attached(&self, id: WorkerId, hostname: &str, os: &str, arch: &str, version: &str, now: i64) -> anyhow::Result<()> {
        sqlx::query("UPDATE workers SET hostname = ?, os = ?, arch = ?, version = ?, last_seen = ? WHERE id = ?")
            .bind(hostname)
            .bind(os)
            .bind(arch)
            .bind(version)
            .bind(now)
            .bind(id.to_string())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn touch_worker(&self, id: WorkerId, now: i64) -> anyhow::Result<()> {
        sqlx::query("UPDATE workers SET last_seen = ? WHERE id = ?").bind(now).bind(id.to_string()).execute(&self.pool).await?;
        Ok(())
    }

    /// Returns false if the worker does not exist.
    pub async fn revoke_worker(&self, id: WorkerId, now: i64) -> anyhow::Result<bool> {
        let r = sqlx::query("UPDATE workers SET revoked_at = COALESCE(revoked_at, ?) WHERE id = ? AND role != 'head'")
            .bind(now)
            .bind(id.to_string())
            .execute(&self.pool)
            .await?;
        Ok(r.rows_affected() > 0)
    }

    pub async fn delete_worker(&self, id: WorkerId) -> anyhow::Result<bool> {
        let r = sqlx::query("DELETE FROM workers WHERE id = ? AND role != 'head'").bind(id.to_string()).execute(&self.pool).await?;
        Ok(r.rows_affected() > 0)
    }
}

// --- Connections --------------------------------------------------------------

#[derive(Clone, Debug, FromRow)]
pub struct ConnectionRow {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub base_url: String,
    pub api_key: Option<Vec<u8>>,
    pub default_model: Option<String>,
    pub context_window: Option<i64>,
    pub created_at: i64,
    /// The realms it is available to (JSON array; empty: all).
    pub realms: String,
    /// A pool's members (JSON array of `api::PoolMember`).
    pub members: String,
    /// The model subagents of its sessions run on when nothing else says.
    pub subagent_model: Option<String>,
    /// Percent of the context window at which its sessions compact.
    pub compact_at: Option<i64>,
}

impl Store {
    pub async fn insert_connection(&self, c: &ConnectionRow) -> anyhow::Result<()> {
        let mut db = self.pool.acquire().await?;
        Self::insert_connection_on(&mut db, c).await
    }

    pub(crate) async fn insert_connection_on(db: &mut sqlx::SqliteConnection, c: &ConnectionRow) -> anyhow::Result<()> {
        sqlx::query(
            "INSERT INTO connections (id, name, kind, base_url, api_key, default_model, created_at, members, context_window, subagent_model, compact_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&c.id)
        .bind(&c.name)
        .bind(&c.kind)
        .bind(&c.base_url)
        .bind(&c.api_key)
        .bind(&c.default_model)
        .bind(c.created_at)
        .bind(&c.members)
        .bind(c.context_window)
        .bind(&c.subagent_model)
        .bind(c.compact_at)
        .execute(db)
        .await?;
        Ok(())
    }

    /// Sets a connection's name, members, optional context window and its
    /// sessions' defaults.
    pub(crate) async fn update_connection_on(db: &mut sqlx::SqliteConnection, c: &ConnectionRow) -> anyhow::Result<()> {
        sqlx::query("UPDATE connections SET name = ?, members = ?, context_window = ?, subagent_model = ?, compact_at = ? WHERE id = ?")
            .bind(&c.name)
            .bind(&c.members)
            .bind(c.context_window)
            .bind(&c.subagent_model)
            .bind(c.compact_at)
            .bind(&c.id)
            .execute(db)
            .await?;
        Ok(())
    }

    /// The encrypted credential is deliberately not part of ConnectionRow or
    /// effective_connections, so generic API credential paths cannot use it.
    pub(crate) async fn claude_code_oauth_token(&self, id: &str) -> anyhow::Result<Option<Vec<u8>>> {
        Ok(sqlx::query_scalar(
            "SELECT t.ciphertext FROM claude_code_oauth_tokens t JOIN connections c ON c.id = t.connection_id \
             WHERE c.id = ? AND c.kind = 'claude_code'",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?)
    }

    pub(crate) async fn has_claude_code_oauth_token(&self, id: &str) -> anyhow::Result<bool> {
        Ok(sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM claude_code_oauth_tokens WHERE connection_id = ?)")
            .bind(id)
            .fetch_one(&self.pool)
            .await?)
    }

    pub(crate) async fn set_claude_code_oauth_token_on(
        db: &mut sqlx::SqliteConnection,
        id: &str,
        ciphertext: Option<&[u8]>,
    ) -> anyhow::Result<()> {
        if let Some(ciphertext) = ciphertext {
            sqlx::query(
                "INSERT INTO claude_code_oauth_tokens (connection_id, ciphertext) VALUES (?, ?) \
                 ON CONFLICT(connection_id) DO UPDATE SET ciphertext = excluded.ciphertext",
            )
            .bind(id)
            .bind(ciphertext)
            .execute(db)
            .await?;
        } else {
            sqlx::query("DELETE FROM claude_code_oauth_tokens WHERE connection_id = ?").bind(id).execute(db).await?;
        }
        Ok(())
    }

    pub async fn connections(&self) -> anyhow::Result<Vec<ConnectionRow>> {
        Ok(sqlx::query_as("SELECT * FROM connections ORDER BY name").fetch_all(&self.pool).await?)
    }

    /// Provider-facing rows retain the selected ID/name, including for an alias.
    pub(crate) async fn effective_connections(&self) -> anyhow::Result<Vec<ConnectionRow>> {
        Ok(sqlx::query_as("SELECT * FROM effective_connections ORDER BY name").fetch_all(&self.pool).await?)
    }

    pub(crate) async fn effective_connection(&self, id: &str) -> anyhow::Result<Option<ConnectionRow>> {
        Ok(self.resolve_connection(id).await?.map(|c| c.row))
    }

    pub(crate) async fn resolve_connection(&self, id: &str) -> anyhow::Result<Option<ResolvedConnection>> {
        Ok(sqlx::query_as("SELECT * FROM effective_connections WHERE id = ?").bind(id).fetch_optional(&self.pool).await?)
    }

    /// The connection and model of your latest session (on a connection, or
    /// on any).
    pub async fn latest_model(&self, connection_id: &str) -> anyhow::Result<Option<(String, String)>> {
        Ok(sqlx::query_as(concat!(
            "SELECT connection_id, model FROM sessions WHERE (? = '' OR connection_id = ?) AND ",
            user_session_sql!(),
            " AND model != '' AND connection_id IN (SELECT id FROM connections) ORDER BY created_at DESC LIMIT 1",
        ))
        .bind(connection_id)
        .bind(connection_id)
        .fetch_optional(&self.pool)
        .await?)
    }

    pub async fn connection(&self, id: &str) -> anyhow::Result<Option<ConnectionRow>> {
        Ok(sqlx::query_as("SELECT * FROM connections WHERE id = ?").bind(id).fetch_optional(&self.pool).await?)
    }

    pub async fn set_connection_secret(&self, id: &str, secret: &[u8]) -> anyhow::Result<()> {
        sqlx::query("UPDATE connections SET api_key = ? WHERE id = ?").bind(secret).bind(id).execute(&self.pool).await?;
        Ok(())
    }

    pub async fn delete_connection(&self, id: &str) -> anyhow::Result<bool> {
        Ok(sqlx::query("DELETE FROM connections WHERE id = ?").bind(id).execute(&self.pool).await?.rows_affected() > 0)
    }
}

#[derive(FromRow)]
pub(crate) struct ResolvedConnection {
    #[sqlx(flatten)]
    pub row: ConnectionRow,
    pub resolved_connection_id: Option<String>,
    pub resolved_connection_name: Option<String>,
}

// --- Sessions and events ------------------------------------------------------

#[derive(Clone, Debug, FromRow)]
pub struct SessionRow {
    pub id: String,
    #[sqlx(skip)]
    pub incognito: bool,
    pub worker_id: String,
    pub ownership_epoch: i64,
    pub title: String,
    pub cwd: String,
    pub connection_id: String,
    pub model: String,
    pub status: String,
    pub error: Option<String>,
    pub effort: Option<String>,
    pub parent_id: Option<String>,
    pub parent_call_id: Option<String>,
    pub fork_seq: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
    pub last_seq: i64,
    pub archived: i64,
    /// Your labels, as a JSON array.
    pub labels: String,
    pub worker_name: String,
    pub repo: String,
    pub folder: String,
    pub home: String,
    pub ssh_target: String,
    /// Tool calls waiting for approval.
    pub awaiting: i64,
    /// Latest time a pending notice needed a person rather than an automatic wake.
    pub notice_waiting_at: Option<i64>,
    pub notices_proceeding: bool,
    /// The model for subagents, from a routing rule or picked in the
    /// session; empty: `model`.
    pub subagent_model: String,
    /// With `subagent_model`: the connection subagents run on (empty: the
    /// session's) and their effort.
    pub subagent_connection_id: String,
    pub subagent_effort: String,
    pub topology_models: String,
    /// Tools from the routing rule, as a JSON array; `[]`: all tools.
    pub tools: String,
    /// The realm it runs in (docs/os.md §3).
    pub realm: String,
    /// Subagents: the named agent; empty for a general-purpose one.
    pub agent: String,
    /// How its last turn ended (`completed`, `interrupted`, `error`,
    /// `worker_restarted`); empty before one did.
    pub end_reason: String,
    /// The top-level session of its tree; `None` for a top-level session.
    pub root_id: Option<String>,
    /// A subagent of Claude Code's, mirrored from its stream: read-only.
    pub observed: bool,
    /// The app instance it acts as (docs/apps.md §5.3); empty: the realm.
    pub instance: String,
    /// Its colour (`c6_api::SESSION_COLOURS`); empty when creating one: a
    /// top-level session gets the one least used among its realm's recent
    /// sessions.
    pub colour: String,
    /// A remote subagent: the template the head started it from
    /// (docs/remote-subagents.md); empty for every other session.
    pub remote_template: String,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct SessionActivity {
    pub subagents_running: u32,
    pub side_chats_running: u32,
    /// Its background tasks that keep it showing as running, and the
    /// servers and watchers that don't.
    pub tasks_running: u32,
    pub servers_running: u32,
}

impl SessionRow {
    pub fn user_labels(&self) -> Vec<String> {
        serde_json::from_str(&self.labels).unwrap_or_default()
    }

    /// All its labels: yours, then the automatic ones.
    pub fn all_labels(&self) -> Vec<String> {
        let folder =
            if self.folder.is_empty() && self.cwd.starts_with('/') && self.ssh_target.is_empty() { &self.cwd } else { &self.folder };
        let mut l = self.user_labels();
        l.extend(c6_api::labels::auto_labels(&self.worker_name, &self.repo, folder, &self.home, &self.model, &self.ssh_target));
        if !self.instance.is_empty() {
            l.push(format!("app:{}", self.instance));
        }
        l
    }

    /// The labels the head passes to the worker (which adds the rest).
    pub fn head_labels(&self) -> Vec<String> {
        let mut l = self.user_labels();
        if !self.worker_name.is_empty() {
            l.push(format!("worker:{}", self.worker_name));
        }
        l
    }
}

#[derive(Clone, Debug, FromRow)]
pub struct CommandRow {
    pub seq: i64,
    pub id: String,
    pub session_id: String,
    pub worker_id: String,
    pub ownership_epoch: i64,
    pub data: Vec<u8>,
    pub text: Option<String>,
    pub created_at: i64,
    pub state: String,
    pub error: Option<String>,
    /// The worker handed it to the agent, which reads it at its next step.
    pub with_agent: i64,
    /// Session event highwater at enqueue; zero for pre-migration commands.
    pub enqueued_after_seq: i64,
}

/// What an event batch changed.
pub struct Ingested {
    pub(crate) incognito: bool,
    pub last_seq: u64,
    pub events: Vec<c6_proto::SessionEvent>,
    /// Commands the worker has now applied.
    pub done_commands: Vec<String>,
    /// Commands now with the agent (`InputDelivered`).
    pub delivered_commands: Vec<String>,
    pub(crate) pending_notices_changed: bool,
}

#[derive(Clone, Copy)]
pub(crate) enum IngestSource {
    Worker,
    Head,
}

async fn project_place_changed(
    tx: &mut sqlx::SqliteConnection,
    session_id: &str,
    seq: u64,
    changed: &c6_proto::PlaceChanged,
) -> anyhow::Result<bool> {
    let Some(place) = &changed.to else { return Ok(false) };
    sqlx::query("UPDATE sessions SET cwd = ?, folder = ?, repo = ? WHERE id = ?")
        .bind(&place.cwd)
        .bind(&place.cwd)
        .bind(&place.repo)
        .bind(session_id)
        .execute(&mut *tx)
        .await?;
    crate::agent_ops::finish_placement_command(tx, session_id, &changed.command_id, Ok((seq, &place.cwd))).await?;
    Ok(true)
}

impl Store {
    /// Creates a session and enqueues its commands atomically: `held` ones
    /// wait for `release_held`. Returns its colour (picked here when `s`
    /// has none).
    pub async fn create_session(&self, s: &SessionRow, commands: &[NewCommand<'_>], held: bool) -> anyhow::Result<String> {
        self.create_session_with_capability(s, commands, held, None, None, crate::sessions::StartAuthority::None).await
    }

    pub(crate) async fn create_session_with_capability(
        &self,
        s: &SessionRow,
        commands: &[NewCommand<'_>],
        held: bool,
        capability: Option<&crate::project_contract::RunStart>,
        scan: Option<&str>,
        authority: crate::sessions::StartAuthority<'_>,
    ) -> anyhow::Result<String> {
        anyhow::ensure!(!s.incognito, "incognito sessions must not enter the durable store");
        anyhow::ensure!(
            scan.is_none() || (authority == crate::sessions::StartAuthority::None && s.parent_id.is_none()),
            "scan sessions cannot receive authority or parent ancestry"
        );
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let colour = match (s.colour.is_empty(), &s.parent_id) {
            (true, None) => least_used_colour(&mut tx, &s.realm).await?,
            _ => s.colour.clone(),
        };
        sqlx::query(
            "INSERT INTO sessions (id, worker_id, title, cwd, connection_id, model, status, created_at, updated_at, effort, parent_id, fork_seq, \
             labels, worker_name, ssh_target, subagent_model, realm, root_id, instance, colour, subagent_connection_id, subagent_effort, tools, \
             parent_call_id, agent, remote_template, topology_models) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&s.id)
        .bind(&s.worker_id)
        .bind(&s.title)
        .bind(&s.cwd)
        .bind(&s.connection_id)
        .bind(&s.model)
        .bind(&s.status)
        .bind(s.created_at)
        .bind(s.updated_at)
        .bind(&s.effort)
        .bind(&s.parent_id)
        .bind(s.fork_seq)
        .bind(&s.labels)
        .bind(&s.worker_name)
        .bind(&s.ssh_target)
        .bind(&s.subagent_model)
        .bind(&s.realm)
        .bind(&s.root_id)
        .bind(&s.instance)
        .bind(&colour)
        .bind(&s.subagent_connection_id)
        .bind(&s.subagent_effort)
        .bind(&s.tools)
        .bind(&s.parent_call_id)
        .bind(&s.agent)
        .bind(&s.remote_template)
        .bind(&s.topology_models)
        .execute(&mut *tx)
        .await?;
        // Authority and ancestry must be visible before even an unheld Ask
        // command can be observed by a worker (including after restart).
        if s.parent_id.is_none() {
            match authority {
                crate::sessions::StartAuthority::User => crate::authority::default_grant(&mut tx, &s.id).await?,
                crate::sessions::StartAuthority::Template(parent) => {
                    sqlx::query("UPDATE sessions SET authority_parent_id = ? WHERE id = ?")
                        .bind(parent)
                        .bind(&s.id)
                        .execute(&mut *tx)
                        .await?;
                }
                crate::sessions::StartAuthority::None => {}
            }
        }
        if let Some(run) = capability {
            sqlx::query("INSERT INTO project_capability_runs (id, parent_id, child_id, project_id, capability, contract, created_at, caller_context, input_key) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)")
                .bind(&run.id).bind(&s.parent_id).bind(&s.id).bind(&run.project)
                .bind(&run.name).bind(&run.contract).bind(run.created_at)
                .bind(&run.caller_context).bind(&run.input_key).execute(&mut *tx).await?;
        }
        if let Some(run) = scan {
            crate::principles::scans::admit(&mut tx, run, s).await?;
        }
        for c in commands {
            insert_command(&mut tx, c, held).await?;
        }
        // Your new session starts as its realm shows new sessions (Settings
        // → Suggestions: the catch-up card, finished turns folded).
        if s.parent_id.is_none() {
            let mut defaults = None;
            for key in [own_key(SESSION_VIEW_DEFAULTS, &s.realm), SESSION_VIEW_DEFAULTS.to_owned()] {
                defaults =
                    sqlx::query_scalar::<_, String>("SELECT value FROM settings WHERE key = ?").bind(key).fetch_optional(&mut *tx).await?;
                if defaults.is_some() {
                    break;
                }
            }
            let view: c6_api::SessionViewSettings = defaults.and_then(|v| serde_json::from_str(&v).ok()).unwrap_or_default();
            if view != c6_api::SessionViewSettings::default() {
                sqlx::query("INSERT OR REPLACE INTO settings (key, value) VALUES (?, ?)")
                    .bind(session_view_key(&s.id))
                    .bind(serde_json::to_string(&view)?)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        tx.commit().await?;
        Ok(colour)
    }

    /// How a session shows itself to you (the catch-up card, finished turns
    /// folded).
    pub async fn session_view(&self, id: &str) -> anyhow::Result<c6_api::SessionViewSettings> {
        Ok(self.raw_setting(&session_view_key(id)).await?.and_then(|v| serde_json::from_str(&v).ok()).unwrap_or_default())
    }

    pub async fn set_session_view(&self, id: &str, view: &c6_api::SessionViewSettings) -> anyhow::Result<()> {
        sqlx::query("INSERT INTO settings (key, value) VALUES (?, ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value")
            .bind(session_view_key(id))
            .bind(serde_json::to_string(view)?)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// How many subagents of a tree are working now.
    pub async fn running_subagents(&self, root: &str) -> anyhow::Result<i64> {
        Ok(sqlx::query_scalar("SELECT COUNT(*) FROM sessions WHERE root_id = ? AND parent_call_id IS NOT NULL AND status = 'running'")
            .bind(root)
            .fetch_one(&self.pool)
            .await?)
    }

    /// Records the report obligation for an input of a remote child.
    /// `call_id` is empty for a steer without a waiting tool.
    pub async fn add_remote_delegation(&self, command_id: &str, child_id: &str, parent_id: &str, call_id: &str) -> anyhow::Result<()> {
        sqlx::query("INSERT OR REPLACE INTO remote_delegations (command_id, child_id, parent_id, call_id, state, created_at) VALUES (?, ?, ?, ?, 'waiting', ?)")
            .bind(command_id)
            .bind(child_id)
            .bind(parent_id)
            .bind(call_id)
            .bind(c6_core::now_ms())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Pending report obligations: (input/turn id, call or empty for a notice).
    pub async fn waiting_delegations(&self, child_id: &str) -> anyhow::Result<Vec<(String, String)>> {
        Ok(sqlx::query_as(
            "SELECT command_id, call_id FROM remote_delegations WHERE child_id = ? AND state = 'waiting' ORDER BY created_at",
        )
        .bind(child_id)
        .fetch_all(&self.pool)
        .await?)
    }

    /// Marks a delegation reported; false if it already was.
    pub async fn delegation_reported(&self, command_id: &str) -> anyhow::Result<bool> {
        Ok(sqlx::query("UPDATE remote_delegations SET state = 'reported' WHERE command_id = ? AND state = 'waiting'")
            .bind(command_id)
            .execute(&self.pool)
            .await?
            .rows_affected()
            > 0)
    }

    /// A delegation's input was sent again under a new id (a restore).
    pub async fn rename_delegation(&self, old: &str, new: &str) -> anyhow::Result<()> {
        sqlx::query("UPDATE remote_delegations SET command_id = ? WHERE command_id = ?").bind(new).bind(old).execute(&self.pool).await?;
        Ok(())
    }

    pub async fn session(&self, id: &str) -> anyhow::Result<Option<SessionRow>> {
        if let Some(row) = self.incognito.get(id) {
            return Ok(Some(row));
        }
        Ok(sqlx::query_as("SELECT * FROM sessions WHERE id = ?").bind(id).fetch_optional(&self.pool).await?)
    }

    pub fn is_incognito(&self, id: &str) -> bool {
        self.incognito.contains(id)
    }

    /// When a session's last turn ended (or it failed) and when you last
    /// saw it (docs/work.md §3); 0 for never.
    pub async fn turn_seen(&self, id: &str) -> anyhow::Result<(i64, i64)> {
        let r = sqlx::query("SELECT turn_ended_at, seen_at FROM sessions WHERE id = ?").bind(id).fetch_optional(&self.pool).await?;
        Ok(r.map(|r| (r.get("turn_ended_at"), r.get("seen_at"))).unwrap_or_default())
    }

    /// You've seen how a session stands, at `at`: a turn that ended before
    /// no longer asks for you. Whether it had one you hadn't seen.
    pub async fn mark_seen(&self, id: &str, at: i64) -> anyhow::Result<bool> {
        let r = sqlx::query("UPDATE sessions SET seen_at = ? WHERE id = ? AND seen_at < turn_ended_at AND turn_ended_at <= ?")
            .bind(at)
            .bind(id)
            .bind(at)
            .execute(&self.pool)
            .await?;
        Ok(r.rows_affected() > 0)
    }

    /// The most recently active top-level sessions, of one realm (or
    /// every realm's): a realm's own, so a busy realm can't crowd another
    /// out of its list.
    pub async fn sessions(&self, realm: Option<&str>, limit: i64) -> anyhow::Result<Vec<SessionRow>> {
        let mut rows: Vec<SessionRow> = sqlx::query_as(concat!(
            "SELECT * FROM sessions WHERE archived = 0 AND ",
            user_session_sql!(),
            " AND (? IS NULL OR realm = ?) ORDER BY updated_at DESC LIMIT ?"
        ))
        .bind(realm)
        .bind(realm)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        rows.extend(
            self.incognito.rows().into_iter().filter(|row| row.parent_id.is_none() && realm.is_none_or(|realm| row.realm == realm)),
        );
        rows.sort_by_key(|row| std::cmp::Reverse(row.updated_at));
        rows.truncate(limit.try_into().unwrap_or(usize::MAX));
        Ok(rows)
    }

    /// The most recently active side chats of one realm (not subagents).
    pub async fn side_chats(&self, realm: &str, limit: i64) -> anyhow::Result<Vec<SessionRow>> {
        Ok(sqlx::query_as(
            "SELECT * FROM sessions WHERE archived = 0 AND parent_id IS NOT NULL AND parent_call_id IS NULL AND fork_seq IS NOT NULL \
             AND realm = ? ORDER BY updated_at DESC LIMIT ?",
        )
        .bind(realm)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?)
    }

    /// Running descendants for display, in one batch for list/feed and detail.
    /// Side chats count for each ancestor; subagents retain their top-level
    /// root semantics. Never follow a relationship into a different realm.
    pub async fn session_activity(&self, realm: Option<&str>) -> anyhow::Result<std::collections::HashMap<String, SessionActivity>> {
        let rows = sqlx::query(
            "WITH RECURSIVE side_ancestors(id, realm, child_id) AS (\
                 SELECT p.id, p.realm, s.id FROM sessions s JOIN sessions p ON p.id = s.parent_id AND p.realm = s.realm \
                 WHERE s.fork_seq IS NOT NULL AND s.parent_call_id IS NULL AND s.status = 'running' AND (?1 IS NULL OR s.realm = ?1) \
                 UNION \
                 SELECT p.id, p.realm, a.child_id FROM side_ancestors a JOIN sessions s ON s.id = a.id \
                 JOIN sessions p ON p.id = s.parent_id AND p.realm = a.realm\
             ), activity AS (\
                 SELECT id, 0 AS subagents, COUNT(*) AS side_chats, 0 AS tasks, 0 AS servers FROM side_ancestors GROUP BY id \
                 UNION ALL \
                 SELECT p.id, COUNT(*), 0, 0, 0 FROM sessions s JOIN sessions p ON p.id = s.root_id AND p.realm = s.realm \
                 WHERE s.parent_call_id IS NOT NULL AND s.status = 'running' AND (?1 IS NULL OR s.realm = ?1) GROUP BY p.id \
                 UNION ALL \
                 SELECT t.session_id, 0, 0, SUM(t.counted), SUM(1 - t.counted) FROM running_tasks t JOIN sessions s ON s.id = t.session_id \
                 WHERE (?1 IS NULL OR s.realm = ?1) GROUP BY t.session_id\
             ) SELECT id, SUM(subagents) AS subagents, SUM(side_chats) AS side_chats, SUM(tasks) AS tasks, SUM(servers) AS servers \
             FROM activity GROUP BY id",
        )
        .bind(realm)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .iter()
            .map(|r| {
                (
                    r.get::<String, _>("id"),
                    SessionActivity {
                        subagents_running: r.get::<i64, _>("subagents") as u32,
                        side_chats_running: r.get::<i64, _>("side_chats") as u32,
                        tasks_running: r.get::<i64, _>("tasks") as u32,
                        servers_running: r.get::<i64, _>("servers") as u32,
                    },
                )
            })
            .collect())
    }

    /// Every session below `id`: its side chats and subagents, theirs, and so
    /// on, oldest first.
    pub async fn descendant_sessions(&self, id: &str) -> anyhow::Result<Vec<SessionRow>> {
        if self.is_incognito(id) {
            let rows = self.incognito.rows();
            let mut parents = vec![id.to_owned()];
            let mut descendants = Vec::new();
            while let Some(parent) = parents.pop() {
                for row in rows.iter().filter(|r| r.parent_id.as_deref() == Some(parent.as_str())) {
                    parents.push(row.id.clone());
                    descendants.push(row.clone());
                }
            }
            descendants.sort_by_key(|r| r.created_at);
            return Ok(descendants);
        }
        Ok(sqlx::query_as(
            "WITH RECURSIVE tree(id) AS (SELECT id FROM sessions WHERE parent_id = ? \
             UNION SELECT s.id FROM sessions s JOIN tree ON s.parent_id = tree.id) \
             SELECT * FROM sessions WHERE id IN (SELECT id FROM tree) ORDER BY created_at",
        )
        .bind(id)
        .fetch_all(&self.pool)
        .await?)
    }

    pub async fn child_sessions(&self, parent_id: &str) -> anyhow::Result<Vec<SessionRow>> {
        if self.is_incognito(parent_id) {
            let mut rows = self.incognito.rows();
            rows.retain(|row| row.parent_id.as_deref() == Some(parent_id));
            rows.sort_by_key(|r| r.created_at);
            return Ok(rows);
        }
        Ok(sqlx::query_as("SELECT * FROM sessions WHERE parent_id = ? ORDER BY created_at").bind(parent_id).fetch_all(&self.pool).await?)
    }

    /// Secrets (names and descriptions), of one realm or (`None`) all.
    pub async fn secrets(&self, realm: Option<&str>) -> anyhow::Result<Vec<c6_api::SecretInfo>> {
        let rows = sqlx::query(
            "SELECT realm, name, description, applies_to, updated_at FROM secrets WHERE (? IS NULL OR realm = ?) ORDER BY name, realm",
        )
        .bind(realm)
        .bind(realm)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .iter()
            .map(|r| c6_api::SecretInfo {
                name: r.get("name"),
                description: r.get("description"),
                applies_to: serde_json::from_str(&r.get::<String, _>("applies_to")).unwrap_or_default(),
                updated_at: r.get("updated_at"),
                realm: r.get("realm"),
            })
            .collect())
    }

    /// The secrets a realm's sessions have: its own, and root's it doesn't
    /// have under the same name.
    pub async fn secrets_for(&self, realm: &str) -> anyhow::Result<Vec<c6_api::SecretInfo>> {
        let mut own = self.secrets(Some(realm)).await?;
        if realm != crate::realms::ROOT {
            for s in self.secrets(Some(crate::realms::ROOT)).await? {
                if !own.iter().any(|o| o.name == s.name) {
                    own.push(s);
                }
            }
            own.sort_by(|a, b| a.name.cmp(&b.name));
        }
        Ok(own)
    }

    /// (encrypted value, applies_to, realm) of a secret a realm has: its
    /// own, else root's.
    pub async fn secret(&self, realm: &str, name: &str) -> anyhow::Result<Option<(Vec<u8>, Vec<String>, String)>> {
        let row = sqlx::query(
            "SELECT value, applies_to, realm FROM secrets WHERE name = ? AND realm IN (?, 'root') ORDER BY realm = 'root' LIMIT 1",
        )
        .bind(name)
        .bind(realm)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|r| (r.get("value"), serde_json::from_str(&r.get::<String, _>("applies_to")).unwrap_or_default(), r.get("realm"))))
    }

    /// Creates or updates a realm's secret; `value: None` keeps the current
    /// value (and fails for a new secret).
    pub async fn put_secret(
        &self,
        realm: &str,
        name: &str,
        value: Option<Vec<u8>>,
        description: &str,
        applies_to: &[String],
    ) -> anyhow::Result<bool> {
        let now = c6_core::now_ms();
        let labels = serde_json::to_string(applies_to)?;
        let done = match value {
            Some(v) => sqlx::query(
                "INSERT INTO secrets (realm, name, value, description, applies_to, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?) \
                 ON CONFLICT(realm, name) DO UPDATE SET value = excluded.value, description = excluded.description, \
                 applies_to = excluded.applies_to, updated_at = excluded.updated_at",
            )
            .bind(realm)
            .bind(name)
            .bind(v)
            .bind(description)
            .bind(&labels)
            .bind(now)
            .bind(now)
            .execute(&self.pool)
            .await?
            .rows_affected(),
            None => sqlx::query("UPDATE secrets SET description = ?, applies_to = ?, updated_at = ? WHERE realm = ? AND name = ?")
                .bind(description)
                .bind(&labels)
                .bind(now)
                .bind(realm)
                .bind(name)
                .execute(&self.pool)
                .await?
                .rows_affected(),
        };
        Ok(done > 0)
    }

    /// Moves a secret to another realm, unless that realm has one already.
    pub async fn move_secret(&self, name: &str, from: &str, to: &str) -> anyhow::Result<()> {
        sqlx::query("UPDATE OR IGNORE secrets SET realm = ? WHERE realm = ? AND name = ?")
            .bind(to)
            .bind(from)
            .bind(name)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn delete_secret(&self, realm: &str, name: &str) -> anyhow::Result<bool> {
        Ok(sqlx::query("DELETE FROM secrets WHERE realm = ? AND name = ?")
            .bind(realm)
            .bind(name)
            .execute(&self.pool)
            .await?
            .rows_affected()
            > 0)
    }

    pub async fn set_session_colour(&self, id: &str, colour: &str) -> anyhow::Result<bool> {
        let r = sqlx::query("UPDATE sessions SET colour = ? WHERE id = ?").bind(colour).bind(id).execute(&self.pool).await?;
        Ok(r.rows_affected() > 0)
    }

    /// The default for a session's subagents (all empty: its own model).
    pub async fn set_subagent_model(&self, id: &str, connection_id: &str, model: &str, effort: &str) -> anyhow::Result<bool> {
        let r = sqlx::query("UPDATE sessions SET subagent_connection_id = ?, subagent_model = ?, subagent_effort = ? WHERE id = ?")
            .bind(connection_id)
            .bind(model)
            .bind(effort)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(r.rows_affected() > 0)
    }

    pub async fn set_session_labels(&self, id: &str, labels: &[String]) -> anyhow::Result<bool> {
        let r = sqlx::query("UPDATE sessions SET labels = ?, updated_at = ? WHERE id = ?")
            .bind(serde_json::to_string(labels)?)
            .bind(c6_core::now_ms())
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(r.rows_affected() > 0)
    }

    /// A setting's value. A system list (docs/os.md §12.2) is read from its
    /// collection in the realm it lives in (or, during a Settings request
    /// for one realm, that realm's own entries), as a JSON array.
    pub async fn setting(&self, key: &str) -> anyhow::Result<Option<String>> {
        if let Some(l) = crate::lists::list(key) {
            let realm = SETTINGS_REALM.try_with(Clone::clone).unwrap_or_else(|_| l.realm.to_owned());
            return Ok(Some(serde_json::to_string(&crate::lists::read(&self.pool, key, &realm).await?)?));
        }
        match request_realm().filter(|_| PER_REALM.contains(&key)) {
            Some(realm) => self.per_realm(key, &realm).await,
            None => self.raw_setting(key).await,
        }
    }

    async fn raw_setting(&self, key: &str) -> anyhow::Result<Option<String>> {
        Ok(sqlx::query("SELECT value FROM settings WHERE key = ?").bind(key).fetch_optional(&self.pool).await?.map(|r| r.get("value")))
    }

    /// A per-realm setting as `realm` has it: its own, else root's.
    async fn per_realm(&self, key: &str, realm: &str) -> anyhow::Result<Option<String>> {
        match self.raw_setting(&own_key(key, realm)).await? {
            Some(v) => Ok(Some(v)),
            None => self.raw_setting(key).await,
        }
    }

    /// Whether `realm` has its own value of a per-realm setting.
    pub async fn has_own_setting(&self, key: &str, realm: &str) -> anyhow::Result<bool> {
        Ok(self.raw_setting(&own_key(key, realm)).await?.is_some())
    }

    /// Drops `realm`'s own value of a per-realm setting: root's applies.
    pub async fn drop_own_setting(&self, key: &str, realm: &str) -> anyhow::Result<()> {
        sqlx::query("DELETE FROM settings WHERE key = ?").bind(own_key(key, realm)).execute(&self.pool).await?;
        Ok(())
    }

    /// A system list as `realm` uses it (root's entries and its own), as a
    /// JSON array; any other setting as it is.
    pub async fn setting_for(&self, key: &str, realm: &str) -> anyhow::Result<Option<String>> {
        if crate::lists::list(key).is_some() {
            return Ok(Some(serde_json::to_string(&crate::lists::effective(&self.pool, key, realm).await?)?));
        }
        if PER_REALM.contains(&key) && realm != crate::realms::ROOT {
            return self.per_realm(key, realm).await;
        }
        self.raw_setting(key).await
    }

    /// A system list as an app instance's sessions use it (docs/apps.md
    /// §5.3), or as the realm's do (`instance` empty), as a JSON array.
    pub async fn setting_in(&self, key: &str, realm: &str, instance: &str) -> anyhow::Result<Option<String>> {
        if crate::lists::list(key).is_some() {
            let inst = Some(instance).filter(|i| !i.is_empty());
            let v: Vec<serde_json::Value> =
                crate::lists::effective_tagged(&self.pool, key, realm, inst).await?.into_iter().map(|(v, _)| v).collect();
            return Ok(Some(serde_json::to_string(&v)?));
        }
        self.setting(key).await
    }

    /// Sets a setting. A system list is written to its collection (its
    /// entries become records, each with its own history).
    pub async fn set_setting(&self, key: &str, value: &str) -> anyhow::Result<()> {
        if let Some(l) = crate::lists::list(key) {
            let entries: Vec<serde_json::Value> = serde_json::from_str(value)?;
            let realm = SETTINGS_REALM.try_with(Clone::clone).unwrap_or_else(|_| l.realm.to_owned());
            return crate::lists::write(&self.pool, key, &realm, &entries, "you").await;
        }
        let key = match request_realm().filter(|_| PER_REALM.contains(&key)) {
            Some(realm) => own_key(key, &realm),
            None => key.to_owned(),
        };
        sqlx::query("INSERT INTO settings (key, value) VALUES (?, ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value")
            .bind(key)
            .bind(value)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn set_worker_labels(&self, id: &str, labels: &[String]) -> anyhow::Result<bool> {
        let r = sqlx::query("UPDATE workers SET labels = ? WHERE id = ? AND role != 'head'")
            .bind(serde_json::to_string(labels)?)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(r.rows_affected() > 0)
    }

    pub async fn set_archived(&self, id: &str, archived: bool) -> anyhow::Result<bool> {
        self.set_archived_at(id, archived, c6_core::now_ms()).await
    }

    async fn set_archived_at(&self, id: &str, archived: bool, now_ms: i64) -> anyhow::Result<bool> {
        // With its side chats and subagents, all the way down.
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let targets: Vec<String> = sqlx::query_scalar(concat!(same_realm_tree_sql!(),
            "UPDATE sessions SET archived = ?, archived_at_ms = CASE WHEN ? = 0 THEN NULL WHEN archived = 0 THEN ? ELSE COALESCE(archived_at_ms, ?) END \
             WHERE id IN (SELECT id FROM tree) RETURNING id",
        ))
        .bind(id)
        .bind(archived as i64)
        .bind(archived as i64)
        .bind(now_ms)
        .bind(now_ms)
        .fetch_all(&mut *tx)
        .await?;
        if archived {
            for target in &targets {
                crate::agent_ops::cancel_placement(&mut tx, target, "Cancelled because the session was archived.").await?;
            }
        }
        tx.commit().await?;
        Ok(!targets.is_empty())
    }

    /// Reopen the whole shared conversation tree. Use
    /// actual ancestry and realm boundaries rather than trusting a cached root id.
    /// None means the caller and target did not share a valid conversation tree.
    pub(crate) async fn unarchive_to_continue(&self, from: &str, to: &str) -> anyhow::Result<Option<bool>> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let root: Option<String> = sqlx::query_scalar(
            "WITH RECURSIVE ancestry(start, id, parent_id, realm) AS (\
                 SELECT id, id, parent_id, realm FROM sessions WHERE id IN (?1, ?2) \
                 UNION SELECT a.start, s.id, s.parent_id, s.realm FROM ancestry a \
                 JOIN sessions s ON s.id = a.parent_id AND s.realm = a.realm\
             ) SELECT f.id FROM ancestry f JOIN ancestry t ON t.id = f.id \
                 WHERE f.start = ?1 AND t.start = ?2 AND f.parent_id IS NULL",
        )
        .bind(from)
        .bind(to)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(root) = root else {
            return Ok(None);
        };
        let changed = sqlx::query(concat!(
            same_realm_tree_sql!(),
            "UPDATE sessions SET archived = 0, archived_at_ms = NULL \
             WHERE archived != 0 AND id IN (SELECT id FROM tree)",
        ))
        .bind(root)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        tx.commit().await?;
        Ok(Some(changed != 0))
    }

    pub async fn set_title(&self, id: &str, title: &str) -> anyhow::Result<bool> {
        let r = sqlx::query("UPDATE sessions SET title = ? WHERE id = ?").bind(title).bind(id).execute(&self.pool).await?;
        Ok(r.rows_affected() > 0)
    }

    /// Last durable seq for each of `ids` that belongs to `worker_id`.
    #[cfg(test)]
    pub async fn session_positions(&self, worker_id: WorkerId, ids: &[String]) -> anyhow::Result<Vec<(String, u64)>> {
        let cursors = ids.iter().map(|id| c6_proto::SessionCursor { session_id: id.clone(), ..Default::default() }).collect::<Vec<_>>();
        Ok(self.session_positions_for_epochs(worker_id, &cursors).await?.into_iter().map(|c| (c.session_id, c.seq)).collect())
    }

    pub(crate) async fn session_positions_for_epochs(
        &self,
        worker_id: WorkerId,
        cursors: &[c6_proto::SessionCursor],
    ) -> anyhow::Result<Vec<c6_proto::SessionCursor>> {
        let mut out = Vec::new();
        for cursor in cursors {
            if let Some(row) = self.incognito.get(&cursor.session_id) {
                if row.worker_id == worker_id.to_string() && row.ownership_epoch as u64 == cursor.ownership_epoch {
                    out.push(c6_proto::SessionCursor { seq: row.last_seq as u64, ..cursor.clone() });
                }
                continue;
            }
            let Ok(epoch) = i64::try_from(cursor.ownership_epoch) else { continue };
            if let Some(last_seq) =
                sqlx::query_scalar::<_, i64>("SELECT last_seq FROM sessions WHERE id = ? AND worker_id = ? AND ownership_epoch = ?")
                    .bind(&cursor.session_id)
                    .bind(worker_id.to_string())
                    .bind(epoch)
                    .fetch_optional(&self.pool)
                    .await?
            {
                out.push(c6_proto::SessionCursor { seq: last_seq as u64, ..cursor.clone() });
            }
        }
        Ok(out)
    }

    /// Normal worker controls must not bypass a move's delivery gate. This is
    /// advisory for messages already sent; the worker fences those locally.
    pub(crate) async fn session_routable(&self, session_id: &str, worker_id: WorkerId, ownership_epoch: i64) -> anyhow::Result<bool> {
        if let Some(row) = self.incognito.get(session_id) {
            return Ok(row.worker_id == worker_id.to_string() && row.ownership_epoch == ownership_epoch);
        }
        Ok(sqlx::query_scalar(concat!(
            "SELECT EXISTS(SELECT 1 FROM sessions s WHERE s.id = ? AND s.worker_id = ? AND s.ownership_epoch = ? AND ",
            without_active_session_move!(),
            ")",
        ))
        .bind(session_id)
        .bind(worker_id.to_string())
        .bind(ownership_epoch)
        .fetch_one(&self.pool)
        .await?)
    }

    pub(crate) async fn recovery_attention(
        &self,
        candidates: &[(String, String, i64, i64)],
    ) -> anyhow::Result<Vec<(String, String, String, i64, bool)>> {
        Ok(sqlx::query_as(concat!(
            "SELECT s.id, s.realm, s.title, json_extract(j.value, '$[3]'), EXISTS(SELECT 1 FROM session_notice_attention a WHERE a.id = s.id) \
             FROM json_each(?) j JOIN sessions s ON s.id = json_extract(j.value, '$[0]') \
             WHERE s.archived = 0 AND s.worker_id = json_extract(j.value, '$[1]') AND s.ownership_epoch = json_extract(j.value, '$[2]') \
             AND ",
            without_active_session_move!(),
        ))
        .bind(serde_json::to_string(candidates)?)
        .fetch_all(&self.pool)
        .await?)
    }

    /// Stores the next contiguous events of a worker's session; duplicates
    /// are skipped and a gap stops the batch (the worker resends from the
    /// ack). Returns `None` if the session is unknown or not this worker's.
    pub async fn ingest(
        &self,
        worker_id: WorkerId,
        session_id: &str,
        events: &[c6_proto::SessionEvent],
    ) -> anyhow::Result<Option<Ingested>> {
        self.ingest_at_epoch(worker_id, session_id, 0, events).await
    }

    pub(crate) async fn ingest_at_epoch(
        &self,
        worker_id: WorkerId,
        session_id: &str,
        ownership_epoch: u64,
        events: &[c6_proto::SessionEvent],
    ) -> anyhow::Result<Option<Ingested>> {
        self.ingest_batch(worker_id, session_id, ownership_epoch, events, IngestSource::Worker).await
    }

    pub(crate) async fn ingest_batch(
        &self,
        worker_id: WorkerId,
        session_id: &str,
        ownership_epoch: u64,
        events: &[c6_proto::SessionEvent],
        source: IngestSource,
    ) -> anyhow::Result<Option<Ingested>> {
        use c6_proto::session_event::Kind;
        use prost::Message;

        if let Some(ingested) = self.incognito.ingest(worker_id, session_id, ownership_epoch, events, c6_core::now_ms()) {
            return Ok(Some(ingested));
        }
        let Ok(epoch) = i64::try_from(ownership_epoch) else { return Ok(None) };
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let mut row = sqlx::query("SELECT worker_id, ownership_epoch, last_seq, status, remote_template FROM sessions WHERE id = ?")
            .bind(session_id)
            .fetch_optional(&mut *tx)
            .await?;
        if row.is_none() && epoch == 0 && create_subagent_session(&mut tx, worker_id, session_id, events).await? {
            row = sqlx::query("SELECT worker_id, ownership_epoch, last_seq, status, remote_template FROM sessions WHERE id = ?")
                .bind(session_id)
                .fetch_optional(&mut *tx)
                .await?;
        }
        let Some(row) = row else {
            return Ok(None);
        };
        if row.get::<String, _>("worker_id") != worker_id.to_string() || row.get::<i64, _>("ownership_epoch") != epoch {
            return Ok(None);
        }
        let mut last = row.get::<i64, _>("last_seq") as u64;
        let mut status: String = row.get("status");
        let remote = !row.get::<String, _>("remote_template").is_empty();
        let mut stored = Vec::new();
        let mut notice_holds_changed = false;
        let mut rebuild_notices = false;
        let mut done = Vec::new();
        let mut delivered: Vec<String> = Vec::new();
        let mut local_reports = std::collections::HashSet::new();
        for ev in events {
            if ev.seq <= last {
                continue;
            }
            if ev.seq != last + 1 {
                break;
            }
            // Check worker attribution before writing or publishing the event.
            // This transaction already knows the selected connection at this
            // sequence, including earlier switches in the same batch.
            let mut ev = ev.clone();
            if matches!(source, IngestSource::Worker)
                && let Some(Kind::Usage(usage)) = &mut ev.kind
            {
                crate::aliases::verify_usage(&mut tx, session_id, usage).await?;
            }
            sqlx::query("INSERT INTO events (session_id, seq, ts, data) VALUES (?, ?, ?, ?)")
                .bind(session_id)
                .bind(ev.seq as i64)
                .bind(ev.ts_ms)
                .bind(ev.encode_to_vec())
                .execute(&mut *tx)
                .await?;
            crate::search::index_event(&mut tx, session_id, &ev).await?;
            crate::analytics::mark(&mut tx, session_id, &ev).await?;
            crate::obligations::exact::record(&mut tx, session_id, &ev).await?;
            if matches!(&ev.kind, Some(Kind::SpecRefreshed(_))) {
                let realm: String =
                    sqlx::query_scalar("SELECT realm FROM sessions WHERE id=?").bind(session_id).fetch_one(&mut *tx).await?;
                crate::principles::policy::delivered(&mut tx, &realm, session_id, epoch, &ev).await?;
            }
            notice_holds_changed |= apply_notice_hold(&mut tx, session_id, &ev).await?;
            last = ev.seq;
            match &ev.kind {
                Some(Kind::Started(s)) => {
                    status = "idle".into();
                    done.push(s.command_id.clone());
                    // A scratch session learns its folder here.
                    sqlx::query(
                        "UPDATE sessions SET repo = ?, folder = ?, home = ?, cwd = CASE WHEN cwd = '' THEN ? ELSE cwd END WHERE id = ?",
                    )
                    .bind(&s.repo)
                    .bind(&s.cwd)
                    .bind(&s.home)
                    .bind(&s.cwd)
                    .bind(session_id)
                    .execute(&mut *tx)
                    .await?;
                }
                Some(Kind::User(u)) => done.push(u.command_id.clone()),
                // A session message the worker recorded as a notice is
                // applied: it is delivered from its log from now on.
                Some(Kind::NoticeQueued(n)) => done.push(n.command_id.clone()),
                Some(Kind::InputDelivered(d)) => delivered.push(d.command_id.clone()),
                // Its background tasks while they run. One that tells the
                // agent when it ends (and every one of Claude Code's own) keeps
                // the session showing as running; a server or watcher doesn't.
                Some(Kind::BackgroundTask(t)) if t.state == "started" => {
                    sqlx::query("INSERT OR REPLACE INTO running_tasks (session_id, task_id, counted) VALUES (?, ?, ?)")
                        .bind(session_id)
                        .bind(&t.task_id)
                        .bind((t.notify || t.kind == "claude_code") as i64)
                        .execute(&mut *tx)
                        .await?;
                }
                Some(Kind::BackgroundTask(t)) => {
                    sqlx::query("DELETE FROM running_tasks WHERE session_id = ? AND task_id = ?")
                        .bind(session_id)
                        .bind(&t.task_id)
                        .execute(&mut *tx)
                        .await?;
                    if t.kind == "agent" {
                        // A detached Task or SendMessage has a launch tool
                        // result already; the parent's terminal task callback
                        // (including synthetic loss on reload) settles its wait.
                        let suffix = format!(":{}", t.task_id);
                        sqlx::query(
                            "UPDATE remote_delegations SET state = 'reported' WHERE parent_id = ? AND state = 'waiting' \
                            AND command_id LIKE 'subagent:local-wait:delegation:%' AND substr(command_id, -length(?)) = ?",
                        )
                        .bind(session_id)
                        .bind(&suffix)
                        .bind(&suffix)
                        .execute(&mut *tx)
                        .await?;
                    }
                }
                Some(Kind::Memory(m)) => crate::memory::apply(&mut tx, session_id, m).await?,
                Some(Kind::Notice(n)) if n.quiet && !n.command_id.is_empty() => done.push(n.command_id.clone()),
                Some(Kind::Usage(u)) => crate::usage::record(&mut tx, session_id, ev.seq, ev.ts_ms, u).await?,
                Some(Kind::Approval(a)) => {
                    let delta = if a.state == "requested" { 1 } else { -1 };
                    sqlx::query("UPDATE sessions SET awaiting = MAX(awaiting + ?, 0) WHERE id = ?")
                        .bind(delta)
                        .bind(session_id)
                        .execute(&mut *tx)
                        .await?;
                }
                Some(Kind::Rewound(r)) => {
                    rebuild_notices = true;
                    done.push(r.command_id.clone());
                }
                Some(Kind::PlaceChanged(p)) => {
                    if project_place_changed(&mut tx, session_id, ev.seq, p).await? {
                        done.push(p.command_id.clone());
                    }
                }
                // A parent's pre-enqueue record. No child FK is needed: a
                // newly created local child's journal may sync second.
                Some(Kind::SubagentReported(r)) if r.status == "waiting" && r.command_id.starts_with(crate::remote::LOCAL_WAIT_PREFIX) => {
                    let now = c6_core::now_ms();
                    let inserted = sqlx::query(
                        "INSERT OR IGNORE INTO remote_delegations (command_id, child_id, parent_id, call_id, state, created_at) \
                        VALUES (?, ?, ?, ?, 'waiting', ?)",
                    )
                    .bind(&r.command_id)
                    .bind(&r.child_session_id)
                    .bind(session_id)
                    .bind(&r.call_id)
                    .bind(now)
                    .execute(&mut *tx)
                    .await?;
                    if inserted.rows_affected() != 0 {
                        // An earlier loss may have been delivered before this
                        // parent record synced. Re-observe rather than leaving
                        // the newly visible waiter behind an old incident.
                        sqlx::query(
                            "UPDATE liveness_incidents SET resolved_at = ? WHERE session_id = ? AND kind = 'lost' AND resolved_at IS NULL",
                        )
                        .bind(now)
                        .bind(&r.child_session_id)
                        .execute(&mut *tx)
                        .await?;
                    }
                    // Parent and child journals can replicate in either order.
                    // A late wait marker must not resurrect a delivered report.
                    local_reports.insert(r.child_session_id.clone());
                }
                Some(Kind::ToolResult(r)) => {
                    settle_foreground_local_waits(&mut tx, session_id, Some(&r.call_id)).await?;
                }
                Some(Kind::SubagentReported(r)) => {
                    // Local receipts are written in the child's journal only
                    // after its parent durably took the report. They cover exact
                    // consumed inputs, even when a detached callback was lost.
                    if r.child_session_id == session_id && r.command_id.starts_with(&format!("subagent:local:{session_id}:")) {
                        local_reports.insert(session_id.to_owned());
                    }
                    done.push(r.command_id.clone());
                }
                Some(Kind::TurnStarted(_)) => status = "running".into(),
                Some(Kind::TurnEnded(t)) => {
                    // Recovery/cancellation may close a turn without its
                    // outstanding callback. Background waiters outlive it.
                    settle_foreground_local_waits(&mut tx, session_id, None).await?;
                    // Commit the report obligation with the turn end, not
                    // in its downstream hook. This includes turns resumed
                    // by the child's own task notices, with no waiting call.
                    if remote {
                        sqlx::query("INSERT OR IGNORE INTO remote_delegations (command_id, child_id, parent_id, call_id, state, created_at) SELECT ?, id, parent_id, '', 'waiting', ? FROM sessions WHERE id = ? AND parent_id IS NOT NULL")
                            .bind(crate::remote::turn_report_id(session_id, ev.seq))
                            .bind(ev.ts_ms)
                            .bind(session_id)
                            .execute(&mut *tx)
                            .await?;
                    }
                    status = "idle".into();
                    let reason = match c6_proto::TurnEndReason::try_from(t.reason) {
                        Ok(c6_proto::TurnEndReason::Completed) => "completed",
                        Ok(c6_proto::TurnEndReason::Interrupted) => "interrupted",
                        Ok(c6_proto::TurnEndReason::WorkerRestarted) => "worker_restarted",
                        _ => "error",
                    };
                    // Nothing waits past its turn; when it ended, for
                    // whether you've seen it (docs/work.md §3).
                    sqlx::query("UPDATE sessions SET awaiting = 0, end_reason = ?, turn_ended_at = ? WHERE id = ?")
                        .bind(reason)
                        .bind(c6_core::now_ms())
                        .bind(session_id)
                        .execute(&mut *tx)
                        .await?;
                }
                Some(Kind::SubagentModelSet(m)) => {
                    done.push(m.command_id.clone());
                    let spec = m.model.clone().unwrap_or_default();
                    sqlx::query("UPDATE sessions SET subagent_connection_id = ?, subagent_model = ?, subagent_effort = ? WHERE id = ?")
                        .bind(&spec.connection_id)
                        .bind(&spec.model)
                        .bind(&spec.effort)
                        .bind(session_id)
                        .execute(&mut *tx)
                        .await?;
                }
                Some(Kind::ModelSwitched(m)) => {
                    let spec = m.model.clone().unwrap_or_default();
                    sqlx::query("UPDATE sessions SET connection_id = ?, model = ?, effort = ? WHERE id = ?")
                        .bind(&spec.connection_id)
                        .bind(&spec.model)
                        .bind(Some(spec.effort).filter(|e| !e.is_empty()))
                        .bind(session_id)
                        .execute(&mut *tx)
                        .await?;
                }
                _ => {}
            }
            stored.push(ev);
        }
        if !stored.is_empty() {
            for child in local_reports {
                settle_delivered_local_waits(&mut tx, &child).await?;
            }
            if rebuild_notices {
                rebuild_notice_holds(&mut tx, session_id).await?;
            } else if notice_holds_changed {
                refresh_notice_waiting(&mut tx, session_id).await?;
            }
            sqlx::query("UPDATE sessions SET last_seq = ?, status = ?, updated_at = CASE WHEN ? THEN ? ELSE updated_at END WHERE id = ?")
                .bind(last as i64)
                .bind(&status)
                .bind(stored.iter().any(|event| !c6_proto::is_keep_warm_event(event)))
                .bind(c6_core::now_ms())
                .bind(session_id)
                .execute(&mut *tx)
                .await?;
            for id in &done {
                sqlx::query("UPDATE commands SET state = 'done' WHERE id = ? AND session_id = ? AND worker_id = ? AND ownership_epoch = ?")
                    .bind(id)
                    .bind(session_id)
                    .bind(worker_id.to_string())
                    .bind(epoch)
                    .execute(&mut *tx)
                    .await?;
            }
            for id in &delivered {
                sqlx::query("UPDATE commands SET with_agent = 1 WHERE id = ? AND state = 'pending' AND session_id = ? AND worker_id = ? AND ownership_epoch = ?")
                    .bind(id).bind(session_id).bind(worker_id.to_string()).bind(epoch).execute(&mut *tx).await?;
            }
        }
        crate::obligations::legacy::settle(&mut tx, Some(session_id), c6_core::now_ms()).await?;
        crate::obligations::exact::eligible(&mut tx, c6_core::now_ms()).await?;
        tx.commit().await?;
        Ok(Some(Ingested {
            incognito: false,
            last_seq: last,
            events: stored,
            done_commands: done,
            delivered_commands: delivered,
            pending_notices_changed: notice_holds_changed || rebuild_notices,
        }))
    }

    /// Append the single head-authored placement event after the caller's
    /// ownership CAS, inside the same transaction. No publication before commit.
    pub(crate) async fn append_move_place_in(
        tx: &mut sqlx::SqliteConnection,
        session_id: &str,
        target_worker: WorkerId,
        target_epoch: i64,
        frozen_seq: i64,
        event: &c6_proto::SessionEvent,
    ) -> anyhow::Result<()> {
        use prost::Message;

        let Some(c6_proto::session_event::Kind::PlaceChanged(place)) = &event.kind else { anyhow::bail!("expected PlaceChanged") };
        anyhow::ensure!(
            i64::try_from(event.seq).ok().and_then(|seq| seq.checked_sub(1)) == Some(frozen_seq),
            "unexpected move event sequence"
        );
        anyhow::ensure!(i64::try_from(place.ownership_epoch).ok() == Some(target_epoch), "unexpected move event epoch");
        anyhow::ensure!(place.to.as_ref().is_some_and(|to| to.worker_id == target_worker.to_string()), "unexpected move destination");
        let updated = sqlx::query(
            "UPDATE sessions SET last_seq = ?, updated_at = ? WHERE id = ? AND worker_id = ? AND ownership_epoch = ? AND last_seq = ?",
        )
        .bind(event.seq as i64)
        .bind(event.ts_ms)
        .bind(session_id)
        .bind(target_worker.to_string())
        .bind(target_epoch)
        .bind(frozen_seq)
        .execute(&mut *tx)
        .await?;
        anyhow::ensure!(updated.rows_affected() == 1, "move event lost its ownership fence");
        sqlx::query("INSERT INTO events (session_id, seq, ts, data) VALUES (?, ?, ?, ?)")
            .bind(session_id)
            .bind(event.seq as i64)
            .bind(event.ts_ms)
            .bind(event.encode_to_vec())
            .execute(&mut *tx)
            .await?;
        crate::search::index_event(tx, session_id, event).await?;
        crate::analytics::mark(tx, session_id, event).await?;
        project_place_changed(tx, session_id, event.seq, place).await?;
        Ok(())
    }

    /// The events of the turn that ends at `end_seq`, from its TurnStarted.
    pub async fn turn_events(&self, session_id: &str, end_seq: u64) -> anyhow::Result<Vec<c6_proto::SessionEvent>> {
        use prost::Message;
        let rows = sqlx::query("SELECT data FROM events WHERE session_id = ? AND seq <= ? ORDER BY seq DESC LIMIT 5000")
            .bind(session_id)
            .bind(end_seq as i64)
            .fetch_all(&self.pool)
            .await?;
        let mut out = Vec::new();
        for r in rows {
            let ev = c6_proto::SessionEvent::decode(r.get::<Vec<u8>, _>("data").as_slice())?;
            let start = matches!(ev.kind, Some(c6_proto::session_event::Kind::TurnStarted(_)));
            out.push(ev);
            if start {
                break;
            }
        }
        out.reverse();
        Ok(out)
    }

    /// The events since the turn before the one that ends at `end_seq`: the
    /// inputs that turn took (written before its TurnStarted) and the turn.
    pub async fn since_last_turn(&self, session_id: &str, end_seq: u64) -> anyhow::Result<Vec<c6_proto::SessionEvent>> {
        use prost::Message;
        let rows = sqlx::query("SELECT data FROM events WHERE session_id = ? AND seq <= ? ORDER BY seq DESC LIMIT 5000")
            .bind(session_id)
            .bind(end_seq as i64)
            .fetch_all(&self.pool)
            .await?;
        let mut out = Vec::new();
        for r in rows {
            let ev = c6_proto::SessionEvent::decode(r.get::<Vec<u8>, _>("data").as_slice())?;
            if ev.seq < end_seq && matches!(ev.kind, Some(c6_proto::session_event::Kind::TurnEnded(_))) {
                break;
            }
            out.push(ev);
        }
        out.reverse();
        Ok(out)
    }

    /// Where a window of the log reaching back to event `seq` starts: the
    /// last of your messages at or before it (so its turn shows whole),
    /// looking back at most `lookback` events; else `seq`.
    pub async fn turn_start(&self, session_id: &str, seq: u64, lookback: u64) -> anyhow::Result<u64> {
        if seq <= 1 {
            return Ok(1);
        }
        let lo = seq.saturating_sub(lookback).max(1);
        let page = self.events_after(session_id, lo - 1, (seq - lo + 1) as i64).await?;
        let user = page.iter().rev().find(|e| matches!(e.kind, Some(c6_proto::session_event::Kind::User(_))));
        Ok(user.map_or(seq, |e| e.seq))
    }

    pub async fn last_seq(&self, session_id: &str) -> anyhow::Result<u64> {
        if let Some(row) = self.incognito.get(session_id) {
            return Ok(row.last_seq as u64);
        }
        let n: Option<i64> =
            sqlx::query_scalar("SELECT MAX(seq) FROM events WHERE session_id = ?").bind(session_id).fetch_one(&self.pool).await?;
        Ok(n.unwrap_or(0) as u64)
    }

    /// The session's last event at or before `ts` (0: none).
    pub async fn seq_at(&self, session_id: &str, ts: i64) -> anyhow::Result<u64> {
        let n: Option<i64> = sqlx::query_scalar("SELECT MAX(seq) FROM events WHERE session_id = ? AND ts <= ?")
            .bind(session_id)
            .bind(ts)
            .fetch_one(&self.pool)
            .await?;
        Ok(n.unwrap_or(0) as u64)
    }

    /// The current conversation, not the append-only audit log. Apply
    /// rewinds before callers take a prefix, window or digest: a marker
    /// outside that window can withdraw events inside it.
    pub async fn effective_events(&self, session_id: &str) -> anyhow::Result<Vec<c6_proto::SessionEvent>> {
        Ok(c6_agent::effective_events(&self.events_after(session_id, 0, i64::MAX).await?))
    }

    /// Latest effective snapshot per still-pending notice, even before the
    /// viewer's history window. The projection and event commit together.
    pub(crate) async fn pending_notices(&self, session_id: &str) -> anyhow::Result<Vec<c6_api::Event>> {
        use prost::Message;
        let rows = sqlx::query_as::<_, (Vec<u8>, i64)>(
            "SELECT e.data, COALESCE(n.first_at, n.at) FROM notice_holds n JOIN events e ON e.session_id = n.session_id AND e.seq = n.event_seq \
             WHERE n.session_id = ? AND n.consumed = 0 ORDER BY n.first_seq",
        )
        .bind(session_id)
        .fetch_all(&self.pool)
        .await?;
        let mut notices = Vec::with_capacity(rows.len());
        for (data, first_at) in rows {
            let queued = c6_proto::SessionEvent::decode(data.as_slice())?;
            // Defend against stale projections from a head that held progress.
            if matches!(&queued.kind, Some(c6_proto::session_event::Kind::NoticeQueued(n)) if is_subagent_progress(n)) {
                continue;
            }
            if let Some(mut event) = crate::convert::event(&queued) {
                // Preserve the grace period's origin while exposing the latest reason.
                event.ts = first_at;
                notices.push(event);
            }
        }
        Ok(notices)
    }

    pub async fn events_after(&self, session_id: &str, after: u64, limit: i64) -> anyhow::Result<Vec<c6_proto::SessionEvent>> {
        if let Some(events) = self.incognito.events(session_id, after, limit.try_into().unwrap_or(usize::MAX)) {
            return Ok(events);
        }
        use prost::Message;
        let rows = sqlx::query("SELECT data FROM events WHERE session_id = ? AND seq > ? ORDER BY seq LIMIT ?")
            .bind(session_id)
            .bind(after as i64)
            .bind(limit)
            .fetch_all(&self.pool)
            .await?;
        rows.iter().map(|r| Ok(c6_proto::SessionEvent::decode(r.get::<Vec<u8>, _>("data").as_slice())?)).collect()
    }
}

/// Progress is journaled for viewers, not queued for the agent. Old wake
/// flags and reason strings do not change that distinction.
pub(crate) fn is_subagent_progress(notice: &c6_proto::NoticeQueued) -> bool {
    notice.task_notice.as_ref().is_some_and(|n| n.kind == "subagent" && n.status == "progress")
}

/// An updated queue snapshot replaces its previous reason. A User event
/// consumes a notice by command id, even if another snapshot arrives later.
async fn apply_notice_hold(tx: &mut sqlx::SqliteConnection, session: &str, ev: &c6_proto::SessionEvent) -> anyhow::Result<bool> {
    use c6_proto::session_event::Kind;
    match &ev.kind {
        Some(Kind::NoticeQueued(n)) if !is_subagent_progress(n) => Ok(sqlx::query(
            "INSERT INTO notice_holds (session_id, command_id, at, needs_you, event_seq, first_at, first_seq) VALUES (?1, ?2, ?3, ?4, ?5, ?3, ?5) \
             ON CONFLICT (session_id, command_id) DO UPDATE SET at = excluded.at, needs_you = excluded.needs_you, \
             event_seq = excluded.event_seq WHERE consumed = 0",
        )
        .bind(session)
        .bind(&n.command_id)
        .bind(ev.ts_ms)
        .bind(c6_api::NoticeHoldReason::parse(&n.reason).needs_you())
        .bind(ev.seq as i64)
        .execute(tx)
        .await?
        .rows_affected()
            != 0),
        Some(Kind::User(u)) if !u.command_id.is_empty() => Ok(sqlx::query_scalar::<_, bool>(
            "INSERT INTO notice_holds (session_id, command_id, at, needs_you, consumed) VALUES (?, ?, 0, 0, 1) \
             ON CONFLICT (session_id, command_id) DO UPDATE SET consumed = 1 WHERE consumed = 0 \
             RETURNING event_seq IS NOT NULL",
        )
        .bind(session)
        .bind(&u.command_id)
        .fetch_optional(tx)
        .await?
        .unwrap_or(false)),
        _ => Ok(false),
    }
}

async fn refresh_notice_waiting(tx: &mut sqlx::SqliteConnection, session: &str) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE sessions SET notice_waiting_at = (SELECT MAX(at) FROM notice_holds WHERE session_id = ?1 AND consumed = 0 AND needs_you = 1), \
         notices_proceeding = EXISTS(SELECT 1 FROM notice_holds WHERE session_id = ?1 AND consumed = 0 AND needs_you = 0) WHERE id = ?1",
    )
    .bind(session)
    .execute(tx)
    .await?;
    Ok(())
}

/// A rewind can restore a previously consumed notice or withdraw a queue
/// snapshot, so replay the effective history for that session only.
async fn rebuild_notice_holds(tx: &mut sqlx::SqliteConnection, session: &str) -> anyhow::Result<()> {
    use c6_proto::{SessionEvent, session_event::Kind};
    use prost::Message;
    let rows = sqlx::query_scalar::<_, Vec<u8>>("SELECT data FROM events WHERE session_id = ? ORDER BY seq")
        .bind(session)
        .fetch_all(&mut *tx)
        .await?;
    let events: Vec<_> = rows
        .into_iter()
        .filter_map(|data| match SessionEvent::decode(data.as_slice()) {
            Ok(event) => Some(event),
            Err(error) => {
                tracing::warn!(session, %error, "skipping damaged event while rebuilding notice holds");
                None
            }
        })
        .collect();
    let mut projection = std::collections::HashMap::new();
    for event in c6_agent::effective_events(&events) {
        match event.kind {
            Some(Kind::NoticeQueued(n)) if !is_subagent_progress(&n) => {
                let seq = event.seq as i64;
                let state = projection.entry(n.command_id).or_insert((0, false, false, None, Some(event.ts_ms), Some(seq)));
                if !state.2 {
                    state.0 = event.ts_ms;
                    state.1 = c6_api::NoticeHoldReason::parse(&n.reason).needs_you();
                    state.3 = Some(seq);
                }
            }
            Some(Kind::User(u)) if !u.command_id.is_empty() => {
                projection.insert(u.command_id, (0, false, true, None, None, None));
            }
            _ => {}
        }
    }
    sqlx::query("DELETE FROM notice_holds WHERE session_id = ?").bind(session).execute(&mut *tx).await?;
    for (id, (at, needs_you, consumed, event_seq, first_at, first_seq)) in projection {
        sqlx::query(
            "INSERT INTO notice_holds (session_id, command_id, at, needs_you, consumed, event_seq, first_at, first_seq) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(session)
        .bind(id)
        .bind(at)
        .bind(needs_you)
        .bind(consumed)
        .bind(event_seq)
        .bind(first_at)
        .bind(first_seq)
        .execute(&mut *tx)
        .await?;
    }
    refresh_notice_waiting(tx, session).await
}

async fn backfill_notice_holds(pool: &SqlitePool) -> anyhow::Result<()> {
    let ids: Vec<String> = sqlx::query_scalar("SELECT session_id FROM notice_holds_backfill ORDER BY session_id").fetch_all(pool).await?;
    for id in ids {
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        rebuild_notice_holds(&mut tx, &id).await?;
        sqlx::query("DELETE FROM notice_holds_backfill WHERE session_id = ?").bind(id).execute(&mut *tx).await?;
        tx.commit().await?;
    }
    Ok(())
}

async fn settle_foreground_local_waits(tx: &mut sqlx::SqliteConnection, parent: &str, call: Option<&str>) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE remote_delegations SET state = 'reported' WHERE parent_id = ?1 AND state = 'waiting' \
        AND (?2 IS NULL OR call_id = ?2) AND command_id LIKE 'subagent:local-wait:delegation:%' \
        AND instr(substr(command_id, length('subagent:local-wait:delegation:') + 1), ':') = 0",
    )
    .bind(parent)
    .bind(call)
    .execute(tx)
    .await?;
    Ok(())
}

/// Repair only outstanding local waits, including receipts saved by older
/// heads. Never infer delivery from idle/completed status or a bare turn end.
async fn reconcile_local_reports(pool: &SqlitePool) -> anyhow::Result<()> {
    let children: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT child_id FROM remote_delegations WHERE state = 'waiting' AND command_id LIKE 'subagent:local-wait:delegation:%'",
    )
    .fetch_all(pool)
    .await?;
    for child in children {
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        settle_delivered_local_waits(&mut tx, &child).await?;
        tx.commit().await?;
    }
    Ok(())
}

async fn settle_delivered_local_waits(tx: &mut sqlx::SqliteConnection, child: &str) -> anyhow::Result<()> {
    use futures::TryStreamExt;
    use prost::Message;

    let waiting: Vec<String> = sqlx::query_scalar(
        "SELECT substr(command_id, length('subagent:local-wait:') + 1) FROM remote_delegations WHERE child_id = ? AND state = 'waiting' AND command_id LIKE 'subagent:local-wait:delegation:%'",
    ).bind(child).fetch_all(&mut *tx).await?;
    if waiting.is_empty() {
        return Ok(());
    }
    let waiting = waiting.into_iter().collect();
    // Read transaction-visible rows, not sessions.last_seq: the receipt can
    // follow its inputs in this very ingest batch, before that watermark moves.
    let mut events = Vec::new();
    {
        let mut rows =
            sqlx::query_scalar::<_, Vec<u8>>("SELECT data FROM events WHERE session_id = ? ORDER BY seq").bind(child).fetch(&mut *tx);
        while let Some(data) = rows.try_next().await? {
            let event = c6_proto::SessionEvent::decode(data.as_slice())?;
            // Replay needs work boundaries and receipts, not large assistant
            // messages or tool output. Stream those past without retaining them.
            if matches!(
                event.kind,
                Some(
                    c6_proto::session_event::Kind::Started(_)
                        | c6_proto::session_event::Kind::User(_)
                        | c6_proto::session_event::Kind::TurnStarted(_)
                        | c6_proto::session_event::Kind::TurnEnded(_)
                        | c6_proto::session_event::Kind::BackgroundTask(_)
                        | c6_proto::session_event::Kind::SubagentReported(_)
                )
            ) {
                events.push(event);
            }
        }
    }
    for (input, receipt) in c6_worker::delivered_local_report_receipts(child, &events, &waiting) {
        crate::obligations::exact::local_receipt(tx, child, &input.command_id, receipt).await?;
        sqlx::query(
            "UPDATE remote_delegations SET state = 'reported' WHERE command_id = ? AND child_id = ? AND call_id = ? AND state = 'waiting' \
             AND parent_id = (SELECT parent_id FROM sessions WHERE id = ?)",
        )
        .bind(format!("subagent:local-wait:{}", input.command_id))
        .bind(child)
        .bind(&input.delegated_by)
        .bind(child)
        .execute(&mut *tx)
        .await?;
    }
    Ok(())
}

/// Subagent sessions are created by the worker. Accept one when its first
/// event names a parent session that belongs to the same worker.
async fn create_subagent_session(
    tx: &mut sqlx::SqliteConnection,
    worker_id: WorkerId,
    session_id: &str,
    events: &[c6_proto::SessionEvent],
) -> anyhow::Result<bool> {
    let Some(c6_proto::session_event::Kind::Started(s)) = events.first().filter(|e| e.seq == 1).and_then(|e| e.kind.as_ref()) else {
        return Ok(false);
    };
    if s.parent_session_id.is_empty() {
        return Ok(false);
    }
    let parent = sqlx::query(
        "SELECT connection_id, model, effort, labels, worker_name, ssh_target, realm, instance, colour, tools, COALESCE(root_id, id) AS root FROM sessions WHERE id = ? AND worker_id = ?",
    )
    .bind(&s.parent_session_id)
    .bind(worker_id.to_string())
    .fetch_optional(&mut *tx)
    .await?;
    let Some(parent) = parent else { return Ok(false) };
    let now = c6_core::now_ms();
    // It runs on its own connection, model and effort (a subagent may run on
    // another connection than its parent's); a log from before subagents
    // named them: its parent's.
    let own = s.model.as_ref().filter(|m| !m.connection_id.is_empty());
    let connection_id = own.map_or_else(|| parent.get::<String, _>("connection_id"), |m| m.connection_id.clone());
    let effort = match own {
        Some(m) => Some(m.effort.clone()).filter(|e| !e.is_empty()),
        None => parent.get::<Option<String>, _>("effort"),
    };
    sqlx::query(
        "INSERT INTO sessions (id, worker_id, title, cwd, connection_id, model, status, created_at, updated_at, effort, parent_id, parent_call_id, \
         labels, worker_name, ssh_target, realm, agent, root_id, observed, instance, colour, tools) VALUES (?, ?, ?, ?, ?, ?, 'starting', ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(session_id)
    .bind(worker_id.to_string())
    .bind(if s.title.is_empty() { "Subagent" } else { &s.title })
    .bind(&s.cwd)
    .bind(connection_id)
    .bind(s.model.as_ref().map(|m| m.model.clone()).filter(|m| !m.is_empty()).unwrap_or_else(|| parent.get::<String, _>("model")))
    .bind(now)
    .bind(now)
    .bind(effort)
    .bind(&s.parent_session_id)
    .bind(&s.parent_call_id)
    .bind(parent.get::<String, _>("labels"))
    .bind(parent.get::<String, _>("worker_name"))
    .bind(parent.get::<String, _>("ssh_target"))
    // A subagent works in its parent's realm.
    .bind(parent.get::<String, _>("realm"))
    .bind(&s.agent)
    .bind(parent.get::<String, _>("root"))
    // Native children are mirrored. A topology assignment explicitly marks
    // worker-managed Tasks, even when the topology has no named lead role.
    .bind(s.tool_profile == "claude_code" && s.topology_role.is_empty() && s.topology_assignment.is_none())
    // And acts as the instance its parent acts as.
    .bind(parent.get::<String, _>("instance"))
    // And has its colour.
    .bind(parent.get::<String, _>("colour"))
    .bind(parent.get::<String, _>("tools"))
    .execute(&mut *tx)
    .await?;
    Ok(true)
}

/// The mark a new top-level session in `realm` takes: the one least used
/// among the realm's most recently active sessions (so the ones you have
/// open tell apart), the first such in `c6_api::marks::all`'s order.
async fn least_used_colour(tx: &mut sqlx::SqliteConnection, realm: &str) -> anyhow::Result<String> {
    let recent: Vec<String> = sqlx::query_scalar(concat!(
        "SELECT colour FROM sessions WHERE archived = 0 AND ",
        user_session_sql!(),
        " AND realm = ? ORDER BY updated_at DESC LIMIT ?",
    ))
    .bind(realm)
    .bind(c6_api::marks::COLOURS.len() as i64)
    .fetch_all(&mut *tx)
    .await?;
    Ok(c6_api::marks::pick(&recent))
}

// --- Commands -----------------------------------------------------------------

pub struct NewCommand<'a> {
    pub id: &'a str,
    pub session_id: &'a str,
    pub worker_id: WorkerId,
    pub data: Vec<u8>,
    pub text: Option<&'a str>,
}

/// Queues `c`: held when asked or while its session has held commands (so
/// it stays behind them), else pending.
pub(crate) async fn insert_command(tx: &mut sqlx::SqliteConnection, c: &NewCommand<'_>, held: bool) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO commands (id, session_id, worker_id, data, text, created_at, state, enqueued_after_seq, ownership_epoch) VALUES (?1, ?2, ?3, ?4, ?5, ?6, \
         CASE WHEN ?7 OR EXISTS (SELECT 1 FROM commands WHERE session_id = ?2 AND state = 'held') THEN 'held' ELSE 'pending' END, \
         COALESCE((SELECT last_seq FROM sessions WHERE id = ?2), 0), COALESCE((SELECT ownership_epoch FROM sessions WHERE id = ?2), 0))",
    )
    .bind(c.id)
    .bind(c.session_id)
    .bind(c.worker_id.to_string())
    .bind(&c.data)
    .bind(c.text)
    .bind(c6_core::now_ms())
    .bind(held)
    .execute(&mut *tx)
    .await
    .map_err(command_insert_error)?;
    crate::obligations::command(tx, c.id, &c.data, None).await?;
    Ok(())
}

fn command_insert_error(error: sqlx::Error) -> anyhow::Error {
    match error.as_database_error().map(|db| db.message()) {
        Some("session is moving") => crate::conflict("the session is moving; try again after it settles"),
        Some("session command has stale owner") => crate::conflict("the session's worker changed; refresh and try again"),
        _ => error.into(),
    }
}

impl Store {
    /// Rebuild the session-message rate window from durable commands once
    /// on head startup. Pending, delivered, rejected and withdrawn sends
    /// all used a slot. A restore's replay is not a new send.
    pub(crate) async fn recent_session_messages(
        &self,
        since: i64,
    ) -> anyhow::Result<std::collections::HashMap<String, std::collections::VecDeque<i64>>> {
        use c6_proto::{SessionCommand, session_command};

        let rows = sqlx::query(
            "SELECT c.created_at, c.data, previous.data AS previous_data FROM commands c \
             LEFT JOIN commands previous ON previous.seq = c.seq - 1 AND previous.session_id = c.session_id \
             WHERE c.created_at >= ? ORDER BY c.created_at, c.seq",
        )
        .bind(since)
        .fetch_all(&self.pool)
        .await?;
        let mut sent: std::collections::HashMap<String, std::collections::VecDeque<i64>> = Default::default();
        for row in rows {
            let data: Vec<u8> = row.get("data");
            let Ok(SessionCommand { kind: Some(session_command::Kind::Input(input)), .. }) = c6_proto::decode_stored_command(&data) else {
                continue;
            };
            if input.from_session_id.is_empty() {
                continue;
            }
            // replace_with_restore inserts Restore and its Input together
            // in that order, retaining the original send's command row.
            let previous: Option<Vec<u8>> = row.get("previous_data");
            if previous
                .as_deref()
                .and_then(|data| c6_proto::decode_stored_command(data).ok())
                .is_some_and(|c| matches!(c.kind, Some(session_command::Kind::Restore(_))))
            {
                continue;
            }
            sent.entry(input.from_session_id).or_default().push_back(row.get("created_at"));
        }
        Ok(sent)
    }

    pub async fn enqueue_command(&self, c: &NewCommand<'_>) -> anyhow::Result<()> {
        anyhow::ensure!(!self.is_incognito(c.session_id), "incognito commands must be sent live");
        let mut conn = self.pool.acquire().await?;
        insert_command(&mut conn, c, false).await
    }

    /// A handover needs an unmixed turn in the source session. Retry an
    /// existing deterministic command without writing a second input.
    pub(crate) async fn enqueue_task_handover(&self, c: &NewCommand<'_>, offered_for: &str) -> anyhow::Result<bool> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let existing: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM commands WHERE id = ? AND session_id = ?)")
            .bind(c.id)
            .bind(c.session_id)
            .fetch_one(&mut *tx)
            .await?;
        if existing {
            return Ok(true);
        }
        let ready: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM sessions WHERE id = ?1 AND worker_id = ?2 AND status = 'idle' AND archived = 0) \
            AND EXISTS(SELECT 1 FROM task_shifts WHERE session_id = ?1 AND command_id = ?3 AND offered = 1) \
            AND NOT EXISTS(SELECT 1 FROM commands WHERE session_id = ?1 AND state IN ('pending', 'held')) \
            AND NOT EXISTS(SELECT 1 FROM session_moves WHERE session_id = ?1 AND state NOT IN ('done', 'failed'))",
        )
        .bind(c.session_id)
        .bind(c.worker_id.to_string())
        .bind(offered_for)
        .fetch_one(&mut *tx)
        .await?;
        if ready {
            insert_command(&mut tx, c, false).await?;
        }
        tx.commit().await?;
        Ok(ready)
    }

    pub(crate) async fn enqueue_placement_command(&self, c: &NewCommand<'_>) -> anyhow::Result<bool> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let idle: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM sessions WHERE id = ?1 AND worker_id = ?2 AND status = 'idle' AND archived = 0) \
            AND NOT EXISTS(SELECT 1 FROM commands WHERE session_id = ?1 AND state IN ('pending', 'held')) \
            AND NOT EXISTS(SELECT 1 FROM session_moves WHERE session_id = ?1 AND state NOT IN ('done', 'failed'))",
        )
        .bind(c.session_id)
        .bind(c.worker_id.to_string())
        .fetch_one(&mut *tx)
        .await?;
        if idle {
            crate::agent_ops::link_placement_command(&mut tx, c.session_id, c.id).await?;
            insert_command(&mut tx, c, false).await?;
        }
        tx.commit().await?;
        Ok(idle)
    }

    /// Retiring delivery obligations and queuing their report are one
    /// transaction. A stable report id makes replay safe even after ack.
    pub async fn enqueue_subagent_report(&self, c: &NewCommand<'_>, inputs: &[String]) -> anyhow::Result<()> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        if let Some(tail) = c.id.strip_prefix("liveness:lost:") {
            use prost::Message;
            let cmd = c6_proto::SessionCommand::decode(c.data.as_slice())?;
            let Some(c6_proto::session_command::Kind::DelegationEnded(ended)) = cmd.kind else {
                anyhow::bail!("liveness loss must be a delegation report");
            };
            let (incident, _) = tail
                .strip_prefix(&ended.child_session_id)
                .and_then(|s| s.strip_prefix(':'))
                .and_then(|s| s.split_once(':'))
                .ok_or_else(|| anyhow::anyhow!("invalid liveness report ID"))?;
            // The child can continue after we read the report's obligations
            // and digest. Check the observation under the same write lock
            // that inserts the report and retires its exact waiters.
            let current: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM liveness_incidents i JOIN sessions s ON s.id = i.session_id \
                 WHERE i.id = ? AND i.session_id = ? AND i.kind = 'lost' AND i.resolved_at IS NULL \
                   AND i.last_seq = s.last_seq AND s.archived = 0 AND s.observed = 0 \
                   AND (i.worker_id IS NULL OR (i.worker_id = s.worker_id AND i.ownership_epoch = s.ownership_epoch)))",
            )
            .bind(incident)
            .bind(&ended.child_session_id)
            .fetch_one(&mut *tx)
            .await?;
            if !current {
                tx.rollback().await?;
                return Ok(());
            }
        }
        let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM commands WHERE id = ?)").bind(c.id).fetch_one(&mut *tx).await?;
        if !exists {
            insert_command(&mut tx, c, false).await?;
        }
        for input in inputs {
            sqlx::query("UPDATE remote_delegations SET state = 'reported' WHERE command_id = ? AND state = 'waiting'")
                .bind(input)
                .execute(&mut *tx)
                .await?;
        }
        if !exists {
            crate::obligations::outbox::register(&mut tx, c.id, inputs, c6_core::now_ms()).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// A durable, visible queue error, even when the report's parent has
    /// disappeared. It is never sent to a model as if it were user input.
    pub async fn subagent_report_failed(&self, c: &NewCommand<'_>, why: &str) -> anyhow::Result<()> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM commands WHERE id = ?)").bind(c.id).fetch_one(&mut *tx).await?;
        if !exists {
            insert_command(&mut tx, c, false).await?;
        }
        sqlx::query("UPDATE commands SET state = 'rejected', error = ? WHERE id = ?").bind(why).bind(c.id).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Sessions whose commands are held.
    pub async fn held_sessions(&self) -> anyhow::Result<Vec<String>> {
        Ok(sqlx::query_scalar("SELECT DISTINCT session_id FROM commands WHERE state = 'held'").fetch_all(&self.pool).await?)
    }

    /// Hands a session's held commands to delivery, in their order, with
    /// `create` (its Create's id and new data) replacing that one. They are
    /// queued anew, after anything a worker's connection was already sent.
    /// Returns how many there were.
    pub async fn release_held(&self, session_id: &str, create: Option<(&str, &[u8])>) -> anyhow::Result<usize> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let mut held: Vec<CommandRow> = sqlx::query_as("DELETE FROM commands WHERE session_id = ? AND state = 'held' RETURNING *")
            .bind(session_id)
            .fetch_all(&mut *tx)
            .await
            .map_err(command_insert_error)?;
        held.sort_by_key(|c| c.seq);
        for c in &held {
            let data = match create {
                Some((id, data)) if id == c.id => data,
                _ => &c.data,
            };
            sqlx::query(
                "INSERT INTO commands (id, session_id, worker_id, data, text, created_at, enqueued_after_seq, ownership_epoch) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(&c.id)
            .bind(&c.session_id)
            .bind(&c.worker_id)
            .bind(data)
            .bind(&c.text)
            .bind(c.created_at)
            .bind(c.enqueued_after_seq)
            .bind(c.ownership_epoch)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(held.len())
    }

    /// Fails a session whose commands are held, and them with it.
    pub async fn fail_held(&self, session_id: &str, reason: &str) -> anyhow::Result<()> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let now = c6_core::now_ms();
        sqlx::query("UPDATE sessions SET status = 'failed', error = ?, updated_at = ?, turn_ended_at = ? WHERE id = ?")
            .bind(reason)
            .bind(now)
            .bind(now)
            .bind(session_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE commands SET state = 'rejected', error = 'session failed to start' WHERE session_id = ? AND state = 'held'")
            .bind(session_id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Pending commands for a worker after `after_seq`, in delivery order.
    pub async fn pending_commands(&self, worker_id: WorkerId, after_seq: i64) -> anyhow::Result<Vec<CommandRow>> {
        self.pending_commands_through(worker_id, after_seq, i64::MAX).await
    }

    pub(crate) async fn pending_commands_through(
        &self,
        worker_id: WorkerId,
        after_seq: i64,
        through_seq: i64,
    ) -> anyhow::Result<Vec<CommandRow>> {
        Ok(sqlx::query_as("SELECT c.* FROM commands c WHERE c.worker_id = ? AND c.state = 'pending' AND c.seq > ? AND c.seq <= ? \
            AND NOT EXISTS(SELECT 1 FROM sessions s WHERE s.id = c.session_id AND (s.worker_id <> c.worker_id OR s.ownership_epoch <> c.ownership_epoch)) \
            AND NOT EXISTS(SELECT 1 FROM session_moves m WHERE m.session_id = c.session_id AND m.state NOT IN ('done', 'failed')) ORDER BY c.seq LIMIT 500")
            .bind(worker_id.to_string())
            .bind(after_seq)
            .bind(through_seq)
            .fetch_all(&self.pool)
            .await?)
    }

    /// The exact still-routable command that a worker deferred before its
    /// journal could record a receipt. No rejection state is written.
    pub(crate) async fn pending_rejected_seq(
        &self,
        worker_id: WorkerId,
        rejection: &c6_proto::CommandRejected,
    ) -> anyhow::Result<Option<i64>> {
        let Ok(epoch) = i64::try_from(rejection.ownership_epoch) else { return Ok(None) };
        Ok(sqlx::query_scalar(concat!(
            "SELECT c.seq FROM commands c JOIN sessions s ON s.id = c.session_id \
             WHERE c.id = ? AND c.session_id = ? AND c.worker_id = ? AND c.ownership_epoch = ? AND c.state = 'pending' \
             AND s.worker_id = c.worker_id AND s.ownership_epoch = c.ownership_epoch AND ",
            without_active_session_move!(),
        ))
        .bind(&rejection.command_id)
        .bind(&rejection.session_id)
        .bind(worker_id.to_string())
        .bind(epoch)
        .fetch_optional(&self.pool)
        .await?)
    }

    /// Inputs not yet applied (or rejected) for a session, oldest first.
    pub async fn queued_inputs(&self, session_id: &str) -> anyhow::Result<Vec<CommandRow>> {
        Ok(sqlx::query_as("SELECT * FROM commands WHERE session_id = ? AND state != 'done' AND text IS NOT NULL ORDER BY seq")
            .bind(session_id)
            .fetch_all(&self.pool)
            .await?)
    }

    /// The session's queued messages from one of them on, in queue order:
    /// the anchor and every message queued after it (other queued
    /// operations, which carry no text, are left alone). `None` if the
    /// anchor is not a queued message of the session.
    pub async fn pending_tail(&self, session_id: &str, anchor: &str) -> anyhow::Result<Option<Vec<CommandRow>>> {
        let Some(seq) = sqlx::query("SELECT seq FROM commands WHERE id = ? AND session_id = ? AND state = 'pending' AND text IS NOT NULL")
            .bind(anchor)
            .bind(session_id)
            .fetch_optional(&self.pool)
            .await?
            .map(|r| r.get::<i64, _>(0))
        else {
            return Ok(None);
        };
        let rows = sqlx::query_as(
            "SELECT * FROM commands WHERE session_id = ? AND state = 'pending' AND text IS NOT NULL AND seq >= ? ORDER BY seq",
        )
        .bind(session_id)
        .bind(seq)
        .fetch_all(&self.pool)
        .await?;
        Ok(Some(rows))
    }

    /// Marks a pending command rejected. A rejected `Create` fails the
    /// session and everything queued behind it. Returns the session id.
    #[cfg(test)]
    pub async fn reject_command(&self, worker_id: WorkerId, id: &str, reason: &str) -> anyhow::Result<Option<String>> {
        self.reject_command_at_epoch(worker_id, id, None, 0, reason).await
    }

    pub(crate) async fn reject_command_at_epoch(
        &self,
        worker_id: WorkerId,
        id: &str,
        session_id: Option<&str>,
        ownership_epoch: i64,
        reason: &str,
    ) -> anyhow::Result<Option<String>> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let Some(row) = sqlx::query(
            "UPDATE commands SET state = 'rejected', error = ?1 \
            WHERE id = ?2 AND worker_id = ?3 AND ownership_epoch = ?4 AND (?5 IS NULL OR session_id = ?5) AND state = 'pending' \
            AND EXISTS (SELECT 1 FROM sessions s WHERE s.id = commands.session_id AND s.worker_id = ?3 AND s.ownership_epoch = ?4) \
            AND NOT EXISTS (SELECT 1 FROM session_moves m WHERE m.session_id = commands.session_id AND m.state NOT IN ('done', 'failed')) \
            RETURNING session_id, data",
        )
        .bind(reason)
        .bind(id)
        .bind(worker_id.to_string())
        .bind(ownership_epoch)
        .bind(session_id)
        .fetch_optional(&mut *tx)
        .await?
        else {
            return Ok(None);
        };
        let session_id: String = row.get("session_id");
        let kind = c6_proto::decode_stored_command(&row.get::<Vec<u8>, _>("data")).ok().and_then(|c| c.kind);
        if let Some(c6_proto::session_command::Kind::DelegationEnded(d)) = kind {
            // A rejected report is not a failed Create. Keep its parent
            // usable and show the actual delivery failure in its queue.
            sqlx::query("UPDATE commands SET text = ? WHERE id = ?")
                .bind(format!("Subagent report delivery failed: report from {}. {reason}", d.child_session_id))
                .bind(id)
                .execute(&mut *tx)
                .await?;
        } else if matches!(kind, Some(c6_proto::session_command::Kind::ChangePlace(_))) {
            sqlx::query("UPDATE commands SET text = 'Placement change refused' WHERE id = ?").bind(id).execute(&mut *tx).await?;
            crate::agent_ops::finish_placement_command(&mut tx, &session_id, id, Err(reason)).await?;
        } else if matches!(kind, Some(c6_proto::session_command::Kind::Create(_))) {
            // Rewind and other controls also have no text. Only a rejected
            // Create means the session could not start.
            let now = c6_core::now_ms();
            sqlx::query("UPDATE sessions SET status = 'failed', error = ?, updated_at = ?, turn_ended_at = ? WHERE id = ?")
                .bind(reason)
                .bind(now)
                .bind(now)
                .bind(&session_id)
                .execute(&mut *tx)
                .await?;
            sqlx::query(
                "UPDATE commands SET state = 'rejected', error = 'session failed to start' WHERE session_id = ? AND state = 'pending'",
            )
            .bind(&session_id)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(Some(session_id))
    }

    /// Head-authored input provenance survives delivery and a head restart,
    /// including old commands that encoded human_origin at fork-only tag 16.
    /// No text/label heuristics: pre-change commands have no such metadata.
    pub(crate) async fn input_origins(
        &self,
        session_id: &str,
        command_ids: &[&str],
    ) -> anyhow::Result<std::collections::HashMap<String, InputOrigin>> {
        use c6_proto::session_command;
        let mut origins = std::collections::HashMap::new();
        if command_ids.is_empty() {
            return Ok(origins);
        }
        let mut query = sqlx::QueryBuilder::<sqlx::Sqlite>::new("SELECT id, data FROM commands WHERE session_id = ");
        query.push_bind(session_id).push(" AND id IN (");
        let mut ids = query.separated(", ");
        for id in command_ids {
            ids.push_bind(id);
        }
        query.push(")");
        for (id, data) in query.build_query_as::<(String, Vec<u8>)>().fetch_all(&self.pool).await? {
            let command = c6_proto::decode_stored_command(&data)?;
            if command.session_id == session_id
                && command.command_id == id
                && let Some(session_command::Kind::Input(input)) = command.kind
                && (input.human_origin || input.task_card_origin != 0)
            {
                origins.insert(id, InputOrigin { human: input.human_origin, task_card: input.task_card_origin });
            }
        }
        Ok(origins)
    }

    /// A head-created session's first durable command is its Create spec.
    /// Imported and locally delegated sessions need not have such a command.
    pub(crate) async fn created_spec(&self, session_id: &str) -> anyhow::Result<Option<c6_proto::CreateSession>> {
        let data: Option<Vec<u8>> = sqlx::query_scalar("SELECT data FROM commands WHERE session_id = ? ORDER BY seq LIMIT 1")
            .bind(session_id)
            .fetch_optional(&self.pool)
            .await?;
        let Some(data) = data else { return Ok(None) };
        match c6_proto::decode_stored_command(&data)?.kind {
            Some(c6_proto::session_command::Kind::Create(spec)) => Ok(Some(spec)),
            _ => Ok(None),
        }
    }

    /// A pending input's text, creation time and encoded command.
    pub async fn pending_input(&self, command_id: &str) -> anyhow::Result<Option<(String, i64, Vec<u8>)>> {
        Ok(sqlx::query("SELECT text, created_at, data FROM commands WHERE id = ? AND state = 'pending'")
            .bind(command_id)
            .fetch_optional(&self.pool)
            .await?
            .map(|r| (r.get::<Option<String>, _>("text").unwrap_or_default(), r.get("created_at"), r.get::<Vec<u8>, _>("data"))))
    }

    /// Original uploads for a pending input, or its already-recorded User.
    /// Prefer the source command: workers may add mentioned files to User.
    /// The fallback streams only the command's enqueue floor through a captured
    /// highwater (legacy/imported messages without a command start at zero).
    /// Nothing is retired or changed, and no write transaction holds the scan.
    pub(crate) async fn message_attachments(
        &self,
        session_id: &str,
        command_id: &str,
    ) -> anyhow::Result<Option<Vec<c6_proto::Attachment>>> {
        use futures::TryStreamExt;
        use prost::Message;

        if command_id.is_empty() {
            return Ok(None);
        }
        let mut conn = self.pool.acquire().await?;
        let row = sqlx::query(
            "SELECT s.last_seq, c.data, c.state, c.enqueued_after_seq FROM sessions s \
             LEFT JOIN commands c ON c.session_id = s.id AND c.id = ? WHERE s.id = ?",
        )
        .bind(command_id)
        .bind(session_id)
        .fetch_optional(&mut *conn)
        .await?;
        let Some(row) = row else { return Ok(None) };
        let source = row.get::<Option<Vec<u8>>, _>("data").map(|data| c6_proto::decode_stored_command(&data)).transpose()?;
        let uploads = source.and_then(|c| {
            if c.session_id != session_id || c.command_id != command_id {
                return None;
            }
            match c.kind {
                Some(c6_proto::session_command::Kind::Input(input)) => Some(input.attachments),
                _ => None,
            }
        });
        if matches!(row.get::<Option<String>, _>("state").as_deref(), Some("pending" | "held")) && uploads.is_some() {
            return Ok(uploads);
        }
        let mut rows = sqlx::query("SELECT data FROM events WHERE session_id = ? AND seq > ? AND seq <= ? ORDER BY seq")
            .bind(session_id)
            .bind(row.get::<Option<i64>, _>("enqueued_after_seq").unwrap_or(0))
            .bind(row.get::<i64, _>("last_seq"))
            .fetch(&mut *conn);
        while let Some(row) = rows.try_next().await? {
            let event = c6_proto::SessionEvent::decode(row.get::<Vec<u8>, _>("data").as_slice())?;
            if let Some(c6_proto::session_event::Kind::User(user)) = event.kind
                && user.command_id == command_id
            {
                return Ok(Some(uploads.unwrap_or(user.attachments)));
            }
        }
        Ok(None)
    }

    /// Retires a rejected input and queues a restore followed by a copy of it.
    pub async fn replace_with_restore(
        &self,
        old_id: &str,
        restore: &NewCommand<'_>,
        input: &NewCommand<'_>,
        epoch: i64,
    ) -> anyhow::Result<bool> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let retired = sqlx::query("UPDATE commands SET state = 'done' WHERE id = ?1 AND session_id = ?2 AND worker_id = ?3 AND ownership_epoch = ?4 AND state = 'pending' \
            AND EXISTS (SELECT 1 FROM sessions WHERE id = ?2 AND worker_id = ?3 AND ownership_epoch = ?4) \
            AND NOT EXISTS (SELECT 1 FROM session_moves WHERE session_id = ?2 AND state NOT IN ('done', 'failed'))")
            .bind(old_id).bind(restore.session_id).bind(restore.worker_id.to_string()).bind(epoch).execute(&mut *tx).await?;
        if retired.rows_affected() != 1 {
            return Ok(false);
        }
        insert_command(&mut tx, restore, false).await?;
        insert_command(&mut tx, input, false).await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Clears rejected inputs from a session's queue (the user dismissed them).
    pub async fn dismiss_rejected(&self, session_id: &str) -> anyhow::Result<()> {
        sqlx::query("UPDATE commands SET state = 'done' WHERE session_id = ? AND state = 'rejected'")
            .bind(session_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Rewrites a queued input in place (the user edited it). `false` if it
    /// is no longer pending (delivered, or canceled, in the meantime).
    pub async fn update_pending_command(&self, id: &str, data: &[u8], text: Option<&str>) -> anyhow::Result<bool> {
        let r = sqlx::query("UPDATE commands SET data = ?, text = ? WHERE id = ? AND state = 'pending'")
            .bind(data)
            .bind(text)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(r.rows_affected() > 0)
    }

    /// Cancels a queued input (the user withdrew it): it is never delivered.
    /// `false` if it is no longer pending.
    pub async fn cancel_pending_command(&self, id: &str) -> anyhow::Result<bool> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let session: Option<String> =
            sqlx::query_scalar("UPDATE commands SET state = 'done' WHERE id = ? AND state = 'pending' RETURNING session_id")
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?;
        if let Some(session) = &session {
            crate::obligations::exact::command_cancelled(&mut tx, session, id).await?;
        }
        tx.commit().await?;
        Ok(session.is_some())
    }

    /// A durable UserMessage means the worker already owns this input,
    /// regardless of stale pending metadata. Read the authoritative log,
    /// not the asynchronously backfilled analytics index. A command that
    /// disappeared or stopped being pending is also unavailable to take back.
    pub(crate) async fn input_recorded(&self, session_id: &str, command_id: &str) -> anyhow::Result<bool> {
        Ok(self.check_pending_input(session_id, command_id).await?.is_none())
    }

    /// Retires only this still-pending, unrecorded input after the worker
    /// confirms inbox cancellation. Decode the bounded log outside the write
    /// transaction; a cheap highwater recheck refuses concurrent log changes.
    pub(crate) async fn take_back_pending_input(&self, session_id: &str, command_id: &str) -> anyhow::Result<bool> {
        let Some(check) = self.check_pending_input(session_id, command_id).await? else { return Ok(false) };
        self.retire_checked_input(session_id, command_id, check).await
    }

    async fn check_pending_input(&self, session_id: &str, command_id: &str) -> anyhow::Result<Option<InputCheck>> {
        let mut conn = self.pool.acquire().await?;
        let row = sqlx::query(
            "SELECT c.enqueued_after_seq, s.last_seq FROM commands c JOIN sessions s ON s.id = c.session_id \
             WHERE c.id = ? AND c.session_id = ? AND c.state = 'pending'",
        )
        .bind(command_id)
        .bind(session_id)
        .fetch_optional(&mut *conn)
        .await?;
        let Some(row) = row else { return Ok(None) };
        let check = InputCheck { after_seq: row.get("enqueued_after_seq"), through_seq: row.get("last_seq") };
        if input_recorded_on(&mut conn, session_id, command_id, check).await? { Ok(None) } else { Ok(Some(check)) }
    }

    async fn retire_checked_input(&self, session_id: &str, command_id: &str, check: InputCheck) -> anyhow::Result<bool> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let retired = sqlx::query(
            "UPDATE commands SET state = 'done' WHERE id = ?1 AND session_id = ?2 AND state = 'pending' \
             AND enqueued_after_seq = ?3 AND EXISTS (SELECT 1 FROM sessions WHERE id = ?2 AND last_seq = ?4)",
        )
        .bind(command_id)
        .bind(session_id)
        .bind(check.after_seq)
        .bind(check.through_seq)
        .execute(&mut *tx)
        .await?
        .rows_affected()
            > 0;
        if retired {
            crate::obligations::exact::command_cancelled(&mut tx, session_id, command_id).await?;
        }
        tx.commit().await?;
        Ok(retired)
    }
}

#[derive(Clone, Copy)]
struct InputCheck {
    after_seq: i64,
    through_seq: i64,
}

async fn input_recorded_on(
    conn: &mut sqlx::SqliteConnection,
    session_id: &str,
    command_id: &str,
    check: InputCheck,
) -> anyhow::Result<bool> {
    use futures::TryStreamExt;
    use prost::Message;

    let mut rows = sqlx::query("SELECT data FROM events WHERE session_id = ? AND seq > ? AND seq <= ? ORDER BY seq")
        .bind(session_id)
        .bind(check.after_seq)
        .bind(check.through_seq)
        .fetch(conn);
    while let Some(row) = rows.try_next().await? {
        let event = c6_proto::SessionEvent::decode(row.get::<Vec<u8>, _>("data").as_slice())?;
        if matches!(event.kind, Some(c6_proto::session_event::Kind::User(u)) if u.command_id == command_id) {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) async fn assert_parent_walk_plan(sql: &str, bindings: &[Option<&str>]) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("head.db")).await.unwrap();
        // Only production SQL from the tests below; values remain bound.
        let mut query = sqlx::query(sqlx::AssertSqlSafe(format!("EXPLAIN QUERY PLAN {sql}")));
        for value in bindings {
            query = query.bind(*value);
        }
        let rows = query.fetch_all(&store.pool).await.unwrap();
        let plan: Vec<(i64, i64, String)> = rows.iter().map(|r| (r.get(0), r.get(1), r.get(3))).collect();
        store.pool.close().await;
        let recursive = |mut parent: i64| {
            while let Some((_, next, detail)) = plan.iter().find(|(id, _, _)| *id == parent) {
                if detail == "RECURSIVE STEP" {
                    return true;
                }
                parent = *next;
            }
            false
        };
        let steps: Vec<_> = plan.iter().filter(|(_, parent, _)| recursive(*parent)).map(|(_, _, detail)| detail).collect();
        assert!(steps.iter().any(|s| s.contains("sessions_by_parent") && s.contains("parent_id=?")), "{plan:#?}");
        assert!(!steps.iter().any(|s| s.contains("sessions_realm")), "{plan:#?}");
    }

    #[tokio::test]
    async fn same_realm_tree_walk_uses_parent_index() {
        assert_parent_walk_plan(concat!(same_realm_tree_sql!(), "SELECT id FROM tree"), &[Some("fixture")]).await;
    }

    #[tokio::test]
    async fn topology_assignment_marks_a_roleless_native_task_as_worker_managed() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("head.db")).await.unwrap();
        let worker = WorkerId::new();
        store.create_session(&session("parent", worker), &[], false).await.unwrap();
        let mut tx = store.pool.begin().await.unwrap();
        for (id, assignment, observed) in [
            ("native-child", None, true),
            (
                "topology-task",
                Some(c6_proto::TopologyAssignment { topology_json: "{\"id\":\"widget\",\"revision\":1}".into(), ..Default::default() }),
                false,
            ),
        ] {
            let event = c6_proto::SessionEvent {
                seq: 1,
                kind: Some(c6_proto::session_event::Kind::Started(c6_proto::SessionStarted {
                    parent_session_id: "parent".into(),
                    parent_call_id: id.into(),
                    tool_profile: "claude_code".into(),
                    topology_assignment: assignment,
                    ..Default::default()
                })),
                ..Default::default()
            };
            assert!(create_subagent_session(&mut tx, worker, id, &[event]).await.unwrap());
            let actual: bool = sqlx::query_scalar("SELECT observed FROM sessions WHERE id = ?").bind(id).fetch_one(&mut *tx).await.unwrap();
            assert_eq!(actual, observed, "{id}");
        }
    }

    #[tokio::test]
    async fn build_folder_archive_clock_is_durable_and_only_rearms_after_unarchive() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("head.db");
        let store = Store::open(&path).await.unwrap();
        let worker = WorkerId::new();
        store.create_session(&session("parent", worker), &[], false).await.unwrap();
        let mut child = session("child", worker);
        child.parent_id = Some("parent".into());
        store.create_session(&child, &[], false).await.unwrap();
        store.set_archived_at("parent", true, 100).await.unwrap();
        store.set_archived_at("parent", true, 200).await.unwrap();
        let archived: Vec<Option<i64>> =
            sqlx::query_scalar("SELECT archived_at_ms FROM sessions ORDER BY id").fetch_all(&store.pool).await.unwrap();
        assert_eq!(archived, [Some(100), Some(100)]);
        store.set_archived_at("parent", false, 300).await.unwrap();
        let archived: Vec<Option<i64>> =
            sqlx::query_scalar("SELECT archived_at_ms FROM sessions ORDER BY id").fetch_all(&store.pool).await.unwrap();
        assert_eq!(archived, [None, None]);
        store.set_archived_at("parent", true, 400).await.unwrap();
        store.pool.close().await;
        let store = Store::open(&path).await.unwrap();
        store.set_archived_at("parent", true, 500).await.unwrap();
        let archived: Vec<Option<i64>> =
            sqlx::query_scalar("SELECT archived_at_ms FROM sessions ORDER BY id").fetch_all(&store.pool).await.unwrap();
        assert_eq!(archived, [Some(400), Some(400)]);
        store.pool.close().await;
    }

    #[tokio::test]
    async fn archive_and_continue_follow_real_same_realm_ancestry() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("head.db")).await.unwrap();
        let worker = WorkerId::new();
        for (id, parent) in [
            ("root", None),
            ("outsider", None),
            ("child", Some("root")),
            ("sibling", Some("root")),
            ("leaf", Some("child")),
            ("foreign", Some("root")),
        ] {
            let mut row = session(id, worker);
            row.parent_id = parent.map(str::to_owned);
            // A cached root id is not authorization to reopen another tree.
            row.root_id = Some("root".into());
            if id == "foreign" {
                row.realm = "root".into();
            }
            store.create_session(&row, &[], false).await.unwrap();
        }
        let state = || sqlx::query_as::<_, (String, i64)>("SELECT id, archived FROM sessions ORDER BY id").fetch_all(&store.pool);
        store.set_archived_at("root", true, 1).await.unwrap();
        assert_eq!(store.unarchive_to_continue("outsider", "leaf").await.unwrap(), None);
        assert_eq!(store.unarchive_to_continue("foreign", "root").await.unwrap(), None);
        let before: Vec<_> = state().await.unwrap();
        assert_eq!(
            before.iter().filter(|(_, a)| *a != 0).map(|(id, _)| id.as_str()).collect::<Vec<_>>(),
            ["child", "leaf", "root", "sibling"]
        );

        assert_eq!(store.unarchive_to_continue("child", "leaf").await.unwrap(), Some(true));
        assert_eq!(store.unarchive_to_continue("child", "leaf").await.unwrap(), Some(false));
        let after: Vec<_> = state().await.unwrap();
        assert!(after.iter().all(|(_, a)| *a == 0), "continuation restores siblings too");
        store.set_archived_at("root", true, 2).await.unwrap();
        assert_eq!(store.unarchive_to_continue("sibling", "root").await.unwrap(), Some(true));
        assert_eq!(store.session("sibling").await.unwrap().unwrap().archived, 0);
        assert_eq!(store.session("root").await.unwrap().unwrap().archived, 0);
    }

    /// Actual fork wire bytes, not a new-schema input with a renamed field.
    pub(crate) fn legacy_input_command(command_id: &str, session_id: &str, mut input: c6_proto::UserInput) -> Vec<u8> {
        use prost::Message;

        assert!(input.prompt.is_empty(), "the fork had no input prompt field");
        let human = input.human_origin;
        input.human_origin = false;
        let mut payload = input.encode_to_vec();
        if human {
            payload.extend_from_slice(&[0x80, 0x01, 0x01]); // bool human_origin = 16
        }
        let mut data =
            c6_proto::SessionCommand { command_id: command_id.into(), session_id: session_id.into(), ..Default::default() }.encode_to_vec();
        prost::encoding::bytes::encode(11, &payload, &mut data);
        data
    }

    /// A full raw conversation with a withdrawn turn (including a summary),
    /// a replacement, and a second rewind. Used by model-context readers.
    pub(crate) fn rewind_history() -> Vec<c6_proto::SessionEvent> {
        use c6_proto::{AssistantMessage, ContentBlock, SessionEvent, UserMessage, content_block, session_event::Kind};
        let user = |text: &str| Kind::User(UserMessage { text: text.into(), ..Default::default() });
        let answer = |turn, text: &str| {
            Kind::Assistant(AssistantMessage {
                turn,
                blocks: vec![ContentBlock { block: Some(content_block::Block::Text(text.into())), ..Default::default() }],
                ..Default::default()
            })
        };
        [
            Kind::Started(Default::default()),
            user("KEEP original user question"),
            Kind::TurnStarted(c6_proto::TurnStarted { turn: 1, ..Default::default() }),
            answer(1, "KEEP_ANSWER"),
            Kind::TurnEnded(c6_proto::TurnEnded { turn: 1, reason: c6_proto::TurnEndReason::Completed as i32 }),
            user("DROP_PRIVATE withdrawn question"),
            Kind::TurnStarted(c6_proto::TurnStarted { turn: 2, ..Default::default() }),
            answer(2, "PRIVATE_WITHDRAWN_ANSWER"),
            Kind::ToolResult(c6_proto::ToolResult { output: "PRIVATE_TOOL_RESULT".into(), ..Default::default() }),
            Kind::Compaction(c6_proto::Compaction { summary: "PRIVATE_SUMMARY".into(), ..Default::default() }),
            Kind::TurnEnded(c6_proto::TurnEnded { turn: 2, reason: c6_proto::TurnEndReason::Completed as i32 }),
            Kind::Rewound(c6_proto::Rewound { to_seq: 6, ..Default::default() }),
            user("KEEP replacement user question"),
            Kind::TurnStarted(c6_proto::TurnStarted { turn: 3, ..Default::default() }),
            answer(3, "KEEP_REPLACEMENT_ANSWER"),
            Kind::TurnEnded(c6_proto::TurnEnded { turn: 3, reason: c6_proto::TurnEndReason::Completed as i32 }),
            user("DROP_PRIVATE again"),
            answer(4, "PRIVATE_WITHDRAWN_AGAIN"),
            Kind::Rewound(c6_proto::Rewound { to_seq: 17, ..Default::default() }),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, kind)| SessionEvent { seq: i as u64 + 1, ts_ms: i as i64, kind: Some(kind) })
        .collect()
    }

    pub(crate) async fn insert_events(store: &Store, id: &str, events: &[c6_proto::SessionEvent]) {
        use prost::Message;
        for e in events {
            sqlx::query("INSERT INTO events (session_id, seq, ts, data) VALUES (?, ?, ?, ?)")
                .bind(id)
                .bind(e.seq as i64)
                .bind(e.ts_ms)
                .bind(e.encode_to_vec())
                .execute(&store.pool)
                .await
                .unwrap();
        }
    }

    fn session(id: &str, worker_id: WorkerId) -> SessionRow {
        SessionRow {
            incognito: false,
            id: id.into(),
            worker_id: worker_id.to_string(),
            ownership_epoch: 0,
            title: "t".into(),
            cwd: String::new(),
            connection_id: "c".into(),
            model: "m".into(),
            status: "starting".into(),
            error: None,
            effort: None,
            parent_id: None,
            parent_call_id: None,
            fork_seq: None,
            created_at: 0,
            updated_at: 0,
            last_seq: 0,
            archived: 0,
            labels: "[]".into(),
            worker_name: "w".into(),
            repo: String::new(),
            folder: String::new(),
            home: String::new(),
            ssh_target: String::new(),
            awaiting: 0,
            notice_waiting_at: None,
            notices_proceeding: false,
            subagent_model: String::new(),
            subagent_connection_id: String::new(),
            subagent_effort: String::new(),
            topology_models: "{}".into(),
            tools: "[]".into(),
            realm: "home".into(),
            agent: String::new(),
            end_reason: String::new(),
            root_id: None,
            observed: false,
            instance: String::new(),
            colour: String::new(),
            remote_template: String::new(),
        }
    }

    fn command<'a>(id: &'a str, session_id: &'a str, worker_id: WorkerId, text: Option<&'a str>) -> NewCommand<'a> {
        NewCommand { id, session_id, worker_id, data: id.as_bytes().to_vec(), text }
    }

    async fn exact_input(store: &Store, worker: WorkerId, session: &str, id: &str) {
        use prost::Message;
        let data = c6_proto::SessionCommand {
            command_id: id.into(),
            session_id: session.into(),
            kind: Some(c6_proto::session_command::Kind::Input(c6_proto::UserInput { text: "work".into(), ..Default::default() })),
            ..Default::default()
        }
        .encode_to_vec();
        store.enqueue_command(&NewCommand { id, session_id: session, worker_id: worker, data, text: Some("work") }).await.unwrap();
    }

    #[tokio::test]
    async fn typed_subscription_projects_exact_outcome_and_receipts_without_settling_its_target() {
        use c6_proto::{NoticeQueued, SessionEvent, SubscriptionWait, TaskNotice, UserMessage, session_event::Kind};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("head.db");
        let store = Store::open(&path).await.unwrap();
        let worker = WorkerId::new();
        store.create_session(&session("s", worker), &[], false).await.unwrap();
        store.create_session(&session("other", worker), &[], false).await.unwrap();
        let wait = SubscriptionWait {
            registration_id: "registration-a".into(),
            command_id: "subscription:call".into(),
            target: "capability:run".into(),
            condition: "progress".into(),
            expires_at_ms: 900000,
            ..Default::default()
        };
        let event = |seq, kind| SessionEvent { seq, ts_ms: seq as i64, kind: Some(kind) };
        let attached = event(1, Kind::SubscriptionWait(wait.clone()));
        store.ingest(worker, "s", std::slice::from_ref(&attached)).await.unwrap();
        store.ingest(worker, "s", &[attached]).await.unwrap();
        let initial: (String, Option<i64>, Option<i64>, i64) = sqlx::query_as(
            "SELECT state,started_at,deadline_at,revision FROM obligations WHERE kind='subscription' AND owner_session_id='s'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(initial.0, "started");
        assert!(initial.1.is_some());
        assert_eq!(initial.2, Some(wait.expires_at_ms));
        let legacy = |seq, call: &str| {
            event(
                seq,
                Kind::ToolResult(c6_proto::ToolResult {
                    call_id: call.into(),
                    tool: "wait_for".into(),
                    output: c6_tools::subscriptions::WAIT_ACCEPTED.into(),
                    ..Default::default()
                }),
            )
        };
        let mut conn = store.pool().acquire().await.unwrap();
        assert!(crate::idle::subscription_wait(&mut conn, "s", &[legacy(2, "call")]).await.unwrap());
        assert!(crate::idle::subscription_wait(&mut conn, "s", &[]).await.unwrap(), "rewind does not erase the typed promise");
        assert!(!crate::idle::subscription_wait(&mut conn, "other", &[]).await.unwrap());
        drop(conn);
        let result = |wait: SubscriptionWait| {
            Kind::NoticeQueued(NoticeQueued {
                command_id: wait.command_id.clone(),
                task_notice: Some(TaskNotice { subscription: Some(wait), ..Default::default() }),
                ..Default::default()
            })
        };
        let mut forged = wait.clone();
        forged.target = "capability:unrelated".into();
        forged.outcome = "matched".into();
        store.ingest(worker, "s", &[event(2, result(forged))]).await.unwrap();
        let state: String = sqlx::query_scalar("SELECT state FROM obligations WHERE kind='subscription' AND owner_session_id='s'")
            .fetch_one(store.pool())
            .await
            .unwrap();
        assert_eq!(state, "started", "a mismatched result cannot settle another registration");
        let mut matched = wait.clone();
        matched.outcome = "matched".into();
        store.ingest(worker, "other", &[event(1, result(matched.clone()))]).await.unwrap();
        store.ingest(worker, "s", &[event(3, result(matched))]).await.unwrap();
        let row: (String, String, Option<i64>, Option<i64>) = sqlx::query_as(
            "SELECT state,outcome,delivered_at,acknowledged_at FROM obligations WHERE kind='subscription' AND owner_session_id='s'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(row, ("finished".into(), "matched".into(), None, None));
        let mut conn = store.pool().acquire().await.unwrap();
        assert!(
            !crate::idle::subscription_wait(&mut conn, "s", &[legacy(2, "call")]).await.unwrap(),
            "typed result and legacy queued-result semantics agree"
        );
        assert!(crate::idle::subscription_wait(&mut conn, "s", &[legacy(20, "after-downgrade")]).await.unwrap());
        let legacy_result =
            event(21, Kind::NoticeQueued(NoticeQueued { command_id: "subscription:after-downgrade".into(), ..Default::default() }));
        assert!(!crate::idle::subscription_wait(&mut conn, "s", &[legacy(20, "after-downgrade"), legacy_result]).await.unwrap());
        drop(conn);
        store
            .ingest(
                worker,
                "s",
                &[event(4, Kind::InputDelivered(c6_proto::InputDelivered { command_id: wait.command_id.clone(), ..Default::default() }))],
            )
            .await
            .unwrap();
        let row: (String, Option<i64>) = sqlx::query_as("SELECT state,acknowledged_at FROM obligations WHERE kind='subscription'")
            .fetch_one(store.pool())
            .await
            .unwrap();
        assert_eq!(row, ("delivered".into(), None));
        let delivered = event(5, Kind::User(UserMessage { command_id: wait.command_id.clone(), ..Default::default() }));
        store.ingest(worker, "s", &[delivered]).await.unwrap();
        let state: String =
            sqlx::query_scalar("SELECT state FROM obligations WHERE kind='subscription'").fetch_one(store.pool()).await.unwrap();
        assert_eq!(state, "delivered", "an unbound User record does not prove consumption");
        let consumed = event(
            6,
            Kind::TurnStarted(c6_proto::TurnStarted { turn: 1, command_ids: vec![wait.command_id.clone()], ..Default::default() }),
        );
        store.ingest(worker, "s", std::slice::from_ref(&consumed)).await.unwrap();
        store.ingest(worker, "s", &[consumed]).await.unwrap();
        store.pool().close().await;
        let store = Store::open(&path).await.unwrap();
        let row: (String, String, Option<i64>, i64) = sqlx::query_as(
            "SELECT state,outcome,acknowledged_at,(SELECT count(*) FROM obligation_events e WHERE e.obligation_id=o.id AND source_event='exact:started') \
             FROM obligations o WHERE kind='subscription'",
        ).fetch_one(store.pool()).await.unwrap();
        assert_eq!(row.0, "acknowledged");
        assert_eq!(row.1, "matched");
        assert!(row.2.is_some());
        assert_eq!(row.3, 1);
        let n: i64 =
            sqlx::query_scalar("SELECT count(*) FROM obligations WHERE kind!='subscription'").fetch_one(store.pool()).await.unwrap();
        assert_eq!(n, 0, "a progress result must not invent or finish an obligation for its target");
    }

    #[tokio::test]
    async fn card_projection_keeps_native_dispositions_distinct_and_requires_session_answer_receipts() {
        use c6_proto::{SessionEvent, TurnStarted, session_event::Kind};
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("head.db")).await.unwrap();
        let worker = WorkerId::new();
        store.create_session(&session("s", worker), &[], false).await.unwrap();
        for (id, reference) in [(1_i64, "native:effect"), (2, "session:s:request-identity"), (3, "session:s")] {
            sqlx::query("INSERT INTO decisions(id,kind,title,source,created_at,updated_at,realm,state,ref,context) VALUES(?,'question','Synthetic ruling','you',1,1,'home','open',?,json_object('session','s'))")
                .bind(id).bind(reference).execute(store.pool()).await.unwrap();
        }
        sqlx::query("UPDATE decisions SET state='expired',answer=json_object('option','Default'),updated_at=2 WHERE id=1")
            .execute(store.pool())
            .await
            .unwrap();
        let row: (String, String, Option<i64>) =
            sqlx::query_as("SELECT state,outcome,acknowledged_at FROM obligations WHERE kind='decision' AND idempotency_key='1'")
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(row, ("acknowledged".into(), "default".into(), Some(2)));
        sqlx::query("UPDATE decisions SET state='open',answer=NULL,updated_at=7 WHERE id=1").execute(store.pool()).await.unwrap();
        sqlx::query("UPDATE decisions SET state='expired',answer=json_object('option','Default','_effect_failed',json('true')),updated_at=8 WHERE id=1")
            .execute(store.pool()).await.unwrap();
        let row: (String, String, Option<i64>, Option<String>) = sqlx::query_as(
            "SELECT state,outcome,acknowledged_at,last_error FROM obligations WHERE kind='decision' AND idempotency_key='1'",
        )
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(row, ("finished".into(), "effect_failed".into(), None, Some("decision_effect_unconfirmed".into())));
        let mut tx = store.pool().begin_with("BEGIN IMMEDIATE").await.unwrap();
        assert!(crate::obligations::cards::prepare_answer(&mut tx, 2, 1, "other", "wrong-answer", "The answer").await.is_err());
        assert!(!crate::obligations::cards::prepare_answer(&mut tx, 2, 1, "s", "answer-2", "The answer").await.unwrap());
        tx.commit().await.unwrap();
        // A destination receipt can beat the card's outcome commit.
        let consumed = SessionEvent {
            seq: 1,
            ts_ms: 1,
            kind: Some(Kind::TurnStarted(TurnStarted { turn: 1, command_ids: vec!["answer-2".into()], ..Default::default() })),
        };
        store.ingest(worker, "s", &[consumed]).await.unwrap();
        sqlx::query("UPDATE decisions SET state='answered',answer=json_object('option','Yes'),updated_at=3 WHERE id=2")
            .execute(store.pool())
            .await
            .unwrap();
        let row: (String, String, Option<i64>) =
            sqlx::query_as("SELECT state,outcome,acknowledged_at FROM obligations WHERE kind='decision' AND idempotency_key='2'")
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!((&row.0[..], &row.1[..]), ("acknowledged", "answered"));
        assert!(row.2.is_some());
        sqlx::query("UPDATE decisions SET state='answered',answer=json_object('option','Yes'),updated_at=4 WHERE id=3")
            .execute(store.pool())
            .await
            .unwrap();
        let row: (String, Option<i64>) =
            sqlx::query_as("SELECT state,acknowledged_at FROM obligations WHERE kind='decision' AND idempotency_key='3'")
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(row, ("finished".into(), None), "publication or enqueue cannot prove answer consumption");
        sqlx::query("UPDATE decisions SET state='open',answer=NULL,updated_at=5 WHERE id=2").execute(store.pool()).await.unwrap();
        let row: (String, i64, Option<i64>, Option<String>) = sqlx::query_as("SELECT state,episode,acknowledged_at,json_extract(subject_refs,'$.answer_command') FROM obligations WHERE kind='decision' AND idempotency_key='2'")
            .fetch_one(store.pool()).await.unwrap();
        assert_eq!(row, ("started".into(), 1, None, None));
        sqlx::query("UPDATE decisions SET state='withdrawn',answer=NULL,updated_at=6 WHERE id=2").execute(store.pool()).await.unwrap();
        let row: (String, String) = sqlx::query_as("SELECT state,outcome FROM obligations WHERE kind='decision' AND idempotency_key='2'")
            .fetch_one(store.pool())
            .await
            .unwrap();
        assert_eq!(row, ("acknowledged".into(), "withdrawn".into()), "withdrawal is a disposition, not an answer");
    }

    #[tokio::test]
    async fn status_tick_occurrences_need_public_report_evidence_not_private_thinking_or_turn_end() {
        use c6_proto::{AssistantMessage, ContentBlock, SessionEvent, TurnEnded, TurnStarted, content_block::Block, session_event::Kind};
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("head.db")).await.unwrap();
        let worker = WorkerId::new();
        store.create_session(&session("s", worker), &[], false).await.unwrap();
        let event = |seq, kind| SessionEvent { seq, ts_ms: seq as i64, kind: Some(kind) };
        for (turn, command, report) in [(1, "tick-a", None), (2, "tick-b", Some("A public update"))] {
            let mut tx = store.pool().begin().await.unwrap();
            crate::obligations::ticks::register(&mut tx, "s", command, 1).await.unwrap();
            crate::obligations::ticks::register(&mut tx, "s", command, 1).await.unwrap();
            tx.commit().await.unwrap();
            let offset = (turn - 1) * 3;
            let public = report.unwrap_or("");
            let block = if public.is_empty() { Block::Thinking("Private reasoning".into()) } else { Block::Narration(public.into()) };
            store
                .ingest(
                    worker,
                    "s",
                    &[
                        event(offset + 1, Kind::TurnStarted(TurnStarted { turn, command_ids: vec![command.into()], ..Default::default() })),
                        event(
                            offset + 2,
                            Kind::Assistant(AssistantMessage {
                                blocks: vec![ContentBlock { block: Some(block), ..Default::default() }],
                                ..Default::default()
                            }),
                        ),
                        event(offset + 3, Kind::TurnEnded(TurnEnded { turn, ..Default::default() })),
                    ],
                )
                .await
                .unwrap();
        }
        let rows: Vec<(String,String,String,bool,bool)> = sqlx::query_as(
            "SELECT idempotency_key,state,outcome,delivered_at IS NOT NULL,acknowledged_at IS NOT NULL FROM obligations WHERE kind='status_tick' ORDER BY idempotency_key",
        ).fetch_all(store.pool()).await.unwrap();
        assert_eq!(rows.len(), 2, "only actual occurrences exist, not future schedule promises");
        assert_eq!((&rows[0].1[..], &rows[0].2[..]), ("finished", "ended_without_public_report"));
        assert_eq!((rows[0].3, rows[0].4), (false, false));
        assert_eq!((&rows[1].1[..], &rows[1].2[..]), ("acknowledged", "reported"));
        assert!(rows[1].3 && rows[1].4);
    }

    #[tokio::test]
    async fn legacy_command_requires_user_and_boundary_and_later_exact_receipts_win() {
        use c6_proto::{SessionEvent, TurnEnded, TurnStarted, UserMessage, session_event::Kind};
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("head.db")).await.unwrap();
        let worker = WorkerId::new();
        store.create_session(&session("s", worker), &[], false).await.unwrap();
        for id in ["input", "unrelated"] {
            exact_input(&store, worker, "s", id).await;
        }
        let ev = |seq, kind| SessionEvent { seq, ts_ms: seq as i64, kind: Some(kind) };
        store
            .ingest(
                worker,
                "s",
                &[
                    ev(1, Kind::User(UserMessage { command_id: "input".into(), ..Default::default() })),
                    ev(2, Kind::TurnStarted(TurnStarted { turn: 1, ..Default::default() })),
                ],
            )
            .await
            .unwrap();
        let open = crate::obligations::open_for_session(store.pool(), "home", "s").await.unwrap();
        assert_eq!(open.len(), 2);
        store.ingest(worker, "s", &[ev(3, Kind::TurnEnded(TurnEnded { turn: 1, reason: 1 }))]).await.unwrap();
        let id: String = sqlx::query_scalar("SELECT id FROM obligations WHERE idempotency_key='input' AND state='acknowledged'")
            .fetch_one(store.pool())
            .await
            .unwrap();
        let mut tx = store.pool().begin().await.unwrap();
        assert_eq!(crate::obligations::legacy::settle(&mut tx, None, 40).await.unwrap(), 0);
        let n:i64=sqlx::query_scalar("SELECT count(*) FROM obligation_events WHERE obligation_id=? AND evidence_source='legacy' AND stage IN ('started','finished','delivered','acknowledged')").bind(&id).fetch_one(&mut *tx).await.unwrap();
        assert_eq!(n, 4);
        sqlx::query("UPDATE obligations SET acknowledged_at=1 WHERE id=?").bind(&id).execute(&mut *tx).await.unwrap();
        for _ in 0..2 {
            crate::obligations::exact::record(
                &mut tx,
                "s",
                &ev(4, Kind::TurnStarted(TurnStarted { turn: 2, command_ids: vec!["input".into()], ..Default::default() })),
            )
            .await
            .unwrap();
            crate::obligations::exact::record(&mut tx, "s", &ev(5, Kind::TurnEnded(TurnEnded { turn: 2, reason: 1 }))).await.unwrap();
        }
        let row:(String,bool,i64)=sqlx::query_as("SELECT o.state,o.acknowledged_at!=1,count(*) FROM obligations o JOIN obligation_events e ON e.obligation_id=o.id WHERE o.id=? AND e.stage='acknowledged' AND e.evidence_source='exact' GROUP BY o.id").bind(&id).fetch_one(&mut *tx).await.unwrap();
        assert_eq!(row, ("acknowledged".into(), true, 1));
        tx.commit().await.unwrap();
        assert_eq!(crate::obligations::open_for_session(store.pool(), "home", "s").await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn legacy_cleanup_once_distinguishes_reported_missing_queued_and_stale_epoch() {
        use crate::obligations::legacy;
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("head.db")).await.unwrap();
        let worker = WorkerId::new();
        store.create_session(&session("parent", worker), &[], false).await.unwrap();
        let mut child = session("child", worker);
        child.parent_id = Some("parent".into());
        store.create_session(&child, &[], false).await.unwrap();
        for id in ["gone", "live", "reported", "stale"] {
            store.add_remote_delegation(id, "child", "parent", id).await.unwrap();
        }
        for id in ["reported", "stale"] {
            store.delegation_reported(id).await.unwrap();
        }
        let pool = store.pool();
        sqlx::query("UPDATE obligations SET owner_epoch=99 WHERE idempotency_key='stale'").execute(pool).await.unwrap();
        sqlx::query("DELETE FROM remote_delegations WHERE command_id='gone'").execute(pool).await.unwrap();
        sqlx::query("DELETE FROM obligation_cleanup").execute(pool).await.unwrap();
        legacy::cleanup(pool, 100).await.unwrap();
        sqlx::query("DELETE FROM remote_delegations WHERE command_id='live'").execute(pool).await.unwrap();
        legacy::cleanup(pool, 200).await.unwrap();
        let rows: Vec<(String, String)> =
            sqlx::query_as("SELECT idempotency_key,coalesce(disposition,state) FROM obligations ORDER BY idempotency_key")
                .fetch_all(pool)
                .await
                .unwrap();
        assert_eq!(
            rows,
            vec![
                ("gone".into(), "unknown".into()),
                ("live".into(), "created".into()),
                ("reported".into(), "acknowledged".into()),
                ("stale".into(), "created".into())
            ]
        );
    }

    #[tokio::test]
    async fn shared_report_supersedes_only_covered_task_and_consumed_notice_closes_continuation() {
        use c6_proto::{SessionEvent, UserMessage, session_event::Kind};
        use prost::Message;
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("head.db")).await.unwrap();
        let worker = WorkerId::new();
        store.create_session(&session("parent", worker), &[], false).await.unwrap();
        let mut child = session("child", worker);
        child.parent_id = Some("parent".into());
        store.create_session(&child, &[], false).await.unwrap();
        for id in ["task", "continuation", "independent"] {
            store.add_remote_delegation(id, "child", "parent", id).await.unwrap();
        }
        for (id, delegated_by, from_session_id) in [("continuation", "call", ""), ("notice", "", "other")] {
            let data = c6_proto::SessionCommand {
                command_id: id.into(),
                session_id: "child".into(),
                kind: Some(c6_proto::session_command::Kind::Input(c6_proto::UserInput {
                    delegated_by: delegated_by.into(),
                    from_session_id: from_session_id.into(),
                    ..Default::default()
                })),
                ..Default::default()
            }
            .encode_to_vec();
            store.enqueue_command(&NewCommand { id, session_id: "child", worker_id: worker, data, text: None }).await.unwrap();
        }
        let n: i64 = sqlx::query_scalar("SELECT count(*) FROM obligations WHERE kind='command'").fetch_one(store.pool()).await.unwrap();
        assert_eq!(n, 0);
        let report = c6_proto::SessionCommand {
            command_id: "result".into(),
            session_id: "parent".into(),
            kind: Some(c6_proto::session_command::Kind::DelegationEnded(Default::default())),
            ..Default::default()
        };
        store
            .enqueue_subagent_report(
                &NewCommand { id: "result", session_id: "parent", worker_id: worker, data: report.encode_to_vec(), text: None },
                &["task".into(), "continuation".into()],
            )
            .await
            .unwrap();
        let display: String =
            sqlx::query_scalar("SELECT disposition FROM obligations WHERE idempotency_key='task'").fetch_one(store.pool()).await.unwrap();
        assert_eq!(display, "superseded");
        let ev = |seq, kind| SessionEvent { seq, ts_ms: seq as i64, kind: Some(kind) };
        store
            .ingest(
                worker,
                "parent",
                &[
                    ev(1, Kind::NoticeQueued(c6_proto::NoticeQueued { command_id: "subagent:result".into(), ..Default::default() })),
                    ev(2, Kind::User(UserMessage { command_id: "subagent:result".into(), ..Default::default() })),
                ],
            )
            .await
            .unwrap();
        let rows = crate::obligations::open_for_session(store.pool(), "home", "parent").await.unwrap();
        assert_eq!(rows.len(), 1);
        let n:i64=sqlx::query_scalar("SELECT count(*) FROM obligation_events e JOIN obligations o ON o.id=e.obligation_id WHERE o.idempotency_key='continuation' AND e.stage='acknowledged' AND e.evidence_source='legacy'").fetch_one(store.pool()).await.unwrap();
        assert_eq!(n, 1);
    }

    #[tokio::test]
    async fn exact_command_work_ignores_receipts_and_unrelated_turns_and_survives_replay() {
        use c6_proto::{SessionEvent, TurnEnded, TurnStarted, UserMessage, session_event::Kind};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("head.db");
        let store = Store::open(&path).await.unwrap();
        let worker = WorkerId::new();
        let mut s = session("s", worker);
        s.status = "idle".into();
        store.create_session(&s, &[], false).await.unwrap();
        crate::obligations::exact::worker_capability(store.pool(), worker, true, 0).await.unwrap();
        exact_input(&store, worker, "s", "a").await;
        exact_input(&store, worker, "s", "b").await;
        let event = |seq, kind| SessionEvent { seq, ts_ms: seq as i64, kind: Some(kind) };
        let events = [
            event(1, Kind::User(UserMessage { command_id: "a".into(), ..Default::default() })),
            event(2, Kind::InputDelivered(c6_proto::InputDelivered { command_id: "b".into(), ..Default::default() })),
            event(3, Kind::TurnStarted(TurnStarted { turn: 1, ..Default::default() })),
        ];
        store.ingest(worker, "s", &events).await.unwrap();
        let rows: Vec<(String, String, Option<i64>)> =
            sqlx::query_as("SELECT idempotency_key,state,started_at FROM obligations ORDER BY idempotency_key")
                .fetch_all(store.pool())
                .await
                .unwrap();
        assert_eq!(rows, vec![("a".into(), "created".into(), None), ("b".into(), "created".into(), None)]);
        let events = [
            event(4, Kind::TurnEnded(TurnEnded { turn: 1, reason: 1 })),
            event(5, Kind::TurnStarted(TurnStarted { turn: 2, command_ids: vec!["a".into()], ..Default::default() })),
            event(6, Kind::TurnEnded(TurnEnded { turn: 2, reason: 1 })),
        ];
        store.ingest(worker, "s", &events).await.unwrap();
        store.ingest(worker, "s", &events).await.unwrap();
        let rows: Vec<(String, String, Option<i64>)> =
            sqlx::query_as("SELECT idempotency_key,state,started_at FROM obligations ORDER BY idempotency_key")
                .fetch_all(store.pool())
                .await
                .unwrap();
        assert_eq!((&rows[0].0, &rows[0].1), (&"a".to_owned(), &"acknowledged".to_owned()));
        assert!(rows[0].2.is_some());
        assert_eq!(rows[1], ("b".into(), "created".into(), None));
        // A denied input has a terminal result without an invented execution.
        store
            .ingest(
                worker,
                "s",
                &[event(7, Kind::User(UserMessage { command_id: "b".into(), blocked: "denied".into(), ..Default::default() }))],
            )
            .await
            .unwrap();
        store.pool().close().await;
        let store = Store::open(&path).await.unwrap();
        let row: (String, Option<i64>, String) =
            sqlx::query_as("SELECT state,started_at,outcome FROM obligations WHERE idempotency_key='b'")
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(row, ("acknowledged".into(), None, "blocked".into()));
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM obligation_events WHERE source_event='exact:started'")
            .fetch_one(store.pool())
            .await
            .unwrap();
        assert_eq!(count, 1);
    }

    #[tokio::test]
    async fn exact_start_eligibility_retains_old_worker_and_held_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("head.db")).await.unwrap();
        let worker = WorkerId::new();
        let mut s = session("s", worker);
        s.status = "idle".into();
        store.create_session(&s, &[], false).await.unwrap();
        exact_input(&store, worker, "s", "old").await;
        crate::obligations::exact::worker_capability(store.pool(), worker, true, 0).await.unwrap();
        exact_input(&store, worker, "s", "new").await;
        let rows: Vec<(String, bool, bool)> =
            sqlx::query_as("SELECT idempotency_key,exact_capable,deadline_at IS NOT NULL FROM obligations ORDER BY idempotency_key")
                .fetch_all(store.pool())
                .await
                .unwrap();
        assert_eq!(rows, vec![("new".into(), true, true), ("old".into(), false, false)]);
        sqlx::query("UPDATE commands SET state='held' WHERE id='new'").execute(store.pool()).await.unwrap();
        let mut tx = store.pool().begin().await.unwrap();
        crate::obligations::exact::eligible(&mut tx, 100).await.unwrap();
        tx.commit().await.unwrap();
        let deadline: Option<i64> =
            sqlx::query_scalar("SELECT deadline_at FROM obligations WHERE idempotency_key='new'").fetch_one(store.pool()).await.unwrap();
        assert_eq!(deadline, None);
        sqlx::query("UPDATE commands SET state='pending' WHERE id='new'").execute(store.pool()).await.unwrap();
        let mut tx = store.pool().begin().await.unwrap();
        crate::obligations::exact::eligible(&mut tx, 200).await.unwrap();
        tx.commit().await.unwrap();
        let deadline: Option<i64> =
            sqlx::query_scalar("SELECT deadline_at FROM obligations WHERE idempotency_key='new'").fetch_one(store.pool()).await.unwrap();
        assert_eq!(deadline, Some(30200));
        crate::obligations::exact::worker_capability(store.pool(), worker, false, 300).await.unwrap();
        let deadline: Option<i64> =
            sqlx::query_scalar("SELECT deadline_at FROM obligations WHERE idempotency_key='new'").fetch_one(store.pool()).await.unwrap();
        assert_eq!(deadline, None);
    }

    #[tokio::test]
    async fn exact_execution_hold_survives_restart_and_cancelled_input_has_an_outcome_without_start() {
        use c6_proto::{SessionEvent, WorkStartGate, session_event::Kind};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("head.db");
        let store = Store::open(&path).await.unwrap();
        let worker = WorkerId::new();
        let mut s = session("s", worker);
        s.status = "idle".into();
        store.create_session(&s, &[], false).await.unwrap();
        crate::obligations::exact::worker_capability(store.pool(), worker, true, 0).await.unwrap();
        for id in ["held-input", "cancel-input"] {
            exact_input(&store, worker, "s", id).await;
        }
        let ev = |seq, kind| SessionEvent { seq, ts_ms: 0, kind: Some(kind) };
        store.ingest(worker, "s", &[ev(1, Kind::WorkStartGate(WorkStartGate { command_id: "reset".into(), held: true }))]).await.unwrap();
        store.pool.close().await;
        let store = Store::open(&path).await.unwrap();
        store
            .ingest(worker, "s", &[ev(2, Kind::WorkStartGate(WorkStartGate { command_id: "unrelated-reset".into(), held: false }))])
            .await
            .unwrap();
        let deadlines: i64 =
            sqlx::query_scalar("SELECT count(*) FROM obligations WHERE deadline_at IS NOT NULL").fetch_one(store.pool()).await.unwrap();
        assert_eq!(deadlines, 0, "a hold persists until its own control or confirmed reset clears it");
        assert!(store.take_back_pending_input("s", "cancel-input").await.unwrap());
        store.ingest(worker, "s", &[ev(3, Kind::Rewound(Default::default()))]).await.unwrap();
        let cancelled: (String, Option<i64>, String, Option<i64>) =
            sqlx::query_as("SELECT state,started_at,outcome,deadline_at FROM obligations WHERE idempotency_key='cancel-input'")
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(cancelled, ("acknowledged".into(), None, "cancelled_before_start".into(), None));
        let due: Option<i64> = sqlx::query_scalar("SELECT deadline_at FROM obligations WHERE idempotency_key='held-input'")
            .fetch_one(store.pool())
            .await
            .unwrap();
        assert!(due.is_some(), "confirmed reset makes queued input eligible again");
    }

    #[tokio::test]
    async fn exact_remote_report_receipts_do_not_confuse_continuations_or_admission_with_ack() {
        use c6_proto::{SessionEvent, session_event::Kind};
        use prost::Message;
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("head.db")).await.unwrap();
        let worker = WorkerId::new();
        store.create_session(&session("parent", worker), &[], false).await.unwrap();
        let mut child = session("child", worker);
        child.parent_id = Some("parent".into());
        store.create_session(&child, &[], false).await.unwrap();
        store.add_remote_delegation("first", "child", "parent", "same-call").await.unwrap();
        store.add_remote_delegation("next", "child", "parent", "same-call").await.unwrap();
        let ev = |seq, kind| SessionEvent { seq, ts_ms: seq as i64, kind: Some(kind) };
        store
            .ingest(
                worker,
                "child",
                &[
                    ev(1, Kind::TurnStarted(c6_proto::TurnStarted { turn: 1, command_ids: vec!["next".into()], ..Default::default() })),
                    ev(2, Kind::TurnEnded(c6_proto::TurnEnded { turn: 1, reason: 1 })),
                ],
            )
            .await
            .unwrap();
        let state: String = sqlx::query_scalar("SELECT state FROM obligations WHERE kind='subagent' AND idempotency_key='next'")
            .fetch_one(store.pool())
            .await
            .unwrap();
        assert_eq!(state, "started", "turn end alone does not finish a task");
        let report = c6_proto::SessionCommand {
            command_id: "report".into(),
            session_id: "parent".into(),
            kind: Some(c6_proto::session_command::Kind::DelegationEnded(Default::default())),
            ..Default::default()
        };
        store
            .enqueue_subagent_report(
                &NewCommand { id: "report", session_id: "parent", worker_id: worker, data: report.encode_to_vec(), text: None },
                &["next".into()],
            )
            .await
            .unwrap();
        let state: String = sqlx::query_scalar("SELECT state FROM obligations WHERE kind='subagent' AND idempotency_key='next'")
            .fetch_one(store.pool())
            .await
            .unwrap();
        assert_eq!(state, "finished");
        store
            .ingest(
                worker,
                "parent",
                &[ev(1, Kind::NoticeQueued(c6_proto::NoticeQueued { command_id: "subagent:report".into(), ..Default::default() }))],
            )
            .await
            .unwrap();
        let state: String = sqlx::query_scalar("SELECT state FROM obligations WHERE kind='subagent' AND idempotency_key='next'")
            .fetch_one(store.pool())
            .await
            .unwrap();
        assert_eq!(state, "delivered");
        store
            .ingest(
                worker,
                "parent",
                &[ev(
                    2,
                    Kind::SubagentReported(c6_proto::SubagentReported {
                        command_id: "report".into(),
                        child_session_id: "child".into(),
                        status: "completed".into(),
                        ..Default::default()
                    }),
                )],
            )
            .await
            .unwrap();
        let state: String = sqlx::query_scalar("SELECT state FROM obligations WHERE kind='subagent' AND idempotency_key='next'")
            .fetch_one(store.pool())
            .await
            .unwrap();
        assert_eq!(state, "delivered", "transport report receipt is not consumption");
        store
            .ingest(
                worker,
                "parent",
                &[ev(
                    3,
                    Kind::SubagentReported(c6_proto::SubagentReported {
                        command_id: "report".into(),
                        child_session_id: "child".into(),
                        status: "completed".into(),
                        consumed: true,
                        ..Default::default()
                    }),
                )],
            )
            .await
            .unwrap();
        let rows: Vec<(String, String)> =
            sqlx::query_as("SELECT idempotency_key,state FROM obligations WHERE kind='subagent' ORDER BY idempotency_key")
                .fetch_all(store.pool())
                .await
                .unwrap();
        assert_eq!(rows, vec![("first".into(), "created".into()), ("next".into(), "acknowledged".into())]);
        // Replay and a later unrelated turn do not consume the earlier waiter.
        store
            .ingest(
                worker,
                "parent",
                &[
                    ev(4, Kind::TurnStarted(c6_proto::TurnStarted { turn: 2, ..Default::default() })),
                    ev(5, Kind::TurnEnded(c6_proto::TurnEnded { turn: 2, reason: 1 })),
                ],
            )
            .await
            .unwrap();
        let state: String = sqlx::query_scalar("SELECT state FROM obligations WHERE kind='subagent' AND idempotency_key='first'")
            .fetch_one(store.pool())
            .await
            .unwrap();
        assert_eq!(state, "created");
        let mut report = report;
        report.command_id = "first-report".into();
        store
            .enqueue_subagent_report(
                &NewCommand { id: "first-report", session_id: "parent", worker_id: worker, data: report.encode_to_vec(), text: None },
                &["first".into()],
            )
            .await
            .unwrap();
        store
            .ingest(
                worker,
                "parent",
                &[ev(6, Kind::User(c6_proto::UserMessage { command_id: "subagent:first-report".into(), ..Default::default() }))],
            )
            .await
            .unwrap();
        let state: String = sqlx::query_scalar("SELECT state FROM obligations WHERE kind='subagent' AND idempotency_key='first'")
            .fetch_one(store.pool())
            .await
            .unwrap();
        assert_eq!(state, "delivered", "notice admission is not execution");
        store
            .ingest(
                worker,
                "parent",
                &[
                    ev(
                        7,
                        Kind::TurnStarted(c6_proto::TurnStarted {
                            turn: 3,
                            command_ids: vec!["subagent:first-report".into()],
                            ..Default::default()
                        }),
                    ),
                    ev(8, Kind::Rewound(Default::default())),
                ],
            )
            .await
            .unwrap();
        let state: String = sqlx::query_scalar("SELECT state FROM obligations WHERE kind='subagent' AND idempotency_key='first'")
            .fetch_one(store.pool())
            .await
            .unwrap();
        assert_eq!(state, "acknowledged", "actual notice execution consumes the report; rewind does not erase raw proof");
    }

    #[tokio::test]
    async fn card_upgrade_preserves_unknown_legacy_effects_and_missing_session_receipts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("head.db");
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(SqliteConnectOptions::new().filename(&path).create_if_missing(true))
            .await
            .unwrap();
        let old = sqlx::migrate::Migrator {
            migrations: std::borrow::Cow::Owned(MIGRATOR.iter().filter(|m| m.version <= 110).cloned().collect()),
            ..sqlx::migrate::Migrator::DEFAULT
        };
        old.run(&pool).await.unwrap();
        sqlx::query("INSERT INTO sessions(id,worker_id,title,cwd,connection_id,model,status,created_at,updated_at,realm) VALUES('legacy','offline','Legacy','','c','m','idle',1,1,'home')")
            .execute(&pool).await.unwrap();
        for (reference, state, answer) in [
            ("native:answered", "answered", Some("{\"option\":\"yes\"}")),
            ("native:expired", "expired", Some("{\"option\":\"yes\"}")),
            ("session:legacy", "answered", Some("{\"option\":\"yes\"}")),
            ("session:legacy", "withdrawn", None),
        ] {
            let id: i64 = sqlx::query_scalar("INSERT INTO decisions(kind,title,source,ref,created_at,updated_at,realm,state) VALUES('question','Synthetic card','you',?,1,1,'home','open') RETURNING id")
                .bind(reference).fetch_one(&pool).await.unwrap();
            sqlx::query("UPDATE decisions SET state=?,answer=?,updated_at=2 WHERE id=?")
                .bind(state)
                .bind(answer)
                .bind(id)
                .execute(&pool)
                .await
                .unwrap();
        }
        let before: Vec<(i64, String, Option<String>)> =
            sqlx::query_as("SELECT id,state,answer FROM decisions ORDER BY id").fetch_all(&pool).await.unwrap();
        pool.close().await;
        let store = Store::open(&path).await.unwrap();
        let after: Vec<(i64, String, Option<String>)> =
            sqlx::query_as("SELECT id,state,answer FROM decisions ORDER BY id").fetch_all(store.pool()).await.unwrap();
        assert_eq!(before, after, "migration must not execute or rewrite card effects");
        let rows: Vec<(String,String,bool)> = sqlx::query_as("SELECT state,outcome,acknowledged_at IS NOT NULL FROM obligations WHERE kind='decision' ORDER BY CAST(idempotency_key AS INTEGER)")
            .fetch_all(store.pool()).await.unwrap();
        assert_eq!(
            rows,
            vec![
                ("acknowledged".into(), "answered".into(), true),
                ("finished".into(), "legacy_effect_unconfirmed".into(), false),
                ("finished".into(), "answered".into(), false),
                ("acknowledged".into(), "withdrawn".into(), true),
            ]
        );
        let commands: i64 = sqlx::query_scalar("SELECT count(*) FROM commands").fetch_one(store.pool()).await.unwrap();
        assert_eq!(commands, 0);
    }

    #[tokio::test]
    async fn obligation_upgrade_pages_legacy_rows_without_dispatch_or_source_changes() {
        use prost::Message;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("head.db");
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(SqliteConnectOptions::new().filename(&path).create_if_missing(true))
            .await
            .unwrap();
        let old = sqlx::migrate::Migrator {
            migrations: std::borrow::Cow::Owned(MIGRATOR.iter().filter(|m| m.version <= 95).cloned().collect()),
            ..sqlx::migrate::Migrator::DEFAULT
        };
        old.run(&pool).await.unwrap();
        sqlx::query("INSERT INTO sessions(id,worker_id,title,cwd,connection_id,model,status,created_at,updated_at,realm) VALUES('legacy','offline','Legacy','','c','m','idle',1,1,'home')")
            .execute(&pool).await.unwrap();
        for n in 0..130 {
            let id = format!("input-{n}");
            let data = c6_proto::SessionCommand {
                command_id: id.clone(),
                session_id: "legacy".into(),
                kind: Some(c6_proto::session_command::Kind::Input(Default::default())),
                ..Default::default()
            }
            .encode_to_vec();
            sqlx::query("INSERT INTO commands(id,session_id,worker_id,data,text,created_at,state) VALUES(?,'legacy','offline',?,'Synthetic input',1,?)")
                .bind(id).bind(data).bind(if n % 2 == 0 { "held" } else { "pending" }).execute(&pool).await.unwrap();
        }
        for n in 0..70 {
            sqlx::query("INSERT INTO remote_delegations(command_id,child_id,parent_id,call_id,created_at) VALUES(?,?,'legacy','call',1)")
                .bind(format!("delegation-{n}"))
                .bind(format!("child-{n}"))
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query("INSERT INTO decisions(kind,title,source,created_at,updated_at,realm,state) VALUES('question','Synthetic ruling','you',1,1,'home','open')")
                .execute(&pool)
                .await
                .unwrap();
        }
        let before: Vec<(String, Vec<u8>, String)> =
            sqlx::query_as("SELECT id,data,state FROM commands ORDER BY seq").fetch_all(&pool).await.unwrap();
        pool.close().await;
        let store = Store::open(&path).await.unwrap();
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM obligations").fetch_one(store.pool()).await.unwrap();
        assert_eq!(count, 270);
        let after: Vec<(String, Vec<u8>, String)> =
            sqlx::query_as("SELECT id,data,state FROM commands ORDER BY seq").fetch_all(store.pool()).await.unwrap();
        assert_eq!(after, before);
        assert!(crate::obligations::open_for_session(store.pool(), "commons", "legacy").await.unwrap().is_empty());
        let active: i64 =
            sqlx::query_scalar("SELECT count(*) FROM obligations WHERE next_action_at IS NOT NULL OR import_grace_until IS NULL")
                .fetch_one(store.pool())
                .await
                .unwrap();
        assert_eq!(active, 0);
        let outbox: i64 = sqlx::query_scalar("SELECT count(*) FROM obligation_outbox").fetch_one(store.pool()).await.unwrap();
        assert_eq!(outbox, 0);
        let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM obligations_backfill").fetch_one(store.pool()).await.unwrap();
        assert_eq!(remaining, 0);
        let identities: Vec<String> = sqlx::query_scalar("SELECT id FROM obligations ORDER BY id").fetch_all(store.pool()).await.unwrap();
        store.pool().close().await;
        let reopened = Store::open(&path).await.unwrap();
        let again: Vec<String> = sqlx::query_scalar("SELECT id FROM obligations ORDER BY id").fetch_all(reopened.pool()).await.unwrap();
        assert_eq!(again, identities);
    }

    #[tokio::test]
    async fn obligation_import_and_live_admission_agree_on_held_inputs() {
        use crate::obligations::{backfill, open_for_session};
        use prost::Message;

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("head.db")).await.unwrap();
        let worker = WorkerId::new();
        let mut input = command("input", "s", worker, Some("hello"));
        input.data = c6_proto::SessionCommand {
            command_id: "input".into(),
            session_id: "s".into(),
            kind: Some(c6_proto::session_command::Kind::Input(Default::default())),
            ..Default::default()
        }
        .encode_to_vec();
        store.create_session(&session("s", worker), &[input], true).await.unwrap();
        let live = open_for_session(store.pool(), "home", "s").await.unwrap();
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].budget_basis, "held");
        assert_eq!(live[0].deadline_at, None);
        sqlx::query("DELETE FROM obligations").execute(store.pool()).await.unwrap();
        sqlx::query("INSERT INTO obligations_backfill VALUES('commands',0)").execute(store.pool()).await.unwrap();
        backfill(store.pool(), 12).await.unwrap();
        let imported = open_for_session(store.pool(), "home", "s").await.unwrap();
        assert_eq!(imported.len(), 1);
        assert_eq!(imported[0].budget_basis, live[0].budget_basis);
        assert_eq!(imported[0].state_since, live[0].state_since);
        store.release_held("s", None).await.unwrap();
        let released = open_for_session(store.pool(), "home", "s").await.unwrap();
        assert_eq!(released[0].id, imported[0].id);
        assert_eq!(released[0].budget_basis, "exact_start_unavailable");
        assert_eq!(released[0].deadline_at, None);
    }

    #[tokio::test]
    async fn obligation_shadow_tracks_delegation_before_child_and_does_not_infer_consumption() {
        use crate::obligations::open_for_session;
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("head.db")).await.unwrap();
        let worker = WorkerId::new();
        store.create_session(&session("parent", worker), &[], false).await.unwrap();
        store.add_remote_delegation("first", "child", "parent", "task").await.unwrap();
        let first = open_for_session(store.pool(), "home", "parent").await.unwrap();
        assert_eq!(first.len(), 1);
        let mut child = session("child", worker);
        child.parent_id = Some("parent".into());
        child.parent_call_id = Some("task".into());
        store.create_session(&child, &[], false).await.unwrap();
        store.rename_delegation("first", "replacement").await.unwrap();
        store.add_remote_delegation("second", "child", "parent", "steer").await.unwrap();
        assert!(store.delegation_reported("replacement").await.unwrap());
        let rows = open_for_session(store.pool(), "home", "parent").await.unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows.iter().filter(|o| !o.legacy_reported).count(), store.waiting_delegations("child").await.unwrap().len());
        assert!(rows.iter().any(|o| o.id == first[0].id && o.legacy_reported && o.state == "created"));
        assert!(open_for_session(store.pool(), "other", "parent").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn recall_receipts_are_transactional_fenced_and_replay_stable() {
        use crate::obligations::{create_principle_recall, principle_recall, record_principle_recall};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("head.db");
        let store = Store::open(&path).await.unwrap();
        store.create_session(&session("s", WorkerId::new()), &[], false).await.unwrap();
        let mut tx = store.pool().begin().await.unwrap();
        create_principle_recall(&mut tx, "home", "rule:1", "s", "run", 1).await.unwrap();
        tx.rollback().await.unwrap();
        let mut tx = store.pool().begin().await.unwrap();
        assert!(principle_recall(&mut tx, "home", "rule:1", "s").await.unwrap().is_none());
        let row = create_principle_recall(&mut tx, "home", "rule:1", "s", "run", 2).await.unwrap();
        assert!(record_principle_recall(&mut tx, "home", &row.id, "s", 1, "invalid", false, 3).await.is_err());
        record_principle_recall(&mut tx, "home", &row.id, "s", 0, "journal:4", false, 4).await.unwrap();
        tx.commit().await.unwrap();
        store.pool().close().await;
        let store = Store::open(&path).await.unwrap();
        let mut tx = store.pool().begin().await.unwrap();
        for now in [5, 6] {
            record_principle_recall(&mut tx, "home", &row.id, "s", 0, "receipt", true, now).await.unwrap();
        }
        let again = create_principle_recall(&mut tx, "home", "rule:1", "s", "rerun", 7).await.unwrap();
        assert_eq!(again.id, row.id);
        assert_eq!(again.waiter_id, "run");
        assert_eq!((again.delivered_at, again.acknowledged_at), (Some(4), Some(5)));
        assert_eq!(again.delivery_ref.as_deref(), Some("journal:4"));
        assert_eq!(again.receipt_ref.as_deref(), Some("receipt"));
        tx.commit().await.unwrap();
    }

    #[tokio::test]
    async fn incognito_ingest_streams_without_writing_and_erases_its_tree() {
        use c6_proto::{SessionEvent, SessionEventBatch, SessionStarted, Usage, session_event::Kind};

        let dir = tempfile::tempdir().unwrap();
        let head = crate::start(crate::HeadConfig {
            data_dir: dir.path().to_owned(),
            bind: vec!["127.0.0.1".parse().unwrap()],
            ui_port: 0,
            worker_port: 0,
            auth: false,
            ..Default::default()
        })
        .await
        .unwrap();
        let st = &head.state;
        let worker = WorkerId::new();
        let (tx, _rx) = crate::registry::HeadTx::new();
        let connection = st.registry.attach(worker, c6_core::now_ms(), tx, vec![c6_proto::INCOGNITO_CAPABILITY.into()], "worker").await;
        let mut root = session("private-root", worker);
        root.incognito = true;
        root.title = "Incognito".into();
        root.updated_at = c6_core::now_ms();
        st.store.incognito.insert(root.clone());
        let mut live = st.hub.subscribe(&root.id);
        let user = input_event(1, "private prompt");
        let usage = SessionEvent { seq: 2, ts_ms: user.ts_ms, kind: Some(Kind::Usage(Usage { input_tokens: 13, ..Default::default() })) };
        let input = SessionEventBatch { session_id: root.id.clone(), ownership_epoch: 0, events: vec![user.clone(), usage] };
        assert_eq!(crate::sessions::ingest(st, worker, input.clone()).await.unwrap(), Some(2));
        assert_eq!(crate::sessions::ingest(st, worker, input).await.unwrap(), Some(2));
        assert!(matches!(live.try_recv(), Ok(c6_api::StreamMsg::Event { event }) if event.seq == 1));
        assert_eq!(st.store.events_after(&root.id, 0, 10).await.unwrap()[0].seq, user.seq);
        assert_eq!(sqlx::query_scalar::<_, i64>("SELECT SUM(input) FROM incognito_usage").fetch_one(&st.store.pool).await.unwrap(), 13);
        assert!(st.store.enqueue_command(&command("private command", &root.id, worker, Some("not on disk"))).await.is_err());
        let memo = serde_json::json!({"session_id": root.id, "text": "synthetic private memory"});
        assert!(crate::fabric::handle(st, worker, "memex.note", memo).await.unwrap_err().to_string().contains("incognito"));
        let goal = c6_api::GoalSet { text: "synthetic goal".into(), ..Default::default() };
        assert!(crate::goals::set(st, &root.id, &goal).await.unwrap_err().to_string().contains("incognito"));

        let started = SessionEvent {
            seq: 1,
            ts_ms: user.ts_ms,
            kind: Some(Kind::Started(SessionStarted {
                parent_session_id: root.id.clone(),
                parent_call_id: "private-call".into(),
                ..Default::default()
            })),
        };
        let child = SessionEventBatch { session_id: "private-child".into(), ownership_epoch: 0, events: vec![started] };
        assert_eq!(crate::sessions::ingest(st, worker, child).await.unwrap(), Some(1));
        assert!(st.store.session("private-child").await.unwrap().unwrap().incognito);
        async fn assert_clean(pool: &sqlx::SqlitePool) {
            for (table, query) in [
                ("sessions", "SELECT count(*) FROM sessions WHERE id IN ('private-root', 'private-child')"),
                ("events", "SELECT count(*) FROM events WHERE session_id IN ('private-root', 'private-child')"),
                ("commands", "SELECT count(*) FROM commands WHERE session_id IN ('private-root', 'private-child')"),
                ("usage", "SELECT count(*) FROM usage WHERE session_id IN ('private-root', 'private-child')"),
                ("notice_holds", "SELECT count(*) FROM notice_holds WHERE session_id IN ('private-root', 'private-child')"),
                ("obligations", "SELECT count(*) FROM obligations WHERE owner_session_id IN ('private-root', 'private-child')"),
                ("obligation_outbox", "SELECT count(*) FROM obligation_outbox WHERE audience IN ('private-root', 'private-child')"),
                ("obligation_turns", "SELECT count(*) FROM obligation_turns WHERE session_id IN ('private-root', 'private-child')"),
                (
                    "obligation_work_inputs",
                    "SELECT count(*) FROM obligation_work_inputs WHERE session_id IN ('private-root', 'private-child')",
                ),
                (
                    "obligation_report_links",
                    "SELECT count(*) FROM obligation_report_links WHERE child_id IN ('private-root', 'private-child') OR parent_id IN ('private-root', 'private-child')",
                ),
                ("decisions", "SELECT count(*) FROM decisions WHERE source IN ('session:private-root', 'session:private-child')"),
                (
                    "project_capability_runs",
                    "SELECT count(*) FROM project_capability_runs WHERE parent_id IN ('private-root', 'private-child') OR child_id IN ('private-root', 'private-child')",
                ),
            ] {
                let count: i64 = sqlx::query_scalar(query).fetch_one(pool).await.unwrap();
                assert_eq!(count, 0, "private records in {table}");
            }
        }
        assert_clean(&st.store.pool).await;
        assert!(crate::sessions::erase_incognito(st, &root.id).await.unwrap());
        assert!(!crate::sessions::erase_incognito(st, &root.id).await.unwrap());
        assert!(st.store.session("private-child").await.unwrap().is_none());
        assert!(st.store.events_after(&root.id, 0, 10).await.unwrap().is_empty());
        assert_clean(&st.store.pool).await;

        // Explicit time, independent of the periodic production sweep.
        let now = c6_core::now_ms();
        root.updated_at = now;
        st.store.incognito.insert(root.clone());
        crate::incognito::sweep(st, now + 119 * 60_000).await;
        assert!(st.store.is_incognito(&root.id));
        crate::incognito::sweep(st, now + 120 * 60_000).await;
        assert!(!st.store.is_incognito(&root.id));

        st.store.incognito.insert(root.clone());
        crate::incognito::reconcile_worker(st, worker, &[]).await;
        assert!(!st.store.is_incognito(&root.id));
        drop(connection);
        head.shutdown().await.unwrap();
    }

    fn input_event(seq: u64, command_id: &str) -> c6_proto::SessionEvent {
        c6_proto::SessionEvent {
            seq,
            ts_ms: c6_core::now_ms(),
            kind: Some(c6_proto::session_event::Kind::User(c6_proto::UserMessage {
                command_id: command_id.into(),
                text: "synthetic input".into(),
                ..Default::default()
            })),
        }
    }

    #[tokio::test]
    async fn keep_warm_accounts_without_advancing_session_progress() {
        use c6_proto::{SessionEvent, Usage, session_event::Kind};

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("c6h.db")).await.unwrap();
        let worker = WorkerId::new();
        let mut row = session("warm", worker);
        row.status = "waiting".into();
        row.updated_at = 17;
        store.create_session(&row, &[], false).await.unwrap();
        let event = |seq, kind| SessionEvent { seq, ts_ms: 25, kind: Some(kind) };
        let events = [
            event(
                1,
                Kind::Notice(c6_proto::Notice {
                    title: "Cache maintenance attempted".into(),
                    message: "1".into(),
                    quiet: true,
                    ..Default::default()
                }),
            ),
            event(2, Kind::Usage(Usage { model: "m".into(), cache_read_tokens: 50_000, keep_warm: true, ..Default::default() })),
            event(3, Kind::Notice(c6_proto::Notice { title: "Kept the cache warm".into(), quiet: true, ..Default::default() })),
        ];
        store.ingest(worker, "warm", &events).await.unwrap().unwrap();
        let row = store.session("warm").await.unwrap().unwrap();
        assert_eq!(row.last_seq, 3, "maintenance is still replicated and accounted");
        assert_eq!(row.updated_at, 17, "cache maintenance is not task progress");
        assert_eq!(row.status, "waiting");
        let work =
            event(4, Kind::Notice(c6_proto::Notice { title: "Cache maintenance started work".into(), quiet: true, ..Default::default() }));
        store.ingest(worker, "warm", &[work]).await.unwrap().unwrap();
        assert!(store.session("warm").await.unwrap().unwrap().updated_at > 17);
    }

    #[tokio::test]
    async fn local_report_receipts_settle_exact_windows_in_either_ingest_order() {
        use c6_proto::{SessionEvent, SubagentReported, TurnEnded, UserMessage, session_event::Kind};

        for child_first in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("c6h.db");
            let store = Store::open(&path).await.unwrap();
            let worker = WorkerId::new();
            store.create_session(&session("parent", worker), &[], false).await.unwrap();
            let mut child = session("child", worker);
            child.parent_id = Some("parent".into());
            store.create_session(&child, &[], false).await.unwrap();
            let event = |seq, kind| SessionEvent { seq, ts_ms: 0, kind: Some(kind) };
            let marker = |seq, input: &str| {
                event(
                    seq,
                    Kind::SubagentReported(SubagentReported {
                        command_id: format!("subagent:local-wait:delegation:{input}"),
                        child_session_id: "child".into(),
                        call_id: "reused".into(),
                        status: "waiting".into(),
                        ..Default::default()
                    }),
                )
            };
            let input = |id: &str| {
                Kind::User(UserMessage { command_id: format!("delegation:{id}"), delegated_by: "reused".into(), ..Default::default() })
            };
            let receipt = |end| {
                Kind::SubagentReported(SubagentReported {
                    command_id: format!("subagent:local:child:{end}"),
                    child_session_id: "child".into(),
                    status: "completed".into(),
                    ..Default::default()
                })
            };
            let ended = || Kind::TurnEnded(TurnEnded { reason: c6_proto::TurnEndReason::Completed as i32, ..Default::default() });
            let markers = [marker(1, "old:bg1"), marker(2, "next:bg2"), marker(3, "queued:bg3")];
            if !child_first {
                store.ingest(worker, "parent", &markers).await.unwrap();
            }
            // The newer interval is delivered first, in the same batch as its
            // inputs. The old report and an unconsumed call remain outstanding.
            store
                .ingest(
                    worker,
                    "child",
                    &[
                        event(
                            1,
                            Kind::SubagentReported(SubagentReported {
                                command_id: "subagent:local:child:tracking".into(),
                                ..Default::default()
                            }),
                        ),
                        event(2, input("old:bg1")),
                        event(3, ended()),
                        event(4, input("next:bg2")),
                        event(5, ended()),
                        event(6, receipt(5)),
                    ],
                )
                .await
                .unwrap();
            if child_first {
                store.ingest(worker, "parent", &markers).await.unwrap();
            }
            let waits = store.waiting_delegations("child").await.unwrap();
            assert_eq!(waits.len(), 2, "only the delivered window settles (child_first={child_first})");
            assert!(waits.iter().any(|(id, _)| id.ends_with("old:bg1")));
            let rows: Vec<(String, String, Option<i64>)> =
                sqlx::query_as("SELECT idempotency_key,state,started_at FROM obligations WHERE kind='subagent' ORDER BY idempotency_key")
                    .fetch_all(store.pool())
                    .await
                    .unwrap();
            assert!(
                rows.iter().any(|(id, state, start)| id.ends_with("next:bg2") && state == "acknowledged" && start.is_none()),
                "a raw report receipt proves completion without inventing an old execution start: {rows:?}"
            );
            assert!(rows.iter().any(|(id, state, _)| id.ends_with("old:bg1") && state == "created"), "{rows:?}");
            assert!(waits.iter().any(|(id, _)| id.ends_with("queued:bg3")));
            store.ingest(worker, "child", &[event(7, receipt(3))]).await.unwrap();
            store.ingest(worker, "parent", &markers).await.unwrap();
            assert_eq!(store.waiting_delegations("child").await.unwrap().len(), 1, "replay cannot resurrect a wait");
            // Reopening repairs obligations left waiting by an older head,
            // using receipts, never the child's terminal status.
            sqlx::query("UPDATE remote_delegations SET state = 'waiting'").execute(store.pool()).await.unwrap();
            store.pool.close().await;
            let reopened = Store::open(&path).await.unwrap();
            let waits = reopened.waiting_delegations("child").await.unwrap();
            assert_eq!(waits.len(), 1);
            assert!(waits[0].0.ends_with("queued:bg3"));
            reopened.pool.close().await;
        }
    }

    #[tokio::test]
    async fn quiet_progress_never_holds_and_legacy_projections_are_rebuilt() {
        use c6_proto::{NoticeQueued, Rewound, SessionEvent, TaskNotice, session_event::Kind};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c6h.db");
        let store = Store::open(&path).await.unwrap();
        let worker = WorkerId::new();
        store.create_session(&session("s", worker), &[], false).await.unwrap();
        let queued = |seq, reason: &str, wake, progress, markdown: &str| SessionEvent {
            seq,
            ts_ms: seq as i64,
            kind: Some(Kind::NoticeQueued(NoticeQueued {
                command_id: format!("report-{seq}"),
                reason: reason.into(),
                wake,
                task_notice: Some(TaskNotice {
                    kind: "subagent".into(),
                    session_id: "child".into(),
                    status: if progress { "progress" } else { "completed" }.into(),
                    markdown: markdown.into(),
                    ..Default::default()
                }),
                ..Default::default()
            })),
        };
        let flags = |store: Store| async move {
            sqlx::query_as::<_, (Option<i64>, bool)>("SELECT notice_waiting_at, notices_proceeding FROM sessions WHERE id = 's'")
                .fetch_one(&store.pool)
                .await
                .unwrap()
        };
        let ing = store
            .ingest(
                worker,
                "s",
                &[queued(1, "paused: limit", true, true, "First report"), queued(2, "collecting reports for delivery", true, true, "")],
            )
            .await
            .unwrap()
            .unwrap();
        assert!(!ing.pending_notices_changed);
        assert_eq!(flags(store.clone()).await, (None, false));
        assert!(store.pending_notices("s").await.unwrap().is_empty());
        for (event, expected) in ing.events.iter().zip(["First report", ""]) {
            let converted = crate::convert::event(event).unwrap();
            assert!(matches!(
                converted.kind,
                c6_api::EventKind::NoticeQueued { task_notice: Some(n), .. }
                    if n.kind == "subagent" && n.session_id == "child" && n.status == "progress" && n.markdown == expected
            ));
        }

        // Both progress events survive the rewind; replay still must not hold them.
        let rewind = SessionEvent { seq: 4, ts_ms: 4, kind: Some(Kind::Rewound(Rewound { to_seq: 3, ..Default::default() })) };
        store.ingest(worker, "s", &[queued(3, "paused: limit", false, false, "Final report"), rewind]).await.unwrap().unwrap();
        assert_eq!(flags(store.clone()).await, (None, false));
        assert!(store.pending_notices("s").await.unwrap().is_empty());

        store.ingest(worker, "s", &[queued(5, "paused: limit", false, false, "Final report")]).await.unwrap().unwrap();
        // Simulate stale rows from a head that still projected progress, along
        // with a genuine pending report that must survive startup backfill.
        sqlx::query(
            "INSERT INTO notice_holds (session_id, command_id, at, needs_you, event_seq, first_at, first_seq) \
             VALUES ('s', 'report-1', 1, 1, 1, 1, 1), ('s', 'report-2', 2, 0, 2, 2, 2)",
        )
        .execute(&store.pool)
        .await
        .unwrap();
        sqlx::query("UPDATE sessions SET notices_proceeding = 1 WHERE id = 's'").execute(&store.pool).await.unwrap();
        assert_eq!(store.pending_notices("s").await.unwrap().iter().map(|event| event.seq).collect::<Vec<_>>(), [5]);
        sqlx::query(include_str!("../migrations/0086_quiet_progress_holds.sql")).execute(&store.pool).await.unwrap();
        store.pool.close().await;

        let store = Store::open(&path).await.unwrap();
        assert_eq!(flags(store.clone()).await, (Some(5), false));
        let holds: Vec<String> =
            sqlx::query_scalar("SELECT command_id FROM notice_holds WHERE session_id = 's'").fetch_all(&store.pool).await.unwrap();
        assert_eq!(holds, ["report-5"]);
    }

    #[tokio::test]
    async fn pending_notices_keep_first_queue_order_across_updates_rewind_and_backfill() {
        use c6_proto::{NoticeQueued, Rewound, SessionEvent, session_event::Kind};

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("c6h.db")).await.unwrap();
        let worker = WorkerId::new();
        store.create_session(&session("s", worker), &[], false).await.unwrap();
        let queued = |seq, command_id: &str, ts_ms| SessionEvent {
            seq,
            ts_ms,
            kind: Some(Kind::NoticeQueued(NoticeQueued { command_id: command_id.into(), ..Default::default() })),
        };
        let pending = || async { store.pending_notices("s").await.unwrap().into_iter().map(|n| (n.seq, n.ts)).collect::<Vec<_>>() };

        store.ingest(worker, "s", &[queued(1, "a", 100), queued(2, "b", 100), queued(3, "a", 101)]).await.unwrap().unwrap();
        assert_eq!(pending().await, [(3, 100), (2, 100)]);
        store.ingest(worker, "s", &[queued(4, "b", 102), queued(5, "a", 103)]).await.unwrap().unwrap();
        assert_eq!(pending().await, [(5, 100), (4, 100)]);

        // Keep A's first update but withdraw the later interleaved updates.
        let rewind = SessionEvent { seq: 6, ts_ms: 104, kind: Some(Kind::Rewound(Rewound { to_seq: 4, ..Default::default() })) };
        store.ingest(worker, "s", &[rewind]).await.unwrap().unwrap();
        assert_eq!(pending().await, [(3, 100), (2, 100)]);

        // Exercise the startup rebuild from a pre-0074 projection.
        sqlx::query("UPDATE notice_holds SET event_seq = NULL, first_at = NULL, first_seq = NULL").execute(&store.pool).await.unwrap();
        sqlx::query("INSERT INTO notice_holds_backfill VALUES ('s')").execute(&store.pool).await.unwrap();
        backfill_notice_holds(&store.pool).await.unwrap();
        assert_eq!(pending().await, [(3, 100), (2, 100)]);
    }

    #[tokio::test]
    async fn move_fences_appends_acks_commands_and_rejections_by_owner_incarnation() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("c6h.db")).await.unwrap();
        let a = WorkerId::new();
        let b = WorkerId::new();
        store.create_session(&session("s", a), &[], false).await.unwrap();
        store.ingest(a, "s", &[input_event(1, "first")]).await.unwrap().unwrap();
        store.enqueue_command(&command("old", "s", a, None)).await.unwrap();

        // Simulate the routing gates and adoption, including a later move
        // back to A. A's old worker ID alone must confer no authority.
        sqlx::query("INSERT INTO session_moves (id,session_id,source_worker_id,target_worker_id,source_epoch,target_epoch,state,request_json,created_at,updated_at) \
            VALUES ('move','s',?,?,0,1,'requested','{}',1,1)")
            .bind(a.to_string()).bind(b.to_string()).execute(&store.pool).await.unwrap();
        let err = store.enqueue_command(&command("blocked", "s", a, None)).await.unwrap_err();
        assert!(
            matches!(err.downcast_ref::<crate::UserError>(), Some(crate::UserError::Conflict(message)) if message.contains("session is moving"))
        );
        assert!(!store.enqueue_placement_command(&command("placement", "s", a, None)).await.unwrap());
        assert!(!store.session_routable("s", a, 0).await.unwrap());
        assert!(store.pending_commands(a, 0).await.unwrap().is_empty());
        assert!(store.ingest_at_epoch(a, "s", 0, &[]).await.unwrap().is_some(), "source can drain before CAS");
        assert!(store.ingest_at_epoch(b, "s", 1, &[input_event(2, "bad")]).await.unwrap().is_none());

        let mut tx = store.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
        sqlx::query("UPDATE sessions SET ownership_epoch = 2 WHERE id = 's'").execute(&mut *tx).await.unwrap();
        let place = c6_proto::SessionEvent {
            seq: 2,
            ts_ms: 2,
            kind: Some(c6_proto::session_event::Kind::PlaceChanged(c6_proto::PlaceChanged {
                to: Some(c6_proto::SessionPlace { worker_id: a.to_string(), cwd: "/new".into(), ..Default::default() }),
                ownership_epoch: 2,
                ..Default::default()
            })),
        };
        Store::append_move_place_in(&mut tx, "s", a, 2, 1, &place).await.unwrap();
        sqlx::query("UPDATE session_moves SET state = 'done' WHERE id = 'move'").execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        assert_eq!(store.session("s").await.unwrap().unwrap().cwd, "/new");
        assert!(store.pending_commands(a, 0).await.unwrap().is_empty(), "old pending row did not follow the session back");
        let stale_turn = c6_proto::SessionEvent {
            seq: 3,
            ts_ms: 3,
            kind: Some(c6_proto::session_event::Kind::TurnStarted(c6_proto::TurnStarted { turn: 1, ..Default::default() })),
        };
        assert!(store.ingest(a, "s", &[stale_turn]).await.unwrap().is_none());
        assert!(store.ingest_at_epoch(b, "s", 2, &[input_event(3, "wrong-worker")]).await.unwrap().is_none());
        assert_eq!(store.last_seq("s").await.unwrap(), 2);
        assert_eq!(store.session("s").await.unwrap().unwrap().status, "starting", "stale turn cannot mark the session running");
        store.enqueue_command(&command("new", "s", a, Some("new"))).await.unwrap();
        assert_eq!(store.pending_commands(a, 0).await.unwrap()[0].ownership_epoch, 2);
        assert!(store.reject_command_at_epoch(a, "new", Some("s"), 0, "stale").await.unwrap().is_none());
        assert_eq!(store.ingest_at_epoch(a, "s", 2, &[input_event(3, "new")]).await.unwrap().unwrap().last_seq, 3);
        let cursor = c6_proto::SessionCursor { session_id: "s".into(), seq: 1, ownership_epoch: 2 };
        let stale = c6_proto::SessionCursor { ownership_epoch: 0, ..cursor.clone() };
        let acks = store.session_positions_for_epochs(a, &[stale, cursor]).await.unwrap();
        assert_eq!(acks.len(), 1);
        assert_eq!((acks[0].ownership_epoch, acks[0].seq), (2, 3));
    }

    #[tokio::test]
    async fn task_card_provenance_is_durable_scoped_and_not_inferred_from_old_commands() {
        use c6_proto::{SessionCommand, TaskCardOrigin, UserInput, session_command};
        use prost::Message;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c6h.db");
        let store = Store::open(&path).await.unwrap();
        let worker = WorkerId::new();
        store.create_session(&session("s", worker), &[], false).await.unwrap();
        for (id, origin) in [("start", TaskCardOrigin::Start), ("answer", TaskCardOrigin::Answer), ("old", TaskCardOrigin::Unspecified)] {
            let data = SessionCommand {
                command_id: id.into(),
                session_id: "s".into(),
                ownership_epoch: 0,
                kind: Some(session_command::Kind::Input(UserInput {
                    text: "Start session: task card #1".into(),
                    command: "card-answer".into(),
                    task_card_origin: origin as i32,
                    ..Default::default()
                })),
            }
            .encode_to_vec();
            store.enqueue_command(&NewCommand { id, session_id: "s", worker_id: worker, data, text: Some("card") }).await.unwrap();
        }
        for (id, legacy) in [("fork-human", true), ("current-human", false)] {
            let input = UserInput { text: "the person's input".into(), human_origin: true, ..Default::default() };
            let data = if legacy {
                legacy_input_command(id, "s", input)
            } else {
                SessionCommand {
                    command_id: id.into(),
                    session_id: "s".into(),
                    kind: Some(session_command::Kind::Input(input)),
                    ownership_epoch: 0,
                }
                .encode_to_vec()
            };
            store.enqueue_command(&NewCommand { id, session_id: "s", worker_id: worker, data, text: Some("person") }).await.unwrap();
        }
        // The table's scope alone cannot authorize a mismatched envelope.
        let data = legacy_input_command("another-id", "another-session", UserInput { human_origin: true, ..Default::default() });
        store
            .enqueue_command(&NewCommand { id: "mismatch", session_id: "s", worker_id: worker, data, text: Some("not evidence") })
            .await
            .unwrap();
        // Delivery retires the command, not its provenance.
        sqlx::query("UPDATE commands SET state = 'done' WHERE session_id = 's'").execute(&store.pool).await.unwrap();
        let legacy = input_event(1, "start");
        store.ingest(worker, "s", std::slice::from_ref(&legacy)).await.unwrap().unwrap();
        store.pool.close().await;
        let store = Store::open(&path).await.unwrap();
        let origins =
            store.input_origins("s", &["start", "answer", "old", "fork-human", "current-human", "mismatch", "missing"]).await.unwrap();
        assert_eq!(origins["start"], InputOrigin { human: false, task_card: TaskCardOrigin::Start as i32 });
        assert_eq!(origins["answer"], InputOrigin { human: false, task_card: TaskCardOrigin::Answer as i32 });
        assert_eq!(origins["fork-human"], InputOrigin { human: true, task_card: 0 });
        assert_eq!(origins["current-human"], InputOrigin { human: true, task_card: 0 });
        assert!(!origins.contains_key("old"), "text and command names cannot reclassify history");
        assert!(!origins.contains_key("mismatch"));
        assert!(!origins.contains_key("missing"));
        assert!(store.input_origins("other", &["start", "fork-human"]).await.unwrap().is_empty());
        assert!(store.input_origins("s", &[]).await.unwrap().is_empty());
        // Even a replay stamped with new metadata cannot rewrite old history.
        let mut replay = legacy.clone();
        let Some(c6_proto::session_event::Kind::User(input)) = &mut replay.kind else { panic!("user event") };
        input.task_card_origin = TaskCardOrigin::Start as i32;
        input.human_origin = true;
        assert!(store.ingest(worker, "s", &[replay]).await.unwrap().unwrap().events.is_empty());
        assert_eq!(store.events_after("s", 0, 10).await.unwrap(), vec![legacy]);
    }

    #[tokio::test]
    async fn user_placement_completes_an_input_written_to_the_agent() {
        use c6_proto::{InputDelivered, SessionEvent, session_event::Kind};

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("head.db")).await.unwrap();
        let worker = WorkerId::new();
        store.create_session(&session("s", worker), &[], false).await.unwrap();
        for id in ["mid-turn", "later"] {
            store.enqueue_command(&command(id, "s", worker, Some(id))).await.unwrap();
        }

        let written = SessionEvent {
            seq: 1,
            ts_ms: c6_core::now_ms(),
            kind: Some(Kind::InputDelivered(InputDelivered { command_id: "mid-turn".into(), ..Default::default() })),
        };
        let ing = store.ingest(worker, "s", &[written]).await.unwrap().unwrap();
        assert_eq!(ing.delivered_commands, ["mid-turn"]);
        assert!(ing.done_commands.is_empty());
        assert!(crate::convert::event(&ing.events[0]).is_none());
        let rows = store.queued_inputs("s").await.unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].state, "pending");
        assert!(crate::convert::queued(&rows[0]).with_agent);
        assert!(!crate::convert::queued(&rows[1]).with_agent);

        let ing = store.ingest(worker, "s", &[input_event(2, "mid-turn")]).await.unwrap().unwrap();
        assert_eq!(ing.done_commands, ["mid-turn"]);
        assert!(ing.delivered_commands.is_empty());
        let event = crate::convert::event(&ing.events[0]).unwrap();
        assert!(matches!(event.kind, c6_api::EventKind::User { command_id, .. } if command_id == "mid-turn"));
        let rows = store.queued_inputs("s").await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, "later");
        assert_eq!(rows[0].state, "pending");
    }

    #[tokio::test]
    async fn fork_inputs_keep_attachments_queue_rejection_and_take_back_ownership() {
        use c6_proto::{Attachment, UserInput};

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("head.db")).await.unwrap();
        let worker = WorkerId::new();
        store.create_session(&session("s", worker), &[], false).await.unwrap();
        let attachment = Attachment { name: "original.txt".into(), mime: "text/plain".into(), data: b"original bytes".to_vec() };
        for id in ["take", "reject", "delivered"] {
            let input =
                UserInput { text: "original text".into(), human_origin: true, attachments: vec![attachment.clone()], ..Default::default() };
            let data = legacy_input_command(id, "s", input);
            store.enqueue_command(&NewCommand { id, session_id: "s", worker_id: worker, data, text: Some("original text") }).await.unwrap();
        }
        assert_eq!(store.queued_inputs("s").await.unwrap().len(), 3);
        assert_eq!(store.message_attachments("s", "take").await.unwrap(), Some(vec![attachment.clone()]));
        assert_eq!(store.message_attachments("other", "take").await.unwrap(), None);
        assert!(store.take_back_pending_input("s", "take").await.unwrap());
        assert_eq!(store.reject_command(worker, "reject", "worker is unavailable").await.unwrap(), Some("s".into()));
        assert_ne!(store.session("s").await.unwrap().unwrap().status, "failed");
        let rows = store.queued_inputs("s").await.unwrap();
        assert_eq!(rows.iter().find(|r| r.id == "reject").unwrap().state, "rejected");
        assert!(!rows.iter().any(|r| r.id == "take"));
        // Recover the original upload from the saved done command, not extra
        // files a worker may have attached when resolving its own mentions.
        let event = input_event(1, "delivered");
        store.ingest(worker, "s", &[event]).await.unwrap().unwrap();
        assert_eq!(store.message_attachments("s", "delivered").await.unwrap(), Some(vec![attachment]));
        assert!(!store.take_back_pending_input("s", "delivered").await.unwrap());
        let origins = store.input_origins("s", &["take", "reject", "delivered"]).await.unwrap();
        assert_eq!(origins.len(), 3);
        assert!(origins.values().all(|origin| origin.human));
    }

    #[tokio::test]
    async fn rejected_rewind_preserves_session_and_pending_inputs() {
        use c6_proto::{Rewind, SessionCommand, UserInput, session_command};
        use prost::Message;

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("c6h.db")).await.unwrap();
        let worker = WorkerId::new();
        let mut s = session("a", worker);
        s.status = "idle".into();
        let input = |id: &'static str, text: &'static str| NewCommand {
            id,
            session_id: "a",
            worker_id: worker,
            data: SessionCommand {
                command_id: id.into(),
                session_id: "a".into(),
                ownership_epoch: 0,
                kind: Some(session_command::Kind::Input(UserInput { text: text.into(), ..Default::default() })),
            }
            .encode_to_vec(),
            text: Some(text),
        };
        let rewind = NewCommand {
            id: "rewind",
            session_id: "a",
            worker_id: worker,
            data: SessionCommand {
                command_id: "rewind".into(),
                session_id: "a".into(),
                ownership_epoch: 0,
                kind: Some(session_command::Kind::Rewind(Rewind { to_seq: 3, restore_files: false, stop_children: false })),
            }
            .encode_to_vec(),
            text: None,
        };
        store.create_session(&s, &[input("before", "before rewind"), rewind, input("after", "after rewind")], false).await.unwrap();

        assert_eq!(store.reject_command(worker, "rewind", "remote child has not stopped").await.unwrap().as_deref(), Some("a"));
        let unchanged = store.session("a").await.unwrap().unwrap();
        assert_eq!(unchanged.status, "idle");
        assert!(unchanged.error.is_none(), "a rejected Rewind must not fail its session");
        let rejected: (String, Option<String>) =
            sqlx::query_as("SELECT state, error FROM commands WHERE id = 'rewind'").fetch_one(store.pool()).await.unwrap();
        assert_eq!(rejected, ("rejected".into(), Some("remote child has not stopped".into())));
        let pending = store.pending_commands(worker, 0).await.unwrap();
        assert_eq!(pending.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), ["before", "after"]);
        assert!(store.queued_inputs("a").await.unwrap().iter().all(|c| c.state == "pending" && c.error.is_none()));

        store.enqueue_command(&input("later", "the session can continue")).await.unwrap();
        assert!(store.reject_command(worker, "rewind", "redelivery").await.unwrap().is_none());
        let pending = store.pending_commands(worker, 0).await.unwrap();
        assert_eq!(pending.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), ["before", "after", "later"]);
        assert_eq!(store.session("a").await.unwrap().unwrap().status, "idle");
    }

    #[tokio::test]
    async fn rejected_command_only_fails_session_for_decoded_create() {
        use c6_proto::{SessionCommand, session_command};
        use prost::Message;

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("c6h.db")).await.unwrap();
        let worker = WorkerId::new();
        for (id, kind, text, fails_session) in [
            ("create", Some(session_command::Kind::Create(Default::default())), None, true),
            ("create-with-text", Some(session_command::Kind::Create(Default::default())), Some("not a kind discriminator"), true),
            ("control", Some(session_command::Kind::Rewind(Default::default())), None, false),
            ("missing-kind", None, None, false),
            ("malformed", None, None, false),
        ] {
            let data = if id == "malformed" {
                vec![0xff]
            } else {
                SessionCommand { command_id: id.into(), session_id: id.into(), kind, ownership_epoch: 0 }.encode_to_vec()
            };
            let queued_id = format!("{id}-input");
            store
                .create_session(
                    &session(id, worker),
                    &[
                        NewCommand { id, session_id: id, worker_id: worker, data, text },
                        command(&queued_id, id, worker, Some("queued input")),
                    ],
                    false,
                )
                .await
                .unwrap();
            assert_eq!(store.reject_command(worker, id, "refused").await.unwrap().as_deref(), Some(id));
            let s = store.session(id).await.unwrap().unwrap();
            assert_eq!(s.status, if fails_session { "failed" } else { "starting" }, "{id}");
            assert_eq!(s.error.as_deref(), fails_session.then_some("refused"), "{id}");
            let queued = store.queued_inputs(id).await.unwrap();
            let input = queued.iter().find(|c| c.id == queued_id).unwrap();
            assert_eq!(input.state, if fails_session { "rejected" } else { "pending" }, "{id}");
            assert_eq!(input.error.as_deref(), fails_session.then_some("session failed to start"), "{id}");
        }
    }

    #[tokio::test]
    async fn message_attachments_bounds_durable_scan_by_enqueue_floor_and_highwater() {
        use c6_proto::{Attachment, SessionCommand, UserInput, session_command};
        use prost::Message;

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("c6h.db")).await.unwrap();
        let worker = WorkerId::new();
        store.create_session(&session("s", worker), &[], false).await.unwrap();
        store.ingest(worker, "s", &[input_event(1, "old")]).await.unwrap().unwrap();
        let files = vec![Attachment { name: "upload.txt".into(), mime: "text/plain".into(), data: b"original".to_vec() }];
        for id in ["taken", "unrecorded"] {
            let mut cmd = command(id, "s", worker, Some("draft"));
            cmd.data = SessionCommand {
                command_id: id.into(),
                session_id: "s".into(),
                ownership_epoch: 0,
                kind: Some(session_command::Kind::Input(UserInput { attachments: files.clone(), ..Default::default() })),
            }
            .encode_to_vec();
            store.enqueue_command(&cmd).await.unwrap();
        }
        sqlx::query("UPDATE commands SET state = 'held' WHERE id = 'unrecorded'").execute(&store.pool).await.unwrap();
        assert_eq!(
            store.message_attachments("s", "unrecorded").await.unwrap(),
            Some(files.clone()),
            "held inputs also retain their uploads"
        );
        store.ingest(worker, "s", &[input_event(2, "taken")]).await.unwrap().unwrap();
        sqlx::query("UPDATE commands SET state = 'done' WHERE id = 'unrecorded'").execute(&store.pool).await.unwrap();
        // Neither the historical prefix nor rows beyond the durable highwater
        // may be decoded, even when no matching User is found in the window.
        sqlx::query("UPDATE events SET data = X'FF' WHERE session_id = 's' AND seq = 1").execute(&store.pool).await.unwrap();
        sqlx::query("INSERT INTO events (session_id, seq, ts, data) VALUES ('s', 3, 0, X'FF')").execute(&store.pool).await.unwrap();
        let got = store.message_attachments("s", "taken").await.unwrap().unwrap();
        assert_eq!(got, files);
        assert!(store.message_attachments("s", "unrecorded").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn take_back_bounds_a_100k_event_history_outside_the_retirement_transaction() {
        use prost::Message;
        use std::time::Instant;

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("c6h.db")).await.unwrap();
        let worker = WorkerId::new();
        store.create_session(&session("s", worker), &[], false).await.unwrap();
        let mut tx = store.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
        for start in (1..=100_000).step_by(500) {
            let mut q = sqlx::QueryBuilder::new("INSERT INTO events (session_id, seq, ts, data) ");
            q.push_values(start..start + 500, |mut row, seq| {
                let event = input_event(seq, "history");
                row.push_bind("s").push_bind(seq as i64).push_bind(event.ts_ms).push_bind(event.encode_to_vec());
            });
            q.build().execute(&mut *tx).await.unwrap();
        }
        sqlx::query("UPDATE sessions SET last_seq = 100000 WHERE id = 's'").execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        store.enqueue_command(&command("target", "s", worker, Some("draft"))).await.unwrap();
        // A held command keeps its original durable floor when handed over.
        store.create_session(&session("held", worker), &[], false).await.unwrap();
        store.ingest(worker, "held", &[input_event(1, "other")]).await.unwrap().unwrap();
        {
            let mut conn = store.pool.acquire().await.unwrap();
            insert_command(&mut conn, &command("held-input", "held", worker, Some("held draft")), true).await.unwrap();
        }
        store.release_held("held", None).await.unwrap();
        assert_eq!(store.queued_inputs("held").await.unwrap()[0].enqueued_after_seq, 1);

        let tail: Vec<_> = (100_001..=100_032).map(|seq| input_event(seq, "other")).collect();
        store.ingest(worker, "s", &tail).await.unwrap().unwrap();
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM events WHERE session_id = 's'").fetch_one(&store.pool).await.unwrap();
        assert_eq!(count, 100_032);
        let mut scans = Vec::new();
        let mut retirements = Vec::new();
        for _ in 0..25 {
            sqlx::query("UPDATE commands SET state = 'pending' WHERE id = 'target'").execute(&store.pool).await.unwrap();
            let start = Instant::now();
            let check = store.check_pending_input("s", "target").await.unwrap().unwrap();
            scans.push(start.elapsed().as_micros());
            assert_eq!((check.after_seq, check.through_seq), (100_000, 100_032));
            let start = Instant::now();
            assert!(store.retire_checked_input("s", "target", check).await.unwrap());
            retirements.push(start.elapsed().as_micros());
        }
        scans.sort_unstable();
        retirements.sort_unstable();
        eprintln!(
            "100k history / 32 scanned / 25 samples (microseconds): outside scan min/median/max={}/{}/{}; retirement BEGIN+UPDATE+COMMIT including pool acquire min/median/max={}/{}/{}",
            scans[0], scans[12], scans[24], retirements[0], retirements[12], retirements[24],
        );
        // A corrupt historical prefix must not even be decoded for a new command.
        sqlx::query("UPDATE events SET data = X'FF' WHERE session_id = 's' AND seq = 1").execute(&store.pool).await.unwrap();
        sqlx::query("UPDATE commands SET state = 'pending' WHERE id = 'target'").execute(&store.pool).await.unwrap();
        assert!(!store.input_recorded("s", "target").await.unwrap());
    }

    #[tokio::test]
    async fn take_back_rechecks_log_highwater_pending_and_enqueue_floor_without_locked_decoding() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("c6h.db")).await.unwrap();
        let worker = WorkerId::new();
        store.create_session(&session("s", worker), &[], false).await.unwrap();
        store.enqueue_command(&command("target", "s", worker, Some("draft"))).await.unwrap();
        let check = store.check_pending_input("s", "target").await.unwrap().unwrap();
        store.ingest(worker, "s", &[input_event(1, "other")]).await.unwrap().unwrap();
        assert!(!store.retire_checked_input("s", "target", check).await.unwrap(), "even an unrelated log advance fails closed");
        let check = store.check_pending_input("s", "target").await.unwrap().unwrap();
        sqlx::query("UPDATE commands SET enqueued_after_seq = 1 WHERE id = 'target'").execute(&store.pool).await.unwrap();
        assert!(!store.retire_checked_input("s", "target", check).await.unwrap(), "changed enqueue boundary fails closed");
        let check = store.check_pending_input("s", "target").await.unwrap().unwrap();
        assert!(store.cancel_pending_command("target").await.unwrap());
        assert!(!store.retire_checked_input("s", "target", check).await.unwrap(), "another retirement wins");
        sqlx::query("UPDATE commands SET state = 'pending', enqueued_after_seq = 0 WHERE id = 'target'")
            .execute(&store.pool)
            .await
            .unwrap();
        let check = store.check_pending_input("s", "target").await.unwrap().unwrap();
        assert_eq!(check.after_seq, 0, "legacy floor remains conservative");
        store.ingest(worker, "s", &[input_event(2, "target")]).await.unwrap().unwrap();
        sqlx::query("UPDATE commands SET state = 'pending' WHERE id = 'target'").execute(&store.pool).await.unwrap();
        assert!(!store.retire_checked_input("s", "target", check).await.unwrap());
        assert!(store.input_recorded("s", "target").await.unwrap(), "legacy scan sees durable ownership despite stale pending state");
        assert!(!store.take_back_pending_input("s", "target").await.unwrap());
        store.ingest(worker, "s", &[input_event(3, "legacy")]).await.unwrap().unwrap();
        // A pre-migration command has no enqueue boundary: the schema's
        // default must refuse a recorded input even below today's highwater.
        sqlx::query(
            "INSERT INTO commands (id, session_id, worker_id, data, text, created_at) VALUES ('legacy', 's', ?, X'', 'old draft', 0)",
        )
        .bind(worker.to_string())
        .execute(&store.pool)
        .await
        .unwrap();
        assert_eq!(store.queued_inputs("s").await.unwrap().iter().find(|c| c.id == "legacy").unwrap().enqueued_after_seq, 0);
        assert!(store.input_recorded("s", "legacy").await.unwrap());
    }

    #[tokio::test]
    async fn a_head_restart_recovers_a_steered_report_committed_before_its_hook() {
        recover_report_after_ingest("", "steering-call", false).await;
    }

    #[tokio::test]
    async fn a_head_restart_recovers_a_report_from_the_childs_own_task_notice() {
        recover_report_after_ingest("task-notification", "", false).await;
    }

    #[tokio::test]
    async fn remote_report_waits_for_the_background_notice_turn_across_batches() {
        remote_report_after_split_background_completion(true).await;
    }

    #[tokio::test]
    async fn remote_report_finishes_when_a_separate_passive_completion_notice_arrives() {
        remote_report_after_split_background_completion(false).await;
    }

    async fn remote_report_after_split_background_completion(wake: bool) {
        use c6_proto::{SessionEvent, SessionEventBatch, TurnEndReason, content_block, session_command, session_event::Kind};

        let dir = tempfile::tempdir().unwrap();
        let head = crate::start(crate::HeadConfig {
            data_dir: dir.path().to_owned(),
            bind: vec!["127.0.0.1".parse().unwrap()],
            ui_port: 0,
            worker_port: 0,
            auth: false,
            ..Default::default()
        })
        .await
        .unwrap();
        let st = &head.state;
        let w = WorkerId::new();
        st.store.create_session(&session("parent", w), &[], false).await.unwrap();
        let mut child = session("child", w);
        child.parent_id = Some("parent".into());
        child.remote_template = "probe".into();
        st.store.create_session(&child, &[], false).await.unwrap();
        st.store.add_remote_delegation("input", "child", "parent", "call").await.unwrap();
        st.store.add_remote_delegation("steer", "child", "parent", "").await.unwrap();
        let event = |seq, kind| SessionEvent { seq, ts_ms: c6_core::now_ms(), kind: Some(kind) };
        let ingest = |events| crate::sessions::ingest(st, w, SessionEventBatch { session_id: "child".into(), ownership_epoch: 0, events });
        let task = |state: &str| {
            Kind::BackgroundTask(c6_proto::BackgroundTask {
                task_id: "bg1".into(),
                kind: if wake { "command" } else { "claude_code" }.into(),
                state: state.into(),
                notify: wake,
                ..Default::default()
            })
        };
        let reason = TurnEndReason::Completed as i32;
        let end = |turn| Kind::TurnEnded(c6_proto::TurnEnded { turn, reason });
        st.store
            .ingest(
                w,
                "child",
                &[
                    event(1, Kind::Started(Default::default())),
                    input_event(2, "input"),
                    event(3, Kind::TurnStarted(c6_proto::TurnStarted { turn: 1, ..Default::default() })),
                    event(4, task("started")),
                    event(5, end(1)),
                ],
            )
            .await
            .unwrap();
        crate::remote::turn_ended(st, "child", 5, reason).await;

        // A replicator can split the terminal record from its NoticeQueued.
        let terminal_state = if wake { "finished" } else { "lost" };
        assert_eq!(ingest(vec![event(6, task(terminal_state))]).await.unwrap(), Some(6));
        assert!(st.store.pending_commands(w, 0).await.unwrap().is_empty());

        let id = format!("task:bg1:{terminal_state}");
        let notice = event(
            7,
            Kind::NoticeQueued(c6_proto::NoticeQueued {
                command_id: id.clone(),
                wake,
                reason: if wake { "collecting reports for delivery" } else { "waiting for your next message" }.into(),
                ..Default::default()
            }),
        );
        assert_eq!(ingest(vec![notice.clone()]).await.unwrap(), Some(7));
        if !wake {
            // The notice-only batch must finalize without a turn or a head
            // restart; its receipt then survives replay and recovery.
            for _ in 0..2 {
                let reports = st.store.pending_commands(w, 0).await.unwrap();
                assert_eq!(reports.len(), 1);
                assert_eq!(reports[0].id, "subagent:child:5:call");
                let Some(session_command::Kind::DelegationEnded(report)) = c6_proto::decode_stored_command(&reports[0].data).unwrap().kind
                else {
                    panic!("expected a delegation report");
                };
                assert_eq!(report.reason, TurnEndReason::WorkerRestarted as i32);
                assert!(report.report.contains("bg1): lost"));
                assert_eq!(st.store.waiting_delegations("child").await.unwrap(), [("steer".to_owned(), String::new())]);
                ingest(vec![notice.clone()]).await.unwrap();
                crate::remote::recover(st).await.unwrap();
            }
            head.shutdown().await.unwrap();
            return;
        }

        assert!(st.store.pending_commands(w, 0).await.unwrap().is_empty());
        // Startup replay sees the notice, but not the turn that takes it.
        crate::remote::recover(st).await.unwrap();
        assert!(st.store.pending_commands(w, 0).await.unwrap().is_empty());

        st.store
            .ingest(
                w,
                "child",
                &[
                    event(
                        8,
                        Kind::User(c6_proto::UserMessage { command_id: id, command: "task-notification".into(), ..Default::default() }),
                    ),
                    event(9, Kind::TurnStarted(c6_proto::TurnStarted { turn: 2, ..Default::default() })),
                    event(
                        10,
                        Kind::Assistant(c6_proto::AssistantMessage {
                            blocks: vec![c6_proto::ContentBlock {
                                block: Some(content_block::Block::Text("Final answer after background work.".into())),
                                ..Default::default()
                            }],
                            ..Default::default()
                        }),
                    ),
                    event(11, end(2)),
                ],
            )
            .await
            .unwrap();
        crate::remote::turn_ended(st, "child", 5, reason).await;
        assert!(st.store.pending_commands(w, 0).await.unwrap().is_empty(), "stale hook must defer to the newest end");
        crate::remote::turn_ended(st, "child", 11, reason).await;
        crate::remote::turn_ended(st, "child", 5, reason).await;
        crate::remote::recover(st).await.unwrap();

        let reports = st.store.pending_commands(w, 0).await.unwrap();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].id, "subagent:child:11:call");
        let Some(session_command::Kind::DelegationEnded(report)) = c6_proto::decode_stored_command(&reports[0].data).unwrap().kind else {
            panic!("expected a delegation report");
        };
        assert_eq!(report.report, "Final answer after background work.");
        assert_eq!(st.store.waiting_delegations("child").await.unwrap(), [("steer".to_owned(), String::new())]);
        head.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_missing_parent_leaves_a_visible_report_failure_and_pending_obligation() {
        recover_report_after_ingest("", "steering-call", true).await;
    }

    async fn recover_report_after_ingest(command: &str, delegated_by: &str, missing_parent: bool) {
        use c6_proto::{SessionEvent, TurnEndReason, content_block, session_command, session_event::Kind};

        let dir = tempfile::tempdir().unwrap();
        let config = || crate::HeadConfig {
            data_dir: dir.path().to_owned(),
            bind: vec!["127.0.0.1".parse().unwrap()],
            ui_port: 0,
            worker_port: 0,
            auth: false,
            ..Default::default()
        };
        let head = crate::start(config()).await.unwrap();
        let w = WorkerId::new();
        if !missing_parent {
            head.state.store.create_session(&session("parent", w), &[], false).await.unwrap();
        }
        let mut child = session("child", w);
        child.parent_id = Some("parent".into());
        child.parent_call_id = Some("original-call".into());
        child.remote_template = "probe".into();
        head.state.store.create_session(&child, &[], false).await.unwrap();
        if !delegated_by.is_empty() {
            head.state.store.add_remote_delegation("input", "child", "parent", "").await.unwrap();
        }
        let kinds = [
            Kind::Started(Default::default()),
            Kind::User(c6_proto::UserMessage {
                command_id: "input".into(),
                command: command.into(),
                delegated_by: delegated_by.into(),
                text: "finish the work".into(),
                ..Default::default()
            }),
            Kind::TurnStarted(c6_proto::TurnStarted { turn: 1, ..Default::default() }),
            Kind::Assistant(c6_proto::AssistantMessage {
                blocks: vec![c6_proto::ContentBlock {
                    block: Some(content_block::Block::Text("The recovered final report.".into())),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            Kind::TurnEnded(c6_proto::TurnEnded { turn: 1, reason: TurnEndReason::Completed as i32 }),
        ];
        let events: Vec<_> = kinds
            .into_iter()
            .enumerate()
            .map(|(i, kind)| SessionEvent { seq: i as u64 + 1, ts_ms: c6_core::now_ms(), kind: Some(kind) })
            .collect();
        // Precisely the crash boundary: the events (and per-turn obligation)
        // commit, but sessions::ingest's relay hook has not run.
        head.state.store.ingest(w, "child", &events).await.unwrap().unwrap();
        assert!(!head.state.store.waiting_delegations("child").await.unwrap().is_empty());
        assert!(head.state.store.pending_commands(w, 0).await.unwrap().is_empty());
        head.shutdown().await.unwrap();
        let head = crate::start(config()).await.unwrap();
        if missing_parent {
            let failures = head.state.store.queued_inputs("child").await.unwrap();
            assert_eq!(failures.len(), 1);
            assert_eq!(failures[0].state, "rejected");
            assert!(failures[0].text.as_ref().unwrap().contains("Subagent report delivery failed"));
            assert!(!head.state.store.waiting_delegations("child").await.unwrap().is_empty());
            head.state.store.create_session(&session("parent", w), &[], false).await.unwrap();
            crate::remote::recover(&head.state).await.unwrap();
            assert!(head.state.store.waiting_delegations("child").await.unwrap().is_empty());
            assert!(head.state.store.queued_inputs("child").await.unwrap().is_empty(), "successful retry clears the failure");
            assert_eq!(head.state.store.pending_commands(w, 0).await.unwrap().len(), 1);
        } else {
            let reports = head.state.store.pending_commands(w, 0).await.unwrap();
            assert_eq!(reports.len(), 1);
            let Some(session_command::Kind::DelegationEnded(ended)) = c6_proto::decode_stored_command(&reports[0].data).unwrap().kind
            else {
                panic!("a report")
            };
            assert_eq!(ended.child_session_id, "child");
            assert_eq!(ended.report, "The recovered final report.");
            assert!(ended.wake && ended.call_id.is_empty());
            assert!(head.state.store.waiting_delegations("child").await.unwrap().is_empty());
            crate::remote::recover(&head.state).await.unwrap();
            assert_eq!(head.state.store.pending_commands(w, 0).await.unwrap().len(), 1, "recovery queues one report, not one per replay");
            head.state.store.reject_command(w, &reports[0].id, "parent cannot accept the report").await.unwrap();
            assert_ne!(
                head.state.store.session("parent").await.unwrap().unwrap().status,
                "failed",
                "a rejected report is not a rejected Create"
            );
            let rejected = head.state.store.queued_inputs("parent").await.unwrap();
            assert_eq!(rejected.len(), 1);
            assert!(rejected[0].text.as_ref().unwrap().contains("Subagent report delivery failed"));
            assert!(rejected[0].error.as_ref().unwrap().contains("parent cannot accept"));
        }
        head.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn message_rate_window_counts_senders_states_and_age_but_not_restore_replays() {
        use c6_proto::{SessionCommand, UserInput, session_command};
        use prost::Message;

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("c6h.db")).await.unwrap();
        let worker = WorkerId::new();
        store.create_session(&session("target", worker), &[], false).await.unwrap();
        let input = |id: &'static str, from: &str| NewCommand {
            id,
            session_id: "target",
            worker_id: worker,
            data: SessionCommand {
                command_id: id.into(),
                session_id: "target".into(),
                ownership_epoch: 0,
                kind: Some(session_command::Kind::Input(UserInput { from_session_id: from.into(), ..Default::default() })),
            }
            .encode_to_vec(),
            text: None,
        };
        for (id, from, state, at) in [
            ("old", "alice", "done", 999),
            ("pending", "alice", "pending", 1_000),
            ("done", "alice", "done", 1_001),
            ("rejected", "alice", "rejected", 1_002),
            ("bob", "bob", "pending", 1_003),
            ("user", "", "pending", 1_004),
        ] {
            let c = input(id, from);
            store.enqueue_command(&c).await.unwrap();
            sqlx::query("UPDATE commands SET created_at = ?, state = ? WHERE id = ?")
                .bind(at)
                .bind(state)
                .bind(id)
                .execute(&store.pool)
                .await
                .unwrap();
        }
        let restore = NewCommand {
            id: "restore",
            session_id: "target",
            worker_id: worker,
            data: SessionCommand { kind: Some(session_command::Kind::Restore(Default::default())), ..Default::default() }.encode_to_vec(),
            text: None,
        };
        assert!(store.replace_with_restore("pending", &restore, &input("replay", "alice"), 0).await.unwrap());
        let sent = store.recent_session_messages(1_000).await.unwrap();
        assert_eq!(sent["alice"], [1_000, 1_001, 1_002]);
        assert_eq!(sent["bob"], [1_003]);
        assert_eq!(sent.len(), 2, "person/API inputs do not count as session sends");
    }

    #[tokio::test]
    async fn session_message_limit_survives_a_head_restart_and_expires() {
        let dir = tempfile::tempdir().unwrap();
        let config = || crate::HeadConfig {
            data_dir: dir.path().to_owned(),
            bind: vec!["127.0.0.1".parse().unwrap()],
            ui_port: 0,
            worker_port: 0,
            auth: false,
            ..Default::default()
        };
        let head = crate::start(config()).await.unwrap();
        let worker = WorkerId::new();
        let (alice, bob) = (session("alice", worker), session("bob", worker));
        for s in [&alice, &bob] {
            head.state.store.create_session(s, &[], false).await.unwrap();
        }
        let limits = c6_api::SubagentLimits { messages_per_hour: 2, ..Default::default() };
        head.state.store.set_setting(crate::sessions::SUBAGENT_LIMITS, &serde_json::to_string(&limits).unwrap()).await.unwrap();
        let message = serde_json::json!({"to": "bob", "message": "queued while offline"});
        for _ in 0..2 {
            crate::sessions::message_from(&head.state, &alice, &message).await.unwrap();
        }
        assert!(crate::sessions::message_from(&head.state, &alice, &message).await.unwrap_err().to_string().contains("last hour"));
        head.shutdown().await.unwrap();

        let head = crate::start(config()).await.unwrap();
        assert!(crate::sessions::message_from(&head.state, &alice, &message).await.unwrap_err().to_string().contains("last hour"));
        // The window belongs to the sending session, not the recipient.
        crate::sessions::message_from(&head.state, &bob, &serde_json::json!({"to": "alice", "message": "reply"})).await.unwrap();
        sqlx::query("UPDATE commands SET created_at = ?")
            .bind(c6_core::now_ms() - 3_600_001)
            .execute(&head.state.store.pool)
            .await
            .unwrap();
        head.shutdown().await.unwrap();

        let head = crate::start(config()).await.unwrap();
        crate::sessions::message_from(&head.state, &alice, &message).await.unwrap();
        head.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn held_commands_wait_and_then_come_after_what_was_sent() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("c6h.db")).await.unwrap();
        let w = WorkerId::new();
        let ids = |rows: &[CommandRow]| rows.iter().map(|c| c.id.clone()).collect::<Vec<_>>();

        store
            .create_session(&session("a", w), &[command("a-create", "a", w, None), command("a-input", "a", w, Some("hi"))], true)
            .await
            .unwrap();
        // Queued behind a held start: held too.
        store.enqueue_command(&command("a-more", "a", w, Some("and"))).await.unwrap();
        // Another session's, sent while a's are held.
        store.create_session(&session("b", w), &[command("b-create", "b", w, None)], false).await.unwrap();
        let sent = store.pending_commands(w, 0).await.unwrap();
        assert_eq!(ids(&sent), ["b-create"]);
        assert_eq!(ids(&store.queued_inputs("a").await.unwrap()), ["a-input", "a-more"], "held inputs show as queued");
        assert_eq!(store.held_sessions().await.unwrap(), ["a"]);

        let created_at = store.queued_inputs("a").await.unwrap()[0].created_at;
        assert_eq!(store.release_held("a", Some(("a-create", b"with brief"))).await.unwrap(), 3);
        let after = store.pending_commands(w, sent[0].seq).await.unwrap();
        assert_eq!(ids(&after), ["a-create", "a-input", "a-more"], "in order, after what was sent");
        assert_eq!(after[0].data, b"with brief");
        assert_eq!(after[1].data, b"a-input");
        assert_eq!(after[1].created_at, created_at);
        assert!(store.held_sessions().await.unwrap().is_empty());
        assert_eq!(store.release_held("a", None).await.unwrap(), 0, "released once");
        store.enqueue_command(&command("a-later", "a", w, None)).await.unwrap();
        assert_eq!(store.pending_commands(w, after[2].seq).await.unwrap()[0].id, "a-later", "no longer held");
    }

    #[tokio::test]
    async fn a_failed_hand_over_fails_the_session() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("c6h.db")).await.unwrap();
        let w = WorkerId::new();
        store
            .create_session(&session("a", w), &[command("a-create", "a", w, None), command("a-input", "a", w, Some("hi"))], true)
            .await
            .unwrap();
        store.fail_held("a", "could not hand it to its worker: disk full").await.unwrap();
        let s = store.session("a").await.unwrap().unwrap();
        assert_eq!((s.status.as_str(), s.error.as_deref()), ("failed", Some("could not hand it to its worker: disk full")));
        let queued = store.queued_inputs("a").await.unwrap();
        assert_eq!((queued.len(), queued[0].state.as_str()), (1, "rejected"));
        assert!(store.held_sessions().await.unwrap().is_empty());
        assert!(store.pending_commands(w, 0).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_failure_is_seen_once_you_look_after_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("c6h.db")).await.unwrap();
        let w = WorkerId::new();
        store.create_session(&session("a", w), &[command("a-create", "a", w, None)], true).await.unwrap();
        assert_eq!(store.turn_seen("a").await.unwrap(), (0, 0));
        assert!(!store.mark_seen("a", c6_core::now_ms()).await.unwrap(), "nothing ended yet");
        store.fail_held("a", "could not hand it to its worker").await.unwrap();
        let (ended, seen) = store.turn_seen("a").await.unwrap();
        assert!(ended > 0 && seen == 0, "{ended} {seen}");
        assert!(store.mark_seen("a", ended).await.unwrap());
        assert!(!store.mark_seen("a", ended + 5).await.unwrap(), "already seen");
        assert_eq!(store.turn_seen("a").await.unwrap(), (ended, ended));
    }
}
