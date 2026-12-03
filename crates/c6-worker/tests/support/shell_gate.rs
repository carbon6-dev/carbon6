//! A file-gated fixture command in a worker-owned, private process group.

use std::path::Path;

pub struct ShellGate(tempfile::TempDir);

impl ShellGate {
    pub fn new() -> Self {
        let dir = tempfile::Builder::new().prefix("c6-fixture-shell-").tempdir().unwrap();
        // This program waits for fixture input, not a status-polling command.
        // Keep its cleanup loop out of Bash's command polling detector, just
        // as a real interactive program owns its internal input wait.
        std::fs::write(
            dir.path().join("wait.sh"),
            r#"alive="${0%/*}"
while :; do
    if [ ! -d "$alive" ]; then kill -KILL 0; exit 1; fi
    if [ -f "$1" ]; then break; fi
    sleep 0.05
done
exec /bin/sh -c "$2"
"#,
        )
        .unwrap();
        Self(dir)
    }

    pub fn command(&self, release: &Path, on_release: &str) -> String {
        let quote = |text: &str| format!("'{}'", text.replace('\'', "'\"'\"'"));
        // TempDir removes the lifetime marker on drop, including unwind.
        // The shell signals its OWN group, never a potentially recycled PGID
        // from a file. Check before the release so late starts are covered too.
        format!(
            "/bin/sh {} {} {}; result=$?; if [ ! -d {} ]; then kill -KILL 0; fi; exit \"$result\"",
            quote(self.0.path().join("wait.sh").to_str().unwrap()),
            quote(release.to_str().unwrap()),
            quote(on_release),
            quote(self.0.path().to_str().unwrap())
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;
    use std::process::Stdio;
    use tokio::io::AsyncReadExt;

    #[test]
    fn gate_command_is_not_a_status_polling_loop() {
        let gate = ShellGate::new();
        let command = gate.command(Path::new("unreleased"), "echo ready");
        assert!(!c6_tools::subscriptions::polling_loop(&command));
    }

    async fn check_cleanup(unwind: bool, late: bool) {
        let files = tempfile::tempdir().unwrap();
        let gate = ShellGate::new();
        let command = gate.command(Path::new("unreleased"), "exit 0");
        let mut gate = Some(gate);
        if late {
            // The program can be gone before a queued Bash launch starts.
            // Its command wrapper must still kill all group descendants.
            drop(gate.take());
        }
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
                    let _gate = gate.take();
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
        check_cleanup(false, false).await;
    }

    #[tokio::test]
    async fn unwinding_gate_kills_fixture_process_group() {
        check_cleanup(true, false).await;
    }

    #[tokio::test]
    async fn dropping_gate_before_launch_kills_fixture_process_group() {
        check_cleanup(false, true).await;
    }
}
