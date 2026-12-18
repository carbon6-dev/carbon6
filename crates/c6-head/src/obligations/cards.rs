//! Cards own their defaults and effects. This adapter only binds the existing
//! answer transport to exact destination receipts; SQL projects card outcomes.

use anyhow::Result;
use sqlx::SqliteConnection;

pub(crate) async fn prepare_answer(
    tx: &mut SqliteConnection,
    decision: i64,
    version: i64,
    session: &str,
    command: &str,
    text: &str,
) -> Result<bool> {
    let existing: Option<(String, String, Vec<u8>)> =
        sqlx::query_as("SELECT session_id,state,data FROM commands WHERE id=?").bind(command).fetch_optional(&mut *tx).await?;
    if let Some((destination, state, data)) = &existing {
        let stored = c6_proto::decode_stored_command(data)?;
        anyhow::ensure!(
            destination == session
                && matches!(stored.kind,
            Some(c6_proto::session_command::Kind::Input(ref input)) if input.text == text.trim()),
            crate::conflict("this card version already admitted a different answer; reconcile it before answering again")
        );
        let received: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM obligations WHERE kind='decision' AND idempotency_key=CAST(? AS TEXT) AND delivered_at IS NOT NULL AND json_extract(subject_refs,'$.answer_command')=?)")
            .bind(decision).bind(command).fetch_one(&mut *tx).await?;
        anyhow::ensure!(
            matches!(state.as_str(), "pending" | "held") || (state == "done" && received),
            crate::conflict("the admitted decision answer needs delivery repair; it was not resent")
        );
    }
    let changed = sqlx::query(
        "UPDATE obligations SET subject_refs=json_set(subject_refs,'$.answer_command',?4,'$.answer_destination',?3),revision=revision+1 \
         WHERE kind='decision' AND idempotency_key=CAST(?1 AS TEXT) AND state!='abandoned' AND EXISTS(\
           SELECT 1 FROM decisions d JOIN sessions s ON s.realm=d.realm AND s.id=?3 \
           WHERE d.id=?1 AND d.updated_at=?2 AND d.realm=obligations.realm AND d.state IN ('open','snoozed') \
           AND (d.ref='session:'||?3 OR substr(d.ref,1,length('session:'||?3||':'))='session:'||?3||':'))",
    )
    .bind(decision)
    .bind(version)
    .bind(session)
    .bind(command)
    .execute(tx)
    .await?
    .rows_affected();
    anyhow::ensure!(changed == 1, crate::conflict("the decision changed or its answer binding is unavailable"));
    Ok(existing.is_some())
}

pub(crate) async fn receipt(
    tx: &mut SqliteConnection,
    session: &str,
    command: &str,
    consumed: bool,
    now: i64,
    reference: &str,
) -> Result<()> {
    let rows: Vec<(String, i64)> = sqlx::query_as(
        "SELECT o.id,o.episode FROM obligations o JOIN sessions s ON s.realm=o.realm AND s.id=?1 \
         WHERE o.kind='decision' AND json_extract(o.subject_refs,'$.answer_destination')=?1 \
         AND json_extract(o.subject_refs,'$.answer_command')=?2 AND o.state NOT IN ('acknowledged','abandoned')",
    )
    .bind(session)
    .bind(command)
    .fetch_all(&mut *tx)
    .await?;
    for (id, episode) in rows {
        for stage in ["delivered", "acknowledged"].into_iter().take(if consumed { 2 } else { 1 }) {
            let n = sqlx::query("INSERT OR IGNORE INTO obligation_events VALUES(?,?,?,?,?)")
                .bind(&id)
                .bind(format!("card:{episode}:{stage}"))
                .bind(stage)
                .bind(now)
                .bind(reference)
                .execute(&mut *tx)
                .await?
                .rows_affected();
            if n == 0 {
                continue;
            }
            sqlx::query(
                "UPDATE obligations SET state=?2,delivered_at=coalesce(delivered_at,?3),\
                 acknowledged_at=CASE WHEN ?2='acknowledged' THEN coalesce(acknowledged_at,?3) ELSE acknowledged_at END,\
                 state_since=max(state_since,?3),revision=revision+1 WHERE id=?1",
            )
            .bind(&id)
            .bind(stage)
            .bind(now)
            .execute(&mut *tx)
            .await?;
        }
    }
    Ok(())
}
