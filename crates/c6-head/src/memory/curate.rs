use super::*;
use regex::Regex;
use std::sync::LazyLock;

pub(super) fn status(text: &str) -> Option<String> {
    static IDS: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)\b(?:[a-f0-9]{7,40}|v?\d+\.\d+\.\d+(?:-[\w.-]+)?)\b|\b(?:run|build|job|ci)\s*#?\d+\b").unwrap());
    static DONE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?i)\b(?:finished|completed|landed|merged|committed|pushed|released|deployed|shipped|passed|failed|green|done|integrated)\b",
        )
        .unwrap()
    });
    let ids = IDS
        .find_iter(text)
        .map(|m| m.as_str())
        .filter(|s| {
            !s.chars().all(|c| c.is_ascii_digit())
                && (s.len() != 7 && s.len() != 8 || s.contains(|c: char| c.is_ascii_digit()) || !s.chars().all(|c| c.is_ascii_hexdigit()))
        })
        .take(3)
        .collect::<Vec<_>>();
    if ids.len() >= 3 || !ids.is_empty() && DONE.is_match(text) {
        Some(format!(
            "{}: {}. Put status in a work item, report or obligation. Rewrite as a durable fact, or set allow_status_like: true if the identifiers matter.",
            if ids.len() >= 3 { "dense identifiers" } else { "completion with identifier" },
            ids.join(", ")
        ))
    } else {
        None
    }
}

pub(super) fn similar(a: &api::Memory, b: &api::Memory) -> bool {
    let norm = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
    if norm(&a.details.name) == norm(&b.details.name) {
        return true;
    }
    let x = select::words(&a.details.description);
    let y = select::words(&b.details.description);
    x.len() >= 4 && y.len() >= 4 && x.intersection(&y).count() * 5 >= x.union(&y).count() * 4
}

/// Called inside the same BEGIN IMMEDIATE as the write. A concurrent create
/// cannot pass the check until the first writer's note is visible.
pub(super) async fn check_write(
    tx: &mut sqlx::SqliteConnection,
    realm: &str,
    m: &api::Memory,
    p: &Value,
    settings: &Settings,
) -> anyhow::Result<Option<String>> {
    let warning = if settings.lint != "off" && p["allow_status_like"] != true {
        status(&format!("{} {} {}", m.details.name, m.details.description, m.text))
    } else {
        None
    };
    if let Some(reason) = &warning
        && settings.lint == "refuse"
    {
        return Err(bad_request(reason.clone()));
    }
    if p["distinct_reason"].as_str().is_none_or(|s| s.trim().is_empty()) {
        let rows = sqlx::query(
            "SELECT * FROM records WHERE collection=? AND realm=? AND id<>? AND coalesce(json_extract(fields,'$.scope'),'')=? ORDER BY id",
        )
        .bind(MEMORY)
        .bind(realm)
        .bind(&m.id)
        .bind(&m.scope)
        .fetch_all(tx)
        .await?;
        let matches = rows
            .iter()
            .map(row)
            .filter(active)
            .filter(|other| similar(m, other))
            .take(10)
            .map(|other| format!("{} v{}", other.id, other.details.version))
            .collect::<Vec<_>>();
        if !matches.is_empty() {
            return Err(crate::conflict(format!(
                "Possible duplicate: {}. Read before retrying with replaces and version, or explain the separate fact in distinct_reason.",
                matches.join(", ")
            )));
        }
    }
    Ok(warning)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_log_tokens() {
        for s in ["CI passed run #27", "merged abc1234", "shipped v1.2.0", "job 4 build 3 run 2"] {
            assert!(status(s).is_some(), "{s}");
        }
        for s in ["Check CI with the status command", "port 12345678 passed", "reference v1.2.0", "done prefixabc1234suffix"] {
            assert!(status(s).is_none(), "{s}");
        }
    }
    #[test]
    fn jaccard_inclusive() {
        let mut a = api::Memory::default();
        a.details.description = "one two three four".into();
        let mut b = a.clone();
        b.details.name = "different".into();
        b.details.description.push_str(" five");
        assert!(similar(&a, &b));
        b.details.description.push_str(" six");
        assert!(!similar(&a, &b));
    }
}
