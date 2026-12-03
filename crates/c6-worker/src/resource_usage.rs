//! Incremental, read-only pressure inventory. No inventory authorizes deletion.
//! Keep directory iterators between samples so a large target cannot restart
//! at its first entry forever. Never follow symlinks or cross device boundaries.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, UNIX_EPOCH};

use c6_api::machines::MachineBuildFolder;

use crate::machines::build_folders::Reference;

struct Frame {
    path: PathBuf,
    entries: std::fs::ReadDir,
    depth: usize,
    device: u64,
    consumers: Vec<PathBuf>,
}

#[derive(Default)]
pub(crate) struct Inventory {
    stack: Vec<Frame>,
    pending: Vec<PathBuf>,
    visited: BTreeSet<PathBuf>,
    rows: BTreeMap<PathBuf, MachineBuildFolder>,
    completed: Vec<MachineBuildFolder>,
    started_ms: Option<i64>,
    done: BTreeSet<PathBuf>,
    unsafe_paths: BTreeSet<PathBuf>,
}

/// A generic cache tag is not proof of Cargo output. Cargo's own tag or the
/// rustc marker is required, and a symlink cannot establish either identity.
pub(crate) fn cargo_target(path: &Path) -> bool {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_DIRECTORY)
        .open(path)
        .is_ok_and(|directory| cargo_target_at(&directory))
}

