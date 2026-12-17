//! Pools (docs/pools.md): connections made of other connections, for what
//! runs in the head (the memex, the assistant and model-backed tasks). Which member
//! takes a call is `c6_llm::pool`'s; the head keeps one pool per pool
//! connection, with its members as configured, and gives them credentials.
//! Sessions don't use pools: their workers dial their connection
//! themselves.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

use c6_api as api;
use c6_llm::LlmError;
use c6_llm::pool::{Endpoint, Member, Pool};
use c6_proto::CredentialRequest;
use futures::StreamExt;
use tracing::warn;

use crate::store::ConnectionRow;
use crate::{HeadState, bad_request};

/// The connection kind.
pub const KIND: &str = "pool";
/// The most calls at once a member may take.
pub const MAX_SLOTS: u32 = 64;

/// The head's pools, by connection id.
#[derive(Default)]
pub struct Pools {
    pools: Mutex<HashMap<String, Arc<Pool>>>,
}

/// Members' credentials, as the head gives them to itself.
struct Dial {
    head: Weak<HeadState>,
}

#[async_trait::async_trait]
impl c6_llm::pool::Dial for Dial {
    fn chatgpt_limits_hook(&self, member: &str) -> Option<c6_llm::openai_responses::ChatGptLimitsHook> {
        let st = self.head.upgrade()?;
        crate::quotas::chatgpt_hook(&st, member)
    }

    async fn endpoint(&self, member: &str) -> Result<Endpoint, LlmError> {
        let st = self.head.upgrade().ok_or_else(|| LlmError::Unavailable("the head stopped".into()))?;
        let req = CredentialRequest { connection_id: member.to_owned(), ..Default::default() };
        let g = crate::sessions::credential_for(&st, None, "head", req).await;
        if !g.error.is_empty() {
            return Err(LlmError::Config(format!("pool member {member}: {}", g.error)));
        }
        Ok(Endpoint { kind: g.kind, base_url: g.base_url, bearer: g.bearer, headers: g.headers, context_window: g.context_window })
    }
}

/// A pool connection's members, as saved.
pub fn members(c: &ConnectionRow) -> Vec<api::PoolMember> {
    serde_json::from_str(&c.members).unwrap_or_default()
}

/// The pool a connection is, if it is one, with its members as configured
/// now (a member since deleted is left out).
pub async fn get(st: &HeadState, id: &str) -> anyhow::Result<Option<Arc<Pool>>> {
    let Some(c) = st.store.connection(id).await?.filter(|c| c.kind == KIND) else { return Ok(None) };
    let mut list = Vec::new();
    for m in members(&c) {
        match st.store.connection(&m.connection_id).await? {
            Some(mc) => list.push(Member { id: mc.id, slots: m.slots, realms: serde_json::from_str(&mc.realms).unwrap_or_default() }),
            None => warn!(pool = %c.name, member = %m.connection_id, "a pool's member is gone"),
        }
    }
    let mut pools = st.pools.pools.lock().unwrap();
    let pool = pools.entry(c.id.clone()).or_insert_with(|| {
        let head = st.arc().map(|a| Arc::downgrade(&a)).unwrap_or_default();
        Pool::new(&c.id, Vec::new(), Arc::new(Dial { head }))
    });
    pool.set_members(list);
    pool.set_context_window(c.context_window.unwrap_or_default() as u64);
    Ok(Some(pool.clone()))
}

/// A model client for something the head runs in `realm`: through the pool
/// when the connection is one, else with its own credentials. Its calls
/// show in the activity panel as `origin`.
pub async fn client(
    st: &HeadState,
    connection_id: &str,
    realm: &str,
    origin: c6_llm::activity::Origin,
) -> anyhow::Result<Box<dyn c6_llm::ModelClient>> {
    if let Some(pool) = get(st, connection_id).await? {
        return Ok(Box::new(c6_llm::pool::PoolClient::new(pool, realm, origin)));
    }
    if crate::aliases::get(&st.store, connection_id).await?.is_some() {
        let head = st.arc().ok_or_else(|| anyhow::anyhow!("the head stopped"))?;
        return Ok(Box::new(AliasClient {
            head,
            connection_id: connection_id.into(),
            realm: realm.into(),
            origin,
            history: Default::default(),
        }));
    }
    // Claude Code answers through the `claude` on the head machine.
    if st.store.connection(connection_id).await?.is_some_and(|c| c.kind == "claude_code") {
        let bin = st.claude_bin().ok_or_else(|| anyhow::anyhow!("{}", NO_CLAUDE))?;
        crate::claude_auth::ensure_ready(st, connection_id).await?;
        let head = st.arc().ok_or_else(|| anyhow::anyhow!("the head stopped"))?;
        return Ok(c6_llm::activity::track(Box::new(ClaudeClient { head, bin, realm: realm.into(), id: connection_id.into() }), origin));
    }
    let g = crate::sessions::head_credential(st, realm, connection_id).await;
    anyhow::ensure!(g.error.is_empty(), "{}", g.error);
    let mut client = c6_llm::client_for(&g.kind, &g.base_url, &g.bearer, g.headers)?;
    if g.kind == "chatgpt"
        && let Some(hook) = crate::quotas::chatgpt_hook(st, connection_id)
    {
        client.set_chatgpt_limits_hook(hook);
    }
    Ok(c6_llm::activity::track(client, origin))
}

