//! Test support: a scripted OpenAI-compatible server, and waiting on
//! conditions (docs/testing.md).

pub mod s3;
pub mod wait;
pub use s3::MockS3;
pub use wait::{eventually, eventually_or, have, need, port, runnable, within};

/// Raise this test process's soft open-file limit, if possible, before its
/// parallel tests start. This is only for test harness startup hooks.
#[cfg(unix)]
pub fn raise_open_file_limit() {
    // SAFETY: getrlimit/setrlimit operate on this process's resource limits.
    unsafe {
        let mut limit = std::mem::MaybeUninit::<libc::rlimit>::uninit();
        if libc::getrlimit(libc::RLIMIT_NOFILE, limit.as_mut_ptr()) != 0 {
            return;
        }
        let mut limit = limit.assume_init();
        let desired = 10_240 as libc::rlim_t;
        if limit.rlim_cur >= desired {
            return;
        }
        limit.rlim_cur = desired.min(limit.rlim_max);
        let _ = libc::setrlimit(libc::RLIMIT_NOFILE, &limit);
    }
}

use std::collections::VecDeque;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};
use tokio::sync::Notify;

/// How the head's call that names a session starts (c6_api::prompts::NAME).
/// It comes whenever a session's first turn ends, in no order a test
/// sets: it takes only a step pushed about it (`push_about(NAMING, …)`),
/// else it fails at once (400) and isn't in `requests()`.
pub const NAMING: &str = "Name this conversation";

#[derive(Clone, Debug)]
pub enum Reply {
    Text(String),
    /// Reasoning, then partial text cut off at the output token limit.
    Truncated {
        reasoning: String,
        text: String,
    },
    /// (name, arguments JSON) per call.
    ToolCalls(Vec<(String, String)>),
    Status(u16),
    /// An HTTP error with the provider's explanation.
    Error(u16, String),
    /// A status the client may retry at once (`retry-after: 0`), so its
    /// retries take no time.
    Retry(u16),
    /// Half of the text, then the provider's error in the stream (a
    /// response that breaks off).
    Broken(String),
}

struct Step {
    reply: Reply,
    /// If set, the first chunk is sent, then the response waits for this.
    gate: Option<Arc<Notify>>,
    /// If not empty, only for a request whose messages contain all of these.
    about: Vec<String>,
}

#[derive(Default)]
struct Inner {
    script: Mutex<VecDeque<Step>>,
    requests: Mutex<Vec<(Value, axum::http::HeaderMap)>>,
    requests_changed: Notify,
    /// Each request as it was answered, one line: for a test's failure.
    log: Mutex<Vec<String>>,
    /// Report the request's own size as its prompt tokens (`real_usage`),
    /// not a fixed 100.
    real_usage: std::sync::atomic::AtomicBool,
}

#[derive(Clone)]
pub struct MockLlm {
    pub addr: SocketAddr,
    inner: Arc<Inner>,
    server: Arc<tokio::task::AbortHandle>,
}

impl MockLlm {
    pub async fn start() -> Self {
        let inner = Arc::new(Inner::default());
        let app = Router::new()
            .route("/v1/chat/completions", post(completions))
            .route("/v1/models", get(|| async { Json(json!({"data": [{"id": "mock-1"}, {"id": "mock-2"}]})) }))
            .route("/v1/embeddings", post(embeddings))
            .route("/v1/audio/transcriptions", post(transcriptions))
            .with_state(inner.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() }).abort_handle();
        Self { addr, inner, server: Arc::new(server) }
    }

    /// Stops listening, as a server that went away: new connections are
    /// refused.
    pub fn stop(&self) {
        self.server.abort();
    }

    /// From now on, report each request's prompt tokens from its size (about
    /// 3.5 characters a token), as a provider would: for tests of what
    /// happens as a conversation grows (trimming, compaction).
    pub fn real_usage(&self) {
        self.inner.real_usage.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn base_url(&self) -> String {
        format!("http://{}/v1", self.addr)
    }

    pub fn push(&self, reply: Reply) {
        self.inner.script.lock().unwrap().push_back(Step { reply, gate: None, about: Vec::new() });
    }

    /// Queues a reply for the first request whose messages contain `about`,
    /// whenever it comes (for callers whose order isn't the test's).
    pub fn push_about(&self, about: &str, reply: Reply) {
        self.push_about_all(&[about], reply);
    }

    /// Queues a reply for the first request whose messages contain all of
    /// `about` (the kind of call, and what it's about).
    pub fn push_about_all(&self, about: &[&str], reply: Reply) {
        let about = about.iter().map(|a| a.to_string()).collect();
        self.inner.script.lock().unwrap().push_back(Step { reply, gate: None, about });
    }

    /// Queues a reply that stalls after its first chunk until the returned
    /// handle is notified.
    pub fn push_gated(&self, reply: Reply) -> Arc<Notify> {
        let gate = Arc::new(Notify::new());
        self.inner.script.lock().unwrap().push_back(Step { reply, gate: Some(gate.clone()), about: Vec::new() });
        gate
    }

    /// `push_gated` for the first request whose messages contain `about`.
    pub fn push_gated_about(&self, about: &str, reply: Reply) -> Arc<Notify> {
        let gate = Arc::new(Notify::new());
        self.inner.script.lock().unwrap().push_back(Step { reply, gate: Some(gate.clone()), about: vec![about.to_owned()] });
        gate
    }

    pub fn requests(&self) -> Vec<Value> {
        self.inner.requests.lock().unwrap().iter().map(|(body, _)| body.clone()).collect()
    }

    /// Waits for a particular request to arrive (0 is the first request).
    /// The reply may still be gated. Returns its HTTP headers as received.
    pub async fn request_headers(&self, index: usize) -> axum::http::HeaderMap {
        within("a mock model request", async {
            loop {
                let changed = self.inner.requests_changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if let Some((_, headers)) = self.inner.requests.lock().unwrap().get(index) {
                    return headers.clone();
                }
                changed.await;
            }
        })
        .await
    }

    /// What each request asked (its model and the start of its last
    /// message) and how it was answered, one per line: for a test to show
    /// when a wait for a model's answer fails.
    pub fn log(&self) -> String {
        self.inner.log.lock().unwrap().join("\n")
    }
}

