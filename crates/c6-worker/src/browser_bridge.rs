//! Chrome native messaging uses the same little-endian length + JSON on both
//! sides of the host. Only the worker interprets frames, one RPC at a time.
use std::fs::{self, File};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

const HOST: &str = "dev.carbon6.browser";
const MAX_REQUEST: usize = 1024 * 1024; // Chrome's host-to-extension limit
const MAX_REPLY: usize = 32 * MAX_REQUEST;

fn uid() -> u32 {
    // SAFETY: geteuid takes no arguments and cannot fail.
    unsafe { nix::libc::geteuid() }
}

fn private_dir(state: &Path) -> Result<PathBuf> {
    let dir = state.join("browser-bridge");
    fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
    let meta = dir.symlink_metadata()?;
    ensure!(meta.is_dir() && meta.uid() == uid() && meta.mode() & 0o077 == 0, "unsafe browser directory: {}", dir.display());
    Ok(dir)
}

fn save(path: &Path, data: &[u8], mode: u32) -> Result<()> {
    let mut tmp = tempfile::NamedTempFile::new_in(path.parent().context("missing parent directory")?)?;
    tmp.write_all(data)?;
    tmp.as_file().set_permissions(fs::Permissions::from_mode(mode))?;
    tmp.persist(path)?;
    Ok(())
}

fn origin(id: &str) -> Result<String> {
    ensure!(id.len() == 32 && id.bytes().all(|b| (b'a'..=b'p').contains(&b)), "invalid Chrome extension ID");
    Ok(format!("chrome-extension://{id}/"))
}

pub fn install(state: &Path, id: &str) -> Result<()> {
    let config = dirs::config_dir().context("cannot locate user configuration directory")?;
    let browsers = if cfg!(target_os = "macos") { ["Google/Chrome", "Chromium"] } else { ["google-chrome", "chromium"] };
    register(state, id, &std::env::current_exe()?, browsers.map(|browser| config.join(browser)))
}

fn register(state: &Path, id: &str, exe: &Path, browsers: [PathBuf; 2]) -> Result<()> {
    let allowed = origin(id)?;
    let state = std::path::absolute(state)?;
    let dir = private_dir(&state)?;
    // Native messaging manifests cannot supply arguments. Pin this worker's
    // state directory even when Chrome has a different environment or cwd.
    let quote = |path: &Path| -> Result<String> {
        Ok(format!("'{}'", path.to_str().context("non-UTF-8 browser host path")?.replace('\'', "'\\''")))
    };
    let script = format!("#!/bin/sh\nexec {} --state-dir {} browser-host \"$1\"\n", quote(exe)?, quote(&state)?);
    let launcher = dir.join("host");
    save(&launcher, script.as_bytes(), 0o700)?;
    save(&dir.join("origin"), allowed.as_bytes(), 0o600)?;
    let manifest = serde_json::to_vec_pretty(&json!({
        "name": HOST, "description": "carbon6 worker browser bridge", "type": "stdio",
        "path": launcher, "allowed_origins": [allowed]
    }))?;
    for browser in browsers {
        let root = browser.join("NativeMessagingHosts");
        fs::create_dir_all(&root)?;
        save(&root.join(format!("{HOST}.json")), &manifest, 0o600)?;
    }
    Ok(())
}

pub async fn host(state: &Path, caller: &str) -> Result<()> {
    let dir = private_dir(state)?;
    ensure!(fs::read_to_string(dir.join("origin"))? == caller, "unexpected browser extension origin");
    let socket = UnixStream::connect(dir.join("worker.sock")).await?;
    ensure!(socket.peer_cred()?.uid() == uid(), "wrong browser worker uid");
    // A detached reader, not Tokio's blocking pool: if the worker exits,
    // runtime shutdown mustn't wait for Chrome to close its end of stdin.
    let mut stream = socket.into_std()?;
    stream.set_nonblocking(false)?;
    let mut writer = stream.try_clone()?;
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut std::io::stdin().lock(), &mut writer);
        let _ = writer.shutdown(std::net::Shutdown::Both);
    });
    let mut out = std::io::stdout().lock();
    let mut buf = [0; 8192];
    loop {
        let n = std::io::Read::read(&mut stream, &mut buf)?;
        if n == 0 {
            return Ok(());
        }
        out.write_all(&buf[..n])?;
        out.flush()?;
    }
}

