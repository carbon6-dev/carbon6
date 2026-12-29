//! Usage, cost and budgets. Each model call's tokens (from `Usage` events)
//! go into the `usage` table as they are stored; costs come from your
//! per-model prices; budgets cap what sessions with given labels spend per
//! day, week or month.

use std::collections::{BTreeMap, HashMap};

use c6_api as api;
use chrono::{DateTime, Datelike, Duration, Local, NaiveTime, TimeZone};
use prost::Message;
use sqlx::Row;
use tracing::{info, warn};

use crate::store::SessionRow;
use crate::{HeadState, bad_request};

/// Settings keys.
pub const PRICES: &str = "prices";
pub const BUDGETS: &str = "budgets";
/// Budgets already used up: name → period key, so each tells you once.
const BUDGET_STATE: &str = "budget_state";

/// Records a model call (while its event is stored).
pub async fn record(tx: &mut sqlx::SqliteConnection, session_id: &str, seq: u64, ts: i64, u: &c6_proto::Usage) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT OR IGNORE INTO usage (session_id, seq, ts, connection_id, model, input, output, cache_read, cache_write, keep_warm, realm) \
         SELECT ?, ?, ?, COALESCE(NULLIF(?, ''), connection_id), CASE WHEN ? = '' THEN model ELSE ? END, ?, ?, ?, ?, ?, realm FROM sessions WHERE id = ?",
    )
    .bind(session_id)
    .bind(seq as i64)
    .bind(ts)
    .bind(&u.resolved_connection_id)
    .bind(&u.model)
    .bind(&u.model)
    .bind(u.input_tokens as i64)
    .bind(u.output_tokens as i64)
    .bind(u.cache_read_tokens as i64)
    .bind(u.cache_write_tokens as i64)
    .bind(u.keep_warm)
    .bind(session_id)
    .execute(&mut *tx)
    .await?;
    if !u.request_manifest.is_empty()
        && let Ok(manifest) = serde_json::from_str::<serde_json::Value>(&u.request_manifest)
        && let Some(id) = manifest["id"].as_str()
    {
        sqlx::query("INSERT OR REPLACE INTO request_index(session_id,request_id,seq,manifest) SELECT ?,?,?,? WHERE EXISTS (SELECT 1 FROM sessions WHERE id=?)")
            .bind(session_id).bind(id).bind(seq as i64).bind(&u.request_manifest).bind(session_id).execute(&mut *tx).await?;
    }
    crate::cache_lifetime::record(tx, session_id, seq).await?;
    Ok(())
}