struct ClaudeClient {
    head: Arc<HeadState>,
    bin: std::path::PathBuf,
    realm: String,
    id: String,
}

#[async_trait::async_trait]
impl c6_llm::ModelClient for ClaudeClient {
    async fn stream(&self, req: &c6_llm::ModelRequest) -> Result<c6_llm::EventStream, LlmError> {
        // Fetch for each call: clients may survive an edit or a rejection.
        let g =
            crate::claude_auth::head_credential(&self.head, &self.realm, &self.id).await.map_err(|e| LlmError::Config(e.to_string()))?;
        let cli = c6_worker::hosted::ClaudeOnce::new(self.bin.clone()).with_token(g.claude_oauth_token);
        let stream = cli.stream(req).await;
        use crate::claude_auth as auth;
        let outcome = match &stream {
            Ok(_) => Some(auth::Outcome::Accepted),
            Err(LlmError::Http { status: 401, .. }) => Some(auth::Outcome::Rejected),
            Err(LlmError::Config(message)) if message == &c6_worker::claude_code::MissingBubblewrap::here().to_string() => {
                Some(auth::Outcome::HeadBubblewrap { cli_rejected: true })
            }
            _ => None,
        };
        if let Some(outcome) = outcome {
            auth::record(&self.head, &self.id, &g.claude_credential_revision, outcome, &self.realm, auth::HEAD, auth::head_os_user()).await;
        }
        stream
    }
}

struct AliasClient {
    head: Arc<HeadState>,
    connection_id: String,
    realm: String,
    origin: c6_llm::activity::Origin,
    history: Arc<c6_llm::replay::AliasHistory>,
}

#[async_trait::async_trait]
impl c6_llm::ModelClient for AliasClient {
    async fn stream(&self, req: &c6_llm::ModelRequest) -> Result<c6_llm::EventStream, LlmError> {
        let g = crate::sessions::head_credential(&self.head, &self.realm, &self.connection_id).await;
        if !g.error.is_empty() {
            return Err(LlmError::Config(g.error));
        }
        let mut client = c6_llm::client_for(&g.kind, &g.base_url, &g.bearer, g.headers)?;
        let mut req = req.clone();
        let replay = self.history.prepare(&mut req, &self.connection_id, &g.kind, &g.resolved_connection_id);
        if g.kind == "chatgpt" {
            if let Some(hook) = crate::quotas::chatgpt_hook(&self.head, &g.resolved_connection_id) {
                client.set_chatgpt_limits_hook(hook);
            }
            if let Some(key) = &req.cache_key {
                req.cache_key = Some(format!("{key}:{}", g.resolved_connection_id));
            }
        }
        let origin = c6_llm::activity::Origin {
            connection: g.resolved_connection_id.clone(),
            via: self.connection_id.clone(),
            ..self.origin.clone()
        };
        let stream = replay.track(c6_llm::activity::track(client, origin).stream(&req).await?);
        let account = c6_llm::ModelAccount {
            resolved_connection_id: g.resolved_connection_id,
            resolved_connection_name: g.resolved_connection_name,
            alias_connection_name: g.alias_connection_name,
        };
        Ok(futures::stream::iter([Ok(c6_llm::ModelEvent::Account(account))]).chain(stream).boxed())
    }
}

const NO_CLAUDE: &str = "Claude Code (`claude`) is not on the head machine's PATH";