struct Request {
    body: Value,
    reply: Option<oneshot::Sender<Value>>,
}

struct Connection {
    capabilities: Vec<String>,
    requests: mpsc::Sender<Request>,
    abort: CancellationToken,
}

pub struct Bridge {
    watchers: Mutex<std::collections::HashMap<String, CancellationToken>>,
    active: Mutex<Option<Connection>>,
    connected: watch::Sender<bool>,
    stop: CancellationToken,
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

impl Bridge {
    pub fn start(state_dir: &Path) -> Arc<Self> {
        let bridge = Arc::new(Self {
            watchers: Mutex::default(),
            active: Mutex::new(None),
            connected: watch::channel(false).0,
            stop: CancellationToken::new(),
        });
        match bind(state_dir) {
            Ok((listener, lock)) => {
                let weak = Arc::downgrade(&bridge);
                let stop = bridge.stop.clone();
                tokio::spawn(async move {
                    let _lock = lock;
                    tokio::select! {
                        _ = stop.cancelled() => {},
                        result = listen(listener, weak) => if let Err(error) = result {
                            tracing::warn!(%error, "browser bridge stopped");
                        },
                    }
                });
            }
            Err(error) => tracing::warn!(%error, "browser bridge unavailable"),
        }
        bridge
    }

    pub fn capabilities(&self) -> Vec<String> {
        self.active.lock().unwrap().as_ref().map(|c| c.capabilities.clone()).unwrap_or_default()
    }

    pub fn subscribe(&self) -> watch::Receiver<bool> {
        self.connected.subscribe()
    }

    pub async fn call(&self, request: Value) -> Result<Value> {
        ensure!(request.is_object(), "expected browser request object");
        let (reply, rx) = oneshot::channel();
        {
            let active = self.active.lock().unwrap();
            let connection = active.as_ref().context("browser extension disconnected")?;
            connection
                .requests
                .try_send(Request { body: request, reply: Some(reply) })
                .map_err(|_| anyhow::anyhow!("browser busy or disconnected"))?;
        }
        timeout(Duration::from_secs(90), rx).await.context("browser request timed out")?.context("browser extension disconnected")
    }

    // Archiving does not necessarily stop the local actor. Revalidate even
    // between turns, while the extension still knows this session.
    pub(crate) fn monitor(self: &Arc<Self>, session: &str, head: &Arc<dyn c6_tools::HeadCaller>) {
        let stop = self.stop.child_token();
        let mut watchers = self.watchers.lock().unwrap();
        if watchers.contains_key(session) {
            return;
        }
        watchers.insert(session.to_owned(), stop.clone());
        let (bridge, head, session) = (Arc::downgrade(self), Arc::downgrade(head), session.to_owned());
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = stop.cancelled() => return,
                    _ = tokio::time::sleep(Duration::from_secs(10)) => {},
                }
                let Some(caller) = head.upgrade() else { break };
                if !matches!(timeout(Duration::from_secs(10), caller.call("session.browser.policy", json!({}))).await, Ok(Ok(_))) {
                    break;
                }
            }
            if !stop.is_cancelled()
                && let Some(bridge) = bridge.upgrade()
            {
                bridge.release(&session);
            }
        });
    }

    pub fn release(&self, session: &str) {
        if let Some(stop) = self.watchers.lock().unwrap().remove(session) {
            stop.cancel();
        }
        if let Some(connection) = self.active.lock().unwrap().as_ref() {
            let request = Request { body: json!({"method":"release", "session":session}), reply: None };
            if connection.requests.try_send(request).is_err() {
                // Disconnect releases all leases; never silently skip cleanup.
                connection.abort.cancel();
            }
        }
    }
}

