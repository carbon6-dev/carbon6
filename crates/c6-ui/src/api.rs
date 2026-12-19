//! HTTP and WebSocket access to the head.

use std::time::Duration;

use c6_api::work::{WorkItem, WorkProposal, WorkRef};
use c6_api::{
    Connection, CreateConnection, CreateEnrollment, CreateSession, Enrollment, LiveEvent, QueuedInput, SendMessage, Session, SessionDetail,
    StreamMsg, Worker,
};
use futures::StreamExt;
use futures::future::{AbortHandle, LocalBoxFuture, abortable};
use gloo_net::http::{RequestBuilder, Response};
use gloo_net::websocket::Message;
use gloo_net::websocket::futures::WebSocket;
use leptos::prelude::*;
use leptos::task::spawn_local;
use serde::Serialize;
use serde::de::DeserializeOwned;

/// Fleet and session lists kept current over `WS /api/v1/live`.
#[derive(Clone, Copy)]
pub struct LiveFeed {
    pub workers: ReadSignal<Vec<Worker>>,
    pub sessions: ReadSignal<Vec<Session>>,
    /// A session snapshot has arrived on the current connection.
    pub(crate) sessions_loaded: ReadSignal<bool>,
    /// Metadata for open workspace sessions, including those absent from
    /// the non-archived live list. Never added to that list or the rail.
    pub(crate) resolved_sessions: RwSignal<std::collections::HashMap<String, Session>>,
    pub connected: ReadSignal<bool>,
    /// The latest change to a document (docs/docs.md §6).
    pub doc: ReadSignal<Option<c6_api::docs::DocChange>>,
    /// Every mark given to an aspect's value (docs/marks.md).
    pub marks: ReadSignal<c6_api::marks::Marks>,
    /// Bumped when what needs you may have changed (read it again).
    pub attention: ReadSignal<u32>,
}

// Reconnection is an invalidation source for session resources. An ordinary
// live frame must not look like another reconnect (same-value sets notify).
fn connection_state(connected: ReadSignal<bool>, set_connected: WriteSignal<bool>, next: bool) {
    if connected.get_untracked() != next {
        set_connected.set(next);
    }
}

impl LiveFeed {
    pub fn connect() -> Self {
        let (workers, set_workers) = signal(Vec::new());
        let (sessions, set_sessions) = signal(Vec::new());
        let (sessions_loaded, set_sessions_loaded) = signal(false);
        let (connected, set_connected) = signal(false);
        let (doc, set_doc) = signal(None);
        let (marks, set_marks) = signal(c6_api::marks::Marks::new());
        let (attention, set_attention) = signal(0u32);
        spawn_local(async move {
            let mut backoff = 500;
            loop {
                if let Ok(ws) = WebSocket::open(&ws_url("/api/v1/live")) {
                    let (_tx, mut rx) = ws.split();
                    while let Some(Ok(msg)) = rx.next().await {
                        let Message::Text(text) = msg else { continue };
                        match serde_json::from_str::<LiveEvent>(&text) {
                            Ok(ev) => {
                                connection_state(connected, set_connected, true);
                                backoff = 500;
                                match ev {
                                    LiveEvent::Workers { workers } => set_workers.set(workers),
                                    LiveEvent::Sessions { sessions } => {
                                        set_sessions.set(sessions.into_iter().filter(Session::is_user_session).collect());
                                        if !sessions_loaded.get_untracked() {
                                            set_sessions_loaded.set(true);
                                        }
                                    }
                                    LiveEvent::Doc { change } => set_doc.set(Some(change)),
                                    LiveEvent::Attention => set_attention.update(|n| *n = n.wrapping_add(1)),
                                    // Sent with every snapshot: only a change wakes what wears them.
                                    LiveEvent::Marks { marks: given } => {
                                        if marks.with_untracked(|m| *m != given) {
                                            set_marks.set(given)
                                        }
                                    }
                                }
                            }
                            Err(e) => leptos::logging::warn!("bad live event: {e}"),
                        }
                    }
                }
                connection_state(connected, set_connected, false);
                if sessions_loaded.get_untracked() {
                    set_sessions_loaded.set(false);
                }
                gloo_timers::future::sleep(Duration::from_millis(backoff)).await;
                backoff = (backoff * 2).min(10_000);
            }
        });
        Self { workers, sessions, sessions_loaded, resolved_sessions: RwSignal::new(Default::default()), connected, doc, marks, attention }
    }

    /// The live row wins when present; otherwise an open tile's by-id row.
    pub fn session(&self, id: &str) -> Option<Session> {
        self.sessions.with(|ss| ss.iter().find(|s| s.id == id).cloned()).or_else(|| self.resolved_sessions.with(|ss| ss.get(id).cloned()))
    }

    pub(crate) fn remember_session(&self, session: Session) {
        let _ = self.resolved_sessions.try_update(|ss| {
            ss.insert(session.id.clone(), session);
        });
    }

    pub fn worker_name(&self, id: &str) -> String {
        self.workers.with(|ws| ws.iter().find(|w| w.id.to_string() == id).map(|w| w.name.clone()).unwrap_or_else(|| "unknown".into()))
    }

    /// Where a session runs: its worker's name, or "head" for the sessions
    /// the head runs itself (the assistant, Ask), which have no worker.
    pub fn session_worker(&self, s: &c6_api::Session) -> String {
        if s.on_head { HEAD.into() } else { self.worker_name(&s.worker_id.to_string()) }
    }
}

/// Where a session the head runs itself is, in place of a worker's name.
pub const HEAD: &str = "head";
/// Its hover: what running in the head means.
pub const HEAD_TITLE: &str = "Runs in carbon6's head, not on a worker: carbon6's own tools only, no shell or files";

pub fn live() -> LiveFeed {
    expect_context::<LiveFeed>()
}

/// Streams a session's events and live deltas, resuming from the last seen
/// seq after reconnects. Returns a handle that stops it.
/// `query`: where to (re)start, as the stream's query (`after=…`).
/// `on_disconnect`: the connection closed or failed to open; retry follows.
pub fn stream_session(
    session_id: String,
    on_msg: impl Fn(StreamMsg) + 'static,
    query: impl Fn() -> String + 'static,
    on_disconnect: impl Fn() + 'static,
) -> AbortHandle {
    let (fut, handle) = abortable(async move {
        let mut backoff = 500;
        loop {
            let url = ws_url(&format!("/api/v1/sessions/{session_id}/stream?{}", query()));
            if let Ok(ws) = WebSocket::open(&url) {
                let (_tx, mut rx) = ws.split();
                while let Some(Ok(msg)) = rx.next().await {
                    let Message::Text(text) = msg else { continue };
                    match serde_json::from_str::<StreamMsg>(&text) {
                        Ok(m) => {
                            backoff = 500;
                            on_msg(m);
                        }
                        Err(e) => leptos::logging::warn!("bad stream message: {e}"),
                    }
                }
            }
            on_disconnect();
            gloo_timers::future::sleep(Duration::from_millis(backoff)).await;
            backoff = (backoff * 2).min(10_000);
        }
    });
    spawn_local(async move {
        let _ = fut.await;
    });
    handle
}

pub fn ws_url(path: &str) -> String {
    let loc = window().location();
    let scheme = if loc.protocol().as_deref() == Ok("https:") { "wss" } else { "ws" };
    format!("{scheme}://{}{}", loc.host().unwrap_or_default(), url(path))
}

/// An API address for what can't send headers (WebSockets, images,
/// downloads): it says where this page is in the query.
pub fn url(path: &str) -> String {
    match crate::place::header() {
        Some(p) => format!("{path}{}c6_realm={}", if path.contains('?') { '&' } else { '?' }, enc(&p)),
        None => path.to_owned(),
    }
}

/// Requests that say where this page is (`X-C6-Realm`, docs/realms-ux.md
/// §3): the head keeps them there.
pub(crate) struct Request;

impl Request {
    pub(crate) fn get(url: &str) -> RequestBuilder {
        placed(gloo_net::http::Request::get(url))
    }
    pub(crate) fn post(url: &str) -> RequestBuilder {
        placed(gloo_net::http::Request::post(url))
    }
    pub(crate) fn put(url: &str) -> RequestBuilder {
        placed(gloo_net::http::Request::put(url))
    }
    pub(crate) fn patch(url: &str) -> RequestBuilder {
        placed(gloo_net::http::Request::patch(url))
    }
    pub(crate) fn delete(url: &str) -> RequestBuilder {
        placed(gloo_net::http::Request::delete(url))
    }
}

fn placed(r: RequestBuilder) -> RequestBuilder {
    match crate::place::header() {
        Some(p) => r.header("X-C6-Realm", &p),
        None => r,
    }
}

/// The realm a session is in (for links from before realms had pages).
pub async fn locate_session(id: &str) -> Result<String, String> {
    let v: serde_json::Value = get_json(format!("/api/v1/locate/sessions/{}", enc(id))).await?;
    v["realm"].as_str().map(str::to_owned).ok_or_else(|| "no realm".into())
}

/// What waits on you in each realm (for the switcher).
pub fn elsewhere() -> LocalBoxFuture<'static, Result<Vec<c6_api::RealmWaiting>, String>> {
    get_json("/api/v1/elsewhere")
}

/// What needs you here, and how many wait in each other realm.
pub fn attention() -> LocalBoxFuture<'static, Result<c6_api::Attention, String>> {
    get_json("/api/v1/attention")
}

pub fn machines() -> LocalBoxFuture<'static, Result<Vec<c6_api::machines::Machine>, String>> {
    get_json(format!("/api/v1/machines{}", in_realm('?')))
}

pub fn machine_samples(
    id: String,
    from_ms: i64,
    to_ms: i64,
) -> LocalBoxFuture<'static, Result<Vec<c6_api::machines::MachineSample>, String>> {
    get_json(format!("/api/v1/machines/{}/samples?from_ms={from_ms}&to_ms={to_ms}&limit=400{}", enc(&id), in_realm('&')))
}

pub async fn machine_disk_scan(id: String) -> Result<c6_api::machines::MachineDiskScan, String> {
    let url = format!("/api/v1/machines/{}/disk_scan{}", enc(&id), in_realm('?'));
    send_json(Request::post(&url), &serde_json::json!({})).await
}

/// You've seen these worth-a-look items (none: all of them).
pub async fn attention_seen(keys: Vec<String>) -> Result<(), String> {
    let body = c6_api::AttentionSeen { keys };
    empty(Request::post("/api/v1/attention/seen").json(&body).map_err(|e| e.to_string())?.send().await).await
}

thread_local! {
    /// Set when the head answers 401: the session ended (expired, revoked,
    /// signed out elsewhere). The app then shows the sign-in page.
    static SIGNED_OUT: RwSignal<bool> = RwSignal::new(false);
}

pub fn signed_out() -> RwSignal<bool> {
    SIGNED_OUT.with(|s| *s)
}

thread_local! {
    /// The realm you are looking at ("": every realm), remembered in this
    /// browser (docs/os.md §3). It has an owner of its own, so it lives as
    /// long as the page, whichever component asks for it first.
    static REALM: (Owner, RwSignal<String>) = {
        let owner = Owner::new_root(None);
        // This page's realm; the console's is root (Settings there edits
        // the defaults every realm inherits).
        let signal = owner.with(|| RwSignal::new(crate::place::realm().unwrap_or_else(|| "root".into())));
        (owner, signal)
    };
}

/// The realm you are looking at ("": every realm).
pub fn realm() -> RwSignal<String> {
    REALM.with(|r| r.1)
}

thread_local! {
    /// Bumped when realms are made, renamed or removed (here, or by an app
    /// you approve), so every list of them reloads.
    static REALMS_CHANGED: (Owner, RwSignal<u32>) = {
        let owner = Owner::new_root(None);
        let signal = owner.with(|| RwSignal::new(0));
        (owner, signal)
    };
}

pub fn realms_changed() -> RwSignal<u32> {
    REALMS_CHANGED.with(|r| r.1)
}

fn bump_realms() {
    realms_changed().update(|n| *n += 1);
}

/// `?realm=…` for the realm you are looking at, or "".
fn in_realm(sep: char) -> String {
    let r = realm().get_untracked();
    if r.is_empty() { String::new() } else { format!("{sep}realm={}", enc(&r)) }
}

/// Importing sessions from Claude Code and Codex (docs/imports.md).
pub fn session_imports() -> LocalBoxFuture<'static, Result<c6_api::SessionImports, String>> {
    get_json("/api/v1/settings/session_imports")
}

pub fn codex_limits() -> LocalBoxFuture<'static, Result<c6_api::CodexLimitsSettings, String>> {
    get_json("/api/v1/settings/codex_limits")
}

pub async fn set_codex_limits(s: c6_api::CodexLimitsSettings) -> Result<(), String> {
    empty(Request::put("/api/v1/settings/codex_limits").json(&s).map_err(|e| e.to_string())?.send().await).await
}

pub async fn set_session_imports(s: c6_api::SessionImports) -> Result<(), String> {
    empty(Request::put("/api/v1/settings/session_imports").json(&s).map_err(|e| e.to_string())?.send().await).await
}

/// What was imported: sessions by source and realm.
pub fn imports() -> LocalBoxFuture<'static, Result<serde_json::Value, String>> {
    get_json("/api/v1/imports")
}

/// The realms (it reloads when they change: track `realms_changed`).
pub fn realms() -> LocalBoxFuture<'static, Result<Vec<c6_api::Realm>, String>> {
    get_json("/api/v1/realms")
}

pub async fn create_realm(r: c6_api::RealmIn) -> Result<c6_api::Realm, String> {
    let made = send_json(Request::post("/api/v1/realms"), &r).await;
    bump_realms();
    made
}

pub async fn update_realm(id: String, r: c6_api::RealmIn) -> Result<c6_api::Realm, String> {
    let done = send_json(Request::patch(&format!("/api/v1/realms/{}", enc(&id))), &r).await;
    bump_realms();
    done
}

pub async fn delete_realm(id: String) -> Result<(), String> {
    let done = empty(Request::delete(&format!("/api/v1/realms/{}", enc(&id))).send().await).await;
    bump_realms();
    done
}

// --- The realm explorer (docs/explorer.md) -----------------------------------

pub fn explorer_map() -> LocalBoxFuture<'static, Result<serde_json::Value, String>> {
    get_json("/api/v1/explorer/map")
}

/// A settings list as a realm uses it: each entry with where it comes from
/// (`root`, `realm`, `app:<name>`).
pub fn effective_list(realm: String, key: String) -> LocalBoxFuture<'static, Result<Vec<serde_json::Value>, String>> {
    get_json(format!("/api/v1/realms/{}/effective/{}", enc(&realm), enc(&key)))
}