/// Why the head can't ask `connection_id` a one-off question itself, if it
/// can't: a Claude Code connection with no `claude` on the head machine.
pub async fn cannot_answer(st: &HeadState, connection_id: &str) -> Option<String> {
    let connections = st.store.connections().await.ok()?;
    let c = connections.iter().find(|c| c.id == connection_id)?;
    (c.kind == "claude_code" && st.claude_bin().is_none()).then(|| format!("{} runs on Claude Code, and {NO_CLAUDE}", c.name))
}

/// A recorded or per-turn window for a head session. Pools use the
/// smallest member window; a connection setting wins.
pub async fn context_window(st: &HeadState, model: &c6_proto::ModelSpec, realm: &str) -> u64 {
    let built_in = c6_llm::window::built_in(&model.connection_kind, &model.model);
    if let Ok(Some(pool)) = get(st, &model.connection_id).await {
        return pool.known_context_window(&model.model, realm).await.unwrap_or(built_in);
    }
    if model.connection_kind == "claude_code" {
        return built_in;
    }
    let g = crate::sessions::head_credential(st, realm, &model.connection_id).await;
    if !g.error.is_empty() {
        return built_in;
    }
    let id = if g.is_alias { &g.resolved_connection_id } else { &model.connection_id };
    let endpoint = Endpoint { kind: g.kind, base_url: g.base_url, bearer: g.bearer, headers: g.headers, context_window: g.context_window };
    c6_llm::window::known(id, &model.model, &endpoint).await.unwrap_or(built_in)
}

/// Checks a pool's members before they are saved: other connections (by
/// id or name), not pools nor Claude Code, each once, with 1 to 64 calls at
/// once. The members, by id.
pub async fn check_members(st: &HeadState, pool_id: &str, members: &[api::PoolMember]) -> anyhow::Result<Vec<api::PoolMember>> {
    if members.is_empty() {
        return Err(bad_request("a pool needs at least one member"));
    }
    let connections = st.store.connections().await?;
    let mut out: Vec<api::PoolMember> = Vec::new();
    for m in members {
        let want = m.connection_id.trim();
        let c = connections
            .iter()
            .find(|c| c.id == want || c.name == want)
            .ok_or_else(|| bad_request(format!("a pool's member: no connection {want:?}")))?;
        if c.kind == KIND || c.id == pool_id {
            return Err(bad_request(format!("{} is a pool: a pool's members are other connections", c.name)));
        }
        if c.kind == crate::aliases::KIND {
            return Err(bad_request(format!("{} is an alias: choose a concrete account as a pool member", c.name)));
        }
        if c.kind == "claude_code" {
            return Err(bad_request(format!("{} is Claude Code, which runs on workers: a pool's members are API connections", c.name)));
        }
        if !(1..=MAX_SLOTS).contains(&m.slots) {
            return Err(bad_request(format!("{}: calls at once is 1 to {MAX_SLOTS}", c.name)));
        }
        if out.iter().any(|o| o.connection_id == c.id) {
            return Err(bad_request(format!("{} is in the pool twice", c.name)));
        }
        out.push(api::PoolMember { connection_id: c.id.clone(), slots: m.slots });
    }
    Ok(out)
}

/// Refuses a pool where a worker dials the connection (sessions, routing
/// rules): pools are for what runs in the head.
pub fn not_for_sessions(c: &ConnectionRow, what: &str) -> anyhow::Result<()> {
    if c.kind == KIND {
        return Err(bad_request(format!(
            "{what}: {} is a pool for head-side model calls (the memex, the assistant, suggestions, work and projects); sessions dial their \
             connection from their worker, so choose one of its members",
            c.name
        )));
    }
    Ok(())
}

/// The models a pool offers: each member's, together.
pub async fn models(st: &HeadState, c: &ConnectionRow, fresh: bool) -> anyhow::Result<Vec<String>> {
    let mut all = Vec::new();
    for m in members(c) {
        let generation = st.models.generation();
        let Some(mc) = st.store.connection(&m.connection_id).await? else { continue };
        let listed = if fresh {
            crate::api::list_connection_models(st, &mc).await
        } else {
            crate::api::connection_models_of(st, &mc, generation).await
        };
        match listed {
            Ok(models) => all.extend(models),
            Err(e) => warn!(pool = %c.name, member = %mc.name, "a pool member's models: {}", e.1),
        }
    }
    all.sort();
    all.dedup();
    Ok(all)
}