fn bind(state: &Path) -> Result<(UnixListener, File)> {
    let dir = private_dir(state)?;
    let lock = File::options().create(true).write(true).truncate(false).open(dir.join("lock"))?;
    lock.try_lock()?;
    let path = dir.join("worker.sock");
    if let Ok(meta) = path.symlink_metadata() {
        ensure!(meta.file_type().is_socket() && meta.uid() == uid(), "unsafe browser socket");
        fs::remove_file(&path)?;
    }
    let listener = UnixListener::bind(&path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok((listener, lock))
}

async fn read_frame(socket: &mut UnixStream, limit: usize) -> Result<Value> {
    let mut header = [0; 4];
    socket.read_exact(&mut header).await?;
    let size = u32::from_le_bytes(header) as usize;
    ensure!(size <= limit, "oversized browser message");
    let mut data = vec![0; size];
    socket.read_exact(&mut data).await?;
    Ok(serde_json::from_slice(&data)?)
}

async fn write_frame(socket: &mut UnixStream, message: &Value) -> Result<()> {
    let data = serde_json::to_vec(message)?;
    ensure!(data.len() <= MAX_REQUEST, "oversized native host message");
    socket.write_all(&(data.len() as u32).to_le_bytes()).await?;
    socket.write_all(&data).await?;
    Ok(())
}

async fn read_reply(socket: &mut UnixStream, id: u64) -> Result<Value> {
    let mut bytes = Vec::new();
    for index in 0..128 {
        let frame = read_frame(socket, MAX_REQUEST).await?;
        ensure!(frame["id"] == id, "wrong browser reply id");
        if index == 0 && frame.get("chunk").is_none() {
            return Ok(frame);
        }
        ensure!(frame["index"] == index, "out of order browser reply");
        let chunk = frame["chunk"].as_str().context("missing browser chunk")?;
        ensure!(bytes.len() + chunk.len() <= MAX_REPLY, "oversized browser reply");
        bytes.extend_from_slice(chunk.as_bytes());
        if frame["last"] == true {
            return Ok(serde_json::from_slice(&bytes)?);
        }
    }
    anyhow::bail!("too many browser chunks")
}

fn capabilities(hello: &Value) -> Option<Vec<String>> {
    let profile = hello["profile"].as_str()?;
    let version = hello["version"].as_str()?;
    for field in [profile, version] {
        if field.is_empty() || field.len() > 64 || !field.bytes().all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b)) {
            return None;
        }
    }
    Some(vec!["browser_bridge_v1".into(), format!("browser_profile:{profile}:{version}")])
}

async fn listen(listener: UnixListener, owner: Weak<Bridge>) -> Result<()> {
    loop {
        let (mut socket, _) = listener.accept().await?;
        if !socket.peer_cred().is_ok_and(|cred| cred.uid() == uid()) {
            continue;
        }
        let Ok(Ok(hello)) = timeout(Duration::from_secs(5), read_frame(&mut socket, 4096)).await else { continue };
        let Some(capabilities) = capabilities(&hello) else { continue };
        let (requests, rx) = mpsc::channel(32);
        let abort = CancellationToken::new();
        if let Some(bridge) = owner.upgrade() {
            *bridge.active.lock().unwrap() = Some(Connection { capabilities, requests, abort: abort.clone() });
            bridge.connected.send_replace(true);
        }
        // Don't leave another profile looking connected in the accept queue.
        let serving = serve(&mut socket, rx);
        tokio::pin!(serving);
        loop {
            tokio::select! {
                _ = abort.cancelled() => break,
                _ = &mut serving => break,
                extra = listener.accept() => if extra.is_err() { break },
            }
        }
        if let Some(bridge) = owner.upgrade() {
            *bridge.active.lock().unwrap() = None;
            for (_, stop) in bridge.watchers.lock().unwrap().drain() {
                stop.cancel();
            }
            bridge.connected.send_replace(false);
        }
    }
}