/// Whether this realm sets a per-realm setting itself (else root's applies).
pub async fn own_setting(name: &'static str) -> Result<bool, String> {
    let v: serde_json::Value = get_json(format!("/api/v1/settings/own/{name}")).await?;
    Ok(v["own"] == true)
}

/// This realm goes back to following root's value.
pub async fn drop_own_setting(name: &'static str) -> Result<(), String> {
    empty(Request::delete(&format!("/api/v1/settings/own/{name}")).send().await).await
}

pub fn realm_summary(realm: String) -> LocalBoxFuture<'static, Result<c6_api::RealmSummary, String>> {
    get_json(format!("/api/v1/realms/{}/summary", enc(&realm)))
}

pub fn realm_activity(realm: String, since: i64) -> LocalBoxFuture<'static, Result<Vec<c6_api::ExRef>, String>> {
    get_json(format!("/api/v1/realms/{}/activity?since={since}&limit=60", enc(&realm)))
}

pub fn realm_list(realm: String, section: String, q: String) -> LocalBoxFuture<'static, Result<Vec<c6_api::ExRef>, String>> {
    get_json(format!("/api/v1/realms/{}/list?section={}&q={}", enc(&realm), enc(&section), enc(&q)))
}

pub fn realm_search(realm: String, q: String) -> LocalBoxFuture<'static, Result<Vec<c6_api::ExGroup>, String>> {
    get_json(format!("/api/v1/realms/{}/search?q={}", enc(&realm), enc(&q)))
}

pub fn realm_neighborhood(realm: String, kind: String, id: String) -> LocalBoxFuture<'static, Result<serde_json::Value, String>> {
    get_json(format!("/api/v1/realms/{}/neighborhood?kind={}&id={}", enc(&realm), enc(&kind), enc(&id)))
}

pub fn realm_object(realm: String, kind: String, id: String) -> LocalBoxFuture<'static, Result<c6_api::ExObject, String>> {
    get_json(format!("/api/v1/realms/{}/object?kind={}&id={}", enc(&realm), enc(&kind), enc(&id)))
}

pub fn packages() -> LocalBoxFuture<'static, Result<Vec<c6_api::PackageInfo>, String>> {
    get_json("/api/v1/packages")
}

pub async fn add_package(p: c6_api::PackageIn) -> Result<c6_api::PackageInfo, String> {
    send_json(Request::post("/api/v1/packages"), &p).await
}

pub fn installs() -> LocalBoxFuture<'static, Result<Vec<c6_api::Install>, String>> {
    get_json("/api/v1/installs")
}

pub async fn install_package(i: c6_api::InstallIn) -> Result<c6_api::Install, String> {
    send_json(Request::post("/api/v1/installs"), &i).await
}

pub async fn upgrade_install(id: i64) -> Result<c6_api::Install, String> {
    send_json(Request::post(&format!("/api/v1/installs/{id}/upgrade")), &serde_json::json!({})).await
}

pub async fn remove_install(id: i64) -> Result<c6_api::Install, String> {
    json(Request::delete(&format!("/api/v1/installs/{id}")).send().await).await
}

/// Where a realm's package downloads from.
/// An app instance's package (`fork`: as a new package of that name, to
/// change and install), with its data or not.
pub fn export_url(realm: &str, instance: &str, fork: &str, data: bool) -> String {
    format!(
        "/api/v1/apps/export?realm={}&instance={}{}{}",
        enc(realm),
        enc(instance),
        if fork.is_empty() { String::new() } else { format!("&fork={}", enc(fork)) },
        if data { "&data=true" } else { "" }
    )
}

/// The accounts connected for an app's OAuth providers.
pub fn app_accounts(realm: &str, instance: &str) -> LocalBoxFuture<'static, Result<Vec<c6_api::OAuthAccount>, String>> {
    get_json(format!("/api/v1/apps/{}/{}/accounts", enc(realm), enc(instance)))
}

/// Starts connecting an account: where to send you.
pub async fn connect_account(realm: &str, instance: &str, provider: &str) -> Result<String, String> {
    let v: serde_json::Value = send_json(
        Request::post(&format!("/api/v1/apps/{}/{}/providers/{}/connect", enc(realm), enc(instance), enc(provider))),
        &serde_json::json!({}),
    )
    .await?;
    Ok(v["authorize_url"].as_str().unwrap_or_default().to_owned())
}

pub async fn remove_account(realm: &str, instance: &str, id: &str) -> Result<(), String> {
    empty(Request::delete(&format!("/api/v1/apps/{}/{}/accounts/{}", enc(realm), enc(instance), enc(id))).send().await).await
}

/// An app instance's operations (docs/apps.md §7).
pub fn operations(realm: &str, instance: &str) -> LocalBoxFuture<'static, Result<Vec<c6_api::Operation>, String>> {
    get_json(format!("/api/v1/apps/{}/{}/operations", enc(realm), enc(instance)))
}

pub async fn call_operation(realm: &str, instance: &str, name: &str, input: serde_json::Value) -> Result<serde_json::Value, String> {
    send_json(
        Request::post(&format!("/api/v1/apps/{}/{}/operations/{}", enc(realm), enc(instance), enc(name))),
        &serde_json::json!({"input": input}),
    )
    .await
}

pub async fn set_install_settings(id: i64, values: serde_json::Value) -> Result<c6_api::Install, String> {
    send_json(Request::put(&format!("/api/v1/installs/{id}/settings")), &values).await
}

pub fn grants() -> LocalBoxFuture<'static, Result<Vec<c6_api::Grant>, String>> {
    get_json("/api/v1/grants")
}

pub async fn create_grant(g: c6_api::GrantIn) -> Result<c6_api::Grant, String> {
    send_json(Request::post("/api/v1/grants"), &g).await
}

pub async fn revoke_grant(id: String) -> Result<(), String> {
    empty(Request::delete(&format!("/api/v1/grants/{}", enc(&id))).send().await).await
}

pub fn grant_uses(id: String) -> LocalBoxFuture<'static, Result<Vec<c6_api::GrantUse>, String>> {
    get_json(format!("/api/v1/grants/{}/uses", enc(&id)))
}

/// Which realms a worker ("workers") or connection ("connections") serves.
pub async fn set_availability(what: &'static str, id: String, realms: Vec<String>) -> Result<(), String> {
    empty(Request::put(&format!("/api/v1/{what}/{id}/realms")).json(&c6_api::RealmsIn { realms }).map_err(|e| e.to_string())?.send().await)
        .await
}

/// Your labels for a worker, which a template's pool picks by.
pub async fn set_worker_labels(id: String, labels: Vec<String>) -> Result<(), String> {
    empty(
        Request::put(&format!("/api/v1/workers/{id}/labels"))
            .json(&c6_api::WorkerLabelsIn { labels })
            .map_err(|e| e.to_string())?
            .send()
            .await,
    )
    .await
}

/// What a new session for some work starts with (docs/dev-starts.md §4).
pub async fn start_plan(q: c6_api::starts::StartQuery) -> Result<c6_api::starts::StartPlan, String> {
    let url = format!(
        "/api/v1/starts?work={}&todo={}&template={}&worker={}&text={}",
        enc(&q.work),
        enc(&q.todo),
        enc(&q.template),
        enc(&q.worker),
        enc(&q.text.chars().take(200).collect::<String>())
    );
    get_json(url).await
}

async fn check(resp: Result<Response, gloo_net::Error>) -> Result<Response, String> {
    let resp = resp.map_err(|e| e.to_string())?;
    if resp.ok() {
        return Ok(resp);
    }
    if resp.status() == 401 {
        signed_out().set(true);
    }
    let msg = resp.json::<c6_api::ApiError>().await.map(|e| e.error).unwrap_or_else(|_| resp.status_text());
    Err(msg)
}

fn json<T: DeserializeOwned + 'static>(req: Result<Response, gloo_net::Error>) -> LocalBoxFuture<'static, Result<T, String>> {
    parse_json(response_text(req))
}

// Keep response decoding out of every endpoint/resource's poll state.
#[inline(never)]
fn parse_json<T: DeserializeOwned + 'static>(
    text: LocalBoxFuture<'static, Result<String, String>>,
) -> LocalBoxFuture<'static, Result<T, String>> {
    Box::pin(async move { serde_json::from_str(&text.await?).map_err(|e| e.to_string()) })
}

// HTTP checking and body-read polling do not depend on T. Keep them shared
// rather than specializing their state and error paths for every JSON type.
// This is gloo's Response::json sequence, with the same lazy read and errors.
#[inline(never)]
fn response_text(req: Result<Response, gloo_net::Error>) -> LocalBoxFuture<'static, Result<String, String>> {
    Box::pin(async move { check(req).await?.text().await.map_err(|e| e.to_string()) })
}

// A plain GET shares its fetch and body-read state across all response types.
#[inline(never)]
fn get_text(url: String) -> LocalBoxFuture<'static, Result<String, String>> {
    Box::pin(async move { check(Request::get(&url).send().await).await?.text().await.map_err(|e| e.to_string()) })
}

fn get_json<T: DeserializeOwned + 'static>(url: impl Into<String>) -> LocalBoxFuture<'static, Result<T, String>> {
    parse_json(get_text(url.into()))
}

fn send_json<T: DeserializeOwned + 'static>(req: RequestBuilder, body: &impl Serialize) -> LocalBoxFuture<'static, Result<T, String>> {
    parse_json(send_text(req.json(body).map_err(|e| e.to_string())))
}

// As with GET, the send/body-read future is independent of both JSON types.
// Do not specialize its network polling and error paths for every request body.
#[inline(never)]
fn send_text(req: Result<gloo_net::http::Request, String>) -> LocalBoxFuture<'static, Result<String, String>> {
    Box::pin(async move { response_text(req?.send().await).await })
}

pub(crate) async fn voice_tidy(text: String, session_id: Option<String>, realm: Option<String>) -> Result<String, String> {
    let request = Request::post("/api/v1/voice/tidy");
    let request = match realm {
        Some(realm) => request.header("X-C6-Realm", &realm),
        None => request,
    };
    let value: serde_json::Value = send_json(request, &serde_json::json!({"text": text, "session_id": session_id})).await?;
    value["text"].as_str().map(str::to_owned).ok_or_else(|| "Tidy returned no text".into())
}

#[inline(never)]
fn empty(req: Result<Response, gloo_net::Error>) -> LocalBoxFuture<'static, Result<(), String>> {
    Box::pin(async move { check(req).await.map(drop) })
}

pub async fn create_enrollment(name: Option<String>) -> Result<Enrollment, String> {
    send_json(Request::post("/api/v1/workers/enrollments"), &CreateEnrollment { name }).await
}

pub async fn revoke_worker(id: String) -> Result<(), String> {
    empty(Request::post(&format!("/api/v1/workers/{id}/revoke")).send().await).await
}

pub async fn delete_worker(id: String) -> Result<(), String> {
    empty(Request::delete(&format!("/api/v1/workers/{id}")).send().await).await
}

pub fn connections() -> LocalBoxFuture<'static, Result<Vec<Connection>, String>> {
    get_json("/api/v1/connections")
}

/// Plan limits per connection, as last seen.
pub fn quotas() -> LocalBoxFuture<'static, Result<Vec<c6_api::ConnectionQuota>, String>> {
    get_json("/api/v1/connections/quotas")
}

pub fn cache_lifetimes(id: &str) -> LocalBoxFuture<'static, Result<Vec<c6_api::cache::ModelCacheLifetime>, String>> {
    get_json(format!("/api/v1/connections/{id}/cache_lifetimes"))
}

pub async fn create_connection(req: CreateConnection) -> Result<Connection, String> {
    send_json(Request::post("/api/v1/connections"), &req).await
}

pub async fn switch_connection_alias(id: String, req: c6_api::SwitchConnectionAlias) -> Result<Connection, String> {
    send_json(Request::post(&format!("/api/v1/connections/{id}/alias/switch")), &req).await
}

/// Starts signing in with ChatGPT: a new account, or `connection_id`'s
/// account again.
pub async fn start_chatgpt(
    name: String,
    connection_id: Option<String>,
    login_hint: Option<String>,
) -> Result<c6_api::ChatGptSignIn, String> {
    send_json(Request::post("/api/v1/connections/chatgpt/start"), &c6_api::StartChatGptSignIn { name, connection_id, login_hint }).await
}

pub async fn complete_chatgpt(callback_url: String) -> Result<Connection, String> {
    send_json(Request::post("/api/v1/connections/chatgpt/complete"), &c6_api::CompleteChatGptSignIn { callback_url }).await
}

/// Renames a connection, or sets a pool's members.
pub async fn update_connection(id: String, req: c6_api::UpdateConnection) -> Result<Connection, String> {
    send_json(Request::patch(&format!("/api/v1/connections/{id}")), &req).await
}

pub async fn delete_connection(id: String) -> Result<(), String> {
    empty(Request::delete(&format!("/api/v1/connections/{id}")).send().await).await
}

pub fn claude_connection_needs_login(id: &str) -> LocalBoxFuture<'static, Result<bool, String>> {
    get_json(format!("/api/v1/connections/{id}/claude-auth"))
}

pub async fn retry_claude_connection_auth(id: &str) -> Result<(), String> {
    empty(Request::post(&format!("/api/v1/connections/{id}/claude-auth")).send().await).await
}

pub fn models(connection_id: String) -> LocalBoxFuture<'static, Result<Vec<String>, String>> {
    get_json(format!("/api/v1/connections/{connection_id}/models"))
}

/// The saved connection's Test button must contact the provider even when
/// a picker already has a successful list cached.
pub fn check_models(connection_id: String) -> LocalBoxFuture<'static, Result<Vec<String>, String>> {
    get_json(format!("/api/v1/connections/{connection_id}/models?fresh=true"))
}

pub async fn create_session(req: CreateSession) -> Result<Session, String> {
    send_json(Request::post("/api/v1/sessions"), &req).await
}

pub async fn create_side_chat(parent: String, req: c6_api::CreateSideChat) -> Result<Session, String> {
    send_json(Request::post(&format!("/api/v1/sessions/{parent}/side-chats")), &req).await
}

/// About `limit` events before event `before`, from the start of a turn
/// (or back to `at`).
pub async fn session_events_before(id: String, before: u64, limit: u64, at: Option<u64>) -> Result<Vec<c6_api::Event>, String> {
    let at = at.map(|a| format!("&at={a}")).unwrap_or_default();
    get_json(format!("/api/v1/sessions/{id}/events?before={before}&limit={limit}{at}")).await
}

pub fn session(id: String) -> LocalBoxFuture<'static, Result<SessionDetail, String>> {
    get_json(format!("/api/v1/sessions/{id}"))
}

