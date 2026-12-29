//! A disposable reading projection. A build is visible only when its cursor
//! reaches the session watermark in the reader's SQLite snapshot.
use crate::{HeadState, catchup::visible, realms::Caller, session_history::Index};
use c6_api::{ContentBlock, Event, EventKind, PromptsQuery, SessionPrompt, TranscriptRow, TranscriptWindow, WindowQuery};
use c6_proto::SessionEvent;
use prost::Message;
use sqlx::{Row, SqliteConnection, SqlitePool};

const VERSION: i64 = 1;

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct Build {
    last: TranscriptRow,
    prompts: Index,
    count: u64,
    turn: Option<u64>,
    usage: [u64; 6],
}

fn classify(e: &EventKind) -> &'static str {
    match e {
        EventKind::User { .. } => "user",
        EventKind::Assistant { blocks, .. } if blocks.iter().any(|b| matches!(b, ContentBlock::ToolUse { .. })) => "tools",
        EventKind::Assistant { .. } => "reply",
        EventKind::ToolResult { .. } => "tools",
        _ if e.summary() => "summary",
        _ => "notice",
    }
}

fn summary_key(kind: &EventKind) -> Option<&'static str> {
    Some(match kind {
        EventKind::Started { .. } => "start",
        EventKind::TurnStarted { .. } => "turn",
        EventKind::TurnEnded { .. } => "end",
        EventKind::ModelSwitched { .. } => "model",
        EventKind::SubagentModelSet { .. } => "child_model",
        EventKind::Usage { .. } => "usage",
        EventKind::Compaction { .. } => "compact",
        _ if kind.summary() => "activity",
        _ => return None,
    })
}

impl Build {
    async fn load(db: &mut SqliteConnection, id: &str) -> anyhow::Result<(i64, Self)> {
        let saved: Option<(i64, String)> = sqlx::query_as("SELECT through,state FROM transcript_builds WHERE session_id=? AND version=?")
            .bind(id)
            .bind(VERSION)
            .fetch_optional(db)
            .await?;
        match saved {
            Some((through, json)) => Ok((through, serde_json::from_str(&json)?)),
            None => Ok((0, Self::default())),
        }
    }

    async fn save(&self, db: &mut SqliteConnection, id: &str, through: i64) -> anyhow::Result<()> {
        sqlx::query("INSERT OR REPLACE INTO transcript_builds VALUES (?,?,?,?)")
            .bind(id)
            .bind(VERSION)
            .bind(through)
            .bind(serde_json::to_string(self)?)
            .execute(db)
            .await?;
        Ok(())
    }