/// Validate markers relative to the held directory, including on the removal
/// path. Replacing the pathname after inventory cannot authorize another tree.
pub(crate) fn cargo_target_at(directory: &std::fs::File) -> bool {
    use std::io::Read;
    use std::os::fd::{AsRawFd, FromRawFd};
    if super::build_folders::contains_source(directory).unwrap_or(true) {
        return false;
    }
    let regular = |name: &std::ffi::CStr| {
        let fd = unsafe {
            nix::libc::openat(
                directory.as_raw_fd(),
                name.as_ptr(),
                nix::libc::O_RDONLY | nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK | nix::libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return None;
        }
        let file = unsafe { std::fs::File::from_raw_fd(fd) };
        file.metadata().is_ok_and(|m| m.is_file()).then_some(file)
    };
    if regular(c".rustc_info.json").is_some() {
        return true;
    }
    let Some(file) = regular(c"CACHEDIR.TAG") else {
        return false;
    };
    let mut tag = String::new();
    file.take(1024).read_to_string(&mut tag).is_ok()
        && tag.starts_with("Signature: 8a477f597d28d172789f06886806bc55")
        && tag.contains("created by cargo")
}

impl Inventory {
    pub(crate) fn incomplete(&self) -> bool {
        !self.stack.is_empty() || !self.pending.is_empty()
    }

    pub(crate) fn advance(&mut self, home: Option<&Path>, temp: &Path, references: &[Reference], now_ms: i64) -> Vec<MachineBuildFolder> {
        self.advance_with(home, temp, references, now_ms, 20_000, Duration::from_millis(150))
    }

    fn advance_with(
        &mut self,
        home: Option<&Path>,
        temp: &Path,
        references: &[Reference],
        now_ms: i64,
        budget: usize,
        time: Duration,
    ) -> Vec<MachineBuildFolder> {
        if self.stack.is_empty() && self.pending.is_empty() {
            // Cache a completed sweep for five minutes; under pressure callers
            // advance unfinished sweeps on each sample, not at every syscall.
            if self.started_ms.is_some_and(|at| now_ms.saturating_sub(at) < 300_000) {
                return self.snapshot(references);
            }
            self.completed = self.rows.values().cloned().collect();
            self.rows.clear();
            self.visited.clear();
            self.done.clear();
            self.unsafe_paths.clear();
            self.started_ms = Some(now_ms);
            let mut roots = Vec::new();
            if let Some(home) = home
                && let Ok(entries) = std::fs::read_dir(home)
            {
                for entry in entries.take(256).flatten() {
                    if entry.file_type().is_ok_and(|t| t.is_dir() && !t.is_symlink()) {
                        roots.push(entry.path());
                    }
                }
            }
            roots.push(temp.to_owned());
            // References last: the stack visits them before generic home data.
            roots.extend(references.iter().map(|r| r.path.clone()));
            self.pending = roots.into_iter().filter_map(|p| p.canonicalize().ok()).filter(|p| p.parent().is_some()).collect();
        }
        let start = Instant::now();
        for _ in 0..budget {
            if start.elapsed() >= time {
                break;
            }
            if self.stack.is_empty() {
                let Some(root) = self.pending.pop() else {
                    break;
                };
                self.enter(root, 0, None, Vec::new(), true);
                continue;
            }
            let frame = self.stack.last_mut().unwrap();
            let next = frame.entries.next();
            let (depth, device, consumers) = (frame.depth, frame.device, frame.consumers.clone());
            match next {
                None => {
                    let frame = self.stack.pop().unwrap();
                    self.done.insert(frame.path);
                }
                Some(Err(_)) => {
                    self.unsafe_paths.extend(consumers);
                }
                Some(Ok(entry)) => {
                    let path = entry.path();
                    let Ok(meta) = std::fs::symlink_metadata(&path) else {
                        self.unsafe_paths.extend(consumers);
                        continue;
                    };
                    if meta.file_type().is_symlink() {
                        continue;
                    }
                    use std::os::unix::fs::MetadataExt;
                    if meta.dev() != device {
                        continue;
                    }
                    let modified = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|t| t.as_millis().min(i64::MAX as u128) as i64);
                    for consumer in &consumers {
                        if let Some(row) = self.rows.get_mut(consumer) {
                            row.bytes = row.bytes.saturating_add(meta.blocks().saturating_mul(512));
                            row.modified_ms = row.modified_ms.max(modified);
                            row.last_used_ms = row.last_used_ms.max(modified);
                        }
                    }
                    if meta.is_dir() {
                        if depth < 64 && (depth < 12 || consumers.iter().any(|p| self.rows.get(p).is_some_and(|r| !r.partial))) {
                            self.enter(path, depth + 1, Some(device), consumers, false);
                        } else {
                            self.unsafe_paths.extend(consumers);
                        }
                    }
                }
            }
        }
        self.snapshot(references)
    }

    fn enter(&mut self, path: PathBuf, depth: usize, device: Option<u64>, mut consumers: Vec<PathBuf>, _top: bool) {
        if self.visited.len() >= 100_000 {
            self.pending.clear();
            self.stack.clear();
            return;
        }
        if !self.visited.insert(path.clone()) {
            if let Some(prior) = self.rows.get(&path).cloned() {
                for consumer in &consumers {
                    if let Some(row) = self.rows.get_mut(consumer) {
                        row.bytes = row.bytes.saturating_add(prior.bytes);
                        row.modified_ms = row.modified_ms.max(prior.modified_ms);
                    }
                }
            }
            return;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            self.unsafe_paths.extend(consumers);
            return;
        };
        use std::os::unix::fs::MetadataExt;
        if !meta.is_dir() || meta.file_type().is_symlink() || device.is_some_and(|d| d != meta.dev()) {
            return;
        }
        let cargo = cargo_target(&path);
        if cargo {
            let modified_ms =
                meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|t| t.as_millis().min(i64::MAX as u128) as i64);
            self.rows.entry(path.clone()).or_insert_with(|| MachineBuildFolder {
                path: path.to_string_lossy().into_owned(),
                partial: !cargo,
                cargo_target: true,
                modified_ms,
                last_used_ms: modified_ms,
                bytes: meta.blocks().saturating_mul(512),
                ..Default::default()
            });
            consumers.push(path.clone());
        }
        match std::fs::read_dir(&path) {
            Ok(entries) => self.stack.push(Frame { path, entries, depth, device: meta.dev(), consumers }),
            Err(_) => {
                self.unsafe_paths.extend(consumers);
            }
        }
    }

    fn snapshot(&self, references: &[Reference]) -> Vec<MachineBuildFolder> {
        let unfinished = !self.stack.is_empty() || !self.pending.is_empty();
        let mut rows: BTreeMap<_, _> = self.completed.iter().filter(|_| unfinished).map(|r| (r.path.clone(), r.clone())).collect();
        for row in self.rows.values() {
            let mut row = row.clone();
            row.partial |= !self.done.contains(Path::new(&row.path)) || self.unsafe_paths.contains(Path::new(&row.path));
            rows.insert(row.path.clone(), row);
        }
        let mut rows: Vec<_> = rows.into_values().collect();
        for row in &mut rows {
            let mut refs: Vec<_> = references.iter().filter(|r| Path::new(&row.path).starts_with(&r.path)).collect();
            // An exact command reference beats a containing workspace scope,
            // including when a subagent builds outside its lead's workspace.
            if let Some(specificity) = refs.iter().map(|r| (r.path.components().count(), !r.scope)).max() {
                refs.retain(|r| (r.path.components().count(), !r.scope) == specificity);
            }
            row.session_ids = refs
                .iter()
                .filter(|r| r.archived_at_ms.is_none())
                .map(|r| r.session_id.clone())
                .filter(|s| !s.is_empty())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            row.last_used_ms = row.last_used_ms.max(refs.iter().filter_map(|r| r.last_used_ms).max());
            row.active = refs.iter().any(|r| r.active);
            // No automatic cleanup, even if this happens to be managed storage.
            row.carbon6_owned = false;
        }
        rows.sort_by_key(|r| std::cmp::Reverse(r.bytes));
        rows.truncate(64);
        rows
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkout_or_source_root_is_never_a_reclaim_candidate_even_with_cargo_markers() {
        for source in [".git", "Cargo.toml", "src", "main.rs"] {
            let tree = tempfile::tempdir().unwrap();
            let root = tree.path().canonicalize().unwrap();
            std::fs::write(root.join(source), "synthetic source").unwrap();
            std::fs::write(root.join(".rustc_info.json"), "{}").unwrap();
            let target = root.join("target");
            std::fs::create_dir(&target).unwrap();
            std::fs::write(target.join(".rustc_info.json"), "{}").unwrap();
            assert!(!cargo_target(&root), "{source} is protected even with a stray marker");
            let mut inventory = Inventory::default();
            let rows = inventory.advance_with(None, &root, &[], 0, 1000, Duration::from_secs(1));
            assert!(rows.iter().all(|row| Path::new(&row.path) != root));
            assert!(rows.iter().any(|row| Path::new(&row.path) == target && row.cargo_target));
            assert!(super::super::build_folders::remove_cargo_target_local(&root).is_err());
            assert!(root.join(source).exists(), "revalidation preserves source");
        }
    }

    #[test]
    fn unowned_temporary_test_data_is_not_a_build_folder_without_cargo_markers() {
        let tree = tempfile::tempdir().unwrap();
        let temp = tree.path().canonicalize().unwrap().join("temporary");
        let data = temp.join("test-data");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("result"), vec![1; 8192]).unwrap();
        let mut scan = Inventory::default();
        // Advance deterministically one traversal step at a time, including
        // incomplete snapshots, without consulting machine pressure or time.
        let mut rows = Vec::new();
        for _ in 0..20 {
            rows = scan.advance_with(None, &temp, &[], 1, 1, Duration::from_secs(60));
        }
        assert!(rows.is_empty(), "generic data is not build output or a reclaim candidate");
        assert!(data.join("result").exists());
    }

    #[test]
    fn empty_sweeps_are_cached_and_filesystem_root_is_not_a_scan_root() {
        let tree = tempfile::tempdir().unwrap();
        let temp = tree.path().join("not-yet-created");
        let mut scan = Inventory::default();
        assert!(scan.advance_with(None, &temp, &[], 1, 10, Duration::from_secs(1)).is_empty());
        std::fs::create_dir(&temp).unwrap();
        std::fs::write(temp.join(".rustc_info.json"), "{}").unwrap();
        assert!(scan.advance_with(None, &temp, &[], 2, 10, Duration::from_secs(1)).is_empty());
        assert!(!scan.advance_with(None, &temp, &[], 300_001, 10, Duration::from_secs(1)).is_empty());
        let mut scan = Inventory::default();
        assert!(scan.advance_with(None, Path::new("/"), &[], 1, 10, Duration::from_secs(1)).is_empty());
        assert!(scan.visited.is_empty());
    }

    #[test]
    fn incremental_nested_output_preserves_adjacent_evidence() {
        let tree = tempfile::tempdir().unwrap();
        let home = tree.path().canonicalize().unwrap().join("home");
        std::fs::create_dir_all(tree.path().join("tmp")).unwrap();
        let target = home.join("sample/target");
        let evidence = home.join("sample/evidence");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::create_dir_all(&evidence).unwrap();
        std::fs::write(target.join(".rustc_info.json"), "{}").unwrap();
        std::fs::write(target.join("output"), vec![1; 8192]).unwrap();
        std::fs::write(evidence.join("result"), "keep").unwrap();
        let mut scan = Inventory::default();
        let mut rows = Vec::new();
        for _ in 0..40 {
            rows = scan.advance_with(Some(&home), &tree.path().join("tmp"), &[], 0, 2, Duration::from_secs(1));
        }
        let output = rows.iter().find(|r| Path::new(&r.path) == target).unwrap();
        assert!(!output.partial);
        assert!(output.bytes >= 8192);
        assert!(rows.iter().filter(|r| !r.partial).all(|r| Path::new(&r.path) == target));
        assert!(rows.iter().all(|r| Path::new(&r.path) != home.join("sample")));
        assert!(evidence.join("result").exists());
    }

    #[test]
    fn generic_cache_tag_is_not_cargo() {
        let tree = tempfile::tempdir().unwrap();
        std::fs::write(tree.path().join("CACHEDIR.TAG"), "Signature: 8a477f597d28d172789f06886806bc55").unwrap();
        assert!(!cargo_target(tree.path()));
        std::fs::write(tree.path().join(".rustc_info.json"), "{}").unwrap();
        assert!(cargo_target(tree.path()));
    }

    #[test]
    fn idle_external_target_is_attributed_to_its_lead_not_containing_scope() {
        let tree = tempfile::tempdir().unwrap();
        let root = tree.path().canonicalize().unwrap();
        let target = root.join("outputs");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join(".rustc_info.json"), "{}").unwrap();
        let reference = |path: PathBuf, session: &str, scope| Reference {
            path,
            scope,
            session_id: session.into(),
            repository: String::new(),
            carbon6_owned: false,
            active: false,
            archived_at_ms: None,
            last_used_ms: Some(123),
        };
        let refs = vec![reference(root.clone(), "child", true), reference(target.clone(), "lead", false)];
        let mut scan = Inventory::default();
        let rows = scan.advance_with(None, &root, &refs, 1_000, 1000, Duration::from_secs(1));
        let folder = rows.iter().find(|r| Path::new(&r.path) == target).unwrap();
        assert_eq!(folder.session_ids, ["lead"]);
        assert!(!folder.active);
        let plan = crate::resource_guardian::plan(std::slice::from_ref(folder));
        assert!(plan.sessions.contains_key("lead"));
        assert!(!plan.sessions.contains_key("child"));
    }
}