/// The live list is bounded. Only a by-ID 404 confirms that an omitted session is gone.
pub(crate) async fn session_if_present(id: &str) -> Result<Option<SessionDetail>, String> {
    let reply = Request::get(&format!("/api/v1/sessions/{id}")).send().await;
    if reply.as_ref().is_ok_and(|r| r.status() == 404) {
        return Ok(None);
    }
    json(reply).await.map(Some)
}

pub fn topology_pin(id: String) -> LocalBoxFuture<'static, Result<bool, String>> {
    get_json(format!("/api/v1/sessions/{id}/topology-pin"))
}

pub async fn set_topology_pin(id: String, pinned: bool) -> Result<bool, String> {
    send_json(Request::put(&format!("/api/v1/sessions/{id}/topology-pin")), &pinned).await
}

#[derive(Clone, Debug, serde::Deserialize)]
pub(crate) struct Placement {
    pub seq: u64,
    pub worker_id: String,
    pub cwd: String,
    pub worktree_branch: String,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum PlacementAction {
    Target { worker: String, cwd: String, clone: bool, worktree: Option<c6_api::starts::WorktreeOptions>, copy_scratch: bool },
}

#[derive(Clone, Debug, Default, serde::Deserialize)]
pub(crate) struct PlacementCandidates {
    #[serde(default)]
    pub remote: Option<String>,
    pub folders: Vec<String>,
}

pub(crate) fn placement_candidates(id: String, worker: String) -> LocalBoxFuture<'static, Result<PlacementCandidates, String>> {
    get_json(format!("/api/v1/sessions/{id}/placement/candidates?worker={}", enc(&worker)))
}

#[derive(Serialize)]
struct PlacementRequest {
    expected_place_seq: u64,
    #[serde(flatten)]
    action: PlacementAction,
}

pub(crate) fn placements(id: String) -> LocalBoxFuture<'static, Result<Vec<Placement>, String>> {
    get_json(format!("/api/v1/sessions/{id}/placement"))
}

pub(crate) fn move_status(id: &str, command: &str) -> LocalBoxFuture<'static, Result<serde_json::Value, String>> {
    get_json(format!("/api/v1/sessions/{id}/moves/{command}"))
}

pub(crate) async fn change_placement(id: &str, expected_place_seq: u64, action: PlacementAction) -> Result<String, String> {
    #[derive(serde::Deserialize)]
    struct Accepted {
        command_id: String,
    }
    let accepted: Accepted =
        send_json(Request::post(&format!("/api/v1/sessions/{id}/placement")), &PlacementRequest { expected_place_seq, action }).await?;
    Ok(accepted.command_id)
}

/// `switch`: (connection, model, effort) to switch the session to from this
/// message; an empty effort is the model's default.
pub async fn send_message(
    id: String,
    text: String,
    switch: Option<(String, String, String)>,
    attachments: Vec<c6_api::AttachmentUpload>,
) -> Result<QueuedInput, String> {
    send_message_waking(id, text, switch, attachments, false, false).await
}

/// `wake`: to a subagent, start a turn in its idle parent when its report
/// comes. `send_now`: while the agent works, it gets it at once rather than
/// at its next step (docs/background.md §4).
pub async fn send_message_waking(
    id: String,
    text: String,
    switch: Option<(String, String, String)>,
    attachments: Vec<c6_api::AttachmentUpload>,
    wake: bool,
    send_now: bool,
) -> Result<QueuedInput, String> {
    let (connection_id, model, effort) = match switch {
        Some((c, m, e)) => (Some(c), Some(m), Some(e).filter(|e| !e.is_empty())),
        None => (None, None, None),
    };
    send_json(
        Request::post(&format!("/api/v1/sessions/{id}/messages")),
        &SendMessage { text, attachments, connection_id, model, effort, wake, send_now },
    )
    .await
}

/// Continues a subagent whose last turn did not finish.
pub async fn resume(id: String, wake: bool) -> Result<QueuedInput, String> {
    send_json(Request::post(&format!("/api/v1/sessions/{id}/resume")), &c6_api::ResumeRequest { wake }).await
}

pub async fn interrupt(id: String) -> Result<(), String> {
    empty(Request::post(&format!("/api/v1/sessions/{id}/interrupt")).send().await).await
}

/// Send now for a message already with the agent: it gets it at once.
pub async fn send_queued_now(id: String, command_id: String) -> Result<(), String> {
    empty(Request::post(&format!("/api/v1/sessions/{id}/queue/{command_id}/now")).send().await).await
}

/// Original attachment bytes, recovered before withdrawing a waiting input.
pub fn message_draft(id: String, command_id: String) -> LocalBoxFuture<'static, Result<Vec<c6_api::AttachmentUpload>, String>> {
    get_json(format!("/api/v1/sessions/{id}/messages/{}/draft", enc(&command_id)))
}

/// Docs made by this session or its subagents, with reasons to keep each.
pub use c6_api::docs_archive::ArchiveDocCandidate as SessionArchiveDoc;

pub fn session_archive_docs(id: String) -> LocalBoxFuture<'static, Result<Vec<SessionArchiveDoc>, String>> {
    get_json(format!("/api/v1/sessions/{id}/archive-docs"))
}

/// One request archives the session and exactly these docs; others stay as they are.
pub async fn archive_with_docs(id: String, archive_docs: Vec<String>) -> Result<(), String> {
    #[derive(Serialize)]
    struct Body {
        archived: bool,
        archive_docs: Vec<String>,
    }
    empty(
        Request::patch(&format!("/api/v1/sessions/{id}"))
            .json(&Body { archived: true, archive_docs })
            .map_err(|e| e.to_string())?
            .send()
            .await,
    )
    .await
}

pub async fn archive(id: String) -> Result<(), String> {
    set_archived(id, true).await
}

/// Archives a session, or brings it back.
pub async fn set_archived(id: String, archived: bool) -> Result<(), String> {
    #[derive(Serialize)]
    struct Body {
        archived: bool,
    }
    empty(Request::patch(&format!("/api/v1/sessions/{id}")).json(&Body { archived }).map_err(|e| e.to_string())?.send().await).await
}

pub async fn erase_incognito(id: &str) -> Result<(), String> {
    empty(Request::post(&format!("/api/v1/sessions/{id}/erase")).send().await).await
}

pub async fn rename(id: String, title: String) -> Result<(), String> {
    #[derive(Serialize)]
    struct Body {
        title: String,
    }
    empty(Request::patch(&format!("/api/v1/sessions/{id}")).json(&Body { title }).map_err(|e| e.to_string())?.send().await).await
}

/// A name for a session from how it started, to start from (docs/suggestions.md §7).
pub async fn suggest_name(id: String) -> Result<String, String> {
    json::<c6_api::SuggestedName>(Request::get(&format!("/api/v1/sessions/{id}/name/suggestion")).send().await).await.map(|n| n.title)
}

pub async fn dismiss_rejected(id: String) -> Result<(), String> {
    empty(Request::delete(&format!("/api/v1/sessions/{id}/queue/rejected")).send().await).await
}

/// Withdraw exactly one queued command after worker confirmation, never a tail
/// or an already-taken transcript event.
pub async fn take_back(id: String, command_id: String) -> Result<(), (String, bool)> {
    let response = Request::post(&format!("/api/v1/sessions/{id}/messages/{}/take-back", enc(&command_id))).send().await;
    // A lost response may hide a successful withdrawal. In that case keep
    // the text in the box even if untouched: it may now be the only copy.
    let response = response.map_err(|e| (e.to_string(), false))?;
    if response.ok() {
        return Ok(());
    }
    if response.status() == 401 {
        signed_out().set(true);
    }
    match response.json::<c6_api::ApiError>().await {
        Ok(error) => Err((error.error, true)),
        Err(_) => Err((response.status_text(), false)),
    }
}

// --- Worker files, git, terminals ---------------------------------------------

pub fn enc(s: &str) -> String {
    js_sys::encode_uri_component(s).as_string().unwrap_or_default()
}

pub fn fs_list(worker: String, path: String, hidden: bool) -> LocalBoxFuture<'static, Result<serde_json::Value, String>> {
    get_json(format!("/api/v1/workers/{worker}/fs/list?path={}&hidden={hidden}", enc(&path)))
}

/// A folder on the head's own disk (its home folder when `path` is empty).
pub fn head_fs_list(path: String, hidden: bool) -> LocalBoxFuture<'static, Result<serde_json::Value, String>> {
    get_json(format!("/api/v1/head/fs/list?path={}&hidden={hidden}", enc(&path)))
}

/// A text file on the head's own disk.
pub fn head_fs_read(path: String) -> LocalBoxFuture<'static, Result<serde_json::Value, String>> {
    get_json(format!("/api/v1/head/fs/read?path={}", enc(&path)))
}

pub fn fs_read(worker: String, path: String) -> LocalBoxFuture<'static, Result<serde_json::Value, String>> {
    get_json(format!("/api/v1/workers/{worker}/fs/read?path={}", enc(&path)))
}

pub fn fs_download_url(worker: &str, path: &str) -> String {
    url(&format!("/api/v1/workers/{worker}/fs/download?path={}", enc(path)))
}

pub fn git_status(worker: String, path: String) -> LocalBoxFuture<'static, Result<serde_json::Value, String>> {
    get_json(format!("/api/v1/workers/{worker}/git/status?path={}", enc(&path)))
}

pub fn git_diff(worker: String, path: String) -> LocalBoxFuture<'static, Result<serde_json::Value, String>> {
    get_json(format!("/api/v1/workers/{worker}/git/diff?path={}", enc(&path)))
}

#[derive(Clone, Debug, serde::Deserialize)]
pub struct TerminalInfo {
    pub id: String,
    pub cwd: String,
    pub exited: Option<i32>,
}

pub fn terminals(worker: String) -> LocalBoxFuture<'static, Result<Vec<TerminalInfo>, String>> {
    get_json(format!("/api/v1/workers/{worker}/terminals"))
}

/// A terminal on a worker, or (`ssh`) on an SSH target through it.
pub async fn open_terminal(worker: String, cwd: String, ssh: Option<String>) -> Result<TerminalInfo, String> {
    send_json(Request::post(&format!("/api/v1/workers/{worker}/terminals")), &serde_json::json!({"cwd": cwd, "ssh": ssh})).await
}

pub async fn close_terminal(worker: String, id: String) -> Result<(), String> {
    empty(Request::delete(&format!("/api/v1/workers/{worker}/terminals/{id}")).send().await).await
}

pub fn children(id: String) -> LocalBoxFuture<'static, Result<Vec<Session>, String>> {
    get_json(format!("/api/v1/sessions/{id}/children"))
}

/// Everything below a session (side chats and subagents, at any depth).
pub fn descendants(id: String) -> LocalBoxFuture<'static, Result<Vec<Session>, String>> {
    get_json(format!("/api/v1/sessions/{id}/children?tree=1"))
}

pub async fn get_setting(name: &'static str) -> Result<serde_json::Value, String> {
    get_json(format!("/api/v1/settings/{name}{}", in_realm('?'))).await
}

pub fn transcript_settings() -> LocalBoxFuture<'static, Result<c6_api::TranscriptSettings, String>> {
    get_json("/api/v1/settings/transcript")
}

pub async fn put_transcript_settings(settings: c6_api::TranscriptSettings) -> Result<(), String> {
    empty(Request::put("/api/v1/settings/transcript").json(&settings).map_err(|e| e.to_string())?.send().await).await
}

pub fn session_bar_settings() -> LocalBoxFuture<'static, Result<c6_api::SessionBarSettings, String>> {
    get_json("/api/v1/settings/session_bar")
}

pub async fn put_session_bar_settings(settings: c6_api::SessionBarSettings) -> Result<(), String> {
    empty(Request::put("/api/v1/settings/session_bar").json(&settings).map_err(|e| e.to_string())?.send().await).await
}

/// A settings list's own entries in `realm` (the console, choosing which
/// realm's rules it edits; "root": the defaults every realm inherits).
pub fn get_setting_in(name: &'static str, realm: String) -> LocalBoxFuture<'static, Result<serde_json::Value, String>> {
    get_json(format!("/api/v1/settings/{name}?realm={}", enc(&realm)))
}

pub async fn analytics(days: u32, labels: Vec<String>, by: String) -> Result<c6_api::AnalyticsReport, String> {
    let (labels, by) = (js_sys::encode_uri_component(&labels.join(",")), js_sys::encode_uri_component(&by));
    get_json(format!("/api/v1/analytics?days={days}&labels={labels}&by={by}")).await
}

pub async fn usage(days: u32, labels: Vec<String>) -> Result<c6_api::UsageReport, String> {
    let labels = js_sys::encode_uri_component(&labels.join(","));
    get_json(format!("/api/v1/usage?days={days}&labels={labels}")).await
}

pub fn prompts() -> LocalBoxFuture<'static, Result<Vec<c6_api::PromptInfo>, String>> {
    get_json("/api/v1/settings/prompts")
}

pub async fn set_prompt(name: String, body: String) -> Result<(), String> {
    match Request::put(&format!("/api/v1/settings/prompts/{}", enc(&name))).json(&c6_api::PromptIn { body }) {
        Ok(r) => empty(r.send().await).await,
        Err(e) => Err(e.to_string()),
    }
}

/// The version the head runs.
pub async fn version() -> Result<String, String> {
    let v: serde_json::Value = get_json("/api/v1/version").await?;
    Ok(v["version"].as_str().unwrap_or_default().to_owned())
}

/// Updating carbon6 from GitHub releases (docs/updates.md).
pub fn updates() -> LocalBoxFuture<'static, Result<c6_api::Updates, String>> {
    get_json("/api/v1/system/updates")
}

/// The activity panel: model calls, sessions running, connectors' syncs.
pub fn activity() -> LocalBoxFuture<'static, Result<serde_json::Value, String>> {
    get_json("/api/v1/system/activity")
}

pub fn activity_counts() -> LocalBoxFuture<'static, Result<serde_json::Value, String>> {
    get_json("/api/v1/system/activity/counts")
}

pub fn activity_call(id: u64) -> LocalBoxFuture<'static, Result<serde_json::Value, String>> {
    get_json(format!("/api/v1/system/activity/calls/{id}"))
}

pub async fn check_updates() -> Result<c6_api::Updates, String> {
    send_json(Request::post("/api/v1/system/updates/check"), &serde_json::json!({})).await
}

/// `what`: apply or skip.
pub async fn update_release(version: String, what: &'static str) -> Result<c6_api::Updates, String> {
    send_json(Request::post(&format!("/api/v1/system/updates/{version}/{what}")), &serde_json::json!({})).await
}

/// A worker waiting for its work to finish updates now.
pub async fn update_machine_now(machine: String) -> Result<c6_api::Updates, String> {
    send_json(Request::post(&format!("/api/v1/system/updates/machines/{machine}/now")), &serde_json::json!({})).await
}

