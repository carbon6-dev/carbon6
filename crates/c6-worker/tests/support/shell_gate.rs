//! A file-gated fixture command in a worker-owned, private process group.

use std::path::Path;

pub struct ShellGate(tempfile::TempDir);

impl ShellGate {
    pub fn new() -> Self {
        Self(tempfile::Builder::new().prefix("c6-fixture-shell-").tempdir().unwrap())
    }

    pub fn command(&self, release: &Path, on_release: &str) -> String {
        let quote = |path: &Path| format!("'{}'", path.to_str().unwrap().replace('\'', "'\"'\"'"));
        let alive = quote(self.0.path());
        let release = quote(release);
        // TempDir removes the lifetime marker on drop, including unwind.
        // The shell signals its OWN group, never a potentially recycled PGID
        // from a file. Check before the release so late starts are covered too.
        format!(
            "while :; do if [ ! -d {alive} ]; then kill -KILL 0; exit 1; fi; \
             if [ -f {release} ]; then break; fi; sleep 0.05; done; {on_release}"
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;
    use std::process::Stdio;
    use tokio::io::AsyncReadExt;

    async fn check_cleanup(unwind: bool) {
        let files = tempfile::tempdir().unwrap();
        let gate = ShellGate::new();
        let command = gate.command(Path::new("unreleased"), "exit 0");
        // A long-lived descendant keeps the output pipe open; finishing the
        // wrapper alone is not sufficient for either assertion below.
        let inner = format!("sleep 300 & echo ready > started; {command}");
        let mut wrapper = tokio::process::Command::new("/bin/sh")
            .args(["-c", r#"/bin/sh -c "$1"; echo wrapper-exited"#, "fixture-wrapper", &inner])
            .current_dir(files.path())
            .stdout(Stdio::piped())
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut output = wrapper.stdout.take().unwrap();
        c6_testkit::eventually("fixture descendant to start", async || files.path().join("started").exists().then_some(())).await;
        if unwind {
            assert!(
                std::panic::catch_unwind(move || {
                    let _gate = gate;
                    panic!("synthetic fixture panic");
                })
                .is_err()
            );
        } else {
            drop(gate);
        }
        let status = c6_testkit::within("fixture wrapper to die", wrapper.wait()).await.unwrap();
        assert_eq!(status.signal(), Some(nix::libc::SIGKILL));
        let mut bytes = Vec::new();
        c6_testkit::within("all fixture group writers to close", output.read_to_end(&mut bytes)).await.unwrap();
        assert!(bytes.is_empty(), "wrapper must not have completed normally");
    }

    #[tokio::test]
    async fn dropping_gate_kills_fixture_process_group() {
        check_cleanup(false).await;
    }

    #[tokio::test]
    async fn unwinding_gate_kills_fixture_process_group() {
        check_cleanup(true).await;
    }
}
