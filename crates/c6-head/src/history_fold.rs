//! Lazy checkpoints over the append-only journal. Never hold a writer while
//! decoding history, and never let a slower reader move a checkpoint back.
use crate::store::Store;
use c6_proto::{SessionEvent, session_event::Kind};
use futures::TryStreamExt;
use prost::Message;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

/// Make any payload read at or before the cursor fail inside SQLite, even
/// if a reader would discard that row before decoding it.
#[cfg(test)]
pub(crate) async fn guard_prefix(store: &Store, through: u64) {
    sqlx::query("ALTER TABLE events RENAME TO guarded_events").execute(&store.pool).await.unwrap();
    sqlx::query("CREATE TABLE guard AS SELECT ? AS cursor").bind(through as i64).execute(&store.pool).await.unwrap();
    sqlx::query(
        "CREATE VIEW events AS SELECT session_id,seq,ts,CASE WHEN seq>(SELECT cursor FROM guard) THEN data ELSE json('bad') END AS data FROM guarded_events"
    )
    .execute(&store.pool)
    .await
    .unwrap();
    assert!(sqlx::query("SELECT data FROM events WHERE seq=1").fetch_one(&store.pool).await.is_err());
}

#[tokio::test]
async fn bounded_placements_resolve_the_original_worker_from_the_suffix() {
    let (_dir, head, _, _) = crate::work::tests::routing_fixture().await;
    let st = &head.state;
    let events = crate::store::tests::rewind_history();
    crate::store::tests::insert_events(&st.store, "session", &events).await;
    assert_eq!(crate::sessions::placements(st, "session").await.unwrap().len(), 1);
    let change = c6_proto::PlaceChanged {
        from: Some(c6_proto::SessionPlace { worker_id: "first".into(), ..Default::default() }),
        to: Some(c6_proto::SessionPlace { worker_id: "second".into(), ..Default::default() }),
        ..Default::default()
    };
    crate::store::tests::insert_events(
        &st.store,
        "session",
        &[SessionEvent { seq: 20, kind: Some(Kind::PlaceChanged(change)), ..Default::default() }],
    )
    .await;
    guard_prefix(&st.store, 19).await;
    let rows = serde_json::to_value(crate::sessions::placements(st, "session").await.unwrap()).unwrap();
    assert_eq!(rows[0]["worker_id"], "second");
    assert_eq!(rows[1]["worker_id"], "first");
    head.shutdown().await.unwrap();
}

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Cuts {
    segment: u64,
    ranges: Vec<(u64, u64)>,
}

impl Cuts {
    // As in c6_agent::effective_events, a Started event begins a new
    // segment, and placement and configuration survive every rewind.
    pub(crate) fn observe(&mut self, e: &SessionEvent) {
        match &e.kind {
            Some(Kind::Started(_)) => self.segment = e.seq,
            Some(Kind::Rewound(r)) => self.ranges.push((r.to_seq.max(self.segment), e.seq)),
            _ => {}
        }
    }

    pub(crate) fn keeps(&self, e: &SessionEvent) -> bool {
        match e.kind {
            Some(Kind::Rewound(_)) => false,
            Some(Kind::PlaceChanged(_) | Kind::SpecRefreshed(_)) => true,
            _ => !self.ranges.iter().any(|&(start, end)| start <= e.seq && e.seq < end),
        }
    }
}

impl Store {
    pub(crate) async fn scan_log(&self, id: &str, after: u64, through: u64, feed: impl FnMut(SessionEvent)) -> anyhow::Result<()> {
        self.scan_window(id, after, through, i64::MAX, feed).await
    }
    pub(crate) async fn scan_window(
        &self,
        id: &str,
        after: u64,
        through: u64,
        limit: i64,
        mut feed: impl FnMut(SessionEvent),
    ) -> anyhow::Result<()> {
        if through <= after {
            return Ok(());
        }
        if self.is_incognito(id) {
            self.incognito.visit(id, after, through, limit as usize, feed);
            return Ok(());
        }
        let _permit = if (through - after).min(limit as u64) > crate::store::LONG_READ_EVENTS as u64 {
            Some(self.long_reads.acquire().await?)
        } else {
            None
        };
        let mut rows =
            sqlx::query_scalar::<_, Vec<u8>>("SELECT data FROM events WHERE session_id=? AND seq>? AND seq<=? ORDER BY seq LIMIT ?")
                .bind(id)
                .bind(after as i64)
                .bind(through as i64)
                .bind(limit)
                .fetch(&self.pool);
        while let Some(data) = rows.try_next().await? {
            feed(SessionEvent::decode(data.as_slice())?);
        }
        Ok(())
    }

    pub(crate) async fn checkpoint<T: Default + Serialize + DeserializeOwned>(
        &self,
        id: &str,
        reader: &str,
        effective: bool,
        mut feed: impl FnMut(&mut T, SessionEvent),
    ) -> anyhow::Result<(u64, T)> {
        let private = self.is_incognito(id);
        let saved: Option<(i64, String)> = if private {
            None
        } else {
            sqlx::query_as("SELECT through,state FROM history_folds WHERE session_id=? AND reader=?")
                .bind(id)
                .bind(reader)
                .fetch_optional(&self.pool)
                .await?
        };
        let (after, (mut cuts, mut state)): (u64, (Cuts, T)) = match saved {
            Some((seq, json)) => (seq as u64, serde_json::from_str(&json)?),
            None => Default::default(),
        };
        let through = self.last_seq(id).await?;
        if through == after {
            return Ok((through, state));
        }
        let old = cuts.ranges.len();
        self.scan_log(id, after, through, |e| {
            if effective {
                cuts.observe(&e);
            }
            if cuts.ranges.len() == old {
                feed(&mut state, e);
            }
        })
        .await?;
        // A withdrawal may invalidate even a previously saved prefix. Only
        // then rebuild it, streaming up to the same immutable high water mark.
        if cuts.ranges.len() != old {
            state = T::default();
            self.scan_log(id, 0, through, |e| {
                if cuts.keeps(&e) {
                    feed(&mut state, e)
                }
            })
            .await?;
        }
        if !private {
            sqlx::query(
                "INSERT INTO history_folds SELECT id,?,?,? FROM sessions WHERE id=? \
                ON CONFLICT(session_id,reader) DO UPDATE SET through=excluded.through,state=excluded.state WHERE excluded.through>through",
            )
            .bind(reader)
            .bind(through as i64)
            .bind(serde_json::to_string(&(cuts, &state))?)
            .bind(id)
            .execute(&self.pool)
            .await?;
        }
        Ok((through, state))
    }
}
