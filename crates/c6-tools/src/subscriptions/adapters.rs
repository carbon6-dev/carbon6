use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Progress {
    pub done: u64,
    pub total: Option<u64>,
    pub label: String,
}

impl std::fmt::Display for Progress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.label, self.done)?;
        if let Some(total) = self.total {
            write!(f, "/{total}")?;
        }
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct Build {
    partial: String,
    overflow: bool,
    passed: u64,
    failed: u64,
    total: Option<u64>,
    artifacts: u64,
    diagnostics: u64,
    pub latest: Option<Progress>,
}

impl Build {
    pub fn feed(&mut self, text: &str) -> bool {
        let mut changed = false;
        for chunk in text.split_inclusive(['\r', '\n']) {
            if self.partial.len() + chunk.len() > 256 * 1024 {
                self.overflow = true;
            }
            if !self.overflow {
                self.partial.push_str(chunk);
            }
            if chunk.ends_with(['\r', '\n']) {
                let line = std::mem::take(&mut self.partial);
                if !self.overflow
                    && let Some(p) = self.parse(line.trim())
                    && self.latest.as_ref() != Some(&p)
                {
                    self.latest = Some(p);
                    changed = true;
                }
                self.overflow = false;
            }
        }
        changed
    }

    fn parse(&mut self, line: &str) -> Option<Progress> {
        if line.starts_with('{') {
            let v: serde_json::Value = serde_json::from_str(line).ok()?;
            if let Some(reason) = v["reason"].as_str() {
                match reason {
                    "compiler-artifact" => self.artifacts += 1,
                    "compiler-message" => self.diagnostics += 1,
                    _ => return None,
                }
                return Some(Progress {
                    done: self.artifacts,
                    total: None,
                    label: format!("cargo artifacts ({} diagnostics)", self.diagnostics),
                });
            }
            match (v["type"].as_str()?, v["event"].as_str()?) {
                ("suite", "started") => {
                    self.total = Some(self.total.unwrap_or(0).saturating_add(v["test_count"].as_u64()?));
                }
                ("test", "ok") => self.passed += 1,
                ("test", "failed") => self.failed += 1,
                _ => return None,
            }
        } else {
            let lower = line.to_ascii_lowercase();
            let stage = if lower.contains("wasm-bindgen") && (lower.contains("running") || lower.contains("executing")) {
                Some((2, "wasm-bindgen"))
            } else if lower.contains("starting build") || lower.contains("starting cargo build") {
                Some((1, "trunk build"))
            } else if lower.contains("applying new distribution") || lower.contains("copying assets") {
                Some((3, "trunk assets"))
            } else if lower.contains("successfully completed build") || lower.contains("build success") {
                Some((4, "trunk complete"))
            } else {
                None
            };
            if let Some((done, label)) = stage {
                return Some(Progress { done, total: Some(4), label: label.into() });
            }
            let mut words = line.split_whitespace();
            match words.next()? {
                "Starting" if line.contains("tests across") => self.total = Some(words.next()?.parse().ok()?),
                "PASS" => self.passed += 1,
                "FAIL" | "TIMEOUT" | "ABORT" => self.failed += 1,
                "Summary" | "Running" if line.contains("passed") => {
                    let before = |key: &str| line.split_once(key)?.0.split_whitespace().next_back()?.parse::<u64>().ok();
                    self.passed = before(" passed")?;
                    self.failed = before(" failed").unwrap_or_default();
                    self.total = before(" tests").or(self.total);
                }
                _ => return None,
            }
        }
        Some(Progress {
            done: self.passed + self.failed,
            total: self.total,
            label: format!("nextest ({} passed, {} failed)", self.passed, self.failed),
        })
    }
}

#[test]
fn split_build_fixtures() {
    let mut b = Build::default();
    assert!(b.feed("Starting 3 tests across 1 binary\nPASS [ 0.02s] a\nFA"));
    assert!(b.feed("IL [ 0.01s] b\n"));
    assert_eq!(b.latest.unwrap().to_string(), "nextest (1 passed, 1 failed): 2/3");
    let mut b = Build::default();
    b.feed(
        r#"{"type":"suite","event":"started","test_count":2}
{"type":"test","event":"ok"}
{"type":"test","event":"failed"}
"#,
    );
    assert_eq!(b.latest.as_ref().unwrap().to_string(), "nextest (1 passed, 1 failed): 2/2");
    b.feed("{\"reason\":\"compiler-artifact\"}\n{\"reason\":\"compiler-message\"}\n");
    assert_eq!(b.latest.as_ref().unwrap().to_string(), "cargo artifacts (1 diagnostics): 1");
    for (i, line) in
        ["INFO starting build\n", "INFO running wasm-bindgen\n", "INFO applying new distribution\n", "INFO successfully completed build\n"]
            .iter()
            .enumerate()
    {
        assert!(b.feed(line));
        assert_eq!(b.latest.as_ref().unwrap().done, i as u64 + 1);
    }
}