/// A transcript (whatever the audio), with timestamps.
async fn transcriptions(body: axum::body::Bytes) -> Json<Value> {
    let multipart = String::from_utf8_lossy(&body).contains("name=\"file\"");
    Json(
        json!({"text": "hello from paris", "segments": [{"start": 0.0, "text": " hello"}, {"start": 61.5, "text": " from paris"}], "multipart": multipart}),
    )
}

/// Embeddings by hashed words (64 dimensions): texts sharing words are
/// near each other, which is enough to test search by meaning. Words are
/// cut to 5 letters, so "deployment" and "deploying" count as one.
async fn embeddings(Json(body): Json<Value>) -> Json<Value> {
    let inputs: Vec<String> = match &body["input"] {
        Value::Array(a) => a.iter().map(|v| v.as_str().unwrap_or("").to_owned()).collect(),
        v => vec![v.as_str().unwrap_or("").to_owned()],
    };
    let data: Vec<Value> = inputs
        .iter()
        .enumerate()
        .map(|(i, t)| {
            let mut v = [0f32; 64];
            for w in t.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|w| w.len() > 2) {
                let stem: String = w.chars().take(5).collect();
                let h = stem.bytes().fold(5381u64, |h, b| h.wrapping_mul(33) ^ b as u64);
                v[(h % 64) as usize] += 1.0;
            }
            json!({"index": i, "embedding": v.to_vec()})
        })
        .collect();
    Json(json!({"data": data, "model": body["model"]}))
}