/// Meter only newly accepted private events. Never write a call row, a
/// session identifier, or an exact timestamp for an incognito session.
pub(crate) async fn incognito_events(st: &HeadState, session_id: &str, events: &[c6_proto::SessionEvent]) {
    use c6_proto::session_event::Kind;

    if !events.iter().any(|e| matches!(e.kind, Some(Kind::Usage(_)))) {
        return;
    }
    let Ok(Some(s)) = st.store.session(session_id).await else { return };
    if !s.incognito {
        return;
    }
    let result = async {
        let mut tx = st.store.pool.begin().await?;
        for e in events {
            let Some(Kind::Usage(u)) = &e.kind else { continue };
            let day = Local.timestamp_millis_opt(e.ts_ms).single().unwrap_or_else(Local::now).format("%Y-%m-%d").to_string();
            let model = if u.model.is_empty() { &s.model } else { &u.model };
            sqlx::query(
                "INSERT INTO incognito_usage (day, realm, model, keep_warm, calls, input, output, cache_read, cache_write) \
                 VALUES (?, ?, ?, ?, 1, ?, ?, ?, ?) ON CONFLICT(day, realm, model, keep_warm) DO UPDATE SET \
                 calls = calls + 1, input = input + excluded.input, output = output + excluded.output, \
                 cache_read = cache_read + excluded.cache_read, cache_write = cache_write + excluded.cache_write",
            )
            .bind(day)
            .bind(&s.realm)
            .bind(model)
            .bind(u.keep_warm)
            .bind(u.input_tokens as i64)
            .bind(u.output_tokens as i64)
            .bind(u.cache_read_tokens as i64)
            .bind(u.cache_write_tokens as i64)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await
    }
    .await;
    if let Err(error) = result {
        warn!(%error, "recording aggregate incognito usage");
    }
}

/// Fills the table from events stored before it existed (once).
pub fn spawn_backfill(st: std::sync::Arc<HeadState>) {
    spawn_event_backfill(st, EventBackfill::Usage);
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum EventBackfill {
    Usage,
    Activity,
}

impl EventBackfill {
    fn keys(self) -> (&'static str, &'static str) {
        // Older heads treat any value in the original marker as finished.
        match self {
            Self::Usage => ("usage_backfilled", "usage_backfill_cursor"),
            Self::Activity => ("activity_backfilled", "activity_backfill_cursor"),
        }
    }

    async fn state<'e, E: sqlx::Executor<'e, Database = sqlx::Sqlite>>(self, db: E) -> anyhow::Result<(bool, Option<String>)> {
        let (done, cursor) = self.keys();
        Ok(sqlx::query_as("SELECT EXISTS(SELECT 1 FROM settings WHERE key = ?), (SELECT value FROM settings WHERE key = ?)")
            .bind(done)
            .bind(cursor)
            .fetch_one(db)
            .await?)
    }
}

pub(crate) fn spawn_event_backfill(st: std::sync::Arc<HeadState>, job: EventBackfill) {
    tokio::spawn(async move {
        match backfill_events(&st.store.pool, &st.shutdown, job).await {
            Ok(events) if events > 0 => info!(?job, events, "filled index from earlier events"),
            Ok(_) => {}
            Err(e) => warn!(?job, "filling index from earlier events: {e:#}"),
        }
    });
}

const EVENT_BACKFILL_BATCH: i64 = 128;

#[derive(serde::Serialize, serde::Deserialize)]
struct BackfillCursor {
    after: (String, i64),
    through: (String, i64),
}

async fn backfill_events(
    pool: &sqlx::SqlitePool,
    shutdown: &tokio_util::sync::CancellationToken,
    job: EventBackfill,
) -> anyhow::Result<usize> {
    let mut events = 0;
    while !shutdown.is_cancelled() {
        let Some(n) = backfill_batch(pool, job).await? else { break };
        events += n;
        // Leave a gap for foreground writers rather than immediately
        // trying to acquire another writer after COMMIT. Stop between
        // pages rather than interrupting a page's transaction.
        tokio::select! {
            _ = shutdown.cancelled() => break,
            _ = tokio::time::sleep(std::time::Duration::from_millis(10)) => {}
        }
    }
    Ok(events)
}

/// None means finished; Some(0) means another backfill won this page.
async fn backfill_batch(pool: &sqlx::SqlitePool, job: EventBackfill) -> anyhow::Result<Option<usize>> {
    let (done, saved) = job.state(pool).await?;
    if done {
        return Ok(None);
    }
    let cursor: Option<BackfillCursor> = saved.as_deref().map(serde_json::from_str).transpose()?;
    // Capture the end once and persist it with the first page. New events
    // are indexed at ingest, even if their key falls before our cursor.
    let through = match &cursor {
        Some(cursor) => Some(cursor.through.clone()),
        None => {
            sqlx::query_as("SELECT session_id, seq FROM events ORDER BY session_id DESC, seq DESC LIMIT 1").fetch_optional(pool).await?
        }
    };
    let mut events = Vec::new();
    let mut next = None;
    if let Some((end_session, end_seq)) = through {
        let query = if let Some(cursor) = cursor {
            sqlx::query(
                "SELECT session_id, seq, ts, data FROM events WHERE (session_id, seq) <= (?, ?) AND (session_id, seq) > (?, ?) \
                 ORDER BY session_id, seq LIMIT ?",
            )
            .bind(&end_session)
            .bind(end_seq)
            .bind(cursor.after.0)
            .bind(cursor.after.1)
        } else {
            sqlx::query("SELECT session_id, seq, ts, data FROM events WHERE (session_id, seq) <= (?, ?) ORDER BY session_id, seq LIMIT ?")
                .bind(&end_session)
                .bind(end_seq)
        };
        // No reader transaction is held while decoding, and no SQLite
        // writer has been acquired. The source log is append-only.
        let mut after = None;
        for r in query.bind(EVENT_BACKFILL_BATCH).fetch_all(pool).await? {
            let session: String = r.get("session_id");
            let seq: i64 = r.get("seq");
            let ev = c6_proto::SessionEvent::decode(r.get::<Vec<u8>, _>("data").as_slice())
                .map_err(|e| anyhow::anyhow!("decoding event {session}:{seq}: {e}"))?;
            after = Some((session.clone(), seq));
            events.push((session, r.get::<i64, _>("ts"), ev));
        }
        if let Some(after) = after {
            next = Some(serde_json::to_string(&BackfillCursor { after, through: (end_session, end_seq) })?);
        }
    }

    let (done_key, cursor_key) = job.keys();
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    // Another backfill may have committed while we read and decoded.
    // Recheck under the write lock so progress can never move backwards.
    let (done, current) = job.state(&mut *tx).await?;
    if done || current != saved {
        tx.rollback().await?;
        return Ok(if done { None } else { Some(0) });
    }
    if let Some(next) = next {
        for (session, ts, ev) in &events {
            match job {
                EventBackfill::Usage => {
                    if let Some(c6_proto::session_event::Kind::Usage(u)) = &ev.kind {
                        record(&mut tx, session, ev.seq, *ts, u).await?;
                    }
                }
                EventBackfill::Activity => crate::analytics::mark(&mut tx, session, ev).await?,
            }
        }
        sqlx::query("INSERT INTO settings (key, value) VALUES (?, ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value")
            .bind(cursor_key)
            .bind(next)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(Some(events.len()))
    } else {
        sqlx::query("INSERT INTO settings (key, value) VALUES (?, '1')").bind(done_key).execute(&mut *tx).await?;
        sqlx::query("DELETE FROM settings WHERE key = ?").bind(cursor_key).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(None)
    }
}

pub async fn prices(st: &HeadState) -> anyhow::Result<Vec<api::Price>> {
    Ok(serde_json::from_str(&st.store.setting(PRICES).await?.unwrap_or_default()).unwrap_or_default())
}

pub async fn budgets(st: &HeadState) -> anyhow::Result<Vec<api::Budget>> {
    Ok(serde_json::from_str(&st.store.setting(BUDGETS).await?.unwrap_or_default()).unwrap_or_default())
}

/// Every budget in force: root's, for every session, and each realm's own,
/// for that realm's sessions only.
async fn all_budgets(st: &HeadState) -> anyhow::Result<Vec<(api::Budget, Option<String>)>> {
    let mut out: Vec<(api::Budget, Option<String>)> = crate::lists::read(&st.store.pool, BUDGETS, crate::realms::ROOT)
        .await?
        .into_iter()
        .filter_map(|v| serde_json::from_value(v).ok())
        .map(|b| (b, None))
        .collect();
    let realms: Vec<String> = sqlx::query_scalar("SELECT id FROM realms WHERE id != 'root'").fetch_all(&st.store.pool).await?;
    for r in realms {
        // The realm's own and its apps' (docs/apps.md §5.3).
        for (v, layer) in crate::lists::effective_tagged(&st.store.pool, BUDGETS, &r, None).await? {
            if layer == crate::lists::Layer::Root {
                continue;
            }
            if let Ok(b) = serde_json::from_value::<api::Budget>(v) {
                out.push((b, Some(r.clone())));
            }
        }
    }
    Ok(out)
}

/// Whether a budget covers a session: its labels, and its realm's budgets
/// only its realm.
fn covers(b: &api::Budget, realm: &Option<String>, labels: &[String], session_realm: &str) -> bool {
    realm.as_deref().is_none_or(|r| r == session_realm) && api::labels::applies(&b.applies_to, labels)
}

pub fn check_prices(prices: &[api::Price]) -> anyhow::Result<()> {
    for p in prices {
        if p.model.trim().is_empty() {
            return Err(bad_request("a price needs a model"));
        }
        let all = [Some(p.input), Some(p.output), p.cache_read, p.cache_write];
        if all.iter().flatten().any(|v| !v.is_finite() || *v < 0.0) {
            return Err(bad_request(format!("{}: prices are USD per million tokens, 0 or more", p.model)));
        }
    }
    Ok(())
}

pub fn check_budgets(budgets: &[api::Budget]) -> anyhow::Result<()> {
    for b in budgets {
        let what = |m: &str| bad_request(format!("budget {:?}: {m}", b.name));
        if b.name.trim().is_empty() {
            return Err(bad_request("a budget needs a name"));
        }
        if !matches!(b.period.as_str(), "day" | "week" | "month") {
            return Err(what("the period is day, week or month"));
        }
        if !matches!(b.action.as_str(), "notify" | "block") {
            return Err(what("the action is notify or block"));
        }
        if !b.limit.is_finite() || b.limit <= 0.0 {
            return Err(what("the limit is an amount in USD above 0"));
        }
        crate::sessions::check_selector(&b.applies_to)?;
    }
    Ok(())
}

/// The price for a model: an exact entry, else the longest matching prefix.
pub(crate) fn price_for<'a>(prices: &'a [api::Price], model: &str) -> Option<&'a api::Price> {
    prices.iter().find(|p| p.model == model).or_else(|| {
        prices
            .iter()
            .filter_map(|p| p.model.strip_suffix('*').filter(|prefix| model.starts_with(prefix)).map(|prefix| (prefix.len(), p)))
            .max_by_key(|(n, _)| *n)
            .map(|(_, p)| p)
    })
}