async fn serve(socket: &mut UnixStream, mut requests: mpsc::Receiver<Request>) -> Result<()> {
    for id in 1_u64.. {
        let Some(Request { mut body, reply }) = (tokio::select! {
            biased;
            _ = socket.read_u8() => return Ok(()), // EOF or unsolicited data
            request = requests.recv() => request,
        }) else {
            return Ok(());
        };
        if reply.as_ref().is_some_and(oneshot::Sender::is_closed) {
            continue;
        }
        body["id"] = json!(id);
        let response = timeout(Duration::from_secs(75), async {
            write_frame(socket, &body).await?;
            read_reply(socket, id).await
        })
        .await??;
        ensure!(response["id"] == id, "wrong browser reply id");
        if let Some(reply) = reply {
            let _ = reply.send(response);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registration_is_private_and_pinned_to_one_extension() -> Result<()> {
        let root = tempfile::tempdir()?;
        let browsers = [root.path().join("chrome"), root.path().join("chromium")];
        let state = root.path().join("user's state");
        let id = "abcdefghijklmnopabcdefghijklmnop";
        let exe = Path::new("/path with spaces/c6w");
        assert!(register(&state, "*", exe, browsers.clone()).is_err());
        assert!(origin(&"q".repeat(32)).is_err());
        register(&state, id, exe, browsers.clone())?;
        for browser in browsers {
            let manifest: Value = serde_json::from_slice(&fs::read(browser.join("NativeMessagingHosts/dev.carbon6.browser.json"))?)?;
            assert_eq!(manifest["allowed_origins"], json!([format!("chrome-extension://{id}/")]));
            let launcher = Path::new(manifest["path"].as_str().unwrap());
            assert_eq!(launcher.metadata()?.mode() & 0o777, 0o700);
            let script = fs::read_to_string(launcher)?;
            assert!(script.contains("exec '/path with spaces/c6w'"));
            assert!(script.contains("user'\\''s state' browser-host \"$1\""));
        }
        Ok(())
    }

    #[tokio::test]
    async fn socket_lifecycle_and_rpc() -> Result<()> {
        let state = tempfile::tempdir_in("/tmp")?;
        let bridge = Bridge::start(state.path());
        let socket = state.path().join("browser-bridge/worker.sock");
        assert_eq!(socket.metadata()?.mode() & 0o777, 0o600);
        assert!(bind(state.path()).is_err());
        assert!(bridge.capabilities().is_empty());
        assert!(bridge.call(json!({})).await.is_err());
        let mut status = bridge.subscribe();
        let mut peer = UnixStream::connect(socket).await?;
        write_frame(&mut peer, &json!({"profile":"abc", "version":"1.0"})).await?;
        timeout(Duration::from_secs(2), status.changed()).await??;
        assert!(*status.borrow());
        assert_eq!(bridge.capabilities(), ["browser_bridge_v1", "browser_profile:abc:1.0"]);
        let extension = async {
            let request = read_frame(&mut peer, MAX_REQUEST).await?;
            assert_eq!(request["method"], "browser_open");
            assert!(request["id"].is_u64());
            let response = json!({"id":request["id"], "result":42, "error":null, "origin":"https://example.org"});
            write_frame(&mut peer, &response).await?;
            Ok::<_, anyhow::Error>(response)
        };
        let (actual, expected) = tokio::try_join!(bridge.call(json!({"method":"browser_open"})), extension)?;
        assert_eq!(actual, expected);
        bridge.release("s");
        let release = timeout(Duration::from_secs(2), read_frame(&mut peer, MAX_REQUEST)).await??;
        assert_eq!(release["method"], "release");
        assert_eq!(release["session"], "s");
        assert_ne!(release["id"], actual["id"]);
        write_frame(&mut peer, &json!({"id":release["id"]})).await?;
        drop(peer);
        timeout(Duration::from_secs(2), status.changed()).await??;
        assert!(!*status.borrow());
        assert!(bridge.capabilities().is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn reassembles_ordered_chunks_only() -> Result<()> {
        let (mut a, mut b) = UnixStream::pair()?;
        write_frame(&mut a, &json!({"id":3,"index":0,"chunk":"{\"id\":"})).await?;
        write_frame(&mut a, &json!({"id":3,"index":1,"chunk":"3}","last":true})).await?;
        assert_eq!(read_reply(&mut b, 3).await?, json!({"id":3}));
        write_frame(&mut a, &json!({"id":3,"index":1,"chunk":"{}","last":true})).await?;
        assert!(read_reply(&mut b, 3).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn rejects_oversized_frame_before_reading_payload() -> Result<()> {
        let (mut a, mut b) = UnixStream::pair()?;
        a.write_all(&u32::MAX.to_ne_bytes()).await?;
        assert!(timeout(Duration::from_secs(1), read_frame(&mut b, MAX_REPLY)).await?.is_err());
        Ok(())
    }
}