async fn completions(State(inner): State<Arc<Inner>>, headers: axum::http::HeaderMap, Json(body): Json<Value>) -> Response {
    let messages = body["messages"].to_string();
    let size = (body.to_string().chars().count() as u64 * 2).div_ceil(7);
    let asked: String = {
        let last = body["messages"].as_array().and_then(|m| m.last()).map(|m| m["content"].to_string()).unwrap_or_default();
        format!("{} {}", body["model"].as_str().unwrap_or("?"), last.chars().take(160).collect::<String>())
    };
    let naming = messages.contains(NAMING);
    let step = {
        let mut script = inner.script.lock().unwrap();
        let at = script.iter().position(|s| {
            // Naming includes the conversation's text too. A foreground
            // selector matching that text is not an explicit naming script.
            (!naming || s.about.iter().any(|a| a.contains(NAMING))) && s.about.iter().all(|a| messages.contains(a.as_str()))
        });
        at.and_then(|i| script.remove(i))
    };
    if !naming || step.is_some() {
        inner.requests.lock().unwrap().push((body, headers));
        inner.requests_changed.notify_waiters();
    }
    let answered = match &step {
        Some(s) => format!("{:?}", s.reply).chars().take(120).collect(),
        None if naming => "a session's name, not scripted (400)".to_owned(),
        None => "script exhausted (500)".to_owned(),
    };
    {
        let mut log = inner.log.lock().unwrap();
        let n = log.len() + 1;
        log.push(format!("{n}. {asked}\n   -> {answered}"));
    }
    let Some(step) = step else {
        if naming {
            return (axum::http::StatusCode::BAD_REQUEST, "no name scripted").into_response();
        }
        return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "mock script exhausted").into_response();
    };
    let chunks = match step.reply {
        Reply::Error(code, body) => return (axum::http::StatusCode::from_u16(code).unwrap(), body).into_response(),
        Reply::Status(code) => return axum::http::StatusCode::from_u16(code).unwrap().into_response(),
        Reply::Retry(code) => return (axum::http::StatusCode::from_u16(code).unwrap(), [("retry-after", "0")]).into_response(),
        Reply::Text(text) => {
            let mid = text.char_indices().nth(text.chars().count() / 2).map(|(i, _)| i).unwrap_or(0);
            vec![delta(json!({"role": "assistant", "content": &text[..mid]})), delta(json!({"content": &text[mid..]})), finish("stop")]
        }
        Reply::Truncated { reasoning, text } => {
            vec![delta(json!({"role": "assistant", "reasoning": reasoning})), delta(json!({"content": text})), finish("length")]
        }
        Reply::Broken(text) => {
            let mid = text.char_indices().nth(text.chars().count() / 2).map(|(i, _)| i).unwrap_or(0);
            vec![delta(json!({"role": "assistant", "content": &text[..mid]})), json!({"error": {"message": "overloaded"}})]
        }
        Reply::ToolCalls(calls) => {
            let mut v = vec![delta(json!({"role": "assistant", "content": null}))];
            for (i, (name, args)) in calls.iter().enumerate() {
                v.push(delta(json!({"tool_calls": [{"index": i, "id": format!("call_{i}_{name}"), "type": "function", "function": {"name": name, "arguments": ""}}]})));
                v.push(delta(json!({"tool_calls": [{"index": i, "function": {"arguments": args}}]})));
            }
            v.push(finish("tool_calls"));
            v
        }
    };
    let prompt = if inner.real_usage.load(std::sync::atomic::Ordering::SeqCst) { size } else { 100 };
    let usage = json!({"choices": [], "usage": {"prompt_tokens": prompt, "completion_tokens": 10,
                       "prompt_tokens_details": {"cached_tokens": prompt * 4 / 5}}});
    let gate = step.gate;
    let stream = async_stream(chunks, usage, gate);
    Response::builder().header("content-type", "text/event-stream").body(Body::from_stream(stream)).unwrap()
}

fn delta(d: Value) -> Value {
    json!({"choices": [{"index": 0, "delta": d, "finish_reason": null}]})
}

fn finish(reason: &str) -> Value {
    json!({"choices": [{"index": 0, "delta": {}, "finish_reason": reason}]})
}

fn async_stream(chunks: Vec<Value>, usage: Value, gate: Option<Arc<Notify>>) -> impl futures::Stream<Item = Result<Bytes, Infallible>> {
    let mut frames: Vec<String> = chunks.iter().chain(std::iter::once(&usage)).map(|c| format!("data: {c}\n\n")).collect();
    frames.push("data: [DONE]\n\n".into());
    futures::stream::unfold((frames.into_iter().enumerate(), gate), |(mut it, gate)| async move {
        let (i, frame) = it.next()?;
        if i == 1
            && let Some(g) = &gate
        {
            g.notified().await;
        } else if i > 0 {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        Some((Ok(Bytes::from(frame)), (it, gate)))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn naming_does_not_consume_scoped_foreground_replies() {
        let inner = Arc::new(Inner::default());
        inner.script.lock().unwrap().push_back(Step { reply: Reply::Status(201), gate: None, about: vec!["lead-control".into()] });
        let naming = json!({"model": "m", "messages": [{"role": "user", "content": format!("{NAMING}: lead-control")}]});
        let reply = completions(State(inner.clone()), axum::http::HeaderMap::new(), Json(naming.clone())).await;
        assert_eq!(reply.status(), axum::http::StatusCode::BAD_REQUEST);
        assert!(inner.requests.lock().unwrap().is_empty());
        assert_eq!(inner.script.lock().unwrap().len(), 1);

        let foreground = json!({"model": "m", "messages": [{"role": "user", "content": "lead-control"}]});
        let reply = completions(State(inner.clone()), axum::http::HeaderMap::new(), Json(foreground)).await;
        assert_eq!(reply.status(), axum::http::StatusCode::CREATED);
        assert!(inner.script.lock().unwrap().is_empty());
        assert_eq!(inner.requests.lock().unwrap().len(), 1);

        inner.script.lock().unwrap().push_back(Step {
            reply: Reply::Status(202),
            gate: None,
            about: vec![NAMING.into(), "lead-control".into()],
        });
        let reply = completions(State(inner.clone()), axum::http::HeaderMap::new(), Json(naming)).await;
        assert_eq!(reply.status(), axum::http::StatusCode::ACCEPTED);
        assert!(inner.script.lock().unwrap().is_empty());
        assert_eq!(inner.requests.lock().unwrap().len(), 2);
    }
}