    async fn feed(&mut self, db: &mut SqliteConnection, id: &str, e: Event) -> anyhow::Result<()> {
        let kind = classify(&e.kind);
        let key = summary_key(&e.kind);
        if let EventKind::TurnStarted { turn, .. } = &e.kind {
            self.turn = Some(*turn);
        }
        // Tool results are drawn inside their calls. Keep consecutive results
        // with the calling message, not as standalone paging stops.
        if matches!(e.kind, EventKind::ToolResult { .. }) && self.last.kind == "tools" {
            self.last.seq_last = e.seq;
            sqlx::query("UPDATE transcript_rows SET seq_last=? WHERE session_id=? AND version=? AND row=?")
                .bind(e.seq as i64)
                .bind(id)
                .bind(VERSION)
                .bind(self.last.row as i64)
                .execute(db)
                .await?;
            return Ok(());
        }
        if let EventKind::Rewound { to_seq, .. } = &e.kind {
            sqlx::query("UPDATE transcript_rows SET prompt=NULL,prompt_no=NULL WHERE session_id=? AND version=? AND seq_last>=? AND prompt IS NOT NULL")
                .bind(id).bind(VERSION).bind(*to_seq as i64).execute(&mut *db).await?;
            let count: i64 = sqlx::query_scalar(
                "SELECT coalesce(max(prompt_no),0) FROM transcript_rows WHERE session_id=? AND version=? AND prompt_no IS NOT NULL",
            )
            .bind(id)
            .bind(VERSION)
            .fetch_one(&mut *db)
            .await?;
            self.count = count as u64;
            self.prompts = Index::default();
            self.turn = None;
        }
        let prompt_no = (kind == "user").then(|| {
            self.count += 1;
            self.count
        });
        self.last =
            TranscriptRow { row: self.last.row + 1, seq_first: e.seq, seq_last: e.seq, kind: kind.into(), prompt_no, turn: self.turn };
        let summary = key.map(|_| serde_json::to_string(&e)).transpose()?;
        let folded = if let EventKind::Usage {
            input_tokens, cache_read_tokens, cache_write_tokens, output_tokens, reasoning_tokens, ..
        } = &e.kind
        {
            let before = serde_json::to_string(&self.usage)?;
            for (total, n) in
                self.usage.iter_mut().zip([1, *input_tokens, *cache_read_tokens, *cache_write_tokens, *output_tokens, *reasoning_tokens])
            {
                *total = total.saturating_add(n);
            }
            Some(before)
        } else {
            None
        };
        sqlx::query("INSERT INTO transcript_rows(session_id,version,row,seq_first,seq_last,kind,prompt_no,turn,summary,summary_key,folded,ts) VALUES(?,?,?,?,?,?,?,?,?,?,?,?)")
            .bind(id).bind(VERSION).bind(self.last.row as i64).bind(e.seq as i64).bind(e.seq as i64).bind(kind)
            .bind(prompt_no.map(|n|n as i64)).bind(self.turn.map(|n|n as i64)).bind(summary).bind(key).bind(folded).bind(e.ts).execute(&mut *db).await?;
        if matches!(
            e.kind,
            EventKind::User { .. } | EventKind::Assistant { .. } | EventKind::TurnStarted { .. } | EventKind::TurnEnded { .. }
        ) {
            // A new input cannot change earlier prompts. In particular, a
            // bulk import of user messages must not rewrite every prefix.
            let start = if prompt_no.is_some() { self.prompts.prompts.len() } else { 0 };
            self.prompts.feed(&e);
            for p in &self.prompts.prompts[start..] {
                sqlx::query("UPDATE transcript_rows SET prompt=?,turn=? WHERE session_id=? AND version=? AND seq_last=?")
                    .bind(serde_json::to_string(p)?)
                    .bind(p.turn.map(|t| t as i64))
                    .bind(id)
                    .bind(VERSION)
                    .bind(p.seq as i64)
                    .execute(&mut *db)
                    .await?;
            }
            if prompt_no.is_none() || matches!(&e.kind, EventKind::User { blocked, .. } if !blocked.is_empty()) {
                self.prompts.compact();
            }
        }
        if matches!(e.kind,EventKind::TurnEnded{turn,..} if Some(turn)==self.turn) {
            self.turn = None;
        }
        Ok(())
    }
}

/// Already in the log writer's transaction. Don't build an old session under
/// the ingest lock: its first reader resumes it in bounded transactions.
pub(crate) async fn append(db: &mut SqliteConnection, id: &str, events: &[SessionEvent]) -> anyhow::Result<()> {
    let (through, mut build) = Build::load(db, id).await?;
    if events.first().is_none_or(|e| e.seq != through as u64 + 1) {
        return Ok(());
    }
    for e in events.iter().filter_map(crate::convert::event) {
        build.feed(db, id, e).await?;
    }
    build.save(db, id, events.last().unwrap().seq as i64).await
}

fn decode(id: &str, seq: i64, data: &[u8]) -> Option<Event> {
    match SessionEvent::decode(data) {
        Ok(e) if e.seq == seq as u64 => crate::convert::event(&e),
        _ => {
            tracing::warn!(id, seq, "skipping malformed transcript event");
            None
        }
    }
}

/// Events read per write transaction. Reading and decoding happen before the
/// write lock is taken, so a cold rebuild never holds it for long.
const REBUILD_PAGE: i64 = 64;

async fn rebuild(pool: &SqlitePool, id: &str) -> anyhow::Result<()> {
    sqlx::query("INSERT OR IGNORE INTO transcript_heads SELECT id,coalesce((SELECT max(seq) FROM events WHERE session_id=?),0) FROM sessions WHERE id=?")
        .bind(id).bind(id).execute(pool).await?;
    loop {
        let head: i64 = sqlx::query_scalar("SELECT last_seq FROM transcript_heads WHERE session_id=?").bind(id).fetch_one(pool).await?;
        let read: i64 = sqlx::query_scalar("SELECT coalesce((SELECT through FROM transcript_builds WHERE session_id=? AND version=?),0)")
            .bind(id)
            .bind(VERSION)
            .fetch_one(pool)
            .await?;
        let mut page = Vec::new();
        let mut last = read;
        if read < head {
            let rows: Vec<(i64, Vec<u8>)> = sqlx::query_as("SELECT seq,data FROM events WHERE session_id=? AND seq>? ORDER BY seq LIMIT ?")
                .bind(id)
                .bind(read)
                .bind(REBUILD_PAGE)
                .fetch_all(pool)
                .await?;
            anyhow::ensure!(!rows.is_empty(), "missing transcript suffix");
            for (seq, data) in rows {
                page.extend(decode(id, seq, &data));
                last = seq;
            }
        }
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
        let (through, mut build) = Build::load(&mut tx, id).await?;
        if through != read {
            // An append or another reader moved on meanwhile: read again.
            tx.rollback().await?;
            continue;
        }
        for e in page {
            build.feed(&mut tx, id, e).await?;
        }
        build.save(&mut tx, id, last).await?;
        tx.commit().await?;
        if last >= head {
            return Ok(());
        }
        tokio::task::yield_now().await;
    }
}