pub async fn set_update_settings(s: c6_api::UpdateSettings) -> Result<(), String> {
    empty(Request::put("/api/v1/settings/updates").json(&s).map_err(|e| e.to_string())?.send().await).await
}

pub fn upgrades() -> LocalBoxFuture<'static, Result<Vec<c6_api::Upgrade>, String>> {
    get_json("/api/v1/system/upgrades")
}

pub fn backups() -> LocalBoxFuture<'static, Result<c6_api::BackupStatus, String>> {
    get_json("/api/v1/system/backups")
}

pub fn backup_settings() -> LocalBoxFuture<'static, Result<c6_api::BackupSettings, String>> {
    get_json("/api/v1/system/backups/settings")
}

pub async fn put_backup_settings(s: c6_api::BackupSettings) -> Result<(), String> {
    empty(Request::put("/api/v1/system/backups/settings").json(&s).map_err(|e| e.to_string())?.send().await).await
}

pub async fn new_backup_key() -> Result<c6_api::BackupKeyPair, String> {
    json(Request::post("/api/v1/system/backups/key").send().await).await
}

pub async fn put_backup_restore_key(key: String) -> Result<(), String> {
    let b = c6_api::BackupRestoreKey { key };
    empty(Request::put("/api/v1/system/backups/restore-key").json(&b).map_err(|e| e.to_string())?.send().await).await
}

pub async fn run_backups(base: bool) -> Result<c6_api::BackupStatus, String> {
    json(Request::post("/api/v1/system/backups/run").json(&c6_api::BackupRun { base }).map_err(|e| e.to_string())?.send().await).await
}

pub async fn test_backups() -> Result<c6_api::BackupStatus, String> {
    json(Request::post("/api/v1/system/backups/test").send().await).await
}

// --- Watchers (docs/watchers.md) ---

pub fn watchers() -> LocalBoxFuture<'static, Result<Vec<c6_api::watchers::Watcher>, String>> {
    get_json("/api/v1/watchers")
}

pub async fn put_watcher(d: c6_api::watchers::WatcherDef) -> Result<c6_api::watchers::WatcherDef, String> {
    json(Request::put(&format!("/api/v1/watchers/{}", enc(&d.name))).json(&d).map_err(|e| e.to_string())?.send().await).await
}

pub async fn reset_watcher(name: String) -> Result<(), String> {
    empty(Request::delete(&format!("/api/v1/watchers/{}", enc(&name))).send().await).await
}

pub async fn run_watcher(name: String) -> Result<(), String> {
    empty(
        Request::post(&format!("/api/v1/watchers/{}/run", enc(&name)))
            .json(&serde_json::json!({}))
            .map_err(|e| e.to_string())?
            .send()
            .await,
    )
    .await
}

pub fn watcher_findings() -> LocalBoxFuture<'static, Result<Vec<c6_api::watchers::Finding>, String>> {
    get_json("/api/v1/watchers/findings?limit=50")
}

pub fn session_watch(id: String) -> LocalBoxFuture<'static, Result<c6_api::watchers::SessionWatch, String>> {
    get_json(format!("/api/v1/sessions/{id}/watch"))
}

pub fn upgrade_backups() -> LocalBoxFuture<'static, Result<c6_api::UpgradeBackups, String>> {
    get_json("/api/v1/system/upgrades/backups")
}

pub async fn put_upgrade_backups(b: c6_api::UpgradeBackups) -> Result<(), String> {
    empty(Request::put("/api/v1/system/upgrades/backups").json(&b).map_err(|e| e.to_string())?.send().await).await
}

pub fn hosts() -> LocalBoxFuture<'static, Result<Vec<c6_api::HostStatus>, String>> {
    get_json("/api/v1/hosts")
}

pub async fn check_host(name: String) -> Result<c6_api::HostCheck, String> {
    json(Request::post(&format!("/api/v1/hosts/{}/check", js_sys::encode_uri_component(&name))).send().await).await
}

pub fn workflows() -> LocalBoxFuture<'static, Result<Vec<c6_api::Workflow>, String>> {
    get_json("/api/v1/settings/workflows")
}

pub fn workflow_runs() -> LocalBoxFuture<'static, Result<Vec<c6_api::WorkflowRun>, String>> {
    get_json("/api/v1/workflows/runs?limit=15")
}

pub async fn run_workflow(name: String, input: String) -> Result<c6_api::WorkflowRun, String> {
    let body = c6_api::RunWorkflow { input };
    send_json(Request::post(&format!("/api/v1/workflows/{}/run", js_sys::encode_uri_component(&name))), &body).await
}

pub async fn decide_workflow_step(run: String, step: String, allow: bool) -> Result<(), String> {
    let body = c6_api::ApprovalDecision { allow };
    empty(
        Request::post(&format!("/api/v1/workflows/runs/{run}/steps/{}/decide", js_sys::encode_uri_component(&step)))
            .json(&body)
            .map_err(|e| e.to_string())?
            .send()
            .await,
    )
    .await
}

pub fn push_key() -> LocalBoxFuture<'static, Result<c6_api::PushKey, String>> {
    get_json("/api/v1/push/key")
}

pub fn push_devices() -> LocalBoxFuture<'static, Result<Vec<c6_api::PushDevice>, String>> {
    get_json("/api/v1/push/subscriptions")
}

pub async fn push_subscribe(s: c6_api::PushSubscription) -> Result<c6_api::PushDevice, String> {
    send_json(Request::post("/api/v1/push/subscriptions"), &s).await
}

pub async fn push_unsubscribe(id: String) -> Result<(), String> {
    empty(Request::delete(&format!("/api/v1/push/subscriptions/{id}")).send().await).await
}

pub fn memex_status() -> LocalBoxFuture<'static, Result<c6_api::MemexStatus, String>> {
    get_json("/api/v1/memex/status")
}

pub async fn memex_search(q: String, kinds: Vec<String>) -> Result<Vec<c6_api::MemexHit>, String> {
    let url = format!(
        "/api/v1/memex/search?q={}&kinds={}&limit=30",
        js_sys::encode_uri_component(&q),
        js_sys::encode_uri_component(&kinds.join(","))
    );
    get_json(url).await
}

/// An item (`{"item": …}`) or a thing (`{"thing": …}`).
pub fn memex_get(id: String) -> LocalBoxFuture<'static, Result<serde_json::Value, String>> {
    get_json(format!("/api/v1/memex/get?id={}", js_sys::encode_uri_component(&id)))
}

pub async fn memex_note(text: String, about: Vec<String>) -> Result<serde_json::Value, String> {
    send_json(Request::post("/api/v1/memex/notes"), &c6_api::MemexNoteIn { text, about }).await
}

/// Mail, calendars and contacts: a memex method (see the head's /memex/rpc).
/// Mail, calendars and contacts are the realm's you look at (each realm
/// has its own); the rest is home's unless a realm's token says otherwise.
pub async fn rpc(method: &str, params: serde_json::Value) -> Result<serde_json::Value, String> {
    let area = method.split('.').nth(1).unwrap_or_default();
    let per_realm = matches!(area, "mail" | "calendar" | "contacts" | "google" | "google_sync" | "feeds" | "chat");
    let url = format!("/api/v1/memex/rpc{}", if per_realm { in_realm('?') } else { String::new() });
    send_json(Request::post(&url), &serde_json::json!({"method": method, "params": params})).await
}

/// A mail attachment's address, in the realm you look at.
/// A file an app kept (a chat's picture), by its source's id.
pub fn memex_file(external_id: &str) -> String {
    format!("/api/v1/memex/file?external_id={}{}", enc(external_id), in_realm('&'))
}

pub fn mail_attachment(item: &str, index: u32) -> String {
    format!("/api/v1/mail/attachment?item={}&index={index}{}", enc(item), in_realm('&'))
}

pub async fn rpc_as<T: serde::de::DeserializeOwned>(method: &str, params: serde_json::Value) -> Result<T, String> {
    serde_json::from_value(rpc(method, params).await?).map_err(|e| e.to_string())
}

/// Slack (docs/slack.md): the realm's setup and workspaces.
pub fn slack_setup() -> LocalBoxFuture<'static, Result<c6_api::SlackSetup, String>> {
    get_json("/api/v1/slack")
}

pub async fn slack_client(client_id: String, client_secret: Option<String>) -> Result<(), String> {
    let body = c6_api::SlackClientIn { client_id, client_secret };
    empty(Request::put("/api/v1/slack/client").json(&body).map_err(|e| e.to_string())?.send().await).await
}

pub async fn slack_install() -> Result<serde_json::Value, String> {
    json(Request::post("/api/v1/slack/install").send().await).await
}

/// Where to send you to connect a workspace.
pub async fn slack_connect() -> Result<String, String> {
    let v: serde_json::Value = json(Request::post("/api/v1/slack/connect").send().await).await?;
    v["authorize_url"].as_str().map(str::to_owned).ok_or_else(|| "no address".into())
}

pub async fn slack_sync() -> Result<(), String> {
    empty(Request::post("/api/v1/slack/sync").send().await).await
}

pub async fn slack_remove(id: String) -> Result<(), String> {
    empty(Request::delete(&format!("/api/v1/slack/accounts/{}", enc(&id))).send().await).await
}

pub async fn google_client() -> Result<c6_api::GoogleClient, String> {
    get_json(format!("/api/v1/google/client{}", in_realm('?'))).await
}

pub async fn set_google_client(client_id: String, client_secret: Option<String>) -> Result<(), String> {
    let body = c6_api::GoogleClientIn { client_id, client_secret };
    empty(Request::put(&format!("/api/v1/google/client{}", in_realm('?'))).json(&body).map_err(|e| e.to_string())?.send().await).await
}

pub async fn google_connect() -> Result<String, String> {
    let v: serde_json::Value = json(Request::post(&format!("/api/v1/google/connect{}", in_realm('?'))).send().await).await?;
    Ok(v["authorize_url"].as_str().unwrap_or_default().to_owned())
}

/// Asks to install the Gmail, Calendar and Contacts apps.
pub async fn google_install() -> Result<Vec<c6_api::Install>, String> {
    json(Request::post(&format!("/api/v1/google/install{}", in_realm('?'))).send().await).await
}

pub async fn google_accounts() -> Result<Vec<c6_api::GoogleAccount>, String> {
    get_json(format!("/api/v1/google/accounts{}", in_realm('?'))).await
}

pub async fn google_remove(id: String) -> Result<(), String> {
    empty(Request::delete(&format!("/api/v1/google/accounts/{id}{}", in_realm('?'))).send().await).await
}

pub async fn memex_upload(u: c6_api::MemexUpload) -> Result<serde_json::Value, String> {
    send_json(Request::post("/api/v1/memex/upload"), &u).await
}

pub fn memex_trails() -> LocalBoxFuture<'static, Result<Vec<c6_api::MemexTrail>, String>> {
    get_json("/api/v1/memex/trails")
}

pub fn memex_trail(id: String) -> LocalBoxFuture<'static, Result<c6_api::MemexTrail, String>> {
    get_json(format!("/api/v1/memex/trails/{}", js_sys::encode_uri_component(&id)))
}

pub async fn memex_trail_append(trail: String, target: String, comment: String) -> Result<serde_json::Value, String> {
    send_json(Request::post("/api/v1/memex/trails"), &serde_json::json!({"trail": trail, "target": target, "comment": comment})).await
}

pub async fn memex_trail_remove(trail: String, step: i64) -> Result<(), String> {
    empty(Request::delete(&format!("/api/v1/memex/trails/{trail}/steps/{step}")).send().await).await
}

pub async fn memex_trail_delete(trail: String) -> Result<(), String> {
    empty(Request::delete(&format!("/api/v1/memex/trails/{trail}")).send().await).await
}

pub async fn memex_scan() -> Result<serde_json::Value, String> {
    json(Request::post("/api/v1/memex/scan").send().await).await
}

/// Whether Ask can run on Claude Code here (docs/ask.md §3).
pub fn ask_claude() -> LocalBoxFuture<'static, Result<c6_api::AskClaude, String>> {
    get_json("/api/v1/assistant/claude")
}

/// What @ offers in an Ask conversation, or in session `session`'s message
/// box, within its knowledge scope (docs/ask.md §4).
/// Before creation, a form supplies its destination realm instead.
pub async fn ask_mentionables(
    q: String,
    session: Option<String>,
    realm: Option<String>,
    cancel: &web_sys::AbortSignal,
) -> Result<Vec<c6_api::Mentionable>, String> {
    let realm = realm.unwrap_or_else(|| self::realm().get_untracked());
    json(
        Request::get(&format!(
            "/api/v1/assistant/mentionables?q={}&realm={}&session={}",
            js_sys::encode_uri_component(&q),
            js_sys::encode_uri_component(&realm),
            js_sys::encode_uri_component(session.as_deref().unwrap_or(""))
        ))
        .abort_signal(Some(cancel))
        .send()
        .await,
    )
    .await
}

pub async fn memex_mentions(q: String, cancel: &web_sys::AbortSignal) -> Result<Vec<c6_api::MemexThingRef>, String> {
    json(Request::get(&format!("/api/v1/memex/mentions?q={}", js_sys::encode_uri_component(&q))).abort_signal(Some(cancel)).send().await)
        .await
}

pub async fn memex_delete(id: String) -> Result<(), String> {
    empty(Request::delete(&format!("/api/v1/memex/items/{id}")).send().await).await
}

pub async fn test_channel(name: String) -> Result<(), String> {
    let body = c6_api::TestChannel { name };
    empty(Request::post("/api/v1/settings/channels/test").json(&body).map_err(|e| e.to_string())?.send().await).await
}

pub async fn put_setting(name: &'static str, value: serde_json::Value) -> Result<(), String> {
    empty(Request::put(&format!("/api/v1/settings/{name}{}", in_realm('?'))).json(&value).map_err(|e| e.to_string())?.send().await).await
}

/// Replaces a settings list's own entries in `realm` (see `get_setting_in`).
pub async fn put_setting_in(name: &'static str, realm: String, value: serde_json::Value) -> Result<(), String> {
    let url = format!("/api/v1/settings/{name}?realm={}", enc(&realm));
    empty(Request::put(&url).json(&value).map_err(|e| e.to_string())?.send().await).await
}

pub async fn fs_mkdir(worker: String, path: String) -> Result<serde_json::Value, String> {
    send_json(Request::post(&format!("/api/v1/workers/{worker}/fs/mkdir")), &serde_json::json!({"path": path})).await
}

/// Checks connection details and returns the models the server offers.
pub async fn test_connection(
    kind: String,
    base_url: String,
    api_key: Option<String>,
    connection_id: Option<String>,
) -> Result<Vec<String>, String> {
    let body = serde_json::json!({"kind": kind, "base_url": base_url, "api_key": api_key, "connection_id": connection_id});
    send_json(Request::post("/api/v1/connections/test"), &body).await
}

