//! The `doc` tool (docs/docs.md §9): sessions write documents the way you
//! do, through the same operations and guards. A session reads any
//! document of its realm. Untrusted sessions ask for each edit outside
//! their family. How agents write is the editable prompt `docs.style`.

use c6_api::docs::{DocBatch, DocNew, DocQuery, DocRead};
use serde_json::{Value, json};

use crate::{HeadState, bad_request};

/// The work items a session belongs to (through its root).
async fn work_of(st: &HeadState, session: &str) -> Vec<String> {
    crate::work::holding(st, &format!("session:{session}")).await.unwrap_or_default()
}

/// The project a session (through its root) is a quick session of.
async fn quick_project(st: &HeadState, session: &str) -> Option<String> {
    let root = match st.store.session(session).await.ok().flatten() {
        Some(s) => s.root_id.clone().or(s.parent_id.clone()).unwrap_or(s.id),
        None => session.to_owned(),
    };
    crate::projects::of_session(st, &root).await
}

/// What a tool result says about a document.
fn about(d: &c6_api::docs::DocSummary) -> Value {
    json!({"id": d.id, "kind": d.kind, "title": d.title, "rev": d.rev, "ref": format!("doc:{}", d.id), "link": format!("/docs/{}", d.id)})
}

/// Blocks by id with what they are (kind, first words) and their hash, so
/// a model never has to guess which id is which.
fn shown(doc: &c6_api::docs::Doc, hashes: &serde_json::Map<String, Value>) -> Vec<Value> {
    let mut out = Vec::new();
    let mut walk = |b: &c6_api::docs::DocBlock| {
        if let Some(h) = hashes.get(&b.id) {
            let words = if b.kind == "pending" {
                b.attrs["intent"].as_str().unwrap_or("").to_owned()
            } else {
                super::markdown::first_words(&b.kind, &b.text, 50)
            };
            out.push(json!({"id": b.id, "kind": b.kind, "words": words, "hash": h}));
        }
    };
    for t in &doc.tabs {
        for b in &t.blocks {
            walk(b);
            b.children.iter().for_each(&mut walk);
        }
    }
    out
}

/// The blocks still to be written: id, intent, and who is writing each.
fn pending(doc: &c6_api::docs::Doc) -> Vec<Value> {
    doc.tabs
        .iter()
        .flat_map(|t| t.blocks.iter())
        .filter(|b| b.kind == "pending")
        .map(|b| json!({"id": b.id, "intent": b.attrs["intent"], "writer": b.attrs["by"]}))
        .collect()
}

