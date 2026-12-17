//! A journal is a conversation, not a permanent copy of the head's settings.
//! Refresh settings on attach and before input, but never inside a turn.

use std::sync::{Arc, Weak};

use c6_api::{Event, EventKind, Session};
use c6_head::HeadConfig;
use c6_proto::{CreateSession, SessionCommand, SessionEvent, session_command, session_event};
use c6_testkit::{MockLlm, Reply, eventually, within};
use c6_worker::{ConnState, Worker, conn, enroll};
use serde_json::{Value, json};
use tokio::sync::{oneshot, watch};
use tokio_util::sync::{CancellationToken, DropGuard};

struct Env {
    head: c6_head::Head,
    api: String,
    http: reqwest::Client,
    mock: MockLlm,
    connection: String,
    state: tempfile::TempDir,
    project: tempfile::TempDir,
    _head_dir: tempfile::TempDir,
}

// A separate runtime is important: stopping only conn::run leaves session
// actors alive and would not exercise replay from the old journal on restart.
struct Running {
    worker: Weak<Worker>,
    stop: DropGuard,
    thread: std::thread::JoinHandle<anyhow::Result<()>>,
}

impl Running {
    fn worker(&self) -> Arc<Worker> {
        self.worker.upgrade().expect("the worker runtime is alive")
    }

    async fn stop(self) {
        let Self { stop, thread, .. } = self;
        drop(stop);
        within("the spec test worker runtime to stop", tokio::task::spawn_blocking(move || thread.join().unwrap())).await.unwrap().unwrap();
    }
}

impl Env {
    async fn new() -> Self {
        let head_dir = tempfile::tempdir().unwrap();
        let head = c6_head::start(HeadConfig {
            data_dir: head_dir.path().to_owned(),
            bind: vec!["127.0.0.1".parse().unwrap()],
            ui_port: 0,
            worker_port: 0,
            auth: false,
            ..Default::default()
        })
        .await
        .unwrap();
        let api = format!("http://127.0.0.1:{}/api/v1", head.ui_addrs[0].port());
        let http = reqwest::Client::new();
        let mock = MockLlm::start().await;
        let connection: c6_api::Connection = http
            .post(format!("{api}/connections"))
            .json(&json!({"name": "main", "base_url": mock.base_url()}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        let state = tempfile::tempdir().unwrap();
        let e = c6_head::api::new_enrollment(&head.state, None).await.unwrap();
        enroll::enroll(&e.token).await.unwrap().save(state.path()).unwrap();
        let env =
            Self { head, api, http, mock, connection: connection.id, state, project: tempfile::tempdir().unwrap(), _head_dir: head_dir };
        // Only conversation requests belong in this mock's transcript.
        env.put("settings/suggestions", json!({"enabled": false, "catchup": false, "fold": false, "names": false})).await;
        env.put("settings/work", json!({"guess": false, "notes": false, "quiet_days": 3, "nudge": false, "needs_hours": 4})).await;
        env
    }

    async fn worker(&self) -> Running {
        let dir = self.state.path().to_owned();
        let stop = CancellationToken::new();
        let guard = stop.clone().drop_guard();
        let (ready, attached) = oneshot::channel();
        let thread = std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async move {
                let worker = crate::open_worker(&dir).await;
                {
                    let mut overrides = worker.overrides.lock().unwrap();
                    overrides.import_home = Some(dir.join("empty-home"));
                    overrides.kit_jobs = Some(false);
                }
                let weak = Arc::downgrade(&worker);
                let (tx, mut rx) = watch::channel(ConnState::Connecting);
                let task = tokio::spawn(conn::run(worker, tx, stop));
                within("the spec test worker to attach", rx.wait_for(|s| matches!(s, ConnState::Attached { .. }))).await.unwrap();
                let _ = ready.send(weak);
                task.await?
            })
        });
        let worker = within("the spec test worker attachment signal", attached).await.unwrap();
        Running { worker, stop: guard, thread }
    }

    async fn put(&self, path: &str, body: Value) {
        let r = self.http.put(format!("{}/{path}", self.api)).json(&body).send().await.unwrap();
        let status = r.status();
        assert!(status.is_success(), "PUT {path}: {status}: {}", r.text().await.unwrap());
    }

    async fn post(&self, path: &str, body: Value) -> Value {
        let r = self.http.post(format!("{}/{path}", self.api)).json(&body).send().await.unwrap();
        let status = r.status();
        let text = r.text().await.unwrap();
        assert!(status.is_success(), "POST {path}: {status}: {text}");
        serde_json::from_str(&text).unwrap_or(Value::Null)
    }

    async fn accept_principle(&self, proposal: Value) {
        let card = self.post("principles/propose", proposal).await;
        let response = self
            .http
            .post(format!("{}/decisions/{}/answer", self.api, card["id"]))
            .header("X-C6-Realm", "home")
            .json(&json!({"option":"Confirm"}))
            .send()
            .await
            .unwrap();
        assert!(response.status().is_success(), "human fixture acceptance: {}", response.text().await.unwrap());
    }

    async fn start(&self, running: &Running, prompt: &str) -> Session {
        serde_json::from_value(
            self.post(
                "sessions",
                json!({"worker_id": running.worker().identity.meta.worker_id.0, "cwd": self.project.path(),
                    "connection_id": self.connection, "model": "original-model", "prompt": prompt}),
            )
            .await,
        )
        .unwrap()
    }

    async fn say(&self, id: &str, text: &str) {
        self.post(&format!("sessions/{id}/messages"), json!({"text": text})).await;
    }

    async fn ended(&self, id: &str, turns: usize) -> Vec<Event> {
        eventually("the spec test turn to end", async || {
            let ev: Vec<Event> = self.http.get(format!("{}/sessions/{id}/events", self.api)).send().await.ok()?.json().await.ok()?;
            let detail: Value = self.http.get(format!("{}/sessions/{id}", self.api)).send().await.ok()?.json().await.ok()?;
            (ev.iter().filter(|e| matches!(e.kind, EventKind::TurnEnded { .. })).count() == turns
                && detail["session"]["status"] == "idle"
                && detail["queued"].as_array()?.is_empty())
            .then_some(ev)
        })
        .await
    }

    async fn prompt(&self, body: &str) {
        self.put("settings/prompts/session.base", json!({"body": body})).await;
    }

    async fn skills(&self, skills: Value) {
        self.put("settings/skills", skills).await;
    }
}