async fn snapshot(pool: &SqlitePool, id: &str) -> anyhow::Result<(sqlx::Transaction<'static, sqlx::Sqlite>, i64, i64)> {
    loop {
        let mut tx = pool.begin().await?;
        let ready:Option<(i64,i64)>=sqlx::query_as("SELECT version,through FROM transcript_builds JOIN transcript_heads USING(session_id) WHERE session_id=? AND through=last_seq AND version<=? ORDER BY version DESC LIMIT 1")
            .bind(id).bind(VERSION).fetch_optional(&mut *tx).await?;
        if let Some((version, head)) = ready {
            if version < VERSION {
                let pool = pool.clone();
                let id = id.to_owned();
                tokio::spawn(async move {
                    if let Err(error) = rebuild(&pool, &id).await {
                        tracing::warn!(id,%error,"rebuilding transcript");
                    }
                });
            }
            return Ok((tx, version, head));
        }
        tx.rollback().await?;
        rebuild(pool, id).await?;
    }
}

pub(crate) async fn prompts(
    pool: &SqlitePool,
    id: &str,
    q: &PromptsQuery,
) -> anyhow::Result<(Vec<SessionPrompt>, Option<i64>, Option<i64>)> {
    let (mut tx, v, _) = snapshot(pool, id).await?;
    let (first,last)=sqlx::query_as("SELECT (SELECT min(ts) FROM transcript_rows WHERE session_id=?1 AND version=?2 AND prompt IS NOT NULL),(SELECT max(ts) FROM transcript_rows WHERE session_id=?1 AND version=?2 AND prompt IS NOT NULL)")
        .bind(id).bind(v).fetch_one(&mut *tx).await?;
    let docs:Vec<String>=sqlx::query_scalar("SELECT prompt FROM transcript_rows WHERE session_id=? AND version=? AND prompt IS NOT NULL AND ts>=? AND ts<? AND (ts,seq_first)>(?,?) ORDER BY ts,seq_first LIMIT ?")
        .bind(id).bind(v).bind(q.since.unwrap_or(i64::MIN)).bind(q.until.unwrap_or(i64::MAX)).bind(q.after_ts.unwrap_or(i64::MIN))
        .bind(q.after_seq.unwrap_or(0).min(i64::MAX as u64) as i64).bind(q.limit.unwrap_or(500).clamp(1,1000) as i64+1).fetch_all(&mut *tx).await?;
    Ok((docs.iter().map(|s| serde_json::from_str(s)).collect::<Result<_, _>>()?, first, last))
}

async fn anchor(db: &mut SqliteConnection, id: &str, v: i64, requested: &str, total: i64, seen: i64) -> anyhow::Result<i64> {
    let bad = || crate::bad_request("anchor must be tail, unread, row:N, seq:N or prompt:N");
    let (sql, n) = match requested {
        "tail" => return Ok(total),
        "unread" => ("SELECT row FROM transcript_rows WHERE session_id=? AND version=? AND ts>? ORDER BY ts,row LIMIT 1", seen),
        s => {
            let (key, value) = s.split_once([':', ' ']).ok_or_else(bad)?;
            let n = value.parse::<i64>().ok().filter(|n| *n >= 0).ok_or_else(bad)?;
            match key {
                "row" => return Ok(n.max(1).min(total)),
                "seq" => ("SELECT row FROM transcript_rows WHERE session_id=? AND version=? AND seq_last>=? ORDER BY seq_last LIMIT 1", n),
                "prompt" => ("SELECT row FROM transcript_rows WHERE session_id=? AND version=? AND prompt_no=?", n),
                _ => return Err(bad()),
            }
        }
    };
    Ok(sqlx::query_scalar(sql).bind(id).bind(v).bind(n).fetch_optional(db).await?.unwrap_or(total))
}