/// A model call.
pub(crate) struct Call {
    pub(crate) keep_warm: bool,
    pub(crate) session_id: String,
    pub(crate) ts: i64,
    pub(crate) connection_id: String,
    pub(crate) model: String,
    pub(crate) input: u64,
    pub(crate) output: u64,
    pub(crate) cache_read: u64,
    pub(crate) cache_write: u64,
}

impl Call {
    pub(crate) fn cost(&self, prices: &[api::Price]) -> Option<f64> {
        let p = price_for(prices, &self.model)?;
        let per = |tokens: u64, price: f64| tokens as f64 * price / 1_000_000.0;
        Some(
            per(self.input, p.input)
                + per(self.output, p.output)
                + per(self.cache_read, p.cache_read.unwrap_or(p.input))
                + per(self.cache_write, p.cache_write.unwrap_or(p.input)),
        )
    }
}

fn add(row: &mut api::UsageRow, c: &Call, cost: Option<f64>) {
    add_calls(row, c, cost, 1);
}

fn add_calls(row: &mut api::UsageRow, c: &Call, cost: Option<f64>, calls: u64) {
    row.input += c.input;
    row.output += c.output;
    row.cache_read += c.cache_read;
    row.cache_write += c.cache_write;
    row.calls += calls;
    match cost {
        Some(x) => row.cost += x,
        None => row.unpriced_calls += calls,
    }
}

pub(crate) async fn calls_since(st: &HeadState, since_ms: i64) -> anyhow::Result<Vec<Call>> {
    let rows = sqlx::query("SELECT * FROM usage WHERE ts >= ? ORDER BY ts").bind(since_ms).fetch_all(&st.store.pool).await?;
    Ok(rows
        .iter()
        .map(|r| Call {
            keep_warm: r.get("keep_warm"),
            session_id: r.get("session_id"),
            ts: r.get("ts"),
            connection_id: r.get("connection_id"),
            model: r.get("model"),
            input: r.get::<i64, _>("input") as u64,
            output: r.get::<i64, _>("output") as u64,
            cache_read: r.get::<i64, _>("cache_read") as u64,
            cache_write: r.get::<i64, _>("cache_write") as u64,
        })
        .collect())
}

struct PrivateBucket {
    day: String,
    calls: u64,
    tokens: Call,
}

async fn private_since(st: &HeadState, start: DateTime<Local>, realm: Option<&str>) -> anyhow::Result<Vec<PrivateBucket>> {
    let rows = sqlx::query(
        "SELECT day, model, keep_warm, calls, input, output, cache_read, cache_write FROM incognito_usage \
         WHERE day >= ? AND (? IS NULL OR realm = ?) ORDER BY day",
    )
    .bind(start.format("%Y-%m-%d").to_string())
    .bind(realm)
    .bind(realm)
    .fetch_all(&st.store.pool)
    .await?;
    Ok(rows
        .iter()
        .map(|r| PrivateBucket {
            day: r.get("day"),
            calls: r.get::<i64, _>("calls") as u64,
            tokens: Call {
                keep_warm: r.get("keep_warm"),
                session_id: String::new(),
                ts: 0,
                connection_id: String::new(),
                model: r.get("model"),
                input: r.get::<i64, _>("input") as u64,
                output: r.get::<i64, _>("output") as u64,
                cache_read: r.get::<i64, _>("cache_read") as u64,
                cache_write: r.get::<i64, _>("cache_write") as u64,
            },
        })
        .collect())
}

