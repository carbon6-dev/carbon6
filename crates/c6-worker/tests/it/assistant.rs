//! The assistant (docs/assistant.md): it runs in the head with no worker
//! attached, finds operations, asks for what it needs with a form, keeps
//! secrets out of the model's sight (they go to you as a card), and waits
//! for your approval before destructive operations. The catalog also
//! serves the CLI.

use c6_api::{Connection, Event, EventKind, Session, StreamMsg};
use c6_head::HeadConfig;
use c6_testkit::eventually;
use c6_testkit::{MockLlm, Reply};
use serde_json::{Value, json};

/// The public catalog must dispatch as the authenticated caller, not as
/// an origin-less internal administrator. Exercise real auth and events.
#[tokio::test]
async fn catalog_forwards_authenticated_callers_and_input_origins() {
    catalog_callers_and_input_origins(true).await;
}

#[tokio::test]
async fn auth_off_browser_path_is_human_but_tokens_and_body_cannot_claim_it() {
    catalog_callers_and_input_origins(false).await;
}

async fn catalog_callers_and_input_origins(auth: bool) {
    use c6_proto::session_event::Kind;
    use prost::Message as _;
    let mock = MockLlm::start().await;
    let model_input_text = |text: &str| {
        mock.requests()
            .iter()
            .rev()
            .find_map(|request| {
                let messages = request["messages"].as_array()?;
                let content = &messages.iter().rev().find(|m| m["role"] == "user")?["content"];
                let content = content.as_str().map(str::to_owned).unwrap_or_else(|| {
                    content.as_array().unwrap().iter().filter_map(|block| block["text"].as_str()).collect::<Vec<_>>().join("\n")
                });
                content.contains(text).then_some(content)
            })
            .expect("the model request for this input")
    };
    let dir = tempfile::tempdir().unwrap();
    let head = c6_head::start(HeadConfig {
        data_dir: dir.path().to_owned(),
        bind: vec!["127.0.0.1".parse().unwrap()],
        ui_port: 0,
        worker_port: 0,
        auth,
        ..Default::default()
    })
    .await
    .unwrap();
    let api = format!("http://127.0.0.1:{}/api/v1", head.ui_addrs[0].port());
    let secret = head.state.store.create_api_token("ops-controller", None).await.unwrap().token.unwrap();
    let http = reqwest::Client::builder()
        .default_headers([(reqwest::header::AUTHORIZATION, format!("Bearer {secret}").parse().unwrap())].into_iter().collect())
        .build()
        .unwrap();
    let input_event = async |id: &str, text: &str| {
        eventually("the created conversation's turn to end", async || {
            head.state
                .store
                .events_after(id, 0, i64::MAX)
                .await
                .unwrap()
                .iter()
                .any(|e| matches!(e.kind, Some(Kind::TurnEnded(_))))
                .then_some(())
        })
        .await;
        let public: Vec<Value> =
            http.get(format!("{api}/sessions/{id}/events?after=0")).send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
        public.into_iter().find(|e| e["type"] == "user" && e["text"] == text).expect("the initial public user event")
    };
    let r = http.post(format!("{api}/connections")).json(&json!({"name": "m", "base_url": mock.base_url()})).send().await.unwrap();
    assert!(r.status().is_success());
    let r =
        http.put(format!("{api}/settings/assistant")).json(&json!({"model": {"connection": "m", "model": "mock-1"}})).send().await.unwrap();
    assert!(r.status().is_success());
    mock.push(Reply::Text("ready".into()));
    let session: Session = http
        .post(format!("{api}/assistant"))
        .json(&json!({"prompt": "start", "human_origin": true, "origin": {"kind": "human"}}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let initial = input_event(&session.id, "start").await;
    assert_eq!(initial["origin"], json!({"kind": "api", "token_name": "ops-controller"}));
    assert!(model_input_text("start").contains("Message sent via the API (token \"ops-controller\"), not typed by the user:"));

    let login = head.state.store.create_login_link().await.unwrap();
    let signed_in = reqwest::Client::new().post(format!("{api}/auth/link")).json(&json!({"token": login})).send().await.unwrap();
    let cookie = signed_in.headers()["set-cookie"].to_str().unwrap().split(';').next().unwrap();
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert("x-c6-realm", "admin".parse().unwrap());
    if auth {
        headers.insert(reqwest::header::COOKIE, cookie.parse().unwrap());
        let no_page = reqwest::Client::new()
            .post(format!("{api}/sessions/{}/messages", session.id))
            .header(reqwest::header::COOKIE, cookie)
            .json(&json!({"text": "cookie without page context", "human_origin": true}))
            .send()
            .await
            .unwrap();
        assert_eq!(no_page.status(), reqwest::StatusCode::BAD_REQUEST, "a cookie alone is not the browser path");
    }
    let browser = reqwest::Client::builder().default_headers(headers).build().unwrap();
    for (i, (catalog, human)) in [(false, false), (true, false), (false, true), (true, true)].into_iter().enumerate() {
        let text = format!("Don't do that: input {i}");
        mock.push(Reply::Text(format!("ack {i}")));
        let client = if human { &browser } else { &http };
        // Request-body provenance is never trusted, in either direction.
        let body = json!({"text": text, "human_origin": !human, "api_origin": {"token_name": "forged"},
            "origin_recorded": true, "origin": {"kind": "human"}});
        let request = if catalog {
            client.post(format!("{api}/catalog/call")).json(&json!({"op": "sessions.send", "input": {"id": session.id, "body": body}}))
        } else {
            client.post(format!("{api}/sessions/{}/messages", session.id)).json(&body)
        };
        // A valid token takes precedence even alongside a signed-in cookie.
        let request = if human { request } else { request.header(reqwest::header::COOKIE, cookie) };
        let r = request.header("x-c6-realm", "admin").send().await.unwrap();
        assert!(r.status().is_success(), "{}", r.text().await.unwrap());
        let events = eventually("the sent input's turn to end", async || {
            let events = head.state.store.events_after(&session.id, 0, i64::MAX).await.unwrap();
            (events.iter().filter(|e| matches!(e.kind, Some(Kind::TurnEnded(_)))).count() == i + 2).then_some(events)
        })
        .await;
        let input = events
            .iter()
            .find_map(|e| match &e.kind {
                Some(Kind::User(u)) if u.text == text => Some(u),
                _ => None,
            })
            .expect("the input was recorded");
        assert_eq!(input.human_origin, human, "catalog={catalog}, human={human}");
        assert_eq!(input.api_origin.as_ref().map(|o| o.token_name.as_str()), (!human).then_some("ops-controller"));
        assert!(input.origin_recorded);
        let public: Vec<Value> = http
            .get(format!("{api}/sessions/{}/events?after=0", session.id))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        let public_input = public.iter().find(|e| e["type"] == "user" && e["text"] == text).expect("the public user event");
        assert_eq!(
            public_input["origin"],
            if human { json!({"kind": "human"}) } else { json!({"kind": "api", "token_name": "ops-controller"}) },
            "catalog={catalog}, human={human}"
        );
        let content = model_input_text(&text);
        assert!(content.contains(&text), "{content}");
        let label = "Message sent via the API (token \"ops-controller\"), not typed by the user:";
        if human {
            assert!(!content.contains("not typed by the user:"), "{content}");
        } else {
            assert!(content.contains(label), "{content}");
        }
        assert!(!format!("{events:?}").contains(&secret), "only the token name is retained");
        assert!(!serde_json::to_string(&public).unwrap().contains(&secret));
        assert!(!serde_json::to_string(&mock.requests()).unwrap().contains(&secret));
    }

    let unsigned = reqwest::Client::new();
    for placed in [true, false] {
        let text = if placed { "Don't do that: unsigned page input" } else { "Don't do that: unknown input" };
        if !auth {
            mock.push(Reply::Text("unsigned input acknowledged".into()));
        }
        let request = unsigned.post(format!("{api}/catalog/call")).json(&json!({"op": "sessions.send", "input": {"id": session.id,
            "body": {"text": text, "human_origin": true, "origin": {"kind": "human"}}}}));
        let r = if placed { request.header("x-c6-realm", "admin") } else { request }.send().await.unwrap();
        if auth {
            assert_eq!(r.status(), reqwest::StatusCode::UNAUTHORIZED);
        } else {
            assert!(r.status().is_success());
            let events = eventually("the unsigned input's turn to end", async || {
                let events = head.state.store.events_after(&session.id, 0, i64::MAX).await.unwrap();
                (events.iter().filter(|e| matches!(e.kind, Some(Kind::TurnEnded(_)))).count() == if placed { 6 } else { 7 })
                    .then_some(events)
            })
            .await;
            let input = events
                .iter()
                .find_map(|e| match &e.kind {
                    Some(Kind::User(u)) if u.text == text => Some(u),
                    _ => None,
                })
                .unwrap();
            assert_eq!(input.human_origin, placed, "only the auth-off page path is human, never a body assertion");
            assert!(input.api_origin.is_none());
            assert!(input.origin_recorded);
            let public: Vec<Event> =
                http.get(format!("{api}/sessions/{}/events?after=0", session.id)).send().await.unwrap().json().await.unwrap();
            assert!(public.iter().any(|e| matches!(&e.kind, EventKind::User { text, origin, .. }
            if text == &input.text && origin.as_deref() == Some(if placed { &c6_api::MessageOrigin::Human } else { &c6_api::MessageOrigin::Unknown }))));
            let content = model_input_text(text);
            assert_eq!(content.contains("Message sent by an automation, not typed by the user:"), !placed, "{content}");
        }
    }

    // Acting with your authority is not proof that you typed the message.
    mock.push(Reply::Text("agent input acknowledged".into()));
    c6_head::assistant::execute(
        &head.state,
        c6_head::catalog::find("sessions.send").unwrap(),
        json!({"id": session.id, "body": {"text": "Don't do that: agent input", "human_origin": true}}),
        "agent",
        None,
    )
    .await
    .unwrap();
    let events = eventually("the agent-authored input's turn to end", async || {
        let events = head.state.store.events_after(&session.id, 0, i64::MAX).await.unwrap();
        (events.iter().filter(|e| matches!(e.kind, Some(Kind::TurnEnded(_)))).count() == if auth { 6 } else { 8 }).then_some(events)
    })
    .await;
    let input = events
        .iter()
        .find_map(|e| match &e.kind {
            Some(Kind::User(u)) if u.text == "Don't do that: agent input" => Some(u),
            _ => None,
        })
        .unwrap();
    assert!(!input.human_origin && input.api_origin.is_none());
    assert!(input.origin_recorded);
    let content = model_input_text("Don't do that: agent input");
    assert!(content.contains("Message sent by an automation, not typed by the user:"), "{content}");

    let scoped_secret = head.state.store.create_api_token("home-only", Some("home")).await.unwrap().token.unwrap();
    let scoped = reqwest::Client::new()
        .post(format!("{api}/catalog/call"))
        .bearer_auth(&scoped_secret)
        .json(&json!({"op": "sessions.send", "input": {"id": session.id, "body": {"text": "not admitted"}}}))
        .send()
        .await
        .unwrap();
    assert_eq!(scoped.status(), reqwest::StatusCode::FORBIDDEN, "realm tokens still cannot use the catalog");
    let unconfirmed = http
        .post(format!("{api}/catalog/call"))
        .json(&json!({"op": "connections.delete", "input": {"id": "unused"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(unconfirmed.status(), reqwest::StatusCode::CONFLICT);
    let direct = http.get(format!("{api}/auth/tokens")).send().await.unwrap();
    if auth {
        assert_eq!(direct.status(), reqwest::StatusCode::UNAUTHORIZED);
    }
    let forwarded = http
        .post(format!("{api}/catalog/call"))
        .json(&json!({"op": "auth.tokens.create", "input": {"body": {"name": "must-not-be-created"}}}))
        .send()
        .await
        .unwrap();
    assert!(!forwarded.status().is_success(), "the catalog cannot turn a token into browser sign-in");
    let tokens: Value = browser.get(format!("{api}/auth/tokens")).send().await.unwrap().json().await.unwrap();
    assert!(!tokens.to_string().contains("must-not-be-created"));

    // Creation carries the same authenticated provenance as subsequent sends.
    mock.push(Reply::Text("browser initial acknowledged".into()));
    let browser_session: Session = browser
        .post(format!("{api}/assistant"))
        .json(&json!({"prompt": "browser initial prompt", "human_origin": false,
            "api_origin": {"token_name": "forged"}, "origin": {"kind": "api", "token_name": "forged"}}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(input_event(&browser_session.id, "browser initial prompt").await["origin"], json!({"kind": "human"}));
    assert!(!model_input_text("browser initial prompt").contains("not typed by the user:"));

    // An offline worker is enough to inspect the durable first command from
    // ordinary session creation; it must carry the authenticated fields too.
    let worker_id = c6_core::WorkerId::new();
    head.state
        .store
        .insert_worker(
            &c6_head::store::NewWorker {
                id: worker_id,
                name: "origin-fixture",
                hostname: "origin-fixture",
                os: "linux",
                arch: "x86_64",
                version: "0",
                cert_serial: "origin-fixture",
            },
            "",
            c6_core::now_ms(),
        )
        .await
        .unwrap();
    head.state.store.set_worker_role(worker_id, "worker").await.unwrap();
    for human in [false, true] {
        let client = if human { &browser } else { &http };
        let text = if human { "browser worker prompt" } else { "API worker prompt" };
        let body = json!({"worker_id": worker_id.0, "cwd": "/srv/app", "connection_id": session.connection_id,
            "model": "mock-1", "prompt": text, "work": "none", "human_origin": !human, "api_origin": {"token_name": "forged"}});
        let request = if human {
            client.post(format!("{api}/sessions")).json(&body)
        } else {
            client.post(format!("{api}/catalog/call")).json(&json!({"op": "sessions.create", "input": {"body": body}}))
        };
        let created: Session = request.send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
        let commands = head.state.store.queued_inputs(&created.id).await.unwrap();
        let command = commands.iter().find(|c| c.text.as_deref() == Some(text)).expect("the first worker input");
        let command = c6_proto::SessionCommand::decode(command.data.as_slice()).unwrap();
        let Some(c6_proto::session_command::Kind::Input(input)) = command.kind else { panic!("expected an input command") };
        assert_eq!(input.human_origin, human);
        assert_eq!(input.api_origin.as_ref().map(|o| o.token_name.as_str()), (!human).then_some("ops-controller"));
    }

    // A side chat's first question, including catalog dispatch, must not lose
    // its caller's origin while branching from another conversation.
    for human in [false, true] {
        let client = if human { &browser } else { &http };
        let text = if human { "browser side chat prompt" } else { "API side chat prompt" };
        let body = json!({"anchor_seq": initial["seq"], "connection_id": session.connection_id,
            "model": "mock-1", "prompt": text, "human_origin": !human, "api_origin": {"token_name": "forged"}});
        mock.push(Reply::Text(format!("ack {text}")));
        let request = if human {
            client.post(format!("{api}/sessions/{}/side-chats", session.id)).json(&body)
        } else {
            client.post(format!("{api}/catalog/call")).json(&json!({"op": "sessions.side_chat", "input": {"id": session.id, "body": body}}))
        };
        let child: Session = request.send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
        assert_eq!(
            input_event(&child.id, text).await["origin"],
            if human { json!({"kind": "human"}) } else { json!({"kind": "api", "token_name": "ops-controller"}) }
        );
        let content = model_input_text(text);
        if human {
            assert!(!content.contains("not typed by the user:"), "{content}");
        } else {
            assert!(content.contains("Message sent via the API (token \"ops-controller\"), not typed by the user:"), "{content}");
        }
    }
    head.shutdown().await.unwrap();
}

/// An old worker's newly received message is unknown, while a saved journal
/// entry remains legacy even when the worker replays it on reconnect.
#[tokio::test]
async fn head_records_old_worker_origins_without_rewriting_legacy_and_limits_rewind() {
    use c6_proto::{ApiMessageOrigin, SessionEvent, SessionEventBatch, UserMessage, session_event::Kind};
    let dir = tempfile::tempdir().unwrap();
    let head = c6_head::start(HeadConfig {
        data_dir: dir.path().to_owned(),
        bind: vec!["127.0.0.1".parse().unwrap()],
        ui_port: 0,
        worker_port: 0,
        auth: false,
        ..Default::default()
    })
    .await
    .unwrap();
    let worker_id = c6_core::WorkerId::new();
    let row = c6_head::store::SessionRow {
        incognito: false,
        id: "origin-fixture".into(),
        worker_id: worker_id.to_string(),
        ownership_epoch: 0,
        title: "Origin fixture".into(),
        cwd: String::new(),
        connection_id: String::new(),
        model: "unused".into(),
        status: "idle".into(),
        error: None,
        effort: None,
        parent_id: None,
        parent_call_id: None,
        fork_seq: None,
        created_at: c6_core::now_ms(),
        updated_at: c6_core::now_ms(),
        last_seq: 0,
        archived: 0,
        labels: "[]".into(),
        worker_name: "origin-fixture".into(),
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
        realm: "admin".into(),
        agent: String::new(),
        end_reason: String::new(),
        root_id: None,
        observed: false,
        instance: String::new(),
        colour: String::new(),
        remote_template: String::new(),
    };
    head.state.store.create_session(&row, &[], false).await.unwrap();
    let messages = [
        UserMessage { text: "saved legacy".into(), ..Default::default() },
        UserMessage { text: "saved session".into(), from_session_id: "other".into(), ..Default::default() },
        UserMessage { text: "saved delegation".into(), delegated_by: "parent-call".into(), ..Default::default() },
        UserMessage { text: "new old-worker unknown".into(), ..Default::default() },
        UserMessage { text: "known human".into(), human_origin: true, ..Default::default() },
        UserMessage {
            text: "known API".into(),
            api_origin: Some(ApiMessageOrigin { token_name: "ops-controller".into() }),
            ..Default::default()
        },
        UserMessage { text: "known session".into(), from_session_id: "other".into(), ..Default::default() },
        UserMessage { text: "known delegation".into(), delegated_by: "parent-call".into(), ..Default::default() },
        UserMessage { text: "recorded unknown".into(), origin_recorded: true, ..Default::default() },
        UserMessage { text: "internal notice".into(), command: "task-notification".into(), ..Default::default() },
        UserMessage { text: "internal hook".into(), command: "stop-hook".into(), ..Default::default() },
    ];
    let events: Vec<_> = messages
        .iter()
        .enumerate()
        .map(|(i, message)| SessionEvent { seq: i as u64 + 1, ts_ms: c6_core::now_ms(), kind: Some(Kind::User(message.clone())) })
        .collect();
    // Bypass the receive path only to represent pre-upgrade durable records.
    head.state.store.ingest(worker_id, &row.id, &events[..3]).await.unwrap().unwrap();
    let mut live = head.state.hub.subscribe(&row.id);
    assert_eq!(
        c6_head::sessions::ingest(
            &head.state,
            worker_id,
            SessionEventBatch { session_id: row.id.clone(), events: events.clone(), ownership_epoch: 0 },
        )
        .await
        .unwrap(),
        Some(11)
    );
    let saved = head.state.store.events_after(&row.id, 0, i64::MAX).await.unwrap();
    assert_eq!(&saved[..3], &events[..3], "replayed legacy events are not backfilled");
    for (i, event) in saved.iter().enumerate().skip(3) {
        let Some(Kind::User(input)) = &event.kind else { panic!("expected user event") };
        let mut expected = messages[i].clone();
        expected.origin_recorded = true;
        assert_eq!(input, &expected, "authoritative fields survive ingestion");
    }
    let expected_origins = [
        json!({"kind": "unknown"}),
        json!({"kind": "human"}),
        json!({"kind": "api", "token_name": "ops-controller"}),
        json!({"kind": "session"}),
        json!({"kind": "unknown"}),
        json!({"kind": "unknown"}),
        json!({"kind": "unknown"}),
        json!({"kind": "unknown"}),
    ];
    for (i, origin) in expected_origins.iter().enumerate() {
        let StreamMsg::Event { event } = live.try_recv().unwrap() else { panic!("expected a live event") };
        assert_eq!(event.seq, i as u64 + 4);
        assert_eq!(serde_json::to_value(event).unwrap()["origin"], *origin);
    }
    let api = format!("http://127.0.0.1:{}/api/v1", head.ui_addrs[0].port());
    let http = reqwest::Client::new();
    let public: Vec<Value> = http
        .get(format!("{api}/sessions/{}/events?after=0", row.id))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(public[0].get("origin").is_none(), "old stored legacy input keeps its old presentation");
    for (event, origin) in public[3..].iter().zip(expected_origins) {
        assert_eq!(event["origin"], origin);
    }
    for seq in 1..=11 {
        let response = http.post(format!("{api}/sessions/{}/rewind", row.id)).json(&json!({"to_seq": seq})).send().await.unwrap();
        let expected = if matches!(seq, 1 | 4 | 5 | 9) { reqwest::StatusCode::ACCEPTED } else { reqwest::StatusCode::BAD_REQUEST };
        assert_eq!(response.status(), expected, "rewind seq={seq}: {}", response.text().await.unwrap());
    }
    head.shutdown().await.unwrap();
}

#[tokio::test]
async fn assistant_restart_closes_abandoned_turns_without_replaying_tools() {
    use c6_proto::{Approval, Question, SessionEvent, SessionEventBatch, ToolResult, TurnEndReason, TurnStarted, session_event::Kind};
    let mock = MockLlm::start().await;
    let dir = tempfile::tempdir().unwrap();
    let start = || {
        c6_head::start(HeadConfig {
            data_dir: dir.path().to_owned(),
            bind: vec!["127.0.0.1".parse().unwrap()],
            ui_port: 0,
            worker_port: 0,
            auth: false,
            ..Default::default()
        })
    };
    let head = start().await.unwrap();
    let api = format!("http://127.0.0.1:{}/api/v1", head.ui_addrs[0].port());
    let http = reqwest::Client::new();
    http.post(format!("{api}/connections"))
        .json(&json!({"name": "m", "base_url": mock.base_url()}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    http.put(format!("{api}/settings/assistant"))
        .json(&json!({"model": {"connection": "m", "model": "mock-1"}}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    mock.push(Reply::Text("ready".into()));
    let s: Session = http.post(format!("{api}/assistant")).json(&json!({"prompt": "start"})).send().await.unwrap().json().await.unwrap();
    let events = eventually("initial assistant turn", async || {
        let events = head.state.store.events_after(&s.id, 0, i64::MAX).await.unwrap();
        events.iter().any(|e| matches!(e.kind, Some(Kind::TurnEnded(_)))).then_some(events)
    })
    .await;
    let mut idle = head.state.store.session(&s.id).await.unwrap().unwrap();
    idle.id = "idle-assistant".into();
    head.state.store.create_session(&idle, &[], false).await.unwrap();
    let mut waiting = idle.clone();
    waiting.id = "waiting-assistant".into();
    head.state.store.create_session(&waiting, &[], false).await.unwrap();
    let wait_events: Vec<_> = [
        Kind::TurnStarted(TurnStarted { turn: 1, ..Default::default() }),
        Kind::Approval(Approval { call_id: "approve".into(), state: "requested".into(), tool: "c6_call".into(), ..Default::default() }),
        Kind::Question(Question {
            call_id: "question".into(),
            title: "Which?".into(),
            state: "asked".into(),
            fields_json: "[]".into(),
            ..Default::default()
        }),
    ]
    .into_iter()
    .enumerate()
    .map(|(i, kind)| SessionEvent { seq: i as u64 + 1, ts_ms: c6_core::now_ms(), kind: Some(kind) })
    .collect();
    c6_head::sessions::ingest(
        &head.state,
        head.state.assistant.head_id().unwrap(),
        SessionEventBatch { session_id: waiting.id.clone(), events: wait_events.clone(), ownership_epoch: 0 },
    )
    .await
    .unwrap();
    let caller = c6_head::realms::Caller::root();
    assert_eq!(c6_head::decisions::open_count(&head.state, &caller).await.unwrap(), 2);
    let external_id = c6_core::WorkerId(uuid::Uuid::now_v7());
    let mut external = idle.clone();
    external.id = "external-worker-session".into();
    external.worker_id = external_id.to_string();
    head.state.store.create_session(&external, &[], false).await.unwrap();
    head.state
        .store
        .ingest(
            external_id,
            &external.id,
            &[SessionEvent {
                seq: 1,
                ts_ms: c6_core::now_ms(),
                kind: Some(Kind::TurnStarted(TurnStarted { turn: 1, ..Default::default() })),
            }],
        )
        .await
        .unwrap()
        .unwrap();
    // Persist exactly the state a killed process leaves: an open turn
    // ending at a successful tool result, with no task in the new process.
    let seq = events.last().unwrap().seq;
    let abandoned = vec![
        SessionEvent {
            seq: seq + 1,
            ts_ms: c6_core::now_ms(),
            kind: Some(Kind::TurnStarted(TurnStarted { turn: 2, ..Default::default() })),
        },
        SessionEvent {
            seq: seq + 2,
            ts_ms: c6_core::now_ms(),
            kind: Some(Kind::ToolResult(ToolResult {
                call_id: "already-done".into(),
                tool: "c6_discover".into(),
                output: "success".into(),
                ..Default::default()
            })),
        },
    ];
    head.state.store.ingest(head.state.assistant.head_id().unwrap(), &s.id, &abandoned).await.unwrap().unwrap();
    assert_eq!(head.state.store.session(&s.id).await.unwrap().unwrap().status, "running");
    head.shutdown().await.unwrap();

    for _ in 0..2 {
        let head = start().await.unwrap();
        let row = head.state.store.session(&s.id).await.unwrap().unwrap();
        assert_eq!(row.status, "idle", "a dead assistant task is not still running");
        assert_eq!(row.end_reason, "worker_restarted");
        let recovered = head.state.store.events_after(&s.id, 0, i64::MAX).await.unwrap();
        assert_eq!(&recovered[events.len()..events.len() + 2], abandoned.as_slice(), "preserve the original evidence");
        assert_eq!(recovered.len(), events.len() + 3, "one recovery event, including across another restart");
        assert!(
            matches!(&recovered.last().unwrap().kind, Some(Kind::TurnEnded(t)) if t.turn == 2 && t.reason == TurnEndReason::WorkerRestarted as i32)
        );
        assert_eq!(mock.requests().len(), 1, "do not continue the model or replay tools automatically");
        assert_eq!(head.state.store.session(&idle.id).await.unwrap().unwrap().status, "idle");
        assert!(head.state.store.events_after(&idle.id, 0, i64::MAX).await.unwrap().is_empty());
        assert_eq!(
            head.state.store.session(&external.id).await.unwrap().unwrap().status,
            "running",
            "external workers survive head restarts"
        );
        assert_eq!(head.state.store.events_after(&external.id, 0, i64::MAX).await.unwrap().len(), 1);
        let row = head.state.store.session(&waiting.id).await.unwrap().unwrap();
        assert_eq!((row.status.as_str(), row.end_reason.as_str(), row.awaiting), ("idle", "worker_restarted", 0));
        let settled = head.state.store.events_after(&waiting.id, 0, i64::MAX).await.unwrap();
        assert_eq!(settled.len(), wait_events.len() + 3, "settle both waiters and the turn exactly once");
        assert!(settled.iter().any(|e| matches!(&e.kind, Some(Kind::Approval(a)) if a.call_id == "approve" && a.state == "expired")));
        assert!(settled.iter().any(|e| matches!(&e.kind, Some(Kind::Question(q)) if q.call_id == "question" && q.state == "cancelled")));
        assert_eq!(c6_head::decisions::open_count(&head.state, &caller).await.unwrap(), 0, "no orphan decision cards");
        head.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn assistant_reload_restores_usage_since_compaction() {
    for reported in [true, false] {
        let mock = MockLlm::start().await;
        let dir = tempfile::tempdir().unwrap();
        let start = || {
            c6_head::start(HeadConfig {
                data_dir: dir.path().to_owned(),
                bind: vec!["127.0.0.1".parse().unwrap()],
                ui_port: 0,
                worker_port: 0,
                auth: false,
                ..Default::default()
            })
        };
        let head = start().await.unwrap();
        let api = format!("http://127.0.0.1:{}/api/v1", head.ui_addrs[0].port());
        let http = reqwest::Client::new();
        let r = http
            .post(format!("{api}/connections"))
            .json(&json!({"name": "m", "base_url": mock.base_url(), "context_window": 200000}))
            .send()
            .await
            .unwrap();
        assert!(r.status().is_success());
        let r = http
            .put(format!("{api}/settings/assistant"))
            .json(&json!({"model": {"connection": "m", "model": "mock-1"}}))
            .send()
            .await
            .unwrap();
        assert!(r.status().is_success());
        mock.push(Reply::Text("ready".into()));
        let s: Session =
            http.post(format!("{api}/assistant")).json(&json!({"prompt": "start"})).send().await.unwrap().json().await.unwrap();
        let events = eventually("the assistant's first turn to end", async || {
            let events = head.state.store.events_after(&s.id, 0, i64::MAX).await.unwrap();
            events.iter().any(|e| matches!(e.kind, Some(c6_proto::session_event::Kind::TurnEnded(_)))).then_some(events)
        })
        .await;
        // A durable history whose raw estimate exceeds the window, with
        // optional usage after the compaction that replaced its predecessor.
        use c6_proto::{AssistantMessage, Compaction, ContentBlock, SessionEvent, Usage, content_block, session_event::Kind};
        let mut kinds = vec![
            Kind::Usage(Usage { input_tokens: 190_000, ..Default::default() }),
            Kind::Compaction(Compaction { summary: "earlier work".into(), ..Default::default() }),
            Kind::Assistant(AssistantMessage {
                blocks: vec![ContentBlock {
                    block: Some(content_block::Block::Text("large history ".repeat(65_000))),
                    ..Default::default()
                }],
                ..Default::default()
            }),
        ];
        if reported {
            kinds.push(Kind::Usage(Usage { input_tokens: 20_000, cache_read_tokens: 10_000, output_tokens: 100, ..Default::default() }));
        }
        let last = events.last().unwrap().seq;
        let added: Vec<_> = kinds
            .into_iter()
            .enumerate()
            .map(|(i, kind)| SessionEvent { seq: last + i as u64 + 1, ts_ms: c6_core::now_ms(), kind: Some(kind) })
            .collect();
        head.state.store.ingest(head.state.assistant.head_id().unwrap(), &s.id, &added).await.unwrap().unwrap();
        head.shutdown().await.unwrap();

        let head = start().await.unwrap();
        let api = format!("http://127.0.0.1:{}/api/v1", head.ui_addrs[0].port());
        if !reported {
            mock.push(Reply::Text("SUMMARY: continued work".into()));
        }
        mock.push(Reply::Text("continued".into()));
        mock.push(Reply::Text("unexpected additional request".into()));
        let r = http.post(format!("{api}/sessions/{}/messages", s.id)).json(&json!({"text": "continue"})).send().await.unwrap();
        assert!(r.status().is_success());
        let events = eventually("the reloaded assistant's turn to end", async || {
            let events = head.state.store.events_after(&s.id, 0, i64::MAX).await.unwrap();
            (events.iter().filter(|e| matches!(e.kind, Some(Kind::TurnEnded(_)))).count() == 2).then_some(events)
        })
        .await;
        assert_eq!(mock.requests().len(), if reported { 2 } else { 3 });
        let compactions: Vec<_> = events
            .iter()
            .filter_map(|e| match &e.kind {
                Some(Kind::Compaction(c)) => Some(c),
                _ => None,
            })
            .collect();
        assert_eq!(compactions.len(), if reported { 1 } else { 2 });
        if !reported {
            assert_eq!(compactions[1].tokens_before, 0, "usage before compaction must not carry over");
        }
        head.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn assistant_discovers_asks_acts_and_asks_first() {
    let mock = MockLlm::start().await;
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
    let conn: Connection = http
        .post(format!("{api}/connections"))
        .json(&json!({"name": "m", "base_url": mock.base_url()}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let old: Connection = http
        .post(format!("{api}/connections"))
        .json(&json!({"name": "old", "base_url": "http://127.0.0.1:9/v1"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    // The assistant's model.
    let put =
        http.put(format!("{api}/settings/assistant")).json(&json!({"model": {"connection": "m", "model": "mock-1"}})).send().await.unwrap();
    assert!(put.status().is_success());
    let bad =
        http.put(format!("{api}/settings/assistant")).json(&json!({"model": {"connection": "nope", "model": "x"}})).send().await.unwrap();
    assert_eq!(bad.status(), reqwest::StatusCode::BAD_REQUEST);

    // The head's own worker is not a worker you see or start sessions on.
    let workers: Vec<Value> = http.get(format!("{api}/workers")).send().await.unwrap().json().await.unwrap();
    assert!(workers.is_empty(), "{workers:?}");
    let head_id = head.state.assistant.head_id().unwrap();
    let r = http
        .post(format!("{api}/sessions"))
        .json(&json!({"worker_id": head_id.0, "cwd": "", "connection_id": conn.id, "model": "m", "prompt": "hi"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), reqwest::StatusCode::BAD_REQUEST);

    // "Create an enrollment token for a new worker": it finds the
    // operation, asks for the name, makes the token, and the token goes to
    // you, not to the model.
    mock.push(Reply::ToolCalls(vec![("c6_discover".into(), r#"{"query":"enrollment token for a new worker"}"#.into())]));
    mock.push(Reply::ToolCalls(vec![(
        "c6_ask".into(),
        r#"{"title":"New worker","fields":[{"name":"name","label":"Worker name","type":"text","required":true},{"name":"connection","type":"choice","choices_from":{"op":"connections.list"}}]}"#.into(),
    )]));
    mock.push(Reply::ToolCalls(vec![(
        "c6_call".into(),
        r#"{"op":"workers.enrollments.create","input":{"body":{"name":"build-1"}}}"#.into(),
    )]));
    mock.push(Reply::Text("Done: the token is in the card above. On the new machine run c6w enroll <token>.".into()));
    let s: Session = http
        .post(format!("{api}/assistant"))
        .json(&json!({"prompt": "create an enrollment token for a new worker", "context": "Workers"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(s.labels, vec!["assistant".to_owned()]);
    let mut live = head.state.hub.subscribe(&s.id);
    let events = |id: String| {
        let (http, api) = (http.clone(), api.clone());
        async move { http.get(format!("{api}/sessions/{id}/events?after=0")).send().await.unwrap().json::<Vec<Event>>().await.unwrap() }
    };
    // The form, with your connections as choices.
    let (call_id, fields) = eventually("a question", async || {
        events(s.id.clone()).await.into_iter().find_map(|e| match e.kind {
            EventKind::Question { call_id, fields, state, .. } if state == "asked" => Some((call_id, fields)),
            _ => None,
        })
    })
    .await;
    assert_eq!(fields[0].name, "name");
    assert_eq!(fields[1].r#type, "choice");
    let names: Vec<&str> = fields[1].choices.iter().map(|c| c.label.as_str()).collect();
    assert_eq!(names, vec!["m", "old"]);
    // The question is a decision too: answered there, the conversation goes on.
    let d = eventually("the question's decision", async || {
        let ds: Vec<c6_api::Decision> = http.get(format!("{api}/decisions")).send().await.ok()?.json().await.ok()?;
        ds.into_iter().find(|d| d.context["call_id"] == call_id)
    })
    .await;
    assert_eq!((d.kind.as_str(), d.waiting, d.form.len()), ("question", true, 2), "{d:?}");
    assert_eq!(d.form[1].choices, vec![conn.id.clone(), old.id.clone()]);
    let r = http
        .post(format!("{api}/decisions/{}/answer", d.id))
        .json(&json!({"values": {"name": "build-1", "connection": "not-a-connection"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), reqwest::StatusCode::BAD_REQUEST, "choices are checked");
    let r = http
        .post(format!("{api}/decisions/{}/answer", d.id))
        .json(&json!({"values": {"name": "build-1", "connection": conn.id}}))
        .send()
        .await
        .unwrap();
    assert!(r.status().is_success(), "{}", r.text().await.unwrap());
    // The secret card, live.
    let card = c6_testkit::within("a secret card", async {
        loop {
            if let Ok(StreamMsg::Secret { title, value, note, .. }) = live.recv().await {
                return (title, value, note);
            }
        }
    })
    .await;
    assert_eq!(card.0, "Enrollment token");
    assert!(card.1.starts_with("c6e1."), "{}", card.1);
    assert!(card.2.contains("c6w enroll"));
    let done = eventually("the turn's end", async || {
        let ev = events(s.id.clone()).await;
        ev.iter().any(|e| matches!(e.kind, EventKind::TurnEnded { .. })).then_some(ev)
    })
    .await;
    let log = serde_json::to_string(&done).unwrap();
    assert!(!log.contains(&card.1), "the token is not in the log");
    assert!(log.contains("[shown to the user]"));
    assert!(log.contains("\"name\":\"build-1\""), "the answer is logged");
    // The model saw the discovery result and the answer, not the token.
    let requests = mock.requests();
    let sent = serde_json::to_string(&requests).unwrap();
    assert!(!sent.contains(&card.1));
    assert!(requests[1].to_string().contains("workers.enrollments.create"), "discovery found it");
    assert!(requests[0].to_string().contains("The user is looking at: Workers"));

    // A destructive operation waits for your approval.
    mock.push(Reply::ToolCalls(vec![("c6_call".into(), format!(r#"{{"op":"connections.delete","input":{{"id":"{}"}}}}"#, old.id))]));
    mock.push(Reply::Text("Deleted the old connection.".into()));
    let r =
        http.post(format!("{api}/sessions/{}/messages", s.id)).json(&json!({"text": "delete the old connection"})).send().await.unwrap();
    assert!(r.status().is_success());
    let call_id = eventually("an approval request", async || {
        events(s.id.clone()).await.into_iter().find_map(|e| match e.kind {
            EventKind::Approval { call_id, state, tool, input, .. } if state == "requested" => {
                assert_eq!(tool, "c6_call");
                assert!(input.contains("connections.delete"));
                Some(call_id)
            }
            _ => None,
        })
    })
    .await;
    let still: Vec<Connection> = http.get(format!("{api}/connections")).send().await.unwrap().json().await.unwrap();
    assert_eq!(still.len(), 2, "nothing deleted before you approve");
    let r = http.post(format!("{api}/sessions/{}/approvals/{call_id}", s.id)).json(&json!({"allow": true})).send().await.unwrap();
    assert!(r.status().is_success());
    eventually("the connection deleted", async || {
        let c: Vec<Connection> = http.get(format!("{api}/connections")).send().await.ok()?.json().await.ok()?;
        (c.len() == 1).then_some(())
    })
    .await;

    // The catalog, for the CLI: destructive operations need confirming.
    let catalog: Value = http.get(format!("{api}/catalog")).send().await.unwrap().json().await.unwrap();
    assert!(catalog["operations"].as_array().unwrap().len() > 100);
    let r =
        http.post(format!("{api}/catalog/call")).json(&json!({"op": "connections.delete", "input": {"id": conn.id}})).send().await.unwrap();
    assert_eq!(r.status(), reqwest::StatusCode::CONFLICT);
    let r = http.post(format!("{api}/catalog/call")).json(&json!({"op": "connections.list"})).send().await.unwrap();
    let list: Value = r.json().await.unwrap();
    assert_eq!(list[0]["name"], "m");
}

/// An assistant opened in a realm works in that realm only (docs/os.md
/// §3.6): its operations reach that realm's data, administration is
/// refused, and its instructions say where it is.
#[tokio::test]
async fn assistant_in_a_realm_stays_there() {
    let mock = MockLlm::start().await;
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
    http.post(format!("{api}/connections")).json(&json!({"name": "m", "base_url": mock.base_url()})).send().await.unwrap();
    http.put(format!("{api}/settings/assistant")).json(&json!({"model": {"connection": "m", "model": "mock-1"}})).send().await.unwrap();
    http.post(format!("{api}/realms")).json(&json!({"id": "crm", "name": "CRM", "description": "relationships"})).send().await.unwrap();
    let schema = json!({"type": "object", "properties": {"name": {"type": "string"}}});
    http.post(format!("{api}/collections")).json(&json!({"name": "home_only", "schema": schema})).send().await.unwrap();

    mock.push(Reply::ToolCalls(vec![(
        "c6_call".into(),
        json!({"op": "collections.create", "input": {"body": {"name": "contacts", "schema": schema}}}).to_string(),
    )]));
    mock.push(Reply::ToolCalls(vec![("c6_call".into(), json!({"op": "collections.list", "input": {}}).to_string())]));
    mock.push(Reply::ToolCalls(vec![("c6_call".into(), json!({"op": "realms.create", "input": {"body": {"id": "sneaky"}}}).to_string())]));
    mock.push(Reply::Text("Done.".into()));
    let s: Session = http
        .post(format!("{api}/assistant"))
        .json(&json!({"prompt": "set up contacts", "realm": "crm"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(s.realm, "crm");
    // It runs in the head, not on a worker: the UI must not call it offline.
    assert!(s.on_head);
    let listed: Vec<Session> = http.get(format!("{api}/sessions")).send().await.unwrap().json().await.unwrap();
    assert!(listed.iter().any(|x| x.id == s.id && x.on_head), "the list says so too");
    let results = eventually("its three calls", async || {
        let es: Vec<Event> = http.get(format!("{api}/sessions/{}/events?after=0", s.id)).send().await.ok()?.json().await.ok()?;
        let outs: Vec<(String, bool)> = es
            .into_iter()
            .filter_map(|e| match e.kind {
                EventKind::ToolResult { output, is_error, .. } => Some((output, is_error)),
                _ => None,
            })
            .collect();
        (outs.len() == 3).then_some(outs)
    })
    .await;
    assert!(!results[0].1, "{results:?}");
    assert!(results[1].0.contains("contacts") && !results[1].0.contains("home_only"), "only crm's: {}", results[1].0);
    assert!(results[2].1 && results[2].0.contains("limited to realm crm"), "{results:?}");
    let crm: Value = http.get(format!("{api}/collections?realm=crm")).send().await.unwrap().json().await.unwrap();
    assert!(crm.to_string().contains("\"contacts\""));
    let realms: Value = http.get(format!("{api}/realms")).send().await.unwrap().json().await.unwrap();
    assert!(!realms.to_string().contains("sneaky"));
    // Its instructions name the realm.
    let first = mock.requests()[0]["messages"].to_string();
    assert!(first.contains("You work in one realm: crm (CRM: relationships)"), "{first}");
    // Commons is not a place to work in.
    let r = http.post(format!("{api}/assistant")).json(&json!({"prompt": "x", "realm": "commons"})).send().await.unwrap();
    assert_eq!(r.status(), reqwest::StatusCode::BAD_REQUEST);
    head.shutdown().await.unwrap();
}

/// The assistant in root starts a session in a realm only once you approve
/// it, seeing the realm and the first message (docs/assistant.md §Realms):
/// the session runs as that realm's, says it came from the console, and the
/// assistant gets its id. Denied, nothing starts; root and commons are no
/// place for one; a realm's assistant still starts them only in its own.
#[tokio::test]
async fn assistant_in_root_starts_sessions_in_a_realm_you_approve() {
    let mock = MockLlm::start().await;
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
    http.post(format!("{api}/connections")).json(&json!({"name": "m", "base_url": mock.base_url()})).send().await.unwrap();
    http.put(format!("{api}/settings/assistant")).json(&json!({"model": {"connection": "m", "model": "mock-1"}})).send().await.unwrap();
    http.post(format!("{api}/realms")).json(&json!({"id": "lab", "name": "Lab"})).send().await.unwrap();
    // A worker the head knows (no process: its sessions just wait for it).
    let worker = c6_core::WorkerId(uuid::Uuid::now_v7());
    let w = c6_head::store::NewWorker {
        id: worker,
        name: "thalassa",
        hostname: "thalassa",
        os: "linux",
        arch: "x86_64",
        version: "0",
        cert_serial: "thalassa",
    };
    head.state.store.insert_worker(&w, "", 0).await.unwrap();
    head.state.store.set_worker_role(worker, "worker").await.unwrap();
    let create = |realm: &str, prompt: &str| {
        let body = json!({"worker_id": worker.0, "cwd": "/srv/app", "realm": realm, "prompt": prompt, "labels": ["ops"]});
        ("c6_call".to_owned(), json!({"op": "sessions.create", "input": {"body": body}}).to_string())
    };
    let events = |id: String| {
        let (http, api) = (http.clone(), api.clone());
        async move { http.get(format!("{api}/sessions/{id}/events?after=0")).send().await.unwrap().json::<Vec<Event>>().await.unwrap() }
    };
    let on_thalassa = async || {
        let all: Vec<Session> = http.get(format!("{api}/sessions")).send().await.unwrap().json().await.unwrap();
        all.into_iter().filter(|s| s.worker_id == worker.0).collect::<Vec<_>>()
    };
    // The tool results once `turns` turns have ended.
    let results = |id: String, turns: usize| async move {
        eventually("the turn's end", async || {
            let es = events(id.clone()).await;
            let ended = es.iter().filter(|e| matches!(e.kind, EventKind::TurnEnded { .. })).count();
            (ended == turns).then(|| {
                es.into_iter()
                    .filter_map(|e| match e.kind {
                        EventKind::ToolResult { output, is_error, .. } => Some((output, is_error)),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            })
        })
        .await
    };
    let approvals = |es: &[Event]| -> Vec<(String, String, String)> {
        es.iter()
            .filter_map(|e| match &e.kind {
                EventKind::Approval { call_id, state, input, message, .. } if state == "requested" => {
                    Some((call_id.clone(), input.clone(), message.clone()))
                }
                _ => None,
            })
            .collect()
    };

    // Asked for work on a machine, it starts nothing until you approve.
    mock.push(Reply::ToolCalls(vec![create("lab", "Check the disk on thalassa")]));
    mock.push(Reply::Text("Started it in Lab.".into()));
    let s: Session = http
        .post(format!("{api}/assistant"))
        .json(&json!({"prompt": "check the disk on thalassa"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(s.realm, "root");
    let (call_id, input, message) = eventually("an approval request", async || approvals(&events(s.id.clone()).await).pop()).await;
    assert_eq!(input, "Check the disk on thalassa", "the first message, as it goes");
    assert!(
        message.contains("Start a session in Lab (lab) on thalassa, in /srv/app")
            && message.contains("labelled ops")
            && message.contains("started-by:console"),
        "{message}"
    );
    assert!(on_thalassa().await.is_empty(), "nothing starts before you approve");
    let d = eventually("the approval's decision", async || {
        let ds: Vec<c6_api::Decision> = http.get(format!("{api}/decisions")).send().await.ok()?.json().await.ok()?;
        ds.into_iter().find(|d| d.context["call_id"] == call_id)
    })
    .await;
    assert!(d.document.contains("Lab (lab)") && d.document.contains("Check the disk on thalassa"), "{}", d.document);
    // Approved: it runs in lab, says where it came from, and the assistant has its id.
    let r = http.post(format!("{api}/sessions/{}/approvals/{call_id}", s.id)).json(&json!({"allow": true})).send().await.unwrap();
    assert!(r.status().is_success());
    let out = results(s.id.clone(), 1).await;
    assert!(!out[0].1, "{out:?}");
    let made: Value = serde_json::from_str(&out[0].0).unwrap();
    let started = on_thalassa().await;
    assert_eq!(started.len(), 1);
    assert_eq!(made["id"], started[0].id.as_str(), "the assistant gets the session's id");
    assert_eq!(started[0].realm, "lab");
    assert!(started[0].labels.contains(&"started-by:console".to_owned()) && started[0].labels.contains(&"ops".to_owned()));

    // Denied: nothing starts, and the assistant is told.
    mock.push(Reply::ToolCalls(vec![create("lab", "Delete the old logs")]));
    mock.push(Reply::Text("Not started.".into()));
    http.post(format!("{api}/sessions/{}/messages", s.id)).json(&json!({"text": "and clean the logs"})).send().await.unwrap();
    let call_id =
        eventually("a second approval request", async || approvals(&events(s.id.clone()).await).into_iter().nth(1).map(|a| a.0)).await;
    let r = http.post(format!("{api}/sessions/{}/approvals/{call_id}", s.id)).json(&json!({"allow": false})).send().await.unwrap();
    assert!(r.status().is_success());
    let out = results(s.id.clone(), 2).await;
    assert!(out[1].1 && out[1].0.contains("did not approve"), "{out:?}");
    assert_eq!(on_thalassa().await.len(), 1);

    // Root and commons are no place for a session, nor is no realm: refused
    // without asking.
    mock.push(Reply::ToolCalls(vec![create("root", "x"), create("commons", "x"), create("", "x")]));
    mock.push(Reply::Text("Cannot.".into()));
    http.post(format!("{api}/sessions/{}/messages", s.id)).json(&json!({"text": "run it here"})).send().await.unwrap();
    let out = results(s.id.clone(), 3).await;
    assert_eq!(out.len(), 5, "{out:?}");
    assert!(out[2].1 && out[2].0.contains("sessions do not run in root"), "{out:?}");
    assert!(out[3].1 && out[3].0.contains("sessions do not run in commons"), "{out:?}");
    assert!(out[4].1 && out[4].0.contains("name the realm"), "{out:?}");
    assert_eq!(approvals(&events(s.id.clone()).await).len(), 2, "no approval asked for those");
    assert_eq!(on_thalassa().await.len(), 1);

    // A realm's assistant starts sessions in its own realm only, as before.
    mock.push(Reply::ToolCalls(vec![create("home", "x"), create("lab", "Tidy up")]));
    mock.push(Reply::Text("Done.".into()));
    let s: Session = http
        .post(format!("{api}/assistant"))
        .json(&json!({"prompt": "tidy up", "realm": "lab"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let out = results(s.id.clone(), 1).await;
    assert!(out[0].1 && out[0].0.contains("limited to realm lab"), "{out:?}");
    assert!(!out[1].1, "{out:?}");
    assert!(approvals(&events(s.id.clone()).await).is_empty());
    let started = on_thalassa().await;
    assert_eq!(started.len(), 2);
    assert!(started.iter().all(|x| x.realm == "lab"));
    let made: Value = serde_json::from_str(&out[1].0).unwrap();
    let own = started.iter().find(|x| made["id"] == x.id.as_str()).unwrap();
    assert!(!own.labels.contains(&"started-by:console".to_owned()), "{:?}", own.labels);
    head.shutdown().await.unwrap();
}

/// Whatever else the assistant in root puts in a realm (a message to a
/// session there, a template's run, a trigger) waits for your approval too,
/// showing the realm and exactly what goes there (docs/assistant.md
/// §Realms): approved, it goes as that realm's and says it came from the
/// console; denied, nothing goes. A realm's own assistant does the same in
/// its realm without asking, as before.
#[tokio::test]
async fn assistant_in_root_puts_things_in_a_realm_only_as_you_approve() {
    use prost::Message as _;
    let mock = MockLlm::start().await;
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
    let conn: Connection = http
        .post(format!("{api}/connections"))
        .json(&json!({"name": "m", "base_url": mock.base_url()}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    http.put(format!("{api}/settings/assistant")).json(&json!({"model": {"connection": "m", "model": "mock-1"}})).send().await.unwrap();
    http.post(format!("{api}/realms")).json(&json!({"id": "lab", "name": "Lab"})).send().await.unwrap();
    // A worker the head knows (no process: what goes to it waits in its queue).
    let worker = c6_core::WorkerId(uuid::Uuid::now_v7());
    let w = c6_head::store::NewWorker {
        id: worker,
        name: "thalassa",
        hostname: "thalassa",
        os: "linux",
        arch: "x86_64",
        version: "0",
        cert_serial: "thalassa",
    };
    head.state.store.insert_worker(&w, "", 0).await.unwrap();
    head.state.store.set_worker_role(worker, "worker").await.unwrap();
    // A session in lab, and a template of lab's.
    let audit: Session = http
        .post(format!("{api}/sessions"))
        .json(&json!({"worker_id": worker.0, "cwd": "/srv/app", "realm": "lab", "title": "Disk audit", "prompt": "Audit the disks",
                      "connection_id": conn.id, "model": "mock-1"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let put = http
        .put(format!("{api}/settings/templates?realm=lab"))
        .json(&json!([{"name": "disk", "workers": ["thalassa"], "cwd": "/srv", "connection": "m", "model": "mock-1",
                      "prompt": "Check the disk under {{input}}"}]))
        .send()
        .await
        .unwrap();
    assert!(put.status().is_success());

    let call = |op: &str, input: Value| ("c6_call".to_owned(), json!({"op": op, "input": input}).to_string());
    let send = |text: &str| call("sessions.send", json!({"id": audit.id, "body": {"text": text}}));
    let run = |input: &str| call("templates.run", json!({"name": "disk", "body": {"realm": "lab", "input": input}}));
    let events = |id: String| {
        let (http, api) = (http.clone(), api.clone());
        async move { http.get(format!("{api}/sessions/{id}/events?after=0")).send().await.unwrap().json::<Vec<Event>>().await.unwrap() }
    };
    let on_thalassa = async || {
        let all: Vec<Session> = http.get(format!("{api}/sessions")).send().await.unwrap().json().await.unwrap();
        all.into_iter().filter(|s| s.worker_id == worker.0).collect::<Vec<_>>()
    };
    // The messages waiting for the audit's agent (its worker is away).
    let messages = async || -> Vec<c6_proto::UserInput> {
        let rows = head.state.store.queued_inputs(&audit.id).await.unwrap();
        rows.into_iter()
            .filter_map(|row| match c6_proto::SessionCommand::decode(row.data.as_slice()).ok()?.kind? {
                c6_proto::session_command::Kind::Input(i) => Some(i),
                _ => None,
            })
            .collect()
    };
    let triggers = async || -> Vec<Value> { http.get(format!("{api}/triggers?realm=lab")).send().await.unwrap().json().await.unwrap() };
    // The tool results once `turns` turns have ended.
    let results = |id: String, turns: usize| async move {
        eventually("the turn's end", async || {
            let es = events(id.clone()).await;
            let ended = es.iter().filter(|e| matches!(e.kind, EventKind::TurnEnded { .. })).count();
            (ended == turns).then(|| {
                es.into_iter()
                    .filter_map(|e| match e.kind {
                        EventKind::ToolResult { output, is_error, .. } => Some((output, is_error)),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            })
        })
        .await
    };
    // The `n`th approval asked for: (call id, what it shows, what it says).
    let approval = |id: String, n: usize| async move {
        eventually("an approval request", async || {
            events(id.clone())
                .await
                .into_iter()
                .filter_map(|e| match e.kind {
                    EventKind::Approval { call_id, state, input, message, .. } if state == "requested" => Some((call_id, input, message)),
                    _ => None,
                })
                .nth(n)
        })
        .await
    };
    let answer = |id: String, call_id: String, allow: bool| {
        let (http, api) = (http.clone(), api.clone());
        async move {
            let r = http.post(format!("{api}/sessions/{id}/approvals/{call_id}")).json(&json!({"allow": allow})).send().await.unwrap();
            assert!(r.status().is_success());
        }
    };

    // A message to a session in lab: nothing goes until you approve it, then
    // it goes word for word, as a message from the console.
    mock.push(Reply::ToolCalls(vec![send("Is the audit done? Root says thalassa is due for a reboot.")]));
    mock.push(Reply::Text("Asked.".into()));
    let s: Session = http
        .post(format!("{api}/assistant"))
        .json(&json!({"prompt": "ask the disk audit how it is going"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(s.realm, "root");
    let (call_id, input, message) = approval(s.id.clone(), 0).await;
    assert_eq!(input, "Is the audit done? Root says thalassa is due for a reboot.", "the message, as it goes");
    assert!(message.contains("the session “Disk audit” in Lab (lab)") && message.contains("Ask in the console"), "{message}");
    let before = messages().await;
    assert!(before.iter().all(|m| !m.text.contains("reboot")), "nothing goes before you approve: {before:?}");
    answer(s.id.clone(), call_id, true).await;
    let out = results(s.id.clone(), 1).await;
    assert!(!out[0].1, "{out:?}");
    let sent: Vec<_> = messages().await.into_iter().filter(|m| m.text.contains("reboot")).collect();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].text, "Is the audit done? Root says thalassa is due for a reboot.");
    assert_eq!(sent[0].from_session_id, s.id, "from the console's conversation");
    assert_eq!(sent[0].from_title, "Ask in the console");

    // Denied, neither another message nor a template's run goes.
    mock.push(Reply::ToolCalls(vec![send("Delete the old logs too."), run("/var/log")]));
    mock.push(Reply::Text("Not done.".into()));
    http.post(format!("{api}/sessions/{}/messages", s.id)).json(&json!({"text": "and clean up"})).send().await.unwrap();
    let (call_id, input, _) = approval(s.id.clone(), 1).await;
    assert_eq!(input, "Delete the old logs too.");
    answer(s.id.clone(), call_id, false).await;
    let (call_id, input, message) = approval(s.id.clone(), 2).await;
    assert_eq!(input, "/var/log", "the template's input, as it goes");
    assert!(message.contains("Start the template “disk” in Lab (lab)") && message.contains("started-by:console"), "{message}");
    answer(s.id.clone(), call_id, false).await;
    let out = results(s.id.clone(), 2).await;
    assert!(out[1].1 && out[1].0.contains("did not approve"), "{out:?}");
    assert!(out[2].1 && out[2].0.contains("did not approve"), "{out:?}");
    assert!(messages().await.iter().all(|m| !m.text.contains("logs")));
    assert_eq!(on_thalassa().await.len(), 1, "no template's session started");

    // Approved, the template's session starts in lab saying it came from the
    // console, and a trigger is made in lab, with its input shown in full.
    let nightly = json!({"name": "nightly disk", "template": "disk", "trigger": "schedule", "cron": "0 3 * * *", "input": "/srv"});
    mock.push(Reply::ToolCalls(vec![run("/srv"), call("triggers.create", json!({"realm": "lab", "body": nightly}))]));
    mock.push(Reply::Text("Done.".into()));
    http.post(format!("{api}/sessions/{}/messages", s.id)).json(&json!({"text": "check /srv now and every night"})).send().await.unwrap();
    let (call_id, input, _) = approval(s.id.clone(), 3).await;
    assert_eq!(input, "/srv");
    assert_eq!(on_thalassa().await.len(), 1, "nothing starts before you approve");
    answer(s.id.clone(), call_id, true).await;
    let (call_id, input, message) = approval(s.id.clone(), 4).await;
    assert!(input.starts_with("triggers.create {") && input.contains("nightly disk") && input.contains("0 3 * * *"), "{input}");
    assert!(message.contains("triggers.create in Lab (lab)") && message.contains("written by the console"), "{message}");
    assert!(triggers().await.is_empty(), "no trigger before you approve");
    answer(s.id.clone(), call_id, true).await;
    let out = results(s.id.clone(), 3).await;
    assert!(!out[3].1 && !out[4].1, "{out:?}");
    let started: Vec<Session> = on_thalassa().await.into_iter().filter(|x| x.id != audit.id).collect();
    assert_eq!(started.len(), 1, "{started:?}");
    assert_eq!(started[0].realm, "lab");
    assert!(started[0].labels.contains(&"started-by:console".to_owned()), "{:?}", started[0].labels);
    let made = triggers().await;
    assert!(made.len() == 1 && made[0]["name"] == "nightly disk", "{made:?}");

    // A realm's assistant messages its realm's sessions and runs its
    // templates without asking, as itself, as before.
    mock.push(Reply::ToolCalls(vec![
        send("How far along are you?"),
        call("templates.run", json!({"name": "disk", "body": {"input": "/tmp"}})),
    ]));
    mock.push(Reply::Text("Asked and started.".into()));
    let own: Session = http
        .post(format!("{api}/assistant"))
        .json(&json!({"prompt": "check on the audit", "realm": "lab"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let out = results(own.id.clone(), 1).await;
    assert!(!out[0].1 && !out[1].1, "{out:?}");
    assert!(events(own.id.clone()).await.iter().all(|e| !matches!(e.kind, EventKind::Approval { .. })), "no approval asked");
    let plain: Vec<_> = messages().await.into_iter().filter(|m| m.text == "How far along are you?").collect();
    assert!(plain.len() == 1 && plain[0].from_session_id.is_empty(), "{plain:?}");
    let theirs: Vec<Session> = on_thalassa().await.into_iter().filter(|x| x.id != audit.id && x.id != started[0].id).collect();
    assert_eq!(theirs.len(), 1, "{theirs:?}");
    assert!(theirs[0].realm == "lab" && !theirs[0].labels.contains(&"started-by:console".to_owned()), "{:?}", theirs[0]);
    head.shutdown().await.unwrap();
}

/// Approvals are yours: the assistant never allows or denies a tool call, a
/// workflow step or an approve decision, in any realm, and says to answer it
/// in its card (docs/assistant.md §Realms).
#[tokio::test]
async fn assistant_never_answers_an_approval_for_you() {
    let mock = MockLlm::start().await;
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
    http.post(format!("{api}/connections")).json(&json!({"name": "m", "base_url": mock.base_url()})).send().await.unwrap();
    http.put(format!("{api}/settings/assistant")).json(&json!({"model": {"connection": "m", "model": "mock-1"}})).send().await.unwrap();
    // An approve decision waiting on you.
    let d: Value = http
        .post(format!("{api}/decisions"))
        .json(&json!({"kind": "approve", "title": "Allow Bash?", "options": [{"label": "Allow"}, {"label": "Deny"}]}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = d["id"].as_i64().expect("a decision id");

    mock.push(Reply::ToolCalls(vec![(
        "c6_call".into(),
        json!({"op": "sessions.approvals.decide", "input": {"id": "some-session", "call_id": "c1", "body": {"allow": true}}}).to_string(),
    )]));
    mock.push(Reply::ToolCalls(vec![(
        "c6_call".into(),
        json!({"op": "decisions.answer", "input": {"id": id, "body": {"option": "Allow"}}}).to_string(),
    )]));
    mock.push(Reply::Text("Done.".into()));
    let s: Session =
        http.post(format!("{api}/assistant")).json(&json!({"prompt": "approve it"})).send().await.unwrap().json().await.unwrap();
    let results = eventually("its two calls", async || {
        let es: Vec<Event> = http.get(format!("{api}/sessions/{}/events?after=0", s.id)).send().await.ok()?.json().await.ok()?;
        let outs: Vec<(String, bool)> = es
            .into_iter()
            .filter_map(|e| match e.kind {
                EventKind::ToolResult { output, is_error, .. } => Some((output, is_error)),
                _ => None,
            })
            .collect();
        (outs.len() == 2).then_some(outs)
    })
    .await;
    for (out, err) in &results {
        assert!(*err && out.contains("approvals are the user's to answer"), "{results:?}");
    }
    // The decision still waits on you.
    let after: Value = http.get(format!("{api}/decisions/{id}")).send().await.unwrap().json().await.unwrap();
    assert_ne!(after["state"], "answered", "{after}");
    head.shutdown().await.unwrap();
}