pub(crate) async fn window(st: &HeadState, id: &str, q: &WindowQuery, caller: &Caller) -> anyhow::Result<TranscriptWindow> {
    if visible(st, id, caller).await?.incognito {
        return Err(crate::bad_request("use the live stream for temporary sessions"));
    }
    let requested = q.anchor.as_deref().unwrap_or("tail");
    let seen = if requested == "unread" { st.store.turn_seen(id).await?.1 } else { 0 };
    let (mut tx, v, head) = snapshot(&st.store.pool, id).await?;
    let total: i64 = sqlx::query_scalar("SELECT coalesce(max(row),0) FROM transcript_rows WHERE session_id=? AND version=?")
        .bind(id)
        .bind(v)
        .fetch_one(&mut *tx)
        .await?;
    let at = anchor(&mut tx, id, v, requested, total, seen).await?;
    let before = q.before.unwrap_or(if requested == "tail" { 399 } else { 199 }).min(399) as i64;
    let after = q.after.unwrap_or(200).min(399 - before as u64) as i64;
    let mut out = TranscriptWindow { version: v, total: total as u64, head_seq: head as u64, ..Default::default() };
    for r in sqlx::query("SELECT row,seq_first,seq_last,kind,prompt_no,turn FROM transcript_rows WHERE session_id=? AND version=? AND row BETWEEN ? AND ? ORDER BY row")
        .bind(id).bind(v).bind(at-before).bind(at+after).fetch_all(&mut *tx).await? {
        out.rows.push(TranscriptRow{row:r.get::<i64,_>(0) as u64,seq_first:r.get::<i64,_>(1) as u64,seq_last:r.get::<i64,_>(2) as u64,
            kind:r.get(3),prompt_no:r.get::<Option<i64>,_>(4).map(|n|n as u64),turn:r.get::<Option<i64>,_>(5).map(|n|n as u64)});
    }
    let Some(first) = out.rows.first() else {
        out.last_seq = head as u64;
        return Ok(out);
    };
    let last = out.rows.last().unwrap();
    out.last_seq = if last.row == out.total { out.head_seq } else { last.seq_last };
    // Fixed number of index seeks, never replay old turns or model calls.
    for key in ["start", "turn", "end", "model", "child_model", "usage", "compact", "activity"] {
        let summaries:Vec<(String,Option<String>)>=sqlx::query_as("SELECT summary,folded FROM transcript_rows WHERE session_id=? AND version=? AND summary_key=? AND row<? ORDER BY row DESC LIMIT ?")
            .bind(id).bind(v).bind(key).bind(first.row as i64).bind(if key=="activity" {128} else {1}).fetch_all(&mut *tx).await?;
        for (json, folded) in summaries {
            out.summaries.push(serde_json::from_str(&json)?);
            if let Some(s) = folded {
                out.folded = serde_json::from_str(&s)?;
            }
        }
    }
    out.summaries.sort_by_key(|e| e.seq);
    // The only event payload read on a warm open. Both bounds matter: in
    // particular don't fetch a whole turn to render a historical anchor.
    let data: Vec<(i64, Vec<u8>)> = sqlx::query_as("SELECT seq,data FROM events WHERE session_id=? AND seq BETWEEN ? AND ? ORDER BY seq")
        .bind(id)
        .bind(first.seq_first as i64)
        .bind(last.seq_last as i64)
        .fetch_all(&mut *tx)
        .await?;
    out.events = data.into_iter().filter_map(|(seq, data)| decode(id, seq, &data)).collect();
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catchup::tests::{ev, reply, result, user};
    use c6_proto::session_event::Kind;

    fn log() -> Vec<SessionEvent> {
        [
            Kind::User(c6_proto::UserMessage { text: "one".into(), ..Default::default() }),
            Kind::TurnStarted(c6_proto::TurnStarted { turn: 1, ..Default::default() }),
            Kind::TurnEnded(c6_proto::TurnEnded { turn: 1, reason: c6_proto::TurnEndReason::Completed as i32, failure: None }),
            Kind::User(c6_proto::UserMessage { text: "two".into(), ..Default::default() }),
            Kind::User(c6_proto::UserMessage { text: "three".into(), ..Default::default() }),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, kind)| SessionEvent { seq: i as u64 + 1, ts_ms: 10 + i as i64, kind: Some(kind) })
        .collect()
    }

    #[tokio::test]
    async fn tool_results_share_the_call_row() {
        let (_dir, head, _, _) = crate::work::tests::routing_fixture().await;
        let mut tx = head.state.store.pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
        let mut b = Build::default();
        for e in
            [ev(1, 1, user("ask")), ev(2, 2, reply(1, "", &[("a", "read", serde_json::json!({}))])), ev(3, 3, result("a", "ok", false))]
        {
            b.feed(&mut tx, "session", e).await.unwrap();
        }
        assert_eq!((b.last.row, b.last.seq_first, b.last.seq_last, b.last.kind.as_str()), (2, 2, 3, "tools"));
        b.feed(&mut tx, "session", ev(4, 4, reply(1, "done", &[]))).await.unwrap();
        assert_eq!((b.last.row, b.last.kind.as_str()), (3, "reply"));
        tx.rollback().await.unwrap();
        head.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn incremental_matches_rebuild_and_anchors_are_one_based() {
        let (_dir, head, _, _) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let pool = &st.store.pool;
        let id = "session";
        let events = log();
        for batch in events.chunks(2) {
            crate::store::tests::insert_events(&st.store, id, batch).await;
            let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.unwrap();
            append(&mut tx, id, batch).await.unwrap();
            tx.commit().await.unwrap();
        }
        let caller = Caller::root();
        let all = window(st, id, &Default::default(), &caller).await.unwrap();
        assert_eq!(all.rows.len(), 5);
        assert_eq!(all.rows[0].turn, Some(1));
        let inputs = prompts(pool, id, &Default::default()).await.unwrap();
        assert_eq!(inputs.0[0].duration_ms, Some(1));
        for sql in ["DELETE FROM transcript_rows WHERE session_id=?", "DELETE FROM transcript_builds WHERE session_id=?"] {
            sqlx::query(sql).bind(id).execute(pool).await.unwrap();
        }
        assert_eq!(all, window(st, id, &Default::default(), &caller).await.unwrap());
        assert_eq!(inputs, prompts(pool, id, &Default::default()).await.unwrap());
        for (name, n) in [("tail", 5), ("seq:2", 2), ("row:3", 3), ("prompt:2", 4), ("unread", 1)] {
            let q = WindowQuery { anchor: Some(name.into()), before: Some(0), after: Some(0) };
            let page = window(st, id, &q, &caller).await.unwrap();
            assert_eq!(page.rows.len(), 1);
            assert_eq!(page.events[0].seq, n, "{name}");
        }
        let url = format!("http://{}/api/v1/sessions/session/window", head.ui_addrs[0]);
        crate::realms::create(st, &c6_api::RealmIn { id: "other".into(), name: "Other".into(), ..Default::default() }, "you")
            .await
            .unwrap();
        let denied = reqwest::Client::new().get(url).header("x-c6-realm", "other").send().await.unwrap();
        assert_eq!(denied.status(), reqwest::StatusCode::NOT_FOUND);
        head.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn warm_window_cannot_read_payloads_outside_its_bounds() {
        let (_dir, head, _, _) = crate::work::tests::routing_fixture().await;
        let st = &head.state;
        let pool = &st.store.pool;
        crate::store::tests::insert_events(&st.store, "session", &log()).await;
        rebuild(pool, "session").await.unwrap();
        // A SQL error, not just an undecodable protobuf: even fetching and
        // then discarding an extra payload would fail this read.
        sqlx::query("ALTER TABLE events RENAME TO test_events").execute(pool).await.unwrap();
        sqlx::query(
            "CREATE VIEW events AS SELECT session_id,seq,ts,CASE WHEN seq=4 THEN data ELSE json('not json') END AS data FROM test_events",
        )
        .execute(pool)
        .await
        .unwrap();
        assert!(sqlx::query("SELECT data FROM events WHERE seq=2").fetch_one(pool).await.is_err());
        let q = WindowQuery { anchor: Some("seq:4".into()), before: Some(0), after: Some(0) };
        let got = window(st, "session", &q, &Caller::root()).await.unwrap();
        assert_eq!(got.events.len(), 1);
        assert_eq!(got.events[0].seq, 4);
        assert_eq!(got.summaries.iter().map(|e| e.seq).collect::<Vec<_>>(), [2, 3]);
        head.shutdown().await.unwrap();
    }
}