// --- Sign-in ------------------------------------------------------------------

pub fn auth_status() -> LocalBoxFuture<'static, Result<c6_api::AuthStatus, String>> {
    get_json("/api/v1/auth/status")
}

pub async fn redeem_link(token: String) -> Result<(), String> {
    empty(Request::post("/api/v1/auth/link").json(&c6_api::RedeemLink { token }).map_err(|e| e.to_string())?.send().await).await
}

pub async fn logout() -> Result<(), String> {
    empty(Request::post("/api/v1/auth/logout").send().await).await
}

pub async fn passkey_options(path: &str) -> Result<serde_json::Value, String> {
    json(Request::post(&format!("/api/v1/auth/passkeys/{path}/begin")).send().await).await
}

pub async fn passkey_login(credential: serde_json::Value) -> Result<(), String> {
    empty(Request::post("/api/v1/auth/passkeys/login/finish").json(&credential).map_err(|e| e.to_string())?.send().await).await
}

pub async fn passkey_register(name: String, credential: serde_json::Value) -> Result<c6_api::Passkey, String> {
    send_json(Request::post("/api/v1/auth/passkeys/register/finish"), &c6_api::RegisterPasskey { name, credential }).await
}

pub fn passkeys() -> LocalBoxFuture<'static, Result<Vec<c6_api::Passkey>, String>> {
    get_json("/api/v1/auth/passkeys")
}

pub async fn delete_passkey(id: String) -> Result<(), String> {
    empty(Request::delete(&format!("/api/v1/auth/passkeys/{id}")).send().await).await
}

pub fn auth_sessions() -> LocalBoxFuture<'static, Result<Vec<c6_api::AuthSession>, String>> {
    get_json("/api/v1/auth/sessions")
}

pub async fn delete_auth_session(id: String) -> Result<(), String> {
    empty(Request::delete(&format!("/api/v1/auth/sessions/{id}")).send().await).await
}

pub fn api_tokens() -> LocalBoxFuture<'static, Result<Vec<c6_api::ApiToken>, String>> {
    get_json("/api/v1/auth/tokens")
}

pub async fn create_api_token(name: String, realm: Option<String>) -> Result<c6_api::ApiToken, String> {
    send_json(Request::post("/api/v1/auth/tokens"), &c6_api::CreateApiToken { name, realm }).await
}

pub async fn delete_api_token(id: String) -> Result<(), String> {
    empty(Request::delete(&format!("/api/v1/auth/tokens/{id}")).send().await).await
}

pub async fn create_login_code() -> Result<c6_api::LoginCode, String> {
    json(Request::post("/api/v1/auth/codes").send().await).await
}

pub async fn redeem_code(code: String) -> Result<(), String> {
    empty(Request::post("/api/v1/auth/code").json(&c6_api::RedeemCode { code }).map_err(|e| e.to_string())?.send().await).await
}

pub async fn rename_passkey(id: String, name: String) -> Result<(), String> {
    empty(
        Request::patch(&format!("/api/v1/auth/passkeys/{id}"))
            .json(&c6_api::RenamePasskey { name })
            .map_err(|e| e.to_string())?
            .send()
            .await,
    )
    .await
}

pub async fn search(q: String, kind: String, worker: String, labels: Vec<String>) -> Result<c6_api::SearchResponse, String> {
    let mut params = vec![("q", q)];
    if !labels.is_empty() {
        params.push(("labels", labels.join(",")));
    }
    if !kind.is_empty() {
        params.push(("kind", kind));
    }
    if !worker.is_empty() {
        params.push(("worker", worker));
    }
    json(Request::get("/api/v1/search").query(params).send().await).await
}

pub async fn session_matches(id: String, q: String) -> Result<c6_api::SessionMatches, String> {
    json(Request::get(&format!("/api/v1/sessions/{id}/matches")).query([("q", q)]).send().await).await
}

pub async fn rewind(id: String, to_seq: u64, restore_files: bool) -> Result<(), String> {
    empty(
        Request::post(&format!("/api/v1/sessions/{id}/rewind"))
            .json(&c6_api::RewindRequest { to_seq, restore_files, stop_children: false })
            .map_err(|e| e.to_string())?
            .send()
            .await,
    )
    .await
}

/// Files and folders under `root` matching `q`, best first: (path, is folder).
pub async fn fs_find(worker: String, root: String, q: String, cancel: &web_sys::AbortSignal) -> Result<Vec<(String, bool)>, String> {
    let v: serde_json::Value = json(
        Request::get(&format!("/api/v1/workers/{worker}/fs/find"))
            .query([("root", root), ("q", q)])
            .abort_signal(Some(cancel))
            .send()
            .await,
    )
    .await?;
    Ok(v["paths"]
        .as_array()
        .map(|a| a.iter().filter_map(|p| Some((p["path"].as_str()?.to_owned(), p["dir"].as_bool().unwrap_or(false)))).collect())
        .unwrap_or_default())
}

/// The slash commands the composer offers in a session (built-in, and the
/// custom ones that apply to it).
pub async fn commands(session: String) -> Result<Vec<c6_api::CommandInfo>, String> {
    json(Request::get("/api/v1/commands").query([("session", session)]).send().await).await
}

/// Sets a session's mark.
pub async fn set_colour(id: String, colour: String) -> Result<Session, String> {
    send_json(Request::put(&format!("/api/v1/sessions/{id}/colour")), &c6_api::SetColour { colour }).await
}

/// The connection, model and effort a session's subagents run on from now
/// on (an empty model: the session's own).
pub async fn set_subagent_model(id: String, req: c6_api::SetSubagentModel) -> Result<Session, String> {
    send_json(Request::put(&format!("/api/v1/sessions/{id}/subagent-model")), &req).await
}

/// The same realm, SSH and worker-filtered catalog advertised by Task.
pub async fn subagent_connections(worker: &str, realm: &str, ssh: bool) -> Result<Vec<c6_api::SubagentConnection>, String> {
    get_json(format!("/api/v1/sessions/subagent-connections?worker_id={}&realm={}&ssh={ssh}", enc(worker), enc(realm))).await
}

pub async fn set_labels(id: String, labels: Vec<String>) -> Result<Session, String> {
    send_json(Request::put(&format!("/api/v1/sessions/{id}/labels")), &c6_api::SetLabels { labels }).await
}

/// What applies to a session (commands, agents, skills, hooks) and why not.
pub fn session_config(id: String) -> LocalBoxFuture<'static, Result<c6_api::EffectiveConfig, String>> {
    get_json(format!("/api/v1/sessions/{id}/config"))
}

/// Stops a session's background task.
/// Delivers the notices waiting for a session's agent now.
pub async fn deliver_notices(id: String) -> Result<(), String> {
    empty(Request::post(&format!("/api/v1/sessions/{}/notices/deliver", enc(&id))).send().await).await
}

pub async fn recover_session(id: String, incident: String, action: &'static str) -> Result<(), String> {
    empty(
        Request::post(&format!("/api/v1/sessions/{}/recovery", enc(&id)))
            .json(&serde_json::json!({"incident": incident, "action": action}))
            .map_err(|e| e.to_string())?
            .send()
            .await,
    )
    .await
}

pub async fn stop_task(id: String, task: String) -> Result<(), String> {
    empty(Request::post(&format!("/api/v1/sessions/{id}/tasks/{task}/stop")).send().await).await
}

/// Read-only inspection, independent of the model's read cursor.
pub async fn task_snapshot(
    session: &str,
    task: &str,
    tail_path: Option<&str>,
    cancel: &web_sys::AbortSignal,
) -> Result<c6_api::TaskSnapshot, String> {
    let mut url = format!("/api/v1/sessions/{}/tasks/{}?processes=true&files=true", enc(session), enc(task));
    if let Some(path) = tail_path {
        url.push_str(&format!("&tail_path={}&tail_lines=100", enc(path)));
    }
    json(Request::get(&url).abort_signal(Some(cancel)).send().await).await
}

/// The realm you look at's secrets (its own and root's), or every realm's.
pub async fn secrets() -> Result<Vec<c6_api::SecretInfo>, String> {
    get_json(format!("/api/v1/settings/secrets{}", in_realm('?'))).await
}

/// Sets a secret in this page's realm (root's, in the console).
pub async fn put_secret(name: String, req: c6_api::PutSecret) -> Result<(), String> {
    empty(Request::put(&format!("/api/v1/settings/secrets/{name}{}", in_realm('?'))).json(&req).map_err(|e| e.to_string())?.send().await)
        .await
}

pub async fn delete_secret(name: String, realm: String) -> Result<(), String> {
    let q = if realm.is_empty() { String::new() } else { format!("?realm={}", enc(&realm)) };
    empty(Request::delete(&format!("/api/v1/settings/secrets/{name}{q}")).send().await).await
}

pub fn templates() -> LocalBoxFuture<'static, Result<Vec<c6_api::Template>, String>> {
    get_json("/api/v1/settings/templates")
}

/// Every template you can run, with its realm.
pub fn all_templates() -> LocalBoxFuture<'static, Result<Vec<c6_api::RealmTemplate>, String>> {
    get_json("/api/v1/templates")
}

pub async fn run_template(name: String, input: String, realm: Option<String>) -> Result<c6_api::TemplateRun, String> {
    send_json(Request::post(&format!("/api/v1/templates/{name}/run")), &c6_api::RunTemplate { input, realm }).await
}

pub async fn automations() -> Result<Vec<c6_api::Automation>, String> {
    get_json(format!("/api/v1/automations{}", in_realm('?'))).await
}

pub async fn create_automation(e: c6_api::AutomationEdit) -> Result<c6_api::Automation, String> {
    send_json(Request::post(&format!("/api/v1/automations{}", in_realm('?'))), &e).await
}

pub async fn update_automation(id: String, e: c6_api::AutomationEdit) -> Result<c6_api::Automation, String> {
    send_json(Request::patch(&format!("/api/v1/automations/{id}")), &e).await
}

pub async fn delete_automation(id: String) -> Result<(), String> {
    empty(Request::delete(&format!("/api/v1/automations/{id}")).send().await).await
}

pub async fn run_automation(id: String) -> Result<c6_api::TemplateRun, String> {
    json(Request::post(&format!("/api/v1/automations/{id}/run")).send().await).await
}

pub fn automation_runs(id: String) -> LocalBoxFuture<'static, Result<Vec<c6_api::AutomationRun>, String>> {
    get_json(format!("/api/v1/automations/{id}/runs?limit=20"))
}

pub async fn rotate_automation(id: String) -> Result<c6_api::Automation, String> {
    json(Request::post(&format!("/api/v1/automations/{id}/rotate")).send().await).await
}

pub type MemoryReview = (String, String, String, Option<i64>);
pub fn memory_reviews() -> LocalBoxFuture<'static, Result<Vec<MemoryReview>, String>> {
    get_json("/api/v1/memories/cleanup")
}
pub async fn memory_cleanup(undo: Option<&str>, use_model: bool) -> Result<serde_json::Value, String> {
    let suffix = undo.map(|id| format!("/{id}/undo")).unwrap_or_default();
    send_json(Request::post(&format!("/api/v1/memories/cleanup{suffix}")), &serde_json::json!({"use_model":use_model})).await
}

pub fn memories(archived: bool) -> LocalBoxFuture<'static, Result<Vec<c6_api::Memory>, String>> {
    get_json(format!("/api/v1/memories?archived={archived}"))
}

pub async fn review_memory(id: &str, version: i64, action: &str, evidence: &str) -> Result<c6_api::Memory, String> {
    send_json(Request::post(&format!("/api/v1/memories/{id}/{action}")), &serde_json::json!({"version":version,"evidence":evidence})).await
}

pub async fn save_memory(m: c6_api::Memory) -> Result<c6_api::Memory, String> {
    if m.id.is_empty() {
        send_json(Request::post("/api/v1/memories"), &m).await
    } else {
        send_json(Request::put(&format!("/api/v1/memories/{}", m.id)), &m).await
    }
}

pub async fn delete_memory(id: String, version: i64) -> Result<(), String> {
    empty(Request::delete(&format!("/api/v1/memories/{id}?version={version}")).send().await).await
}

/// Your answer for a tool call waiting for approval.
pub async fn decide(id: String, call_id: String, allow: bool) -> Result<(), String> {
    let resp = Request::post(&format!("/api/v1/sessions/{id}/approvals/{call_id}"))
        .json(&c6_api::ApprovalDecision { allow })
        .map_err(|e| e.to_string())?
        .send()
        .await;
    empty(resp).await
}

/// Asks the assistant (a new conversation).
pub async fn ask_assistant(prompt: String, context: String) -> Result<c6_api::Session, String> {
    let realm = Some(realm().get_untracked()).filter(|r| !r.is_empty());
    send_json(Request::post("/api/v1/assistant"), &c6_api::AskAssistant { prompt, context, realm, ..Default::default() }).await
}

/// A new Ask conversation, with its model and personal switch.
pub async fn ask(req: c6_api::AskAssistant) -> Result<c6_api::Session, String> {
    send_json(Request::post("/api/v1/assistant"), &req).await
}

/// Your answers to the assistant's question.
pub async fn answer(
    id: String,
    call_id: String,
    values: serde_json::Map<String, serde_json::Value>,
    cancelled: bool,
) -> Result<(), String> {
    empty(
        Request::post(&format!("/api/v1/sessions/{id}/answers/{call_id}"))
            .json(&c6_api::AnswerIn { values, cancelled })
            .map_err(|e| e.to_string())?
            .send()
            .await,
    )
    .await
}

pub fn decisions(state: String) -> LocalBoxFuture<'static, Result<Vec<c6_api::Decision>, String>> {
    get_json(format!("/api/v1/decisions?state={state}"))
}

pub fn decision(id: i64) -> LocalBoxFuture<'static, Result<c6_api::Decision, String>> {
    get_json(format!("/api/v1/decisions/{id}"))
}

/// Whether the selected realm has the task-shift prerequisites configured.
pub async fn task_shift_status() -> Result<c6_api::TaskShiftStatus, String> {
    get_json(format!("/api/v1/settings/task-shift/status{}", in_realm('?'))).await
}

/// The current fresh-start offer, if any.
pub async fn task_shift_offer(id: String) -> Result<Option<c6_api::TaskShiftOffer>, String> {
    get_json(format!("/api/v1/sessions/{id}/task-shift")).await
}

pub async fn task_shift_choice(id: String, command_id: String, fresh: bool) -> Result<(), String> {
    let req = Request::post(&format!("/api/v1/sessions/{id}/task-shift"))
        .json(&c6_api::TaskShiftChoice { command_id, fresh })
        .map_err(|e| e.to_string())?;
    empty(req.send().await).await
}