/// Model usage in `realm` as points of a usage series (docs/os.md §4.4):
/// `model_spend` (at today's prices), `model_tokens` or `model_calls`,
/// each with the dimensions model and connection.
pub async fn as_points(
    st: &HeadState,
    realm: &str,
    series: &str,
    from: i64,
    to: i64,
) -> anyhow::Result<Vec<(i64, f64, serde_json::Map<String, serde_json::Value>)>> {
    let prices = prices(st).await?;
    let rows = sqlx::query("SELECT * FROM usage WHERE realm = ? AND ts >= ? AND ts < ? ORDER BY ts LIMIT 200000")
        .bind(realm)
        .bind(from)
        .bind(to)
        .fetch_all(&st.store.pool)
        .await?;
    Ok(rows
        .iter()
        .map(|r| {
            let c = Call {
                keep_warm: r.get("keep_warm"),
                session_id: r.get("session_id"),
                ts: r.get("ts"),
                connection_id: r.get("connection_id"),
                model: r.get("model"),
                input: r.get::<i64, _>("input") as u64,
                output: r.get::<i64, _>("output") as u64,
                cache_read: r.get::<i64, _>("cache_read") as u64,
                cache_write: r.get::<i64, _>("cache_write") as u64,
            };
            let value = match series {
                "model_spend" => c.cost(&prices).unwrap_or(0.0),
                "model_tokens" => (c.input + c.output + c.cache_read + c.cache_write) as f64,
                _ => 1.0,
            };
            let mut dims = serde_json::Map::new();
            dims.insert("model".into(), c.model.clone().into());
            dims.insert("connection".into(), c.connection_id.clone().into());
            (c.ts, value, dims)
        })
        .collect())
}

/// The sessions calls were made in, loaded once each.
#[derive(Default)]
pub(crate) struct Sessions(HashMap<String, Option<SessionRow>>);

impl Sessions {
    pub(crate) async fn get(&mut self, st: &HeadState, id: &str) -> Option<&SessionRow> {
        if !self.0.contains_key(id) {
            let row = st.store.session(id).await.ok().flatten();
            self.0.insert(id.to_owned(), row);
        }
        self.0.get(id).and_then(Option::as_ref)
    }
}

/// When the current period of a budget began.
pub(crate) fn period_start(period: &str, now: DateTime<Local>) -> DateTime<Local> {
    let today = now.date_naive();
    let day = match period {
        "week" => today - Duration::days(today.weekday().num_days_from_monday() as i64),
        "month" => today.with_day(1).unwrap_or(today),
        _ => today,
    };
    Local.from_local_datetime(&day.and_time(NaiveTime::MIN)).earliest().unwrap_or(now)
}

fn period_end(period: &str, start: DateTime<Local>) -> DateTime<Local> {
    match period {
        "week" => start + Duration::days(7),
        "month" => {
            let d = start.date_naive();
            let next = if d.month() == 12 { d.with_year(d.year() + 1).and_then(|x| x.with_month(1)) } else { d.with_month(d.month() + 1) };
            next.and_then(|n| Local.from_local_datetime(&n.and_time(NaiveTime::MIN)).earliest()).unwrap_or(start + Duration::days(31))
        }
        _ => start + Duration::days(1),
    }
}

/// What sessions a budget covers have spent this period.
async fn spent(
    st: &HeadState,
    b: &api::Budget,
    realm: &Option<String>,
    prices: &[api::Price],
    sessions: &mut Sessions,
) -> anyhow::Result<f64> {
    let start = period_start(&b.period, Local::now());
    let mut total = 0.0;
    for c in calls_since(st, start.timestamp_millis()).await? {
        let Some(s) = sessions.get(st, &c.session_id).await else { continue };
        if covers(b, realm, &s.all_labels(), &s.realm) {
            total += c.cost(prices).unwrap_or(0.0);
        }
    }
    if b.applies_to.is_empty() {
        total += private_since(st, start, realm.as_deref()).await?.iter().filter_map(|b| b.tokens.cost(prices)).sum::<f64>();
    }
    Ok(total)
}

/// Why new work in a session with `labels` is refused: a blocking budget
/// that applies is used up.
pub async fn blocked(st: &HeadState, labels: &[String], realm: &str) -> anyhow::Result<Option<String>> {
    let budgets = all_budgets(st).await?;
    let applicable: Vec<&(api::Budget, Option<String>)> =
        budgets.iter().filter(|(b, r)| b.enabled && b.action == "block" && covers(b, r, labels, realm)).collect();
    if applicable.is_empty() {
        return Ok(None);
    }
    let prices = prices(st).await?;
    let mut sessions = Sessions::default();
    for (b, r) in applicable {
        let spent = spent(st, b, r, &prices, &mut sessions).await?;
        if spent >= b.limit {
            let until = period_end(&b.period, period_start(&b.period, Local::now()));
            return Ok(Some(format!(
                "budget {:?} is used up (${spent:.2} of ${:.2} this {}); it resets {}",
                b.name,
                b.limit,
                b.period,
                until.format("%a %b %-d %H:%M")
            )));
        }
    }
    Ok(None)
}

/// After a session's model calls are stored: tells you (once a period)
/// about budgets they used up, and for blocking ones stops matching turns.
pub async fn after_calls(st: &HeadState, session_id: &str) {
    if let Err(e) = enforce(st, session_id).await {
        warn!(session = %session_id, "checking budgets: {e:#}");
    }
    if let Err(e) = crate::quotas::after_calls(st, session_id, c6_core::now_ms()).await {
        warn!(session = %session_id, "checking plan forecast: {e:#}");
    }
}

/// Which calls were in notice-started turns? A notice delivered into an
/// attended turn doesn't make it unattended, and direct input ends the
/// unattended portion. Reject incomplete attribution rather than guessing.
pub(crate) fn unattended_calls(events: &[c6_proto::SessionEvent]) -> std::collections::HashSet<i64> {
    use c6_proto::session_event::Kind;
    use std::collections::HashSet;
    let mut queue = HashSet::new();
    let mut notice = false;
    let mut direct = false;
    let mut turn = None;
    let mut unattended = false;
    let mut calls = HashSet::new();
    for event in events {
        match &event.kind {
            Some(Kind::Started(_)) => {
                queue.clear();
                notice = false;
                direct = false;
                turn = None;
                unattended = false;
                calls.clear();
            }
            Some(Kind::NoticeQueued(n)) if !n.command_id.is_empty() => {
                queue.insert(n.command_id.as_str());
            }
            Some(Kind::User(u)) if u.blocked.is_empty() => {
                let task_notification = u.command == "task-notification" && (u.origin_recorded || u.task_notice.is_some());
                let notice_input = !u.human_origin
                    && u.api_origin.is_none()
                    && (queue.remove(u.command_id.as_str()) || task_notification || !u.from_session_id.is_empty());
                if turn.is_none() {
                    notice |= notice_input;
                    direct |= !notice_input;
                } else if !notice_input {
                    unattended = false;
                }
            }
            Some(Kind::TurnStarted(t)) => {
                turn = Some(t.turn);
                unattended = notice && !direct;
                notice = false;
                direct = false;
            }
            Some(Kind::TurnEnded(t)) if turn == Some(t.turn) => {
                turn = None;
                unattended = false;
            }
            Some(Kind::Usage(u)) if unattended && !u.keep_warm => {
                calls.insert(event.seq as i64);
            }
            _ => {}
        }
    }
    calls
}