/// The `doc` tool for a session (`session` is its root for side chats and
/// subagents: they work for its conversation).
pub async fn for_session(st: &HeadState, session: &str, p: &Value) -> anyhow::Result<Value> {
    let realm = crate::realms::of_session(st, session).await?.unwrap_or_else(|| crate::realms::HOME.to_owned());
    let by = format!("session:{session}");
    let id = p["id"].as_str().map(str::trim).unwrap_or("").trim_start_matches("doc:").to_owned();
    let need_id = || if id.is_empty() { Err(bad_request("say which document: id")) } else { Ok(()) };
    // A read view named as the action (models write {"action": "outline"}).
    let mut p = p.clone();
    if let Some(v) =
        p["action"].as_str().filter(|a| matches!(*a, "outline" | "block" | "slide" | "search" | "since" | "markdown")).map(str::to_owned)
    {
        p["view"] = json!(v);
        p["action"] = json!("read");
    }
    let p = &p;
    match p["action"].as_str().unwrap_or("") {
        "guide" => {
            let style = crate::prompts::get(st, "docs.style", &realm).await;
            // A deck's flow, design and themes too.
            let deck = p["kind"] == "deck" || (!id.is_empty() && super::title_of(st, &realm, &id).await.is_some_and(|t| t.1 == "deck"));
            if deck {
                return Ok(json!({"style": style, "decks": crate::decks::guide(st, &realm).await}));
            }
            Ok(json!({"style": style, "note": "For a deck, ask the guide with kind deck."}))
        }
        "list" => {
            let q = DocQuery {
                archived: p["archived"].as_bool().unwrap_or(false),
                kind: p["kind"].as_str().map(str::to_owned),
                q: p["q"].as_str().map(str::to_owned),
                limit: Some(50),
                ..Default::default()
            };
            let all = super::list(st, &realm, &q).await?;
            // Its work's documents first.
            let mut mine = Vec::new();
            for w in work_of(st, session).await {
                for r in crate::work::refs(st, &w).await {
                    if let Some(d) = r.strip_prefix("doc:") {
                        mine.push(d.to_owned());
                    }
                }
            }
            let (ours, rest): (Vec<_>, Vec<_>) = all.into_iter().partition(|d| mine.contains(&d.id) || d.created_by == by);
            let line = |d: &c6_api::docs::DocSummary| json!({"id": d.id, "kind": d.kind, "title": d.title, "rev": d.rev, "updated_by": d.updated_by, "pending": d.pending, "archived_at": d.archived_at});
            Ok(json!({"yours": ours.iter().map(line).collect::<Vec<_>>(), "others": rest.iter().map(line).collect::<Vec<_>>()}))
        }
        "create" => {
            let n: DocNew =
                serde_json::from_value(p.clone()).map_err(|e| bad_request(format!("create takes kind, title, markdown, blocks: {e}")))?;
            let (doc, applied) = super::create(st, &realm, &n, &by).await?;
            // It belongs to the session's work, so it outlives the session.
            for w in work_of(st, session).await {
                let r = c6_api::work::WorkRef { reference: format!("doc:{}", doc.summary.id), title: doc.summary.title.clone() };
                if let Err(e) = crate::work::attach_by(st, &w, &r, &by).await {
                    tracing::warn!(work = %w, "attaching a document: {e:#}");
                }
                // And to its project, so it outlives the work.
                if let Some(p) = crate::work::project_of(st, &w).await
                    && let Ok(Some(row)) = crate::projects::load(st, &p).await
                {
                    let d = c6_api::projects::ProjectDocIn { doc: doc.summary.id.clone(), role: String::new() };
                    if let Err(e) = crate::projects::add_doc_in(st, &row, &d, &by).await {
                        tracing::warn!(project = %p, "attaching a document: {e:#}");
                    }
                }
            }
            // A quick session's documents belong to its project.
            if let Some(p) = quick_project(st, session).await
                && let Ok(Some(row)) = crate::projects::load(st, &p).await
            {
                let d = c6_api::projects::ProjectDocIn { doc: doc.summary.id.clone(), role: String::new() };
                if let Err(e) = crate::projects::add_doc_in(st, &row, &d, &by).await {
                    tracing::warn!(project = %p, "attaching a document: {e:#}");
                }
            }
            Ok(json!({"did": "created", "doc": about(&doc.summary), "keys": applied.keys, "blocks": shown(&doc, &applied.hashes),
                      "pending": pending(&doc),
                      "note": "It is open for the user now. Fill each pending block with its own edit: {\"op\": \"replace\", \"id\": \
                               <its id from pending>, \"markdown\": ...}, one section or slide per call."}))
        }
        "read" => {
            need_id()?;
            let q: DocRead =
                serde_json::from_value(p.clone()).map_err(|e| bad_request(format!("read takes view, id, q, rev, tab, at: {e}")))?;
            let mut q = q;
            q.id = p["block"].as_str().map(str::to_owned).or(q.id.filter(|b| *b != id));
            let v = super::read(st, &realm, &id, &q).await?;
            Ok(v)
        }
        "edit" => {
            need_id()?;
            super::ensure_writable(st, &realm, &id).await?;
            let b: DocBatch = serde_json::from_value(json!({"ops": p["ops"], "answering": p["answering"].as_str().unwrap_or("")}))
                .map_err(|e| {
                    bad_request(format!(
                        "edit takes id (the document) and ops, a list of operations, each naming its block by id: \
                         [{{\"op\": \"replace\", \"id\": \"<block id>\", \"markdown\": \"## Heading\\n\\nText\"}}] fills a pending block you \
                         are writing; other whole-block replaces add \"ifRev\" and \"ifHash\" from your read. ({e})"
                    ))
                })?;
            if !crate::agent_ops::may_edit_doc(st, &realm, session, &id).await? {
                return Box::pin(crate::agent_ops::call_for(st, session, "docs.edit", json!({"id": id, "body": b}))).await;
            }
            let a = super::apply(st, &realm, &id, &b, &by, None).await?;
            let doc = super::get(st, &realm, &id).await?;
            Ok(json!({"did": "edited", "doc": about(&doc.summary), "rev": a.rev, "keys": a.keys, "changed": shown(&doc, &a.hashes),
                      "pending": pending(&doc)}))
        }
        "restore" => {
            need_id()?;
            super::ensure_writable(st, &realm, &id).await?;
            let r = c6_api::docs::DocRestore {
                rev: p["rev"].as_i64().ok_or_else(|| bad_request("restore takes rev (the version), and block to bring back one block"))?,
                block: p["block"].as_str().map(str::to_owned),
            };
            if !crate::agent_ops::may_edit_doc(st, &realm, session, &id).await? {
                return Box::pin(crate::agent_ops::call_for(st, session, "docs.restore", json!({"id": id, "body": r}))).await;
            }
            let a = super::restore(st, &realm, &id, &r, &by).await?;
            let doc = super::get(st, &realm, &id).await?;
            Ok(json!({"did": "restored", "doc": about(&doc.summary), "rev": a.rev, "hashes": a.hashes}))
        }
        // Comments (docs/docs.md §8): create, reply, list, resolve its own.
        "comment" => {
            need_id()?;
            super::comments::for_session(st, &realm, &id, p, &by).await
        }
        // A file of it, kept with the version (docs/docs.md §10).
        "export" => {
            need_id()?;
            let format = p["format"].as_str().unwrap_or("").trim().to_owned();
            // To Google Docs or Slides: its Google file updated (never over
            // edits made in Google since: that is yours to decide), or new.
            if format == "google" {
                let g = c6_api::docs::GoogleExportIn { new: p["new"].as_bool().unwrap_or(false), anyway: false, account: None };
                let f = super::google::export(st, &realm, &id, &g, &by).await?;
                return Ok(json!({"did": "exported", "google": f}));
            }
            let e = super::export::export(st, &realm, &id, &format, &by).await?;
            Ok(
                json!({"did": "exported", "export": e, "note": "Attach it to your work with the work tool (ref: the export's url) if it belongs there."}),
            )
        }
        // Pictures of slides (or a doc's pages), for the model to see.
        "look" => {
            need_id()?;
            let first = p["first"].as_u64().or(p["slide"].as_u64()).unwrap_or(1).max(1) as usize;
            let last = p["last"].as_u64().or(p["slide"].as_u64()).map(|l| l as usize).unwrap_or(first + 11).max(first).min(first + 11);
            let pics = super::export::pictures(st, &realm, &id, first, last).await?;
            if pics.is_empty() {
                return Err(bad_request(format!("no slides {first} to {last} (the deck counts from 1, hidden slides included)")));
            }
            let b64 = base64::engine::general_purpose::STANDARD;
            use base64::Engine as _;
            Ok(json!({"did": "looked", "first": first, "count": pics.len(),
                      "images": pics.iter().map(|p| b64.encode(p)).collect::<Vec<_>>()}))
        }
        "history" => {
            need_id()?;
            Ok(json!({"versions": super::history(st, &realm, &id, 50).await?}))
        }
        other => Err(bad_request(format!(
            "doc's actions are guide, list, create, read, edit, comment, look, export, history and restore, not {other:?}"
        ))),
    }
}