pub async fn task_shift_handover(id: String, command_id: String) -> Result<c6_api::TaskShiftHandover, String> {
    json(Request::post(&format!("/api/v1/sessions/{id}/task-shift/{command_id}/handover")).send().await).await
}

/// What you'd likely type next in a session (docs/suggestions.md); None when there's none.
pub async fn session_suggestion(id: String) -> Result<Option<c6_api::Suggestion>, String> {
    let resp = check(Request::get(&format!("/api/v1/sessions/{id}/suggestion")).send().await).await?;
    if resp.status() == 204 {
        return Ok(None);
    }
    resp.json().await.map(Some).map_err(|e| e.to_string())
}

pub async fn suggestion_settings() -> Result<c6_api::SuggestionSettings, String> {
    get_json(format!("/api/v1/settings/suggestions{}", in_realm('?'))).await
}

pub async fn set_suggestion_settings(s: c6_api::SuggestionSettings) -> Result<(), String> {
    empty(Request::put(&format!("/api/v1/settings/suggestions{}", in_realm('?'))).json(&s).map_err(|e| e.to_string())?.send().await).await
}

pub async fn decision_clarity() -> Result<bool, String> {
    get_json(format!("/api/v1/settings/decision-clarity{}", in_realm('?'))).await
}

pub async fn set_decision_clarity(enabled: bool) -> Result<(), String> {
    empty(
        Request::put(&format!("/api/v1/settings/decision-clarity{}", in_realm('?')))
            .json(&enabled)
            .map_err(|e| e.to_string())?
            .send()
            .await,
    )
    .await
}

/// Whether a session shows a catch-up card, and folds its finished turns.
pub fn session_view(id: String) -> LocalBoxFuture<'static, Result<c6_api::SessionViewSettings, String>> {
    get_json(format!("/api/v1/sessions/{id}/view"))
}

pub async fn set_session_view(id: String, v: c6_api::SessionViewSettings) -> Result<(), String> {
    empty(Request::put(&format!("/api/v1/sessions/{id}/view")).json(&v).map_err(|e| e.to_string())?.send().await).await
}

/// What a session did since you last looked (or since event `since`;
/// `looked_at`: when this page last had it on screen), with the paragraph
/// if `summary`; None while its catch-up is off.
pub async fn catchup(id: String, since: Option<u64>, looked_at: Option<i64>, summary: bool) -> Result<Option<c6_api::Catchup>, String> {
    let since = since.map(|s| format!("&since={s}")).unwrap_or_default();
    let looked = looked_at.map(|t| format!("&looked_at={t}")).unwrap_or_default();
    let resp = check(Request::get(&format!("/api/v1/sessions/{id}/catchup?summary={summary}{since}{looked}")).send().await).await?;
    if resp.status() == 204 {
        return Ok(None);
    }
    resp.json().await.map(Some).map_err(|e| e.to_string())
}

/// A session's turns (`hour`: those of the hour from then, with their
/// lines).
pub async fn timeline(id: String, hour: Option<i64>) -> Result<Vec<c6_api::TimelineTurn>, String> {
    let hour = hour.map(|h| format!("?hour={h}")).unwrap_or_default();
    get_json(format!("/api/v1/sessions/{id}/timeline{hour}")).await
}

/// Read the complete, compact prompt index independently of transcript paging.
pub async fn session_prompts(id: String) -> Result<c6_api::PromptsPage, String> {
    let mut out: Option<c6_api::PromptsPage> = None;
    let mut cursor = String::new();
    loop {
        let page: c6_api::PromptsPage = get_json(format!("/api/v1/sessions/{id}/prompts?limit=1000{cursor}")).await?;
        let next = page.next_ts.zip(page.next_seq);
        match &mut out {
            Some(out) => out.prompts.extend(page.prompts),
            None => out = Some(page),
        }
        let Some((ts, seq)) = next else { break };
        let next = format!("&after_ts={ts}&after_seq={seq}");
        if next == cursor {
            return Err("Prompt history returned a repeated page".into());
        }
        cursor = next;
    }
    Ok(out.unwrap_or_default())
}

/// A suggestion was shown, or (`accepted`) taken.
pub async fn suggestion_seen(id: String, for_seq: i64, accepted: bool) {
    let body = c6_api::SuggestionSeen { for_seq, accepted };
    if let Ok(req) = Request::post(&format!("/api/v1/sessions/{id}/suggestion/seen")).json(&body) {
        let _ = empty(req.send().await).await;
    }
}

/// You've seen how a session stands (it's shown): its finished turn stops
/// making its work need you.
pub async fn session_seen(id: String) {
    let _ = empty(Request::post(&format!("/api/v1/sessions/{id}/seen")).send().await).await;
}

/// You viewed a session: it goes first in recently viewed, on every device.
pub async fn session_viewed(id: String) -> bool {
    empty(Request::post(&format!("/api/v1/sessions/{id}/viewed")).send().await).await.is_ok()
}

/// The sessions you viewed lately in this realm, newest first.
pub fn recent_sessions() -> LocalBoxFuture<'static, Result<Vec<c6_api::RecentView>, String>> {
    get_json("/api/v1/sessions/recent")
}

/// A session's open decisions (not its approvals and questions: those are in its log).
pub fn session_decisions(id: String) -> LocalBoxFuture<'static, Result<Vec<c6_api::Decision>, String>> {
    get_json(format!("/api/v1/sessions/{id}/decisions"))
}

pub fn session_waiting(id: String) -> LocalBoxFuture<'static, Result<Vec<c6_api::AttentionItem>, String>> {
    get_json(format!("/api/v1/sessions/{id}/waiting"))
}

pub fn session_obligations(
    id: String,
    history: bool,
    unknown: bool,
    cursor: Option<String>,
) -> LocalBoxFuture<'static, Result<c6_api::obligations::Page, String>> {
    let cursor = cursor.map_or_else(String::new, |c| format!("&cursor={}", enc(&c)));
    get_json(format!("/api/v1/sessions/{id}/obligations?history={history}&unknown={unknown}&limit=25{cursor}"))
}

pub async fn abandon_obligation(id: &str, expected_revision: i64, reason: String) -> Result<serde_json::Value, String> {
    send_json(
        Request::post(&format!("/api/v1/obligations/{}/abandon", enc(id))),
        &c6_api::obligations::Abandon { expected_revision, reason },
    )
    .await
}

pub async fn decision_count() -> Result<(i64, i64), String> {
    let v: serde_json::Value = get_json("/api/v1/decisions/count").await?;
    Ok((v["open"].as_i64().unwrap_or(0), v["review"].as_i64().unwrap_or(0)))
}

pub fn decision_stats() -> LocalBoxFuture<'static, Result<serde_json::Value, String>> {
    get_json("/api/v1/decisions/stats")
}

#[derive(Clone, Debug, serde::Deserialize)]
pub struct DecisionBackfillStatus {
    pub enabled: bool,
    pub route_available: bool,
    pub pending_rewrite: u64,
    pub model_calls: u64,
    pub model_call_cap: u64,
    pub batch_size: u64,
    pub running: bool,
}

pub fn decision_backfill_status() -> LocalBoxFuture<'static, Result<DecisionBackfillStatus, String>> {
    get_json(format!("/api/v1/decisions/backfill{}", in_realm('?')))
}

pub fn rewrite_open_decisions() -> LocalBoxFuture<'static, Result<DecisionBackfillStatus, String>> {
    let url = format!("/api/v1/decisions/backfill{}", in_realm('?'));
    Box::pin(async move { json(Request::post(&url).send().await).await })
}

#[derive(Clone, Copy, Debug, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct DecisionBackfillSettings {
    pub enabled: bool,
    pub batch_size: u64,
    pub model_call_cap: u64,
    pub stale_days: u64,
}

pub fn decision_backfill_settings() -> LocalBoxFuture<'static, Result<DecisionBackfillSettings, String>> {
    get_json(format!("/api/v1/settings/decision-backfill{}", in_realm('?')))
}

pub fn set_decision_backfill_settings(settings: DecisionBackfillSettings) -> LocalBoxFuture<'static, Result<(), String>> {
    let url = format!("/api/v1/settings/decision-backfill{}", in_realm('?'));
    Box::pin(async move { empty(Request::put(&url).json(&settings).map_err(|e| e.to_string())?.send().await).await })
}

pub async fn decision_batch(stale: bool, cards: &[(i64, i64)]) -> Result<Vec<c6_api::Decision>, String> {
    let action = if stale { "close-stale" } else { "review-recommended" };
    let mut body = serde_json::json!({ "ids": cards.iter().map(|(id, _)| *id).collect::<Vec<_>>() });
    if !stale {
        body["expected_updated_at"] = serde_json::json!(cards.iter().copied().collect::<std::collections::BTreeMap<_, _>>());
    }
    let result = send_json(Request::post(&format!("/api/v1/decisions/{action}")), &body).await;
    if !stale {
        bump_realms();
    }
    result
}

pub async fn edit_decision(id: i64, body: serde_json::Value) -> Result<c6_api::Decision, String> {
    send_json(Request::patch(&format!("/api/v1/decisions/{id}")), &body).await
}

pub fn browser_policy() -> LocalBoxFuture<'static, Result<c6_api::BrowserPolicy, String>> {
    get_json(format!("/api/v1/settings/browser{}", in_realm('?')))
}

pub fn authority_settings() -> LocalBoxFuture<'static, Result<crate::authority::Settings, String>> {
    get_json(format!("/api/v1/settings/authority{}", in_realm('?')))
}

pub fn authority_grants(session: &str) -> LocalBoxFuture<'static, Result<crate::authority::Grants, String>> {
    let query = if session.is_empty() { in_realm('?') } else { format!("?session_id={}{}", enc(session), in_realm('&')) };
    get_json(format!("/api/v1/authority/grants{query}"))
}

pub fn session_authority(session: &str, realm: &str) -> LocalBoxFuture<'static, Result<crate::authority::Grants, String>> {
    get_json(format!("/api/v1/authority/grants?session_id={}&realm={}", enc(session), enc(realm)))
}

pub fn set_session_authority(session: &str, realm: &str, enabled: bool) -> LocalBoxFuture<'static, Result<(), String>> {
    let action = if enabled { "grants" } else { "revoke" };
    let request =
        Request::post(&format!("/api/v1/authority/{action}?realm={}", enc(realm))).json(&serde_json::json!({"session_id":session}));
    Box::pin(async move { empty(request.map_err(|e| e.to_string())?.send().await).await })
}

pub fn authority_audit() -> LocalBoxFuture<'static, Result<crate::authority::Audit, String>> {
    get_json(format!("/api/v1/authority/audit{}", in_realm('?')))
}

pub fn change_authority(change: crate::authority::Change) -> LocalBoxFuture<'static, Result<(), String>> {
    use crate::authority::Change;
    let post = |action: &str| Request::post(&format!("/api/v1/authority/{action}{}", in_realm('?')));
    let request = match change {
        Change::Save(settings) => Request::put(&format!("/api/v1/settings/authority{}", in_realm('?'))).json(&settings),
        Change::SaveBrowser(policy) => Request::put(&format!("/api/v1/settings/browser{}", in_realm('?'))).json(&policy),
        Change::GrantBrowser(session) => {
            post("grants").json(&serde_json::json!({"session_id":session,"scopes":["browser"],"includes_descendants":false}))
        }
        Change::RevokeBrowser(session) => post("revoke").json(&serde_json::json!({"session_id":session,"scopes":["browser"]})),
        Change::Grant(session) => post("grants").json(&serde_json::json!({"session_id": session})),
        Change::Revoke(session) => post("revoke").json(&serde_json::json!({"session_id": session})),
        Change::Reopen(id) => post("reopen").json(&serde_json::json!({"id": id})),
    };
    Box::pin(async move { empty(request.map_err(|e| e.to_string())?.send().await).await })
}

pub async fn answer_decision(id: i64, a: c6_api::DecisionAnswer) -> Result<c6_api::Decision, String> {
    if a.option.as_deref().is_none_or(|s| s.trim().is_empty()) && a.values.is_empty() && a.note.trim().is_empty() {
        return Err("Enter an answer before sending.".into());
    }
    let d = send_json(Request::post(&format!("/api/v1/decisions/{id}/answer")), &a).await;
    // An app you approve may have made a realm of its own.
    bump_realms();
    d
}

pub async fn decision_session(id: i64) -> Result<c6_api::Session, String> {
    send_json(Request::post(&format!("/api/v1/decisions/{id}/session")), &serde_json::json!({})).await
}

pub fn decision_discussion(id: i64) -> LocalBoxFuture<'static, Result<c6_api::DecisionDiscussion, String>> {
    get_json(format!("/api/v1/decisions/{id}/discussion"))
}

pub async fn discuss_decision(id: i64, text: String) -> Result<c6_api::DecisionDiscussion, String> {
    send_json(Request::post(&format!("/api/v1/decisions/{id}/discussion")), &c6_api::DecisionDiscuss { text }).await
}

pub async fn decision_discussion_session(id: i64, text: String) -> Result<c6_api::Session, String> {
    send_json(Request::post(&format!("/api/v1/decisions/{id}/discussion/session")), &c6_api::DecisionDiscuss { text }).await
}

// --- Collections (docs/os.md §4.1) ---------------------------------------------

pub async fn collections() -> Result<Vec<c6_api::Collection>, String> {
    get_json(format!("/api/v1/collections{}", in_realm('?'))).await
}

/// The views of the realm you are looking at (home's when "All realms").
pub async fn views() -> Result<Vec<c6_api::View>, String> {
    get_json(format!("/api/v1/views{}", in_realm('?'))).await
}

pub async fn view_act(name: String, a: c6_api::ViewAct) -> Result<serde_json::Value, String> {
    send_json(Request::post(&format!("/api/v1/views/{}/act{}", enc(&name), in_realm('?'))), &a).await
}

/// The items a messages, calendar or gallery view shows; `q` is more of
/// the query (`before=…`, `from=…&to=…`, `kind=video`).
pub async fn view_items(name: String, q: String) -> Result<Vec<c6_api::ViewItem>, String> {
    let realm = in_realm('&');
    get_json(format!("/api/v1/views/{}/items?{q}{realm}", enc(&name))).await
}

/// An item's picture in a view.
pub fn view_thumb(name: &str, id: &str) -> String {
    format!("/api/v1/views/{}/items/{}/thumb{}", enc(name), enc(id), in_realm('?'))
}

pub async fn series() -> Result<Vec<c6_api::Series>, String> {
    get_json(format!("/api/v1/series{}", in_realm('?'))).await
}

pub async fn create_series(s: c6_api::SeriesIn) -> Result<c6_api::Series, String> {
    send_json(Request::post(&format!("/api/v1/series{}", in_realm('?'))), &s).await
}