async fn enforce(st: &HeadState, session_id: &str) -> anyhow::Result<()> {
    let budgets = all_budgets(st).await?;
    if budgets.is_empty() {
        return Ok(());
    }
    let Some(session) = st.store.session(session_id).await? else { return Ok(()) };
    let labels = session.all_labels();
    let prices = prices(st).await?;
    let mut sessions = Sessions::default();
    for (b, r) in budgets.iter().filter(|(b, r)| b.enabled && covers(b, r, &labels, &session.realm)) {
        let spent = spent(st, b, r, &prices, &mut sessions).await?;
        if spent < b.limit {
            continue;
        }
        let start = period_start(&b.period, Local::now());
        let key = format!("{}:{}", b.period, start.format("%Y-%m-%d"));
        let mut state: HashMap<String, String> =
            serde_json::from_str(&st.store.setting(BUDGET_STATE).await?.unwrap_or_default()).unwrap_or_default();
        if state.get(&b.name) == Some(&key) {
            continue;
        }
        state.insert(b.name.clone(), key);
        st.store.set_setting(BUDGET_STATE, &serde_json::to_string(&state)?).await?;
        let mut stopped = 0;
        if b.action == "block" {
            let running: Vec<SessionRow> =
                sqlx::query_as("SELECT * FROM sessions WHERE status = 'running'").fetch_all(&st.store.pool).await?;
            for s in running.iter().filter(|s| covers(b, r, &s.all_labels(), &s.realm)) {
                if crate::sessions::interrupt(st, &s.id).await.unwrap_or(false) {
                    stopped += 1;
                }
            }
        }
        let until = period_end(&b.period, start).format("%a %b %-d %H:%M");
        info!(budget = %b.name, spent, limit = b.limit, stopped, "budget used up");
        st.notifier.send(crate::notify::Note {
            event: "budget",
            title: format!("Budget {} used up", b.name),
            message: if b.action == "block" {
                format!(
                    "${spent:.2} of ${:.2} this {}. Stopped {stopped} running session(s); new work is refused until {until}.",
                    b.limit, b.period
                )
            } else {
                format!("${spent:.2} of ${:.2} this {} (resets {until}).", b.limit, b.period)
            },
            priority: "high",
            session_id: Some(session_id.to_owned()),
            labels: labels.clone(),
            ..Default::default()
        });
    }
    Ok(())
}

/// What sessions (and their subagents) cost: (USD, model calls).
pub async fn cost_of(st: &HeadState, session_ids: &[String]) -> anyhow::Result<(f64, u64)> {
    if session_ids.is_empty() {
        return Ok((0.0, 0));
    }
    let prices = prices(st).await?;
    let list = serde_json::to_string(session_ids)?;
    // The sessions, their side chats and subagents, all the way down.
    let rows = sqlx::query(
        "WITH RECURSIVE tree(id) AS (SELECT value FROM json_each(?) UNION SELECT s.id FROM sessions s JOIN tree ON s.parent_id = tree.id) \
         SELECT u.* FROM usage u JOIN tree ON tree.id = u.session_id",
    )
    .bind(&list)
    .fetch_all(&st.store.pool)
    .await?;
    let mut cost = 0.0;
    for r in &rows {
        let c = Call {
            keep_warm: r.get("keep_warm"),
            session_id: String::new(),
            ts: 0,
            connection_id: String::new(),
            model: r.get("model"),
            input: r.get::<i64, _>("input") as u64,
            output: r.get::<i64, _>("output") as u64,
            cache_read: r.get::<i64, _>("cache_read") as u64,
            cache_write: r.get::<i64, _>("cache_write") as u64,
        };
        cost += c.cost(&prices).unwrap_or(0.0);
    }
    Ok((cost, rows.len() as u64))
}

/// Labels worth a row in the report: yours (but not each run's) and
/// host:, worker:, repo:.
fn report_label(l: &str) -> bool {
    match l.split_once(':') {
        Some(("run", _)) => false,
        Some((k, _)) => matches!(k, "host" | "worker" | "repo") || !api::labels::AUTO_KEYS.contains(&k),
        None => true,
    }
}