async fn journal(running: &Running, id: &str) -> (CreateSession, Vec<SessionEvent>) {
    running.worker().journal.load_session(id).await.unwrap().expect("session in the worker journal")
}

fn refreshes(events: &[SessionEvent]) -> Vec<&SessionEvent> {
    events.iter().filter(|e| matches!(&e.kind, Some(session_event::Kind::SpecRefreshed(_)))).collect()
}

fn refresh_notices(events: &[SessionEvent]) -> usize {
    events
        .iter()
        .filter(|e| matches!(&e.kind, Some(session_event::Kind::Notice(n)) if n.title == "Session configuration refreshed"))
        .count()
}

async fn actor_barrier(running: &Running, id: &str) {
    let barrier = uuid::Uuid::now_v7().to_string();
    running
        .worker()
        .sessions
        .handle(SessionCommand {
            command_id: barrier.clone(),
            session_id: id.into(),
            kind: Some(session_command::Kind::SetSubagentModel(c6_proto::SetSubagentModel::default())),
            ..Default::default()
        })
        .await
        .unwrap();
    eventually("the actor to process the mailbox barrier", async || {
        let (_, events) = journal(running, id).await;
        events.iter().any(|e| matches!(&e.kind, Some(session_event::Kind::SubagentModelSet(m)) if m.command_id == barrier)).then_some(())
    })
    .await;
}

fn system(request: &Value) -> &str {
    request["messages"][0]["content"].as_str().expect("the system prompt")
}

fn tools(request: &Value) -> Vec<&str> {
    request["tools"].as_array().unwrap().iter().map(|t| t["function"]["name"].as_str().unwrap()).collect()
}

// A naming request can quote the task. Match the end of its actual user
// message, allowing a provenance prefix in the content.
fn user_prompt_scope(prompt: &str) -> String {
    let message = json!({"content": prompt, "role": "user"}).to_string();
    message.strip_prefix("{\"content\":\"").expect("serialized Chat user message").to_owned()
}

#[tokio::test]
async fn principle_recall_refreshes_only_when_quiet_and_receipts_follow_actual_journal_delivery() {
    use c6_api::principles::Policy;

    let env = Env::new().await;
    let db = env.head.state.store.pool();
    let running = env.worker().await;
    let gate = env.mock.push_gated(Reply::Text("Original turn completed.".into()));
    let s = env.start(&running, "PRINCIPLE-QUIET-BOUNDARY").await;
    eventually("the original turn to reach the provider gate", async || (!env.mock.requests().is_empty()).then_some(())).await;
    let card = env
        .post(
            "principles/propose",
            json!({
                "scope":"session", "scope_ref":s.id, "statement":"Keep the fixture interface stable."
            }),
        )
        .await;
    let response = env
        .http
        .post(format!("{}/decisions/{}/answer", env.api, card["id"]))
        .header("X-C6-Realm", "home")
        .json(&json!({"option":"Confirm"}))
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success(), "human fixture acceptance: {}", response.text().await.unwrap());
    actor_barrier(&running, &s.id).await;
    let (_, events) = journal(&running, &s.id).await;
    assert!(
        !refreshes(&events).iter().any(|e| matches!(&e.kind,
        Some(session_event::Kind::SpecRefreshed(f)) if f.system_prompt.contains("Keep the fixture interface stable."))),
        "a live turn retains its original policy"
    );
    env.mock.push(Reply::Text("The recall has been read; acknowledgment follows separately.".into()));
    gate.notify_one();
    env.ended(&s.id, 2).await;
    let (spec, events) = journal(&running, &s.id).await;
    let policy: Policy = serde_json::from_str(spec.principles_policy_json.as_deref().unwrap()).unwrap();
    assert_eq!(policy.recalls.len(), 1);
    let recall = &policy.recalls[0];
    let command = format!("principle-recall:{}:{}", recall.obligation_id, recall.epoch);
    let refresh = events
        .iter()
        .position(|e| {
            matches!(&e.kind,
        Some(session_event::Kind::SpecRefreshed(f)) if f.system_prompt.contains("Keep the fixture interface stable."))
        })
        .unwrap();
    let notice = events
        .iter()
        .position(|e| {
            matches!(&e.kind,
        Some(session_event::Kind::NoticeQueued(n)) if n.command_id == command)
        })
        .unwrap();
    assert!(refresh < notice, "policy is durably installed before recall is queued");
    eventually("the real owner-fenced journal delivery to reach the head", async || {
        let state: String =
            sqlx::query_scalar("SELECT state FROM obligations WHERE id=?").bind(&recall.obligation_id).fetch_one(db).await.ok()?;
        (state == "delivered").then_some(())
    })
    .await;
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM principle_receipts").fetch_one(db).await.unwrap();
    assert_eq!(count, 0, "injection, queueing and delivery do not acknowledge");
    let receipt = json!({"obligation_id":recall.obligation_id,"principle_id":recall.reference.id,
        "version":recall.reference.version,"epoch":recall.epoch,"outcome":"applied",
        "detail":"The fixture interface already conforms.","evidence_refs":["fixture:interface@1"]});
    env.mock.push(Reply::ToolCalls(vec![("principle_receipt".into(), receipt.to_string())]));
    env.mock.push(Reply::Text("Receipt recorded.".into()));
    env.say(&s.id, "PRINCIPLE-ACKNOWLEDGE").await;
    env.ended(&s.id, 3).await;
    let (state, count): (String, i64) =
        sqlx::query_as("SELECT state,(SELECT count(*) FROM principle_receipts WHERE obligation_id=o.id) FROM obligations o WHERE id=?")
            .bind(&recall.obligation_id)
            .fetch_one(db)
            .await
            .unwrap();
    let results: Vec<_> = env
        .mock
        .requests()
        .into_iter()
        .flat_map(|r| r["messages"].as_array().cloned().unwrap_or_default().into_iter().filter(|m| m["role"] == "tool"))
        .collect();
    assert_eq!((state.as_str(), count), ("acknowledged", 1), "fixture tool results: {results:?}");
    running.stop().await;
    let running = env.worker().await;
    env.mock.push(Reply::Text("Still acknowledged after restart.".into()));
    env.say(&s.id, "PRINCIPLE-RESTART").await;
    env.ended(&s.id, 4).await;
    let (_, events) = journal(&running, &s.id).await;
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(&e.kind,
        Some(session_event::Kind::User(n)) if n.command_id == command))
            .count(),
        1
    );
    running.stop().await;
    env.head.shutdown().await.unwrap();
}