pub async fn delete_series(name: String) -> Result<(), String> {
    empty(Request::delete(&format!("/api/v1/series/{}{}", enc(&name), in_realm('?'))).send().await).await
}

pub async fn query_series(name: String, q: c6_api::SeriesQuery) -> Result<c6_api::SeriesResult, String> {
    send_json(Request::post(&format!("/api/v1/series/{}/query{}", enc(&name), in_realm('?'))), &q).await
}

pub async fn collection(name: String) -> Result<c6_api::Collection, String> {
    get_json(format!("/api/v1/collections/{}{}", enc(&name), in_realm('?'))).await
}

/// A collection's data card (docs/apps.md §8).
pub async fn set_card(name: String, card: c6_api::DataCard) -> Result<c6_api::Collection, String> {
    let c = c6_api::CollectionIn { card: Some(card), ..Default::default() };
    send_json(Request::patch(&format!("/api/v1/collections/{}{}", enc(&name), in_realm('?'))), &c).await
}

pub async fn create_collection(c: c6_api::CollectionIn) -> Result<c6_api::Collection, String> {
    send_json(Request::post(&format!("/api/v1/collections{}", in_realm('?'))), &c).await
}

pub async fn drop_collection(name: String) -> Result<(), String> {
    empty(Request::delete(&format!("/api/v1/collections/{}{}", enc(&name), in_realm('?'))).send().await).await
}

pub async fn query_records(name: String, q: c6_api::RecordQuery) -> Result<c6_api::RecordPage, String> {
    send_json(Request::post(&format!("/api/v1/collections/{}/query{}", enc(&name), in_realm('?'))), &q).await
}

pub async fn save_record(name: String, id: Option<String>, r: c6_api::RecordIn) -> Result<c6_api::Record, String> {
    match id {
        Some(id) => send_json(Request::put(&format!("/api/v1/collections/{}/records/{}{}", enc(&name), enc(&id), in_realm('?'))), &r).await,
        None => send_json(Request::post(&format!("/api/v1/collections/{}/records{}", enc(&name), in_realm('?'))), &r).await,
    }
}

pub async fn delete_record(name: String, id: String) -> Result<(), String> {
    empty(Request::delete(&format!("/api/v1/collections/{}/records/{}{}", enc(&name), enc(&id), in_realm('?'))).send().await).await
}

pub async fn record_history(name: String, id: String) -> Result<Vec<c6_api::RecordChange>, String> {
    get_json(format!("/api/v1/collections/{}/records/{}/history{}", enc(&name), enc(&id), in_realm('?'))).await
}

// --- Work (docs/work.md) ---------------------------------------------------

/// Open work (with snoozed), or closed work.
/// Gives an aspect's value its mark (empty: takes it away).
pub async fn set_mark(key: String, mark: String) -> Result<c6_api::marks::Marks, String> {
    send_json(Request::put("/api/v1/marks"), &c6_api::marks::SetMark { key, mark }).await
}

pub fn work_list(closed: bool) -> LocalBoxFuture<'static, Result<Vec<WorkItem>, String>> {
    get_json(format!("/api/v1/work{}", if closed { "?closed=true" } else { "" }))
}

/// A task card's destinations, even when viewed from the all-realms console.
pub fn task_work_list(realm: String) -> LocalBoxFuture<'static, Result<Vec<WorkItem>, String>> {
    get_json(format!("/api/v1/work?realm={}", enc(&realm)))
}

pub fn work_get(id: String) -> LocalBoxFuture<'static, Result<WorkItem, String>> {
    get_json(format!("/api/v1/work/{id}"))
}

/// The open work something belongs to (`session:<id>`, `request:<id>`, …).
pub async fn work_of(reference: String) -> Result<Vec<WorkItem>, String> {
    let q = js_sys::encode_uri_component(&reference).as_string().unwrap_or_default();
    get_json(format!("/api/v1/work/of?ref={q}")).await
}

pub async fn work_add(title: String, done_when: String, attach: Vec<WorkRef>) -> Result<WorkItem, String> {
    let w = c6_api::work::WorkNew { title, done_when, attach, labels: Vec::new() };
    send_json(Request::post("/api/v1/work"), &w).await
}

pub async fn work_patch(id: String, p: c6_api::work::WorkPatch) -> Result<WorkItem, String> {
    send_json(Request::patch(&format!("/api/v1/work/{id}")), &p).await
}

pub async fn work_attach(id: String, reference: String, title: String) -> Result<WorkItem, String> {
    send_json(Request::post(&format!("/api/v1/work/{id}/attach")), &WorkRef { reference, title }).await
}

pub async fn work_detach(id: String, reference: String) -> Result<WorkItem, String> {
    send_json(Request::post(&format!("/api/v1/work/{id}/detach")), &WorkRef { reference, title: String::new() }).await
}

pub async fn work_merge(id: String, from: String) -> Result<WorkItem, String> {
    send_json(Request::post(&format!("/api/v1/work/{id}/merge")), &c6_api::work::WorkMerge { from }).await
}

pub async fn work_refresh(id: String) -> Result<(), String> {
    empty(Request::post(&format!("/api/v1/work/{id}/refresh")).send().await).await
}

/// You've seen how its sessions stand: their finished turns stop asking.
pub async fn work_seen(id: String) -> Result<WorkItem, String> {
    json(Request::post(&format!("/api/v1/work/{id}/seen")).send().await).await
}

pub async fn work_proposals() -> Result<Vec<WorkProposal>, String> {
    json(Request::post("/api/v1/work/proposals").send().await).await
}

/// The first message of a session that picks the work up again.
pub async fn work_pickup(id: String) -> Result<String, String> {
    let v: serde_json::Value = get_json(format!("/api/v1/work/{id}/pickup")).await?;
    Ok(v["text"].as_str().unwrap_or_default().to_owned())
}

pub async fn work_todo_add(id: String, text: String) -> Result<WorkItem, String> {
    send_json(Request::post(&format!("/api/v1/work/{id}/todos")), &c6_api::work::TodoNew { text, ..Default::default() }).await
}

pub async fn work_todo_patch(id: String, todo: String, p: c6_api::work::TodoPatch) -> Result<WorkItem, String> {
    send_json(Request::patch(&format!("/api/v1/work/{id}/todos/{todo}")), &p).await
}

pub async fn work_todo_remove(id: String, todo: String) -> Result<WorkItem, String> {
    json(Request::delete(&format!("/api/v1/work/{id}/todos/{todo}")).send().await).await
}

/// A session's first message for a to-do, and the session to start from.
pub fn work_todo_start(id: String, todo: String) -> LocalBoxFuture<'static, Result<c6_api::work::TodoStart, String>> {
    get_json(format!("/api/v1/work/{id}/todos/{todo}/start"))
}

/// The first message of one session for several to-dos, and where it
/// starts from (docs/batch-starts.md).
pub async fn work_todos_start(id: String, todos: Vec<String>) -> Result<c6_api::work::TodoStart, String> {
    json(Request::get(&format!("/api/v1/work/{id}/todos/start")).query([("todos", todos.join(","))]).send().await).await
}

/// The open task cards of a work's sessions.
pub fn work_cards(id: String) -> LocalBoxFuture<'static, Result<Vec<c6_api::Decision>, String>> {
    get_json(format!("/api/v1/work/{id}/cards"))
}

/// Keeps task cards as a work's to-dos; their ids, in order.
pub async fn work_todos_from_cards(id: String, ids: Vec<i64>) -> Result<Vec<String>, String> {
    let kept: c6_api::work::FromCardsKept =
        send_json(Request::post(&format!("/api/v1/work/{id}/todos/from-cards")), &c6_api::work::FromCards { ids }).await?;
    Ok(kept.todos)
}

/// Starts task cards together: `how` "start" or "here".
pub async fn task_batch(ids: Vec<i64>, how: &str) -> Result<Option<String>, String> {
    let r: c6_api::work::TaskBatchStarted =
        send_json(Request::post("/api/v1/decisions/task-batch"), &c6_api::work::TaskBatch { ids, how: how.to_owned() }).await?;
    Ok(r.session)
}

// --- Goals (docs/goals.md) ------------------------------------------------------

pub async fn goal_set(id: String, text: String) -> Result<c6_api::SessionGoal, String> {
    send_json(Request::put(&format!("/api/v1/sessions/{id}/goal")), &c6_api::GoalSet { text, ..Default::default() }).await
}

/// Pauses, resumes ("active") or stops a session's goal.
pub async fn goal_state(id: String, state: &str) -> Result<(), String> {
    let _: c6_api::SessionGoal =
        send_json(Request::patch(&format!("/api/v1/sessions/{id}/goal")), &c6_api::GoalPatch { state: state.to_owned() }).await?;
    Ok(())
}

pub async fn goal_clear(id: String) -> Result<(), String> {
    empty(Request::delete(&format!("/api/v1/sessions/{id}/goal")).send().await).await
}

pub async fn keep_going(id: String) -> Result<c6_api::SessionIdle, String> {
    get_json(format!("/api/v1/sessions/{id}/keep-going")).await
}

pub async fn set_keep_going(id: String, enabled: bool) -> Result<c6_api::SessionIdle, String> {
    send_json(Request::put(&format!("/api/v1/sessions/{id}/keep-going")), &c6_api::SessionIdleSet { enabled }).await
}

pub async fn set_session_updates(id: String, request: c6_api::UpdatesSet) -> Result<c6_api::SessionUpdates, String> {
    send_json(Request::put(&format!("/api/v1/sessions/{id}/updates")), &request).await
}

pub async fn clear_session_updates(id: String) -> Result<(), String> {
    empty(Request::delete(&format!("/api/v1/sessions/{id}/updates")).send().await).await
}

// --- Capture (docs/capture.md) ------------------------------------------------

/// A to-do on a session's work; the work it went to.
pub async fn session_todo(id: String, text: String, quote: Option<c6_api::work::Quote>) -> Result<c6_api::work::SessionTodoAdded, String> {
    send_json(Request::post(&format!("/api/v1/sessions/{id}/todos")), &c6_api::work::SessionTodo { text, quote }).await
}

pub fn followups(id: String) -> LocalBoxFuture<'static, Result<Vec<c6_api::work::Followup>, String>> {
    get_json(format!("/api/v1/sessions/{id}/followups"))
}

pub async fn followup_add(id: String, text: String, quote: Option<c6_api::work::Quote>) -> Result<c6_api::work::Followup, String> {
    send_json(Request::post(&format!("/api/v1/sessions/{id}/followups")), &c6_api::work::FollowupNew { text, quote }).await
}

pub async fn followup_edit(id: String, followup: String, text: String) -> Result<c6_api::work::Followup, String> {
    send_json(Request::patch(&format!("/api/v1/sessions/{id}/followups/{followup}")), &c6_api::work::FollowupNew { text, quote: None })
        .await
}

pub async fn followup_remove(id: String, followup: String) -> Result<(), String> {
    empty(Request::delete(&format!("/api/v1/sessions/{id}/followups/{followup}")).send().await).await
}

/// Sends follow-ups (all, when `ids` is empty) as one message.
pub async fn followups_send(id: String, ids: Vec<String>) -> Result<(), String> {
    let _: serde_json::Value =
        send_json(Request::post(&format!("/api/v1/sessions/{id}/followups/send")), &c6_api::work::FollowupSend { ids }).await?;
    Ok(())
}

pub async fn followup_to_todo(id: String, followup: String) -> Result<c6_api::work::SessionTodoAdded, String> {
    json(Request::post(&format!("/api/v1/sessions/{id}/followups/{followup}/todo")).send().await).await
}

// --- Documents (docs/docs.md) ------------------------------------------------

pub async fn docs_list(q: &c6_api::docs::DocQuery) -> Result<Vec<c6_api::docs::DocSummary>, String> {
    let mut params = Vec::new();
    if q.archived {
        params.push("archived=true".to_owned());
    }
    for (k, v) in [("kind", &q.kind), ("q", &q.q), ("label", &q.label), ("by", &q.by)] {
        if let Some(v) = v {
            params.push(format!("{k}={}", enc(v)));
        }
    }
    get_json(format!("/api/v1/docs?{}", params.join("&"))).await
}

pub fn doc_get(id: String) -> LocalBoxFuture<'static, Result<c6_api::docs::Doc, String>> {
    get_json(format!("/api/v1/docs/{}", enc(&id)))
}

pub async fn doc_create(n: &c6_api::docs::DocNew) -> Result<c6_api::docs::Doc, String> {
    send_json(Request::post("/api/v1/docs"), n).await
}

/// A picture or file for a document's embed.
pub async fn doc_add_file(id: String, f: &c6_api::docs::DocFileIn) -> Result<c6_api::docs::DocFile, String> {
    send_json(Request::post(&format!("/api/v1/docs/{}/files", enc(&id))), f).await
}

/// carbon6 things as they are now, for ref chips.
pub async fn doc_refs(refs: Vec<String>) -> Result<Vec<c6_api::work::LiveAttached>, String> {
    send_json(Request::post("/api/v1/docs/refs"), &c6_api::docs::RefsIn { refs }).await
}

pub async fn doc_ops(id: String, b: &c6_api::docs::DocBatch) -> Result<c6_api::docs::DocApplied, String> {
    send_json(Request::post(&format!("/api/v1/docs/{}/ops", enc(&id))), b).await
}

pub async fn doc_markdown(id: &str, tab: &str, markdown: &str, rev: i64) -> Result<c6_api::docs::DocApplied, String> {
    send_json(
        Request::post(&format!("/api/v1/docs/{}/markdown", enc(id))),
        &serde_json::json!({"tab": tab, "markdown": markdown, "if_rev": rev}),
    )
    .await
}

pub async fn doc_patch(id: String, p: &c6_api::docs::DocPatch) -> Result<c6_api::docs::Doc, String> {
    send_json(Request::patch(&format!("/api/v1/docs/{}", enc(&id))), p).await
}

/// A small read of a document (`view=outline|block|…`, as a query).
pub fn doc_read(id: &str, query: &str) -> LocalBoxFuture<'static, Result<serde_json::Value, String>> {
    get_json(format!("/api/v1/docs/{}/read?{query}", enc(id)))
}

pub fn doc_history(id: String) -> LocalBoxFuture<'static, Result<Vec<c6_api::docs::DocVersion>, String>> {
    get_json(format!("/api/v1/docs/{}/history", enc(&id)))
}

pub async fn doc_restore(id: String, r: &c6_api::docs::DocRestore) -> Result<c6_api::docs::DocApplied, String> {
    send_json(Request::post(&format!("/api/v1/docs/{}/restore", enc(&id))), r).await
}

// --- Projects (docs/projects.md) -----------------------------------------------

use c6_api::projects::{ProjectItem, ProjectNew, ProjectPatch};

