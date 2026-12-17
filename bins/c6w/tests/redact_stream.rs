use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

#[tokio::test]
async fn forwards_a_redacted_line_before_more_input_or_eof() {
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_c6w"))
        .arg("redact-stream")
        .env("CLAUDE_CODE_OAUTH_TOKEN", "fixture-secret")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    input.write_all(b"first fixture-secret fixture-secret\n").await.unwrap();
    let mut line = Vec::new();
    // Keep the writer open and gate the next write on receipt of this line.
    tokio::time::timeout(std::time::Duration::from_secs(15), output.read_until(b'\n', &mut line))
        .await
        .expect("filter was waiting for more input")
        .unwrap();
    assert_eq!(line, b"first [redacted] [redacted]\n");
    let mut long = vec![b'x'; 1024 * 1024];
    long.extend_from_slice(b"fixture-secret\n\xfffixture-secret");
    let mut tail = Vec::new();
    let ((), read) = tokio::join!(
        async move {
            input.write_all(&long).await.unwrap();
            drop(input);
        },
        output.read_to_end(&mut tail)
    );
    read.unwrap();
    let mut expected = vec![b'x'; 1024 * 1024];
    expected.extend_from_slice(b"[redacted]\n\xff[redacted]");
    assert!(tail == expected);
    let result = child.wait_with_output().await.unwrap();
    assert!(result.status.success());
    assert!(result.stderr.is_empty());
}
