//! Best-effort topology command capabilities, not build scheduling or a sandbox.
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use c6_tools::CommandGuard;

#[derive(Default)]
pub(crate) struct Manager {
    roles: Mutex<BTreeMap<String, c6_api::topology::Role>>,
    patterns: Vec<regex::Regex>,
}

impl Manager {
    pub(crate) fn open(directory: &Path) -> Arc<Self> {
        // Retain only custom command classification from old settings. Bad or
        // missing settings never prevent commands from running.
        let patterns = std::fs::read(directory.join("build-slots.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .and_then(|value| value["patterns"].as_array().cloned())
            .unwrap_or_default()
            .iter()
            .filter_map(|value| regex::Regex::new(value["command"].as_str()?).ok())
            .collect();
        // Obsolete runtime state must never be recovered or hold admission.
        // Cleanup is best effort, including corrupt and unreadable files.
        for name in ["build-leases.json", "lease.sock"] {
            if let Err(error) = std::fs::remove_file(directory.join(name))
                && error.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(%error, name, "could not remove obsolete build state; ignoring it");
            }
        }
        Arc::new(Self { roles: Mutex::default(), patterns })
    }

    pub(crate) fn register_role(&self, session: &str, role: c6_api::topology::Role) {
        self.roles.lock().unwrap().insert(session.into(), role);
    }

    pub(crate) fn guard(self: &Arc<Self>, session: &str) -> Arc<dyn CommandGuard> {
        Arc::new(Guard { manager: self.clone(), session: session.into() })
    }
}

fn is_build(command: &str) -> bool {
    static BUILD: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?:^|[\s;&|()])(?:\S*/)?(?:cargo\s+(?:(?:\+\S+|--\S+)\s+)*(?:build|test|check|bench|clippy|rustc|run)|make|gmake|trunk\s+build|docker\s+(?:build|buildx\s+build))(?:\s|$)").unwrap()
    });
    BUILD.is_match(command)
}

struct Guard {
    manager: Arc<Manager>,
    session: String,
}

impl CommandGuard for Guard {
    fn refusal(&self, command: &str, _cwd: &Path) -> Option<String> {
        let role = self.manager.roles.lock().unwrap().get(&self.session).cloned()?;
        if !role.capabilities.may_build && (is_build(command) || self.manager.patterns.iter().any(|pattern| pattern.is_match(command))) {
            return Some(format!("Topology role {:?} may not run classified build commands.", role.name));
        }
        static PUSH: std::sync::LazyLock<regex::Regex> =
            std::sync::LazyLock::new(|| regex::Regex::new(r"(?:^|[\s;&|()])(?:\S*/)?git\s+(?:-[^\s]+\s+)*push(?:\s|$)").unwrap());
        static MUTATION: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(
                r"(?:^|[\s;&|()])(?:\S*/)?(?:rm|mv|cp|mkdir|rmdir|touch|truncate|tee|chmod|chown)(?:\s|$)|(?:^|[^0-9&])>{1,2}",
            )
            .unwrap()
        });
        if (!role.capabilities.may_push || role.capabilities.read_only) && PUSH.is_match(command) {
            return Some(format!("Topology role {:?} may not push; ask the user, or a role that may push.", role.name));
        }
        if role.capabilities.read_only && MUTATION.is_match(command) {
            return Some(format!("Topology role {:?} is read-only.", role.name));
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn obsolete_state_is_ignored_and_removed() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("build-leases.json"), "not json").unwrap();
        let manager = Manager::open(dir.path());
        assert!(!dir.path().join("build-leases.json").exists());
        assert!(manager.guard("ordinary").refusal("cargo build", dir.path()).is_none());
    }

    #[test]
    fn custom_classifier_and_starter_push_capabilities_are_preserved() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("build-slots.json"), r#"{"patterns":[{"command":"^compile-widget$"}]}"#).unwrap();
        let manager = Manager::open(dir.path());
        let starter: c6_api::topology::Topology =
            serde_json::from_str(include_str!("../../c6-head/src/topologies/supervised.json")).unwrap();
        for name in ["lead", "implementer"] {
            manager.register_role(name, starter.roles.iter().find(|role| role.name == name).unwrap().clone());
        }
        let lead = manager.guard("lead");
        assert!(lead.refusal("compile-widget", dir.path()).unwrap().contains("classified build"));
        assert!(lead.refusal("inspect-widget", dir.path()).is_none());
        assert!(lead.refusal("git push origin widget", dir.path()).is_none());
        assert!(manager.guard("implementer").refusal("git push origin widget", dir.path()).unwrap().contains("may not push"));
    }

    #[test]
    fn optional_evidence_reviewer_cannot_build_push_or_write() {
        let dir = tempfile::tempdir().unwrap();
        let manager = Manager::open(dir.path());
        let topology: c6_api::topology::Topology =
            serde_json::from_str(include_str!("../../c6-head/src/topologies/supervised.json")).unwrap();
        manager.register_role("reviewer", topology.role("evidence_reviewer").unwrap().clone());
        let guard = manager.guard("reviewer");
        assert!(guard.refusal("cargo test", dir.path()).unwrap().contains("classified build"));
        assert!(guard.refusal("git push origin widget", dir.path()).unwrap().contains("may not push"));
        assert!(guard.refusal("touch widget", dir.path()).unwrap().contains("read-only"));
        assert!(guard.refusal("git status", dir.path()).is_none());
    }

    #[test]
    fn existing_guard_observes_role_changes_and_preserves_push_and_read_only_rules() {
        let dir = tempfile::tempdir().unwrap();
        let manager = Manager::open(dir.path());
        let guard = manager.guard("role");
        let mut role = c6_api::topology::Role {
            name: "writer".into(),
            count: 1,
            prompt: "Check widgets".into(),
            capabilities: c6_api::topology::RoleCapabilities { may_build: true, may_push: true, ..Default::default() },
        };
        manager.register_role("role", role.clone());
        assert!(guard.refusal("cargo test", dir.path()).is_none());
        assert!(guard.refusal("git push --dry-run", dir.path()).is_none());
        role.capabilities = c6_api::topology::RoleCapabilities { read_only: true, ..Default::default() };
        manager.register_role("role", role);
        for command in ["cargo build", "cd widget && make test", "trunk build", "docker build ."] {
            assert!(guard.refusal(command, dir.path()).unwrap().contains("classified build"));
        }
        assert!(guard.refusal("git push --dry-run", dir.path()).unwrap().contains("may not push"));
        assert!(guard.refusal("touch widget", dir.path()).unwrap().contains("read-only"));
        assert!(guard.refusal("git status", dir.path()).is_none());
    }
}