pub fn projects_list(closed: bool) -> LocalBoxFuture<'static, Result<Vec<ProjectItem>, String>> {
    get_json(format!("/api/v1/projects{}", if closed { "?closed=true" } else { "" }))
}

pub fn project_get(id: String) -> LocalBoxFuture<'static, Result<ProjectItem, String>> {
    get_json(format!("/api/v1/projects/{}", enc(&id)))
}

pub async fn project_add(n: &ProjectNew) -> Result<ProjectItem, String> {
    send_json(Request::post("/api/v1/projects"), n).await
}

pub async fn project_patch(id: String, p: &ProjectPatch) -> Result<ProjectItem, String> {
    send_json(Request::patch(&format!("/api/v1/projects/{}", enc(&id))), p).await
}

pub async fn project_contract_set(
    id: String,
    change: &c6_api::project_contract::ContractSet,
) -> Result<c6_api::project_contract::ProjectContract, String> {
    send_json(Request::put(&format!("/api/v1/projects/{}/contract", enc(&id))), change).await
}

pub fn project_lines(id: String) -> LocalBoxFuture<'static, Result<c6_api::lines::LineView, String>> {
    get_json(format!("/api/v1/projects/{}/lines", enc(&id)))
}

pub fn project_principles(id: String) -> LocalBoxFuture<'static, Result<Vec<serde_json::Value>, String>> {
    get_json(format!("/api/v1/projects/{}/principles", enc(&id)))
}

pub fn project_principle_reviews(id: String) -> LocalBoxFuture<'static, Result<serde_json::Value, String>> {
    get_json(format!("/api/v1/projects/{}/principles/reviews", enc(&id)))
}

pub async fn propose_principle(proposal: &c6_api::principles::Proposal) -> Result<c6_api::Decision, String> {
    send_json(Request::post("/api/v1/principles/propose"), proposal).await
}

pub async fn retry_principle_scan(id: &str) -> Result<serde_json::Value, String> {
    send_json(Request::post(&format!("/api/v1/principles/scans/{}/retry", enc(id))), &serde_json::json!({})).await
}

use c6_api::topology::{Batch, Topology};

fn topology_url(realm: &str, path: &str) -> String {
    format!("/api/v1/topologies{path}?realm={}", enc(realm))
}

pub async fn topologies(realm: &str) -> Result<Vec<Topology>, String> {
    get_json(topology_url(realm, "")).await
}

pub async fn topology(realm: &str, id: &str) -> Result<Topology, String> {
    get_json(topology_url(realm, &format!("/{}", enc(id)))).await
}

pub async fn topology_proposals(realm: &str, id: &str) -> Result<Vec<c6_api::Decision>, String> {
    get_json(topology_url(realm, &format!("/{}/proposals", enc(id)))).await
}

pub async fn topology_save(realm: &str, topology: &Topology) -> Result<Topology, String> {
    let request = if topology.id.is_empty() {
        Request::post(&topology_url(realm, ""))
    } else {
        Request::put(&topology_url(realm, &format!("/{}", enc(&topology.id))))
    };
    send_json(request, topology).await
}

pub async fn session_batches(id: &str) -> Result<Option<Vec<Batch>>, String> {
    let response = Request::get(&format!("/api/v1/sessions/{}/batches", enc(id))).send().await;
    // The head returns 403 when the session does not participate in a board.
    if response.as_ref().is_ok_and(|r| r.status() == 403) {
        return Ok(None);
    }
    json(response).await.map(Some)
}

pub async fn project_line_enroll(id: String, input: &c6_api::lines::Enroll) -> Result<c6_api::lines::LineView, String> {
    send_json(Request::post(&format!("/api/v1/projects/{}/lines", enc(&id))), input).await
}

pub async fn project_line_assign(id: String, input: &c6_api::lines::AssignOwner) -> Result<c6_api::lines::LineView, String> {
    send_json(Request::post(&format!("/api/v1/projects/{}/lines/owner", enc(&id))), input).await
}

pub async fn project_work(id: String, work: String, phase: String) -> Result<ProjectItem, String> {
    send_json(
        Request::post(&format!("/api/v1/projects/{}/work", enc(&id))),
        &c6_api::projects::ProjectWorkIn { work, phase, ..Default::default() },
    )
    .await
}

/// Projects an agent finds in your work.
pub async fn project_proposals() -> Result<Vec<c6_api::projects::ProjectProposal>, String> {
    json(Request::post("/api/v1/projects/propose").send().await).await
}

/// A new work item, made in a project (and a phase).
pub async fn project_new_work(id: String, title: String, done_when: String, phase: String) -> Result<ProjectItem, String> {
    send_json(
        Request::post(&format!("/api/v1/projects/{}/work", enc(&id))),
        &c6_api::projects::ProjectWorkIn { work: String::new(), phase, title, done_when },
    )
    .await
}

/// A session joins the project as a quick session (one serving work can't).
pub async fn project_session_add(id: String, session: String) -> Result<ProjectItem, String> {
    send_json(Request::post(&format!("/api/v1/projects/{}/sessions", enc(&id))), &c6_api::projects::ProjectSessionIn { session }).await
}

pub async fn project_detach(id: String, d: &c6_api::projects::ProjectDetach) -> Result<ProjectItem, String> {
    send_json(Request::post(&format!("/api/v1/projects/{}/detach", enc(&id))), d).await
}

pub async fn project_merge(id: String, from: String) -> Result<ProjectItem, String> {
    send_json(Request::post(&format!("/api/v1/projects/{}/merge", enc(&id))), &c6_api::projects::ProjectMerge { from }).await
}

pub async fn project_doc(id: String, doc: String, role: String) -> Result<ProjectItem, String> {
    send_json(Request::post(&format!("/api/v1/projects/{}/docs", enc(&id))), &c6_api::projects::ProjectDocIn { doc, role }).await
}

pub async fn project_link(id: String, reference: String, title: String) -> Result<ProjectItem, String> {
    send_json(Request::post(&format!("/api/v1/projects/{}/links", enc(&id))), &c6_api::projects::ProjectLinkIn { reference, title }).await
}

pub async fn project_refresh(id: String) -> Result<(), String> {
    empty(Request::post(&format!("/api/v1/projects/{}/refresh", enc(&id))).send().await).await
}

pub async fn project_phases(id: String, c: &c6_api::projects::PhaseIn) -> Result<ProjectItem, String> {
    send_json(Request::post(&format!("/api/v1/projects/{}/phases", enc(&id))), c).await
}

pub async fn project_plan(id: String, q: &c6_api::projects::ProjectPlanIn) -> Result<c6_api::projects::ProjectStart, String> {
    send_json(Request::post(&format!("/api/v1/projects/{}/plan", enc(&id))), q).await
}

pub async fn project_proposed(id: String, proposal: String, accept: bool) -> Result<ProjectItem, String> {
    send_json(Request::post(&format!("/api/v1/projects/{}/proposed", enc(&id))), &c6_api::projects::ProposedIn { proposal, accept }).await
}

/// The project a session is a quick session of (docs/projects.md §3.1).
pub async fn project_of_session(session: String) -> Result<Option<ProjectItem>, String> {
    let list: Vec<ProjectItem> = get_json(format!("/api/v1/projects/of-session/{}", enc(&session))).await?;
    Ok(list.into_iter().next())
}

/// Archives a project's quick session.
pub async fn project_session_archive(id: String, session: String) -> Result<ProjectItem, String> {
    json(Request::post(&format!("/api/v1/projects/{}/sessions/{}/archive", enc(&id), enc(&session))).send().await).await
}

/// Keeps a project's quick session as work: the new work item.
pub async fn project_session_promote(id: String, session: String) -> Result<WorkItem, String> {
    json(Request::post(&format!("/api/v1/projects/{}/sessions/{}/promote", enc(&id), enc(&session))).send().await).await
}

/// The realm's deck themes (docs/docs.md §5).
pub fn deck_themes() -> LocalBoxFuture<'static, Result<Vec<c6_api::slides::DeckTheme>, String>> {
    get_json("/api/v1/decks/themes")
}

pub async fn set_deck_themes(list: &[c6_api::slides::DeckTheme]) -> Result<(), String> {
    empty(Request::put("/api/v1/decks/themes").json(&list).map_err(|e| e.to_string())?.send().await).await
}

pub async fn doc_export(id: String, format: String) -> Result<c6_api::docs::DocExport, String> {
    send_json(Request::post(&format!("/api/v1/docs/{}/export", enc(&id))), &c6_api::docs::DocExportIn { format }).await
}

pub fn doc_exports(id: String) -> LocalBoxFuture<'static, Result<Vec<c6_api::docs::DocExport>, String>> {
    get_json(format!("/api/v1/docs/{}/exports", enc(&id)))
}

/// A document's Google file and the realm's Google accounts for documents.
pub fn doc_google(id: String) -> LocalBoxFuture<'static, Result<c6_api::docs::DocGoogle, String>> {
    get_json(format!("/api/v1/docs/{}/google", enc(&id)))
}

pub async fn doc_to_google(id: String, g: c6_api::docs::GoogleExportIn) -> Result<c6_api::docs::GoogleFile, String> {
    send_json(Request::post(&format!("/api/v1/docs/{}/google", enc(&id))), &g).await
}

/// A Google sign-in for documents: where to go (coming back to `back`).
pub async fn docs_google_connect(back: String, settings: bool) -> Result<String, String> {
    let q = if settings { in_realm('?') } else { String::new() };
    let v: serde_json::Value =
        send_json(Request::post(&format!("/api/v1/docs/google/connect{q}")), &c6_api::docs::GoogleConnect { back }).await?;
    Ok(v["authorize_url"].as_str().unwrap_or_default().to_owned())
}

pub async fn docs_google_accounts() -> Result<Vec<c6_api::OAuthAccount>, String> {
    get_json(format!("/api/v1/docs/google/accounts{}", in_realm('?'))).await
}

pub async fn docs_google_remove(id: String) -> Result<(), String> {
    empty(Request::delete(&format!("/api/v1/docs/google/accounts/{}{}", enc(&id), in_realm('?'))).send().await).await
}

pub async fn doc_import(i: &c6_api::docs::DocImport) -> Result<c6_api::docs::Doc, String> {
    send_json(Request::post("/api/v1/docs/import"), i).await
}

/// The decks app's decks still to come in (docs/docs.md §13).
pub fn decks_bring_status() -> LocalBoxFuture<'static, Result<serde_json::Value, String>> {
    get_json("/api/v1/decks/bring-in")
}

pub async fn decks_bring_in() -> Result<serde_json::Value, String> {
    json(Request::post("/api/v1/decks/bring-in").send().await).await
}

pub fn doc_threads(id: String) -> LocalBoxFuture<'static, Result<Vec<c6_api::docs::DocThread>, String>> {
    get_json(format!("/api/v1/docs/{}/threads", enc(&id)))
}

pub async fn doc_thread_new(id: String, t: &c6_api::docs::ThreadNew) -> Result<c6_api::docs::DocThread, String> {
    send_json(Request::post(&format!("/api/v1/docs/{}/threads", enc(&id))), t).await
}

pub async fn doc_thread_reply(id: String, thread: String, c: &c6_api::docs::CommentNew) -> Result<c6_api::docs::DocThread, String> {
    send_json(Request::post(&format!("/api/v1/docs/{}/threads/{}/comments", enc(&id), enc(&thread))), c).await
}

/// Your comment's new text (while no agent has received it).
pub async fn doc_comment_edit(id: String, thread: String, comment: String, text: String) -> Result<c6_api::docs::DocThread, String> {
    let url = format!("/api/v1/docs/{}/threads/{}/comments/{}", enc(&id), enc(&thread), enc(&comment));
    send_json(Request::patch(&url), &c6_api::docs::CommentEdit { text }).await
}

/// Deletes your comment (while no agent has received it); a thread's only
/// comment takes the thread with it.
pub async fn doc_comment_delete(id: String, thread: String, comment: String) -> Result<(), String> {
    empty(Request::delete(&format!("/api/v1/docs/{}/threads/{}/comments/{}", enc(&id), enc(&thread), enc(&comment))).send().await).await
}

/// Sends comment threads to an agent together (`threads` empty: all your
/// open ones not sent yet).
pub async fn doc_threads_send(id: String, threads: Vec<String>) -> Result<Vec<c6_api::docs::DocThread>, String> {
    send_json(Request::post(&format!("/api/v1/docs/{}/threads/send", enc(&id))), &c6_api::docs::ThreadsSend { threads }).await
}

pub async fn doc_thread_resolve(id: String, thread: String) -> Result<c6_api::docs::DocThread, String> {
    json(Request::post(&format!("/api/v1/docs/{}/threads/{}/resolve", enc(&id), enc(&thread))).send().await).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placement_candidates_allow_scratch_without_a_remote() {
        let candidates: PlacementCandidates = serde_json::from_value(serde_json::json!({"remote": null, "folders": []})).unwrap();
        assert!(candidates.remote.is_none());
        assert!(candidates.folders.is_empty());
    }

    #[test]
    fn target_placement_sends_complete_destination_and_explicit_consent() {
        let request = PlacementRequest {
            expected_place_seq: 23,
            action: PlacementAction::Target {
                worker: "worker-id".into(),
                cwd: "/repo/existing-worktree".into(),
                clone: false,
                worktree: None,
                copy_scratch: false,
            },
        };
        assert_eq!(
            serde_json::to_value(request).unwrap(),
            serde_json::json!({"expected_place_seq": 23, "kind": "target", "worker": "worker-id", "cwd": "/repo/existing-worktree", "clone": false, "worktree": null, "copy_scratch": false}),
        );
    }

    #[test]
    fn ordinary_live_frames_do_not_invalidate_reconnect_subscribers() {
        let owner = Owner::new();
        owner.with(|| {
            let (connected, set_connected) = signal(false);
            let reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let fetched = {
                let reads = reads.clone();
                Memo::new(move |_| {
                    connected.track();
                    reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                })
            };
            assert_eq!(fetched.get_untracked(), 0);
            connection_state(connected, set_connected, true);
            assert_eq!(fetched.get_untracked(), 1, "the first connection reloads its resources");
            for _ in 0..100 {
                connection_state(connected, set_connected, true);
                assert_eq!(fetched.get_untracked(), 1, "workers, sessions, marks and attention are not reconnects");
            }
            connection_state(connected, set_connected, false);
            assert_eq!(fetched.get_untracked(), 2, "disconnection is still observable");
            connection_state(connected, set_connected, false);
            assert_eq!(fetched.get_untracked(), 2, "failed retries do not pretend the connection changed");
            connection_state(connected, set_connected, true);
            assert_eq!(fetched.get_untracked(), 3, "a real reconnect still reloads its resources");
        });
    }
}
