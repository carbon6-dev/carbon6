//! Store an envelope followed by the prompt, tools and individual wire messages.
use super::{Journal, SqlitePool};
use ring::digest::{SHA256, digest};
use serde_json::{Value, json};

pub(super) fn hash(bytes: &[u8]) -> String {
    digest(&SHA256, bytes).as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

fn sanitize(value: &mut Value) {
    match value {
        Value::Object(map) => {
            if matches!(
                map.get("type").and_then(Value::as_str),
                Some("image" | "input_image" | "image_url" | "thinking" | "redacted_thinking" | "reasoning" | "document" | "input_file")
            ) || map.contains_key("signature")
            {
                *value = json!({"sha256":hash(value.to_string().as_bytes())});
                return;
            }
            map.retain(|k, _| {
                !matches!(
                    k.to_ascii_lowercase().as_str(),
                    "headers" | "authorization" | "api_key" | "x-api-key" | "credentials" | "access_token"
                )
            });
            for (key, item) in map {
                if matches!(key.as_str(), "reasoning_content" | "encrypted_content" | "image_url") {
                    *item = json!({"sha256":hash(item.to_string().as_bytes())});
                } else {
                    sanitize(item);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(sanitize),
        _ => {}
    }
}

fn split(mut body: Value) -> anyhow::Result<Vec<String>> {
    sanitize(&mut body);
    let fields = body.as_object_mut().ok_or_else(|| anyhow::anyhow!("expected provider object"))?;
    let mut messages = fields.get_mut("messages").and_then(Value::as_array_mut).map(std::mem::take);
    if messages.is_none() {
        messages = fields.get_mut("input").and_then(Value::as_array_mut).map(std::mem::take);
    }
    let mut messages = messages.unwrap_or_default();
    let prompt = if let Some(system) = fields.get_mut("system") {
        system.take()
    } else if let Some(instructions) = fields.get_mut("instructions") {
        instructions.take()
    } else if messages.first().is_some_and(|m| m["role"] == "system") {
        messages.remove(0)
    } else {
        Value::Null
    };
    let tools = fields.get_mut("tools").map(Value::take).unwrap_or_default();
    Ok([body, prompt, tools].into_iter().chain(messages).map(|v| v.to_string()).collect())
}

fn days() -> i64 {
    std::env::var("C6_INSPECT_DAYS").ok().and_then(|s| s.parse::<u32>().ok()).unwrap_or(30).into()
}

pub(super) async fn prune(pool: &SqlitePool, now: i64) -> anyhow::Result<()> {
    expire(pool, now.saturating_sub(days() * 86_400_000)).await
}

async fn expire(pool: &SqlitePool, cutoff: i64) -> anyhow::Result<()> {
    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM request_refs WHERE ts < ?").bind(cutoff).execute(&mut *tx).await?;
    sqlx::query("DELETE FROM request_parts WHERE NOT EXISTS (SELECT 1 FROM request_refs r WHERE r.hash=request_parts.hash)")
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

impl Journal {
    pub(crate) async fn evidence_cursor(&self, session: &str) -> anyhow::Result<u64> {
        Ok(sqlx::query_scalar::<_, i64>("SELECT COALESCE(MAX(seq),0) FROM events WHERE session_id=?")
            .bind(session)
            .fetch_one(&mut *self.checkout(self.pool_for(session), "evidence_cursor").await?)
            .await? as u64)
    }

    pub(crate) async fn save_request(
        &self,
        session: &str,
        ts: i64,
        last: u64,
        connection: &str,
        effort: Option<&str>,
        body: Value,
    ) -> anyhow::Result<String> {
        if self.is_incognito(session) || days() == 0 {
            return Ok(String::new());
        }
        let id = uuid::Uuid::now_v7().to_string();
        let model = body["model"].clone();
        let parts = split(body)?;
        let hashes: Vec<_> = parts.iter().map(|s| hash(s.as_bytes())).collect();
        let mut tx = self.begin_session_write(session, "save_request").await?;
        for (pos, (text, key)) in parts.iter().zip(&hashes).enumerate() {
            sqlx::query("INSERT OR IGNORE INTO request_parts(hash,body) VALUES (?,?)").bind(key).bind(text).execute(&mut *tx).await?;
            sqlx::query("INSERT INTO request_refs(session_id,request_id,ts,position,hash) VALUES (?,?,?,?,?)")
                .bind(session)
                .bind(&id)
                .bind(ts)
                .bind(pos as i64)
                .bind(key)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(json!({"id":id,"time":ts,"seq_first":last.min(1),"seq_last":last,"connection":connection,"model":model,"effort":effort,
            "envelope_hash":hashes[0],"prompt_hash":hashes[1],"tools_hash":hashes[2],"messages":&hashes[3..]})
        .to_string())
    }

    pub(crate) async fn request_body(&self, session: &str, id: &str) -> anyhow::Result<Value> {
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT body FROM request_refs JOIN request_parts USING(hash) WHERE session_id=? AND request_id=? ORDER BY position",
        )
        .bind(session)
        .bind(id)
        .fetch_all(&mut *self.checkout(self.pool_for(session), "request_body").await?)
        .await?;
        anyhow::ensure!(rows.len() >= 3, "request evidence expired or unavailable on this worker");
        let mut parts = rows.iter().map(|s| serde_json::from_str::<Value>(s)).collect::<Result<Vec<_>, _>>()?.into_iter();
        let mut body = parts.next().unwrap();
        let prompt = parts.next().unwrap();
        let tools = parts.next().unwrap();
        let mut messages = Vec::new();
        if body.get("system").is_some() {
            body["system"] = prompt;
        } else if body.get("instructions").is_some() {
            body["instructions"] = prompt;
        } else if !prompt.is_null() {
            messages.push(prompt);
        }
        if body.get("tools").is_some() {
            body["tools"] = tools;
        }
        messages.extend(parts);
        let key = if body.get("input").is_some() { "input" } else { "messages" };
        body[key] = Value::Array(messages);
        Ok(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn hashes_and_redacts() {
        assert_eq!(hash(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        let saved=split(json!({"headers":{"authorization":"secret"},"api_key":"secret","messages":[{"content":[{"type":"thinking","signature":"secret"},{"type":"input_image","image_url":"secret"}]}]})).unwrap().join("");
        assert!(!saved.contains("secret") && !saved.contains("headers"));
        assert_eq!(saved.matches("sha256").count(), 2);
    }
    #[tokio::test]
    async fn shared_parts_live_until_last_reference() {
        let dir = tempfile::tempdir().unwrap();
        let j = Journal::open(&dir.path().join("journal.db")).await.unwrap();
        let body = json!({"model":"m","messages":[{"role":"system","content":"base"},{"role":"user","content":"hello"}],"tools":[]});
        for ts in [10, 20] {
            let manifest: Value = serde_json::from_str(&j.save_request("s", ts, 3, "c", None, body.clone()).await.unwrap()).unwrap();
            let id = manifest["id"].as_str().unwrap();
            assert_eq!(j.request_body("s", id).await.unwrap(), body);
            assert!(j.request_body("other", id).await.is_err());
        }
        for (cutoff, count) in [(10, 4), (20, 4), (21, 0)] {
            expire(&j.pool, cutoff).await.unwrap();
            assert_eq!(sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM request_parts").fetch_one(&j.pool).await.unwrap(), count);
        }
    }
}