/// `GET /api/v1/usage`: the last `days` days, for sessions with `filter`
/// (and in `realm`, for a realm's caller).
pub async fn report(st: &HeadState, days: u32, filter: &[String], realm: Option<&str>) -> anyhow::Result<api::UsageReport> {
    let days = days.clamp(1, 366);
    let since = period_start("day", Local::now()) - Duration::days(days as i64 - 1);
    let prices = prices(st).await?;
    let connections: HashMap<String, String> = st.store.connections().await?.into_iter().map(|c| (c.id, c.name)).collect();
    let mut sessions = Sessions::default();
    let mut total = api::UsageRow { key: "total".into(), ..Default::default() };
    let mut keep_warm = api::UsageRow { key: "keep_warm".into(), name: "Keep-warm".into(), ..Default::default() };
    let (mut by_day, mut by_model, mut by_connection, mut by_label, mut by_session) =
        (BTreeMap::new(), BTreeMap::new(), BTreeMap::new(), BTreeMap::new(), BTreeMap::new());
    let mut unpriced = std::collections::BTreeSet::new();
    for c in calls_since(st, since.timestamp_millis()).await? {
        let Some(s) = sessions.get(st, &c.session_id).await.cloned() else { continue };
        let labels = s.all_labels();
        if !api::labels::applies(filter, &labels) || realm.is_some_and(|r| r != s.realm) {
            continue;
        }
        let cost = c.cost(&prices);
        if cost.is_none() {
            unpriced.insert(c.model.clone());
        }
        add(&mut total, &c, cost);
        if c.keep_warm {
            add(&mut keep_warm, &c, cost);
        }
        let day = Local.timestamp_millis_opt(c.ts).single().map(|t| t.format("%Y-%m-%d").to_string()).unwrap_or_default();
        let row = |m: &mut BTreeMap<String, api::UsageRow>, key: String, name: String| {
            add(m.entry(key.clone()).or_insert_with(|| api::UsageRow { key, name, ..Default::default() }), &c, cost);
        };
        row(&mut by_day, day.clone(), day);
        row(&mut by_model, c.model.clone(), c.model.clone());
        row(&mut by_connection, c.connection_id.clone(), connections.get(&c.connection_id).cloned().unwrap_or_else(|| "(deleted)".into()));
        for l in labels.iter().filter(|l| report_label(l)) {
            row(&mut by_label, l.clone(), l.clone());
        }
        // Subagents count toward the session that started them (at any
        // depth).
        let (mut root, mut title, mut up) = (s.id.clone(), s.title.clone(), s.parent_id.clone().filter(|_| s.parent_call_id.is_some()));
        for _ in 0..16 {
            let Some(p) = up.take() else { break };
            let Some(r) = sessions.get(st, &p).await else { break };
            (root, title) = (r.id.clone(), r.title.clone());
            up = r.parent_id.clone().filter(|_| r.parent_call_id.is_some());
        }
        row(&mut by_session, root, title);
    }
    if filter.is_empty() {
        for PrivateBucket { day, calls, tokens: c } in private_since(st, since, realm).await? {
            let cost = c.cost(&prices);
            if cost.is_none() {
                unpriced.insert(c.model.clone());
            }
            let add_bucket = |row: &mut api::UsageRow| add_calls(row, &c, cost, calls);
            add_bucket(&mut total);
            if c.keep_warm {
                add_bucket(&mut keep_warm);
            }
            add_bucket(by_day.entry(day.clone()).or_insert_with(|| api::UsageRow { key: day.clone(), name: day, ..Default::default() }));
            let model = c.model.clone();
            add_bucket(by_model.entry(model.clone()).or_insert_with(|| api::UsageRow {
                key: model.clone(),
                name: model,
                ..Default::default()
            }));
        }
    }
    let by_cost = |m: BTreeMap<String, api::UsageRow>, n: usize| {
        let mut v: Vec<api::UsageRow> = m.into_values().collect();
        v.sort_by(|a, b| b.cost.total_cmp(&a.cost).then(b.calls.cmp(&a.calls)));
        v.truncate(n);
        v
    };
    let mut budget_status = Vec::new();
    let mut spent_sessions = Sessions::default();
    // A realm sees root's budgets and its own.
    for (b, r) in all_budgets(st).await?.into_iter().filter(|(_, r)| realm.is_none() || r.is_none() || r.as_deref() == realm) {
        let spent = spent(st, &b, &r, &prices, &mut spent_sessions).await?;
        budget_status.push(api::BudgetStatus {
            blocking: b.enabled && b.action == "block" && spent >= b.limit,
            // A realm's own budget says so.
            name: match &r {
                Some(r) => format!("{} (realm {r})", b.name),
                None => b.name,
            },
            period: b.period,
            limit: b.limit,
            spent,
            action: if b.enabled { b.action } else { "off".into() },
        });
    }
    Ok(api::UsageReport {
        since_ms: since.timestamp_millis(),
        total,
        keep_warm,
        by_day: by_day.into_values().collect(),
        by_model: by_cost(by_model, 50),
        by_connection: by_cost(by_connection, 50),
        by_label: by_cost(by_label, 30),
        top_sessions: by_cost(by_session, 20),
        unpriced_models: unpriced.into_iter().collect(),
        budgets: budget_status,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;

    #[tokio::test]
    async fn keep_warm_usage_is_a_priced_subset_of_totals() {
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
        let worker = c6_core::WorkerId::new();
        backfill_session(&st.store, worker, "priced", 0).await;
        backfill_session(&st.store, worker, "unpriced", 0).await;
        st.store.set_setting(PRICES, r#"[{"model":"model","input":2.0,"output":4.0,"cache_read":0.2,"cache_write":2.5}]"#).await.unwrap();
        let now = Local::now().timestamp_millis();
        let event = |seq, model: &str, keep_warm| c6_proto::SessionEvent {
            seq,
            ts_ms: now,
            kind: Some(c6_proto::session_event::Kind::Usage(c6_proto::Usage {
                model: model.into(),
                keep_warm,
                input_tokens: 100,
                output_tokens: 10,
                cache_read_tokens: 200,
                cache_write_tokens: 20,
                ..Default::default()
            })),
        };
        let events = [event(1, "model", false), event(2, "model", true)];
        st.store.ingest(worker, "priced", &events).await.unwrap();
        // Replay must not count the maintenance call twice.
        st.store.ingest(worker, "priced", &events).await.unwrap();
        st.store.ingest(worker, "unpriced", &[event(1, "unknown", true)]).await.unwrap();
        let r = report(st, 1, &[], Some("home")).await.unwrap();
        assert_eq!((r.total.calls, r.keep_warm.calls, r.keep_warm.unpriced_calls), (3, 2, 1));
        assert_eq!((r.keep_warm.input, r.keep_warm.output, r.keep_warm.cache_read, r.keep_warm.cache_write), (200, 20, 400, 40));
        assert!((r.keep_warm.cost - 0.00033).abs() < 1e-12);
        assert!((r.total.cost - 2.0 * r.keep_warm.cost).abs() < 1e-12);
        assert_eq!(r.by_day[0].calls, 3);
        assert_eq!(r.by_model.iter().map(|r| r.calls).sum::<u64>(), 3);
        assert_eq!(r.top_sessions.iter().map(|r| r.calls).sum::<u64>(), 3);
        assert_eq!(r.unpriced_models, ["unknown"]);
        let budget = api::Budget {
            name: "All calls".into(),
            applies_to: vec![],
            period: "day".into(),
            limit: 1.0,
            action: "block".into(),
            enabled: true,
        };
        assert_eq!(
            spent(st, &budget, &Some("home".into()), &prices(st).await.unwrap(), &mut Sessions::default()).await.unwrap(),
            r.total.cost
        );
        let (cost, calls) = cost_of(st, &["priced".into(), "unpriced".into()]).await.unwrap();
        assert_eq!((cost, calls), (r.total.cost, 3));
        assert_eq!(report(st, 1, &[], Some("elsewhere")).await.unwrap().keep_warm.calls, 0);
        assert_eq!(report(st, 1, &["missing".into()], None).await.unwrap().keep_warm.calls, 0);
        let a = crate::analytics::report(st, 1, &[], "repo", Some("home")).await.unwrap();
        assert_eq!((a.total.calls, a.total.keep_warm_calls), (3, 2));
        assert_eq!(a.total.keep_warm_cost, r.keep_warm.cost);
        assert_eq!(a.by_day[0].keep_warm_calls, 2);
        assert_eq!(a.by_model.iter().map(|r| r.keep_warm_calls).sum::<u64>(), 2);
        assert_eq!(a.by_group.iter().map(|r| r.keep_warm_calls).sum::<u64>(), 2);
        head.shutdown().await.unwrap();
    }

    #[test]
    fn plan_awareness_identifies_notice_started_calls_from_the_journal() {
        use c6_proto::session_event::Kind;
        use c6_proto::{NoticeQueued, TurnEnded, TurnStarted, Usage, UserMessage};
        let direct = || Kind::User(UserMessage { human_origin: true, ..Default::default() });
        let report = || Kind::User(UserMessage { command_id: "report".into(), ..Default::default() });
        let start = |turn| Kind::TurnStarted(TurnStarted { turn, ..Default::default() });
        let end = |turn| Kind::TurnEnded(TurnEnded { turn, ..Default::default() });
        let usage = || Kind::Usage(Usage::default());
        let queue = || Kind::NoticeQueued(NoticeQueued { command_id: "report".into(), ..Default::default() });
        let events = [
            direct(),
            start(1),
            queue(),
            report(),
            usage(),
            end(1), // notice joins a direct turn
            queue(),
            report(),
            start(2),
            usage(),
            direct(),
            usage(),
            end(2), // attended again after direct input
            queue(),
            report(),
            direct(),
            start(3),
            usage(),
            end(3), // merged with human input
        ]
        .into_iter()
        .enumerate()
        .map(|(i, kind)| c6_proto::SessionEvent { seq: (i + 1) as u64, ts_ms: i as i64, kind: Some(kind) })
        .collect::<Vec<_>>();
        assert_eq!(unattended_calls(&events), [10].into());
    }

    #[test]
    fn plan_awareness_excludes_keep_warm_calls_from_open_notice_turns() {
        use c6_proto::session_event::Kind;
        let kinds = [
            Kind::NoticeQueued(c6_proto::NoticeQueued { command_id: "report".into(), ..Default::default() }),
            Kind::User(c6_proto::UserMessage { command_id: "report".into(), ..Default::default() }),
            Kind::TurnStarted(c6_proto::TurnStarted { turn: 1, ..Default::default() }),
            Kind::Usage(c6_proto::Usage { keep_warm: true, ..Default::default() }),
            Kind::Usage(c6_proto::Usage::default()),
        ];
        let events = kinds
            .into_iter()
            .enumerate()
            .map(|(i, kind)| c6_proto::SessionEvent { seq: (i + 1) as u64, kind: Some(kind), ..Default::default() })
            .collect::<Vec<_>>();
        assert_eq!(unattended_calls(&events), [5].into());
    }

    fn usage_event(seq: i64) -> c6_proto::SessionEvent {
        c6_proto::SessionEvent {
            seq: seq as u64,
            ts_ms: seq,
            kind: Some(c6_proto::session_event::Kind::Usage(c6_proto::Usage {
                model: "model".into(),
                input_tokens: 5,
                ..Default::default()
            })),
        }
    }

    async fn backfill_session(store: &Store, worker: c6_core::WorkerId, id: &str, historical: i64) {
        sqlx::query(
            "INSERT INTO sessions (id, worker_id, title, cwd, connection_id, model, status, created_at, updated_at, last_seq) \
             VALUES (?, ?, '', '', 'c', 'session-model', 'idle', 0, 0, ?)",
        )
        .bind(id)
        .bind(worker.to_string())
        .bind(historical)
        .execute(&store.pool)
        .await
        .unwrap();
        let mut tx = store.pool.begin().await.unwrap();
        for seq in 1..=historical {
            sqlx::query("INSERT INTO events (session_id, seq, ts, data) VALUES (?, ?, ?, ?)")
                .bind(id)
                .bind(seq)
                .bind(seq)
                .bind(usage_event(seq).encode_to_vec())
                .execute(&mut *tx)
                .await
                .unwrap();
        }
        tx.commit().await.unwrap();
    }

    async fn derived_counts(store: &Store) -> (i64, i64) {
        sqlx::query_as("SELECT (SELECT COUNT(*) FROM usage), (SELECT COUNT(*) FROM activity)").fetch_one(&store.pool).await.unwrap()
    }

    #[tokio::test]
    async fn keep_warm_flag_survives_backfill_and_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("head.db");
        let store = Store::open(&path).await.unwrap();
        backfill_session(&store, c6_core::WorkerId::new(), "history", 2).await;
        let mut event = usage_event(2);
        if let Some(c6_proto::session_event::Kind::Usage(u)) = &mut event.kind {
            u.keep_warm = true;
        }
        sqlx::query("UPDATE events SET data = ? WHERE session_id = 'history' AND seq = 2")
            .bind(event.encode_to_vec())
            .execute(&store.pool)
            .await
            .unwrap();
        // An old-style insertion omitting the additive column stays ordinary.
        sqlx::query("INSERT INTO usage (session_id, seq, ts, connection_id, model, input, output, cache_read, cache_write) VALUES ('history', 1, 1, 'c', 'model', 5, 0, 0, 0)")
            .execute(&store.pool)
            .await
            .unwrap();
        assert_eq!(backfill_batch(&store.pool, EventBackfill::Usage).await.unwrap(), Some(2));
        store.pool.close().await;
        drop(store);
        let store = Store::open(&path).await.unwrap();
        let flags: Vec<bool> = sqlx::query_scalar("SELECT keep_warm FROM usage ORDER BY seq").fetch_all(&store.pool).await.unwrap();
        assert_eq!(flags, [false, true]);
    }

    #[tokio::test]
    async fn event_backfills_resume_bounded_pages_after_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("head.db");
        let store = Store::open(&path).await.unwrap();
        let worker = c6_core::WorkerId::new();
        let cap = EVENT_BACKFILL_BATCH;
        backfill_session(&store, worker, "history", cap + 2).await;
        backfill_session(&store, worker, "earlier", 0).await;
        let jobs = [EventBackfill::Usage, EventBackfill::Activity];
        for job in jobs {
            assert_eq!(backfill_batch(&store.pool, job).await.unwrap(), Some(cap as usize));
            let (done, saved) = job.state(&store.pool).await.unwrap();
            assert!(!done);
            let cursor: BackfillCursor = serde_json::from_str(&saved.unwrap()).unwrap();
            assert_eq!(cursor.after, ("history".to_owned(), cap));
            assert_eq!(cursor.through, ("history".to_owned(), cap + 2));
        }
        assert_eq!(derived_counts(&store).await, (cap, cap));

        // Actual foreground ingest both before the cursor and beyond the
        // captured end. Neither write should need a historical replay.
        assert!(store.ingest(worker, "earlier", &[usage_event(1)]).await.unwrap().is_some());
        assert!(store.ingest(worker, "history", &[usage_event(cap + 3)]).await.unwrap().is_some());
        assert_eq!(derived_counts(&store).await, (cap + 2, cap + 2));

        store.pool.close().await;
        drop(store);
        let store = Store::open(&path).await.unwrap();
        for job in jobs {
            assert_eq!(backfill_batch(&store.pool, job).await.unwrap(), Some(2));
            assert_eq!(backfill_batch(&store.pool, job).await.unwrap(), None);
            assert_eq!(job.state(&store.pool).await.unwrap(), (true, None));
        }
        assert_eq!(derived_counts(&store).await, (cap + 4, cap + 4));
    }

    #[tokio::test]
    async fn event_backfill_rejects_partial_page_and_honors_legacy_done() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("head.db")).await.unwrap();
        let job = EventBackfill::Usage;
        backfill_session(&store, c6_core::WorkerId::new(), "history", 2).await;
        sqlx::query(
            "CREATE TRIGGER fail_cursor BEFORE INSERT ON settings WHEN NEW.key = 'usage_backfill_cursor' \
             BEGIN SELECT RAISE(ABORT, 'cursor failure'); END",
        )
        .execute(&store.pool)
        .await
        .unwrap();
        let e = backfill_batch(&store.pool, job).await.unwrap_err();
        assert!(e.to_string().contains("cursor failure"));
        assert_eq!(job.state(&store.pool).await.unwrap(), (false, None));
        assert_eq!(derived_counts(&store).await, (0, 0));
        sqlx::query("DROP TRIGGER fail_cursor").execute(&store.pool).await.unwrap();

        store.set_setting(EventBackfill::Activity.keys().0, "1").await.unwrap();
        assert_eq!(backfill_batch(&store.pool, EventBackfill::Activity).await.unwrap(), None);
        assert_eq!(backfill_batch(&store.pool, job).await.unwrap(), Some(2));
        assert_eq!(backfill_batch(&store.pool, job).await.unwrap(), None);
        assert_eq!(derived_counts(&store).await, (2, 0));
    }

    #[test]
    fn prices_and_periods() {
        let p = |m: &str, i: f64| api::Price { model: m.into(), input: i, output: i * 5.0, cache_read: None, cache_write: None };
        let prices = vec![p("claude-*", 1.0), p("claude-opus-*", 5.0), p("claude-opus-5-5", 6.0)];
        assert_eq!(price_for(&prices, "claude-opus-5-5").unwrap().input, 6.0);
        assert_eq!(price_for(&prices, "claude-opus-4-8").unwrap().input, 5.0, "longest prefix");
        assert_eq!(price_for(&prices, "claude-haiku-4-5").unwrap().input, 1.0);
        assert!(price_for(&prices, "qwen3.6:27b").is_none());
        let c = Call {
            keep_warm: false,
            session_id: String::new(),
            ts: 0,
            connection_id: String::new(),
            model: "claude-opus-4-8".into(),
            input: 1_000_000,
            output: 100_000,
            cache_read: 2_000_000,
            cache_write: 0,
        };
        assert!((c.cost(&prices).unwrap() - (5.0 + 2.5 + 10.0)).abs() < 1e-9);

        // 2026-10-14 is a Wednesday.
        let now = Local.with_ymd_and_hms(2026, 10, 14, 15, 30, 0).unwrap();
        assert_eq!(period_start("day", now), Local.with_ymd_and_hms(2026, 10, 14, 0, 0, 0).unwrap());
        assert_eq!(period_start("week", now), Local.with_ymd_and_hms(2026, 10, 12, 0, 0, 0).unwrap());
        assert_eq!(period_start("month", now), Local.with_ymd_and_hms(2026, 10, 1, 0, 0, 0).unwrap());
        let dec = Local.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap();
        assert_eq!(period_end("month", dec), Local.with_ymd_and_hms(2027, 1, 1, 0, 0, 0).unwrap());
    }
}