#[tokio::test]
async fn principle_policy_is_resolved_for_a_childs_first_turn_and_private_sessions_remain_read_only() {
    let env = Env::new().await;
    let project = env.post("projects", json!({"title":"Principle fixture", "plan":false})).await;
    let pid = project["id"].as_str().unwrap();
    env.accept_principle(json!({"scope":"project","scope_ref":pid,"statement":"PROJECT-FIRST-TURN-POLICY"})).await;
    env.accept_principle(json!({"scope":"all_agents","scope_ref":"home","statement":"REALM-READ-ONLY-POLICY"})).await;
    let running = env.worker().await;
    env.mock.push(Reply::Text("Initial project policy received.".into()));
    let parent: Session = serde_json::from_value(
        env.post(
            "sessions",
            json!({
                "worker_id":running.worker().identity.meta.worker_id.0,"cwd":env.project.path(),
                "connection_id":env.connection,"model":"original-model","prompt":"PRINCIPLE-PARENT",
                "work":format!("project:{pid}")
            }),
        )
        .await,
    )
    .unwrap();
    env.ended(&parent.id, 1).await;
    assert!(system(&env.mock.requests()[0]).contains("PROJECT-FIRST-TURN-POLICY"));
    env.mock.push(Reply::Text("Parent-only recall read.".into()));
    env.accept_principle(json!({"scope":"session","scope_ref":parent.id,"statement":"PARENT-ONLY-POLICY"})).await;
    env.ended(&parent.id, 2).await;
    let child_prompt = "PRINCIPLE-CHILD\nCheck the project interface.";
    let child_scope = user_prompt_scope(&format!("{child_prompt}\n\n---\n{}", c6_agent::SUBAGENT_NOTE));
    env.mock.push(Reply::ToolCalls(vec![("task".into(), json!({"description":"Check project policy","prompt":child_prompt}).to_string())]));
    env.mock.push_about(&child_scope, Reply::Text("Child checked the project policy.".into()));
    env.mock.push_about(r#""tool_call_id":"call_0_task""#, Reply::Text("Child report received.".into()));
    env.say(&parent.id, "PRINCIPLE-LAUNCH-CHILD").await;
    env.ended(&parent.id, 3).await;
    let requests = env.mock.requests();
    let child = requests.iter().find(|r| r["messages"].to_string().contains(&child_scope)).expect("the real child first turn");
    assert!(system(child).contains("PROJECT-FIRST-TURN-POLICY"));
    assert!(!system(child).contains("PARENT-ONLY-POLICY"), "session scope is not inherited with the parent's prompt");
    assert!(tools(child).contains(&"principles_in_scope"));
    env.mock.push(Reply::ToolCalls(vec![("principles_in_scope".into(), "{}".into())]));
    env.mock.push(Reply::Text("Private policy read.".into()));
    let private: Session = serde_json::from_value(
        env.post(
            "sessions",
            json!({
                "worker_id":running.worker().identity.meta.worker_id.0,"cwd":env.project.path(),
                "connection_id":env.connection,"model":"original-model","prompt":"PRINCIPLE-PRIVATE",
                "incognito":true
            }),
        )
        .await,
    )
    .unwrap();
    env.ended(&private.id, 1).await;
    let requests = env.mock.requests();
    let private_request = &requests[requests.len() - 2];
    assert!(system(private_request).contains("REALM-READ-ONLY-POLICY"));
    assert!(!system(private_request).contains("PROJECT-FIRST-TURN-POLICY"));
    assert!(tools(private_request).contains(&"principles_in_scope"));
    assert!(!tools(private_request).contains(&"principle_receipt"));
    let reads: Vec<_> = requests.last().unwrap()["messages"].as_array().unwrap().iter().filter(|m| m["role"] == "tool").collect();
    assert!(reads.iter().any(|m| m["content"].as_str().is_some_and(|s| s.contains("REALM-READ-ONLY-POLICY"))));
    let durable: i64 = sqlx::query_scalar("SELECT (SELECT count(*) FROM sessions WHERE id=?1)+(SELECT count(*) FROM obligations WHERE owner_session_id=?1)+(SELECT count(*) FROM principle_receipts WHERE actor_session=?1)")
        .bind(&private.id).fetch_one(env.head.state.store.pool()).await.unwrap();
    assert_eq!(durable, 0, "read-only private policy produces no durable session, recall or receipt");
    running.stop().await;
    env.head.shutdown().await.unwrap();
}

#[tokio::test]
async fn task_lists_exactly_the_realms_named_connections_after_legacy_attach() {
    let env = Env::new().await;
    // Subscription connections normally come from OAuth. This catalog-only
    // fixture needs no login or provider calls, just an existing account row.
    let mut account = env.head.state.store.connection(&env.connection).await.unwrap().unwrap();
    account.id = uuid::Uuid::now_v7().to_string();
    account.name = "ChatGPT Account".into();
    account.kind = "chatgpt".into();
    account.default_model = Some("gpt-6.2-sol".into());
    env.head.state.store.insert_connection(&account).await.unwrap();
    let target = json!({"id": account.id});
    let alias = env.post("connections", json!({"name": "ChatGPT Subscription", "kind": "alias", "alias_target_id": target["id"]})).await;
    let cc = env.post("connections", json!({"name": "Claude Code", "kind": "claude_code", "default_model": "opus"})).await;
    env.post("realms", json!({"id": "elsewhere"})).await;
    let forbidden = env.post("connections", json!({"name": "Forbidden", "base_url": env.mock.base_url()})).await;
    env.put(&format!("connections/{}/realms", forbidden["id"].as_str().unwrap()), json!({"realms": ["elsewhere"]})).await;
    env.post("connections", json!({"name": "Head pool", "kind": "pool", "members": [{"connection_id": env.connection, "slots": 1}]})).await;
    let running = env.worker().await;
    env.mock.push(Reply::Text("first".into()));
    let s = env.start(&running, "start").await;
    env.ended(&s.id, 1).await;
    env.put(&format!("sessions/{}/subagent-model", s.id), json!({"connection_id": alias["id"], "model": "gpt-6.2-sol"})).await;
    eventually("the selected alias to reach the journal", async || {
        let (spec, _) = journal(&running, &s.id).await;
        (spec.subagent_target.as_ref()?.connection_id == alias["id"].as_str().unwrap()).then_some(())
    })
    .await;
    eventually("the alias default to be acknowledged before editing the stopped journal", async || {
        running.worker().journal.unacked().await.unwrap().is_empty().then_some(())
    })
    .await;
    running.stop().await;

    // Exercise the live regression: an old journal has head-authorized model
    // and alias-default events, but lacks the realm's connection catalog.
    let local = c6_worker::journal::Journal::open(&env.state.path().join("journal.db")).await.unwrap();
    let (mut old, events) = local.load_session(&s.id).await.unwrap().unwrap();
    old.subagent_connections_json.clear();
    assert_eq!(local.trim(i64::MAX, &[]).await.unwrap(), 1, "only the acknowledged idle fixture is replaced");
    local.import(&s.id, &old, &events).await.unwrap();
    drop(local);
    // The catalog comes back with the configuration the session checks
    // before its next turn (docs/control-plane.md §5.3).
    let running = env.worker().await;
    env.mock.push(Reply::Text("second".into()));
    env.say(&s.id, "list the current tools").await;
    env.ended(&s.id, 2).await;
    let (spec, _) = journal(&running, &s.id).await;
    let catalog: Vec<c6_api::SubagentConnection> = serde_json::from_str(&spec.subagent_connections_json).unwrap();
    let mut expected = vec![
        (target["id"].as_str().unwrap(), "ChatGPT Account"),
        (alias["id"].as_str().unwrap(), "ChatGPT Subscription"),
        (env.connection.as_str(), "main"),
    ];
    // Exactly the pre-existing native-worker eligibility rule. The guarded
    // integration run has no CLI; installed/fake-CLI runs may advertise it.
    let live = env.head.state.registry.get(running.worker().identity.meta.worker_id).unwrap();
    if live.capabilities.iter().any(|c| c == "claude_code_subagents_v1") {
        expected.push((cc["id"].as_str().unwrap(), "Claude Code"));
    }
    let actual: std::collections::BTreeMap<_, _> = catalog.iter().map(|c| (c.id.as_str(), c.name.as_str())).collect();
    assert_eq!(actual, expected.into_iter().collect(), "no pool, forbidden connection or fabricated model row");
    let requests = env.mock.requests();
    let task = requests[1]["tools"].as_array().unwrap().iter().find(|t| t["function"]["name"] == "task").unwrap();
    let names: Vec<_> = catalog.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(task["function"]["parameters"]["properties"]["connection"]["enum"], json!(names));
    let description = task["function"]["description"].as_str().unwrap();
    for c in &catalog {
        assert!(description.contains(&format!("- {} ({}", c.name, c.kind)), "{description}");
        assert!(!description.contains(&c.id), "raw connection IDs must not replace names: {description}");
    }
    assert!(description.contains("ChatGPT Subscription (chatgpt"), "the alias keeps its name, not its target's");
    running.stop().await;
    env.head.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_idle_journal_gets_current_settings_before_its_next_turn_without_recreating_the_conversation() {
    let env = Env::new().await;
    env.prompt("SPEC-OLD: original instructions.").await;
    let running = env.worker().await;
    env.mock.push(Reply::Text("SPEC-REMEMBER: the answer is forty-two.".into()));
    let s = env.start(&running, "SPEC-FIRST: remember our answer").await;
    env.ended(&s.id, 1).await;
    let (old, before) = journal(&running, &s.id).await;
    assert!(refreshes(&before).is_empty(), "creation already uses current settings");
    assert!(system(&env.mock.requests()[0]).contains("SPEC-OLD"));
    assert!(!tools(&env.mock.requests()[0]).contains(&"load_skill"));
    eventually("the idle journal to be fully acknowledged before restart", async || {
        running.worker().journal.unacked().await.unwrap().is_empty().then_some(())
    })
    .await;
    running.stop().await;

    // No worker is connected while these settings change. Its existing
    // journal's SessionStarted and saved CreateSession still have SPEC-OLD.
    env.prompt("SPEC-NEW: updated instructions.").await;
    env.skills(json!([{"name": "fresh-skill", "description": "SPEC-FRESH-SKILL", "body": "new skill body"}])).await;
    let running = env.worker().await;
    // Attaching sends nothing per session (docs/control-plane.md §5): the
    // session checks its settings when its next turn is about to start.
    env.mock.push(Reply::Text("I remember forty-two.".into()));
    env.say(&s.id, "SPEC-SECOND: what was our answer?").await;
    env.ended(&s.id, 2).await;
    let (fresh, events) = journal(&running, &s.id).await;
    assert!(fresh.base_prompt.contains("SPEC-NEW"));
    assert_eq!(refreshes(&events).len(), 1);
    assert_eq!(fresh.model, old.model, "refresh is not model switching");
    assert_eq!(fresh.cwd, old.cwd);
    assert_eq!(fresh.worktree, old.worktree);
    assert_eq!(fresh.ssh_target, old.ssh_target);
    assert_eq!(fresh.labels, old.labels);
    assert_eq!(&events[..before.len()], before.as_slice(), "the original conversation is not rewritten");
    let Some(session_event::Kind::SpecRefreshed(snapshot)) = &refreshes(&events)[0].kind else { unreachable!() };
    assert!(snapshot.system_prompt.contains("SPEC-NEW") && !snapshot.system_prompt.contains("SPEC-OLD"));
    assert!(snapshot.tools.iter().any(|n| n == "load_skill"));
    assert_eq!(env.mock.requests().len(), 2, "refresh itself runs no turn of its own");
    let requests = env.mock.requests();
    let req = &requests[1];
    assert_eq!(req["model"], "original-model");
    assert!(system(req).contains("SPEC-NEW") && !system(req).contains("SPEC-OLD"));
    assert!(system(req).contains("SPEC-FRESH-SKILL"));
    assert!(tools(req).contains(&"load_skill"));
    assert!(req["messages"].to_string().contains("SPEC-REMEMBER"), "the old assistant reply remains in context");
    assert!(req["messages"].to_string().contains("SPEC-FIRST"));
    assert_eq!(refreshes(&journal(&running, &s.id).await.1).len(), 1, "unchanged next-turn snapshot is a no-op");
    running.stop().await;

    // Replaying SpecRefreshed must not resurrect SessionStarted's old prompt
    // or append another user-visible configuration line on the next attach.
    let running = env.worker().await;
    env.mock.push(Reply::Text("Still current.".into()));
    env.say(&s.id, "SPEC-THIRD: check after another restart").await;
    env.ended(&s.id, 3).await;
    assert!(system(&env.mock.requests()[2]).contains("SPEC-NEW"));
    let (_, events) = journal(&running, &s.id).await;
    assert_eq!(refreshes(&events).len(), 1);
    assert_eq!(refresh_notices(&events), 1, "unchanged attaches and inputs must not duplicate the timeline line");
    running.stop().await;
    env.head.shutdown().await.unwrap();
}

#[tokio::test]
async fn settings_edits_take_effect_on_the_next_turn_not_a_tool_continuation() {
    let env = Env::new().await;
    env.prompt("SPEC-BEFORE: complete this turn with the original configuration.").await;
    let running = env.worker().await;
    let gate = env.mock.push_gated(Reply::ToolCalls(vec![("bash".into(), json!({"command": "printf SPEC-TOOL-OUTPUT"}).to_string())]));
    env.mock.push(Reply::Text("The original turn is finished.".into()));
    let s = env.start(&running, "SPEC-BUSY: run a command").await;
    env.mock.request_headers(0).await;
    let (old, _) = journal(&running, &s.id).await;
    env.prompt("SPEC-AFTER: use these instructions for the next turn.").await;

    // Inject the same wire command an attaching head sends, while a model
    // response is gated. This deliberately covers the worker's deferral too,
    // rather than relying on whether the head buffers a busy session's input.
    let mut fresh = old.derived();
    fresh.base_prompt = "SPEC-AFTER: use these instructions for the next turn.".into();
    running
        .worker()
        .sessions
        .handle(SessionCommand {
            command_id: uuid::Uuid::now_v7().to_string(),
            session_id: s.id.clone(),
            kind: Some(session_command::Kind::RefreshSpec(fresh)),
            ..Default::default()
        })
        .await
        .unwrap();
    // This recorded actor message follows RefreshSpec in the same inbox.
    // Wait for it before releasing the model: a busy actor has definitely
    // observed the refresh, so a broken eager refresh cannot pass by racing
    // the end of the turn. Resetting the already-implicit child model is a
    // harmless way to obtain an existing durable actor acknowledgement.
    actor_barrier(&running, &s.id).await;
    assert!(refreshes(&journal(&running, &s.id).await.1).is_empty(), "a busy actor must defer the snapshot");
    gate.notify_one();
    env.ended(&s.id, 1).await;
    let requests = env.mock.requests();
    assert_eq!(requests.len(), 2);
    for request in &requests {
        assert!(system(request).contains("SPEC-BEFORE") && !system(request).contains("SPEC-AFTER"));
    }
    assert!(requests[1]["messages"].to_string().contains("SPEC-TOOL-OUTPUT"));
    env.mock.push(Reply::Text("The new turn uses the new settings.".into()));
    env.say(&s.id, "SPEC-NEXT: now use the new settings").await;
    env.ended(&s.id, 2).await;
    assert!(system(&env.mock.requests()[2]).contains("SPEC-AFTER"));
    let (_, events) = journal(&running, &s.id).await;
    let first_end = events.iter().find(|e| matches!(&e.kind, Some(session_event::Kind::TurnEnded(_)))).unwrap().seq;
    let changes = refreshes(&events);
    assert_eq!(changes.len(), 1, "head's matching pre-input refresh is a no-op");
    assert!(changes[0].seq > first_end, "configuration is installed only after the original turn ends");
    running.stop().await;
    env.head.shutdown().await.unwrap();
}

#[tokio::test]
async fn topology_edits_refresh_a_live_lead_and_role_at_their_quiet_boundaries() {
    use c6_api::topology::{Role, Topology};

    let mut env = Env::new().await;
    env.http = reqwest::Client::builder()
        .default_headers([(reqwest::header::HeaderName::from_static("x-c6-realm"), "home".parse().unwrap())].into_iter().collect())
        .build()
        .unwrap();
    let mut topology: Topology = serde_json::from_value(
        env.post(
            "topologies?realm=home",
            json!({"id":"", "name":"Widget checks", "kind":"review", "playbook":"WIDGET-PLAYBOOK-BEFORE",
                "roles":[{"name":"lead", "count":1, "prompt":"WIDGET-LEAD-BEFORE", "capabilities":{"may_push":true}},
                         {"name":"reviewer", "count":1, "prompt":"WIDGET-ROLE-BEFORE", "capabilities":{"read_only":true}}]}),
        )
        .await,
    )
    .unwrap();
    let running = env.worker().await;
    let child_prompt = "WIDGET-CHILD\nReview the label.";
    env.mock.push(Reply::ToolCalls(vec![(
        "task".into(),
        json!({"description":"check a widget", "prompt":child_prompt, "role":"reviewer"}).to_string(),
    )]));
    let child_message = format!("{child_prompt}\n\n---\n{}", c6_agent::SUBAGENT_NOTE);
    let child_gate = env.mock.push_gated_about(&user_prompt_scope(&child_message), Reply::Text("Reviewed the label.".into()));
    let lead_gate = env.mock.push_gated_about(r#""tool_call_id":"call_0_task""#, Reply::Text("Initial check complete.".into()));
    let lead: Session = serde_json::from_value(
        env.post(
            "sessions",
            json!({"worker_id":running.worker().identity.meta.worker_id.0, "cwd":env.project.path(),
                "connection_id":env.connection, "model":"original-model", "prompt":"WIDGET-START", "topology":topology.id}),
        )
        .await,
    )
    .unwrap();
    let child = eventually("the lead and its reviewer to be running", async || {
        let child = env.head.state.store.events_after(&lead.id, 0, 100).await.ok()?.into_iter().find_map(|event| match event.kind {
            Some(session_event::Kind::SubagentSpawned(s)) => Some(s.child_session_id),
            _ => None,
        })?;
        let row = env.head.state.store.session(&child).await.ok()??;
        (row.last_seq > 0 && env.mock.requests().len() >= 2).then_some(child)
    })
    .await;
    let first_requests = env.mock.requests();
    assert!(first_requests.iter().all(|r| system(r).contains("WIDGET-PLAYBOOK-BEFORE")));
    assert!(system(&first_requests[1]).contains("WIDGET-ROLE-BEFORE"));
    assert!(tools(&first_requests[0]).contains(&"write"));
    assert!(!tools(&first_requests[1]).contains(&"write"));

    assert_eq!(topology.revision, 1);
    let edit_path = format!("topologies/{}?realm=home", topology.id);
    for (suffix, max_running) in [("INTERMEDIATE-2", 4), ("INTERMEDIATE-3", 5), ("INTERMEDIATE-4", 6), ("AFTER", 7)] {
        topology.playbook = format!("WIDGET-PLAYBOOK-{suffix}");
        topology.roles[0].prompt = format!("WIDGET-LEAD-{suffix}");
        topology.roles[0].capabilities.may_push = false;
        topology.roles[0].capabilities.read_only = true;
        topology.roles[1].prompt = format!("WIDGET-ROLE-{suffix}");
        topology.roles[1].capabilities.read_only = false;
        if suffix == "AFTER" {
            let starter: Topology = serde_json::from_str(include_str!("../../../c6-head/src/topologies/supervised.json")).unwrap();
            topology.roles.push(starter.role("evidence_reviewer").unwrap().clone());
        }
        env.put(&edit_path, json!(topology)).await;
        topology.revision += 1;

        // Each limit change follows a topology edit. The lazy pull reads the
        // limits before the topology, so the matching immediate limits notice
        // proves a pull of at least this revision reached the inbox. A second
        // barrier then proves that the queued RefreshSpec has been processed.
        env.put("settings/subagent-limits", json!({"max_depth": 1, "max_running": max_running})).await;
        for id in [&lead.id, &child] {
            eventually("new notice limits to reach the busy actor", async || {
                let (_, events) = journal(&running, id).await;
                events
                    .iter()
                    .any(|event| match &event.kind {
                        Some(session_event::Kind::Notice(note)) if note.title == "Notice settings refreshed" => {
                            serde_json::from_str::<Value>(&note.message)
                                .is_ok_and(|v| v["max_running_subagents"].as_u64() == Some(max_running))
                        }
                        _ => false,
                    })
                    .then_some(())
            })
            .await;
            actor_barrier(&running, id).await;
            let (spec, events) = journal(&running, id).await;
            let active: Topology = serde_json::from_str(spec.topology_json.as_deref().unwrap()).unwrap();
            assert_eq!(active.revision, 1, "an active turn must retain its topology");
            let start = events.iter().find(|event| matches!(&event.kind, Some(session_event::Kind::TurnStarted(_)))).unwrap().seq;
            assert!(refreshes(&events).iter().all(|event| event.seq < start), "a busy actor must not journal a refresh: {id}");
        }
    }
    let rev = topology.revision;
    assert_eq!(rev, 5, "the latest refresh includes the optional Evidence Reviewer");
    child_gate.notify_one();

    for (id, role_name, role_prompt, read_only) in
        [(&child, "reviewer", "WIDGET-ROLE-AFTER", false), (&lead.id, "lead", "WIDGET-LEAD-AFTER", true)]
    {
        let title = format!("topology updated to revision {rev}: playbook changed; role definitions changed; role capabilities changed");
        let ack = eventually("the head to receive the live topology acknowledgement without prompting a new turn", async || {
            let events = env.head.state.store.events_after(id, 0, 100).await.ok()?;
            let end = events.iter().find(|event| matches!(&event.kind, Some(session_event::Kind::TurnEnded(_))))?.seq;
            let (note_seq, note) = events.iter().find_map(|event| match &event.kind {
                Some(session_event::Kind::Notice(note)) if note.title == title => Some((event.seq, note)),
                _ => None,
            })?;
            assert!(note.quiet && note.message.is_empty());
            assert_eq!(
                refreshes(&events).iter().filter(|event| event.seq > end).count(),
                1,
                "the intermediate revision must not be installed"
            );
            events.into_iter().find_map(|event| match event.kind {
                Some(session_event::Kind::SpecRefreshed(ack)) if event.seq > end => {
                    assert!(note_seq > event.seq, "the topology notice follows installation");
                    let updated: Topology = serde_json::from_str(ack.spec.as_ref()?.topology_json.as_deref()?).ok()?;
                    (updated.revision == rev && updated.id == topology.id).then_some(ack)
                }
                _ => None,
            })
        })
        .await;
        let role: Role = serde_json::from_str(ack.spec.as_ref().unwrap().topology_role_json.as_deref().unwrap()).unwrap();
        let updated: Topology = serde_json::from_str(ack.spec.as_ref().unwrap().topology_json.as_deref().unwrap()).unwrap();
        assert_eq!(updated.role("evidence_reviewer").unwrap().count, 0);
        if role_name == "lead" {
            assert!(ack.system_prompt.contains("evidence_reviewer optional, on demand; no default instance"));
        }
        assert_eq!(role.name, role_name);
        assert_eq!(role.capabilities.read_only, read_only);
        assert!(ack.system_prompt.contains(role_prompt) && ack.system_prompt.contains("WIDGET-PLAYBOOK-AFTER"));
        assert!(!ack.system_prompt.contains("WIDGET-PLAYBOOK-BEFORE"));
        assert_eq!(ack.tools.iter().any(|name| name == "write"), !read_only);
        if role_name == "reviewer" {
            let continuation = eventually("the lead's in-turn continuation to be held independently", async || {
                env.mock.requests().into_iter().find(|r| r["messages"].to_string().contains(r#""tool_call_id":"call_0_task""#))
            })
            .await;
            assert!(system(&continuation).contains("WIDGET-PLAYBOOK-BEFORE"));
            assert!(tools(&continuation).contains(&"write"));
            let (_, events) = journal(&running, &lead.id).await;
            let start = events.iter().find(|event| matches!(&event.kind, Some(session_event::Kind::TurnStarted(_)))).unwrap().seq;
            assert!(
                refreshes(&events).iter().all(|event| event.seq < start),
                "finishing the reviewer must not refresh the still-running lead"
            );
            lead_gate.notify_one();
        }
    }
    env.ended(&lead.id, 1).await;

    let lead_next = "WIDGET-NEXT-LEAD";
    let lead_scope = user_prompt_scope(lead_next);
    env.mock
        .push_about(&lead_scope, Reply::ToolCalls(vec![("bash".into(), json!({"command":"touch widget-should-not-exist"}).to_string())]));
    env.mock.push_about_all(&[&lead_scope, r#""tool_call_id":"call_0_bash""#], Reply::Text("Mutation refused.".into()));
    env.say(&lead.id, lead_next).await;
    let lead_events = env.ended(&lead.id, 2).await;
    assert!(lead_events.iter().any(|event| matches!(&event.kind, EventKind::ToolResult { output, .. } if output.contains("is read-only"))));
    assert!(!env.project.path().join("widget-should-not-exist").exists());

    let child_next = "WIDGET-NEXT-ROLE";
    let child_scope = user_prompt_scope(child_next);
    env.mock.push_about(&child_scope, Reply::ToolCalls(vec![("bash".into(), json!({"command":"git push --dry-run"}).to_string())]));
    env.mock.push_about_all(&[&child_scope, r#""tool_call_id":"call_0_bash""#], Reply::Text("Push refused.".into()));
    env.say(&child, child_next).await;
    let child_events = env.ended(&child, 2).await;
    assert!(
        child_events.iter().any(|event| matches!(&event.kind, EventKind::ToolResult { output, .. } if output.contains("may not push")))
    );
    let (_, lead_events) = journal(&running, &lead.id).await;
    let children: Vec<_> = lead_events
        .iter()
        .filter_map(|event| match &event.kind {
            Some(session_event::Kind::SubagentSpawned(spawned)) => Some(spawned.child_session_id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(children, [child.as_str()], "refreshing an optional role must not launch it");
    running.stop().await;
    env.head.shutdown().await.unwrap();
}

#[tokio::test]
async fn topology_role_default_does_not_cap_parallel_tasks() {
    let mut env = Env::new().await;
    env.http = reqwest::Client::builder()
        .default_headers([(reqwest::header::HeaderName::from_static("x-c6-realm"), "home".parse().unwrap())].into_iter().collect())
        .build()
        .unwrap();
    env.put("settings/subagent-limits", json!({"max_depth": 1, "max_running": 2})).await;
    let topology = env
        .post(
            "topologies?realm=home",
            json!({"id":"", "name":"Widget reviews", "kind":"review", "playbook":"Review independent widget labels.",
                "roles":[{"name":"lead", "count":1, "prompt":"Assign reviews", "capabilities":{}},
                         {"name":"reviewer", "count":1, "prompt":"Review the assigned widget", "capabilities":{"read_only":true}}]}),
        )
        .await;
    let running = env.worker().await;
    let task = |prompt: &str, background| {
        (
            "task".into(),
            json!({"description":"Review widget label", "role":"reviewer", "prompt":prompt, "run_in_background":background}).to_string(),
        )
    };
    env.mock.push(Reply::ToolCalls(vec![task("WIDGET-ONE", true), task("WIDGET-TWO", true)]));
    let try_third = env.mock.push_gated_about(r#""tool_call_id":"call_1_task""#, Reply::ToolCalls(vec![task("WIDGET-THREE", false)]));
    let prompts = [r#"WIDGET-ONE\n\n---\n"#, r#"WIDGET-TWO\n\n---\n"#];
    let gates = prompts.map(|prompt| env.mock.push_gated_about(prompt, Reply::Text("Widget review done.".into())));
    env.mock.push_about("2 subagents are already working", Reply::Text("Both reviewer slots are in use.".into()));
    let lead: Session = serde_json::from_value(
        env.post(
            "sessions",
            json!({"worker_id":running.worker().identity.meta.worker_id.0, "cwd":env.project.path(),
                "connection_id":env.connection, "model":"original-model", "prompt":"WIDGET-LEAD", "topology":topology["id"]}),
        )
        .await,
    )
    .unwrap();
    // Both role instances must be active before attempting the third. No
    // fixed delay or model ordering between the two children is assumed.
    eventually("two reviewers with a count of one to be running", async || {
        let requests = env.mock.requests();
        prompts.iter().all(|prompt| requests.iter().any(|r| r["messages"].to_string().contains(prompt))).then_some(())
    })
    .await;
    try_third.notify_one();
    let events = env.ended(&lead.id, 1).await;
    assert_eq!(events.iter().filter(|event| matches!(&event.kind, EventKind::SubagentSpawned { .. })).count(), 2);
    assert!(events.iter().any(|event| matches!(
        &event.kind,
        EventKind::ToolResult { tool, is_error: true, output, .. }
            if tool == "task" && output.contains("2 subagents are already working")
    )));
    for gate in gates {
        gate.notify_one();
    }
    running.stop().await;
    env.head.shutdown().await.unwrap();
}

#[tokio::test]
async fn revoking_catalog_entries_removes_both_their_advertisement_and_execution() {
    let env = Env::new().await;
    env.skills(json!([{"name": "revoked-skill", "description": "SPEC-REVOKED-SKILL", "body": "SPEC-SECRET-BODY"}])).await;
    env.put("settings/agents", json!([{"name": "revoked-agent", "description": "SPEC-REVOKED-AGENT", "prompt": "SPEC-REVOKED-CHILD"}]))
        .await;
    let running = env.worker().await;
    env.mock.push(Reply::Text("I can see both catalog entries.".into()));
    let s = env.start(&running, "SPEC-CATALOG: inspect the available catalog").await;
    env.ended(&s.id, 1).await;
    let first = &env.mock.requests()[0];
    assert!(system(first).contains("SPEC-REVOKED-SKILL"));
    assert!(first["tools"].to_string().contains("SPEC-REVOKED-AGENT"));
    assert!(tools(first).contains(&"load_skill"));

    env.skills(json!([])).await;
    env.put("settings/agents", json!([])).await;
    // A model can still hallucinate a removed tool/agent name from history.
    // Neither its old tool implementation nor an old Task catalog may run.
    env.mock.push(Reply::ToolCalls(vec![
        ("load_skill".into(), json!({"name": "revoked-skill"}).to_string()),
        ("task".into(), json!({"description": "try revoked agent", "prompt": "do not run", "subagent_type": "revoked-agent"}).to_string()),
    ]));
    env.mock.push(Reply::Text("Both revoked entries are unavailable.".into()));
    env.say(&s.id, "SPEC-REVOKE: try the old catalog entries").await;
    let events = env.ended(&s.id, 2).await;
    let requests = env.mock.requests();
    assert_eq!(requests.len(), 3, "no revoked agent was allowed to call a model");
    let next = &requests[1];
    assert!(!system(next).contains("SPEC-REVOKED-SKILL"));
    assert!(!next["tools"].to_string().contains("SPEC-REVOKED-AGENT"));
    assert!(!tools(next).contains(&"load_skill"));
    let results: Vec<&Value> = requests[2]["messages"].as_array().unwrap().iter().filter(|m| m["role"] == "tool").collect();
    assert_eq!(results.len(), 2, "both stale calls get results");
    assert!(results.iter().any(|r| r.to_string().contains("Unknown tool `load_skill`")), "removed skill tool must be refused: {results:?}");
    assert!(!results.iter().any(|r| r.to_string().contains("SPEC-SECRET-BODY")), "revoked skill contents must not leak");
    assert!(results.iter().any(|r| r.to_string().contains("no agent named")), "the stale named agent must be refused: {results:?}");
    assert!(!events.iter().any(|e| matches!(&e.kind, EventKind::SubagentSpawned { .. })));
    running.stop().await;
    env.head.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_worker_without_the_capability_receives_neither_attach_nor_pre_input_refreshes() {
    use c6_proto::{Hello, Ping, SessionCursor, WorkerMsg, head_msg, worker_hub_client::WorkerHubClient, worker_msg};

    let env = Env::new().await;
    env.prompt("SPEC-LEGACY: the old worker's instructions.").await;
    let running = env.worker().await;
    env.mock.push(Reply::Text("The old conversation is idle.".into()));
    let s = env.start(&running, "SPEC-LEGACY-FIRST").await;
    env.ended(&s.id, 1).await;
    let (_, events) = journal(&running, &s.id).await;
    running.stop().await;
    env.prompt("SPEC-LEGACY-EDIT: an unsupported worker must not receive the new wire variant.").await;

    // Reattach the same enrolled identity and cursor as an older binary,
    // advertising no session_spec_refresh_v1 support. Keep the real mTLS
    // transport and head delivery lane, but inspect the wire ourselves.
    let identity = c6_worker::Identity::load(env.state.path()).unwrap();
    let channel = tonic::transport::Endpoint::from_shared(identity.meta.head_url.clone())
        .unwrap()
        .tls_config(identity.tls_config())
        .unwrap()
        .connect()
        .await
        .unwrap();
    let (tx, rx) = tokio::sync::mpsc::channel(16);
    tx.send(WorkerMsg {
        msg: Some(worker_msg::Msg::Hello(Hello {
            protocol_version: c6_core::PROTOCOL_VERSION,
            capabilities: Vec::new(),
            sessions: vec![SessionCursor { session_id: s.id.clone(), seq: events.last().unwrap().seq, ownership_epoch: 0 }],
            ..Default::default()
        })),
    })
    .await
    .unwrap();
    let mut inbound = WorkerHubClient::new(channel).attach(tokio_stream::wrappers::ReceiverStream::new(rx)).await.unwrap().into_inner();
    let welcome = within("the old worker's Welcome", inbound.message()).await.unwrap().unwrap();
    let Some(head_msg::Msg::Welcome(welcome)) = welcome.msg else { panic!("not a Welcome: {welcome:?}") };
    assert!(!welcome.session_spec_refresh, "an older worker does not participate in the attach barrier");

    // A Pong overtakes queued session data (docs/control-plane.md), so it
    // shows only that the attach finished. The ordering check is the input
    // below: every command for this session shares its flow, so an attach or
    // pre-input refresh would arrive before the Input does.
    tx.send(WorkerMsg { msg: Some(worker_msg::Msg::Ping(Ping { nonce: 17, ..Default::default() })) }).await.unwrap();
    within("the old worker's attach barrier", async {
        loop {
            let msg = inbound.message().await.unwrap().expect("old worker disconnected");
            match msg.msg {
                Some(head_msg::Msg::Pong(p)) => {
                    assert_eq!(p.nonce, 17);
                    break;
                }
                Some(head_msg::Msg::Command(c)) => panic!("an old worker received an unsolicited attach command: {c:?}"),
                _ => {}
            }
        }
    })
    .await;
    env.accept_principle(json!({"scope":"session","scope_ref":s.id,"statement":"LEGACY-PENDING-POLICY"})).await;
    let rule: String =
        sqlx::query_scalar("SELECT id FROM principles WHERE scope_ref=?").bind(&s.id).fetch_one(env.head.state.store.pool()).await.unwrap();
    let recalls: Value = env.http.get(format!("{}/principles/{rule}", env.api)).send().await.unwrap().json().await.unwrap();
    assert_eq!(recalls[0]["recalls"]["pending"], 1);
    assert_eq!(recalls[0]["recalls"]["unsupported"], 1);
    assert_eq!(recalls[0]["recalls"]["acknowledged"], 0);
    env.say(&s.id, "SPEC-LEGACY-NEXT").await;
    within("the old worker's ordinary input", async {
        loop {
            let msg = inbound.message().await.unwrap().expect("old worker disconnected");
            if let Some(head_msg::Msg::Command(c)) = msg.msg {
                assert_eq!(c.session_id, s.id);
                let Some(session_command::Kind::Input(input)) = c.kind else { panic!("unsupported command to an old worker: {c:?}") };
                assert_eq!(input.text, "SPEC-LEGACY-NEXT");
                break;
            }
        }
    })
    .await;
    drop(inbound);
    drop(tx);
    env.head.shutdown().await.unwrap();
}
