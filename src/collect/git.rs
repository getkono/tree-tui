//! Git collectors (pure-Rust via `gix`): churn over recent history and
//! working-tree status, each keyed by path relative to the scanned root.
//!
//! Everything degrades gracefully: a missing/unreadable repository, an unborn
//! HEAD, or any gix error yields an empty map rather than failing the lens. All
//! work runs on a blocking thread (see the event loop).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use gix::bstr::BStr;

use crate::model::{ChurnData, StatusData};

/// How many commits of history churn inspects, newest first. Bounds the cost on
/// repositories with very long histories.
const CHURN_MAX_COMMITS: usize = 5000;

/// Whether `root` is inside a git repository.
pub fn is_repo(root: &Path) -> bool {
    gix::discover(root).is_ok()
}

/// The short (7-hex) hash of the repository's current `HEAD` commit, or `None`
/// when `root` is not in a git repository or `HEAD` is unborn.
pub fn head_short_hash(root: &Path) -> Option<String> {
    let repo = gix::discover(root).ok()?;
    let head = repo.head_id().ok()?;
    Some(head.to_hex_with_len(7).to_string())
}

/// Per-file churn (lines added/deleted and commit touches) over the most recent
/// [`CHURN_MAX_COMMITS`] commits reachable from HEAD.
///
/// Note: summed up the tree a directory's `commits` double-counts a commit that
/// touched several of its files — it is a churn weight, not a commit count.
pub fn churn(scan_root: &Path) -> HashMap<PathBuf, ChurnData> {
    let mut map = HashMap::new();
    let Ok(repo) = gix::discover(scan_root) else {
        return map;
    };
    let prefix = repo_prefix(&repo, scan_root);

    let Ok(head_id) = repo.head_id() else {
        return map; // unborn HEAD / empty repo
    };
    let Ok(walk) = repo.rev_walk(Some(head_id.detach())).all() else {
        return map;
    };
    let Ok(mut cache) = repo.diff_resource_cache_for_tree_diff() else {
        return map;
    };

    for info in walk.filter_map(Result::ok).take(CHURN_MAX_COMMITS) {
        let Ok(commit) = repo.find_commit(info.id) else {
            continue;
        };
        let Ok(tree) = commit.tree() else {
            continue;
        };
        let parent_tree = match commit.parent_ids().next() {
            Some(parent) => {
                let Ok(parent_commit) = repo.find_commit(parent.detach()) else {
                    continue;
                };
                let Ok(parent_tree) = parent_commit.tree() else {
                    continue;
                };
                parent_tree
            }
            None => repo.empty_tree(),
        };

        let Ok(mut platform) = parent_tree.changes() else {
            continue;
        };
        let _ = platform.for_each_to_obtain_tree(&tree, |change| {
            if let Some(counts) = change
                .diff(&mut cache)
                .ok()
                .and_then(|mut p| p.line_counts().ok())
                .flatten()
                && let Some(rel) = tree_rel(change.location(), &prefix)
            {
                let entry: &mut ChurnData = map.entry(rel).or_default();
                entry.added += u64::from(counts.insertions);
                entry.deleted += u64::from(counts.removals);
                entry.commits += 1;
            }
            cache.clear_resource_cache_keep_allocation();
            Ok(gix::object::tree::diff::Action::Continue(()))
        });
    }

    map
}

/// Per-file working-tree status counts (added/modified/deleted), including
/// untracked files.
pub fn status(scan_root: &Path) -> HashMap<PathBuf, StatusData> {
    use gix::status::index_worktree::iter::Summary;

    let mut map = HashMap::new();
    let Ok(repo) = gix::discover(scan_root) else {
        return map;
    };
    let prefix = repo_prefix(&repo, scan_root);

    let Ok(platform) = repo.status(gix::progress::Discard) else {
        return map;
    };
    let platform = platform.untracked_files(gix::status::UntrackedFiles::Files);
    let Ok(iter) = platform.into_index_worktree_iter(Vec::<gix::bstr::BString>::new()) else {
        return map;
    };

    for item in iter {
        let Ok(item) = item else {
            continue;
        };
        let Some(summary) = item.summary() else {
            continue;
        };
        let Some(rel) = tree_rel(item.rela_path(), &prefix) else {
            continue;
        };
        let entry: &mut StatusData = map.entry(rel).or_default();
        match summary {
            Summary::Added | Summary::IntentToAdd | Summary::Copied => entry.added += 1,
            Summary::Removed => entry.deleted += 1,
            // Modified / TypeChange / Conflict / Renamed and any future variant
            // count as a modification.
            _ => entry.modified += 1,
        }
    }

    map
}

/// Every path the git index tracks, relative to the scanned root.
///
/// The walk alone cannot answer this: a file that is tracked *and* matches a
/// `.gitignore` rule is still tracked, and an ignore-rule walk drops it. The
/// skeleton unions this set in so a tracked file always has a node.
///
/// Returns an empty vec outside a repository, for a bare repository, or on any
/// gix error (a torn read while `git` rewrites `.git/index`, say) — the caller
/// then shows the walk's own set, and the next rescan corrects it.
/// Whether `scan_root` is in a repository, and everything that repository's
/// index tracks — from a single `discover`, since the walk needs both and this
/// runs again on every filesystem event.
pub fn repo_files(scan_root: &Path) -> (bool, Vec<PathBuf>) {
    let Ok(repo) = gix::discover(scan_root) else {
        return (false, Vec::new());
    };
    (true, tracked_in(&repo, scan_root))
}

fn tracked_in(repo: &gix::Repository, scan_root: &Path) -> Vec<PathBuf> {
    // `None` here means a bare repo (no worktree files to show) or a workdir
    // that won't relate to the scan root. Either way, bail: unlike the lens
    // collectors — whose stray keys `aggregate` drops for want of a node —
    // this set *creates* nodes, so a wrong prefix would fabricate them.
    let Some(prefix) = repo_prefix(repo, scan_root) else {
        return Vec::new();
    };
    let Ok(index) = repo.index_or_empty() else {
        return Vec::new();
    };
    let state: &gix::index::State = &index;
    let prefix = Some(prefix);
    state
        .entries()
        .iter()
        .filter(|entry| is_tracked_file(entry.mode))
        .filter_map(|entry| tree_rel(entry.path(state), &prefix))
        .collect()
}

/// Whether an index entry names a file the tree should show — excluding
/// submodule gitlinks and the directory entries a sparse index holds, neither
/// of which is a file on disk.
fn is_tracked_file(mode: gix::index::entry::Mode) -> bool {
    !mode.is_submodule() && !mode.is_sparse()
}

/// The scan root's path relative to the repository work directory (the prefix to
/// strip from repo-relative git paths). `None` if it can't be determined.
fn repo_prefix(repo: &gix::Repository, scan_root: &Path) -> Option<PathBuf> {
    let workdir = repo.workdir()?.canonicalize().ok()?;
    // Canonicalize both sides: a root reached through a symlink would not
    // strip, and `tracked_files` treats that as "no prefix" and bails — which
    // would silently switch the tracked-file union off.
    let scan_root = scan_root.canonicalize().ok()?;
    scan_root.strip_prefix(&workdir).ok().map(Path::to_path_buf)
}

/// Convert a repo-relative git path to a path relative to the scanned root, or
/// `None` if it lies outside the scanned subtree, or isn't representable as a
/// native path (non-UTF-8 bytes on a non-Unix platform).
fn tree_rel(location: &BStr, prefix: &Option<PathBuf>) -> Option<PathBuf> {
    let path = gix::path::from_bstr(location).ok()?;
    match prefix {
        Some(p) if !p.as_os_str().is_empty() => path.strip_prefix(p).ok().map(Path::to_path_buf),
        _ => Some(path.into_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loc(s: &str) -> &BStr {
        BStr::new(s.as_bytes())
    }

    #[test]
    fn tree_rel_passes_through_at_repo_root() {
        // No prefix (scan root == repo root): paths are already tree-relative.
        assert_eq!(
            tree_rel(loc("src/main.rs"), &None),
            Some(PathBuf::from("src/main.rs"))
        );
        // An empty prefix behaves the same.
        assert_eq!(
            tree_rel(loc("src/main.rs"), &Some(PathBuf::new())),
            Some(PathBuf::from("src/main.rs"))
        );
    }

    #[test]
    fn tree_rel_strips_the_subdir_prefix() {
        let prefix = Some(PathBuf::from("crate"));
        assert_eq!(
            tree_rel(loc("crate/src/main.rs"), &prefix),
            Some(PathBuf::from("src/main.rs"))
        );
    }

    #[test]
    fn tree_rel_drops_paths_outside_the_scanned_subtree() {
        let prefix = Some(PathBuf::from("crate"));
        assert_eq!(tree_rel(loc("other/file.rs"), &prefix), None);
    }

    /// A scratch repository under the system temp dir, removed on drop.
    struct TempRepo(PathBuf);

    impl TempRepo {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "tree-tui-git-{tag}-{}-{:?}",
                std::process::id(),
                std::thread::current().id(),
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("create the temp root");
            Self(dir)
        }

        fn write(&self, rel: &str, body: &str) {
            let path = self.0.join(rel);
            std::fs::create_dir_all(path.parent().expect("a parent"))
                .expect("create a fixture directory");
            std::fs::write(path, body).expect("write a fixture file");
        }

        fn remove(&self, rel: &str) {
            std::fs::remove_file(self.0.join(rel)).expect("remove a fixture file");
        }

        /// Run `git` in the repository. The variables a git hook exports are
        /// dropped, so running the suite from a hook cannot redirect these
        /// commands at the checkout being pushed; the user's configuration is
        /// ignored so signing or hooks cannot interfere.
        fn git(&self, args: &[&str]) {
            let output = std::process::Command::new("git")
                .arg("-C")
                .arg(&self.0)
                .args(args)
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_INDEX_FILE")
                .env_remove("GIT_OBJECT_DIRECTORY")
                .env_remove("GIT_COMMON_DIR")
                .env_remove("GIT_PREFIX")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", self.0.join(".git/no-global-config"))
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .output()
                .expect("run git");
            assert!(output.status.success(), "git {args:?}: {output:?}");
        }

        fn commit_all(&self, message: &str) {
            self.git(&["add", "-A"]);
            self.git(&["commit", "-q", "-m", message]);
        }
    }

    impl Drop for TempRepo {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Whether a `git` binary exists; without one these tests skip.
    fn has_git() -> bool {
        std::process::Command::new("git")
            .arg("--version")
            .output()
            .is_ok()
    }

    /// `(path, added, deleted, commits)` per file, sorted by path.
    fn churn_rows(root: &Path) -> Vec<(String, u64, u64, u64)> {
        let mut rows: Vec<_> = churn(root)
            .into_iter()
            .map(|(path, c)| {
                let path = path.to_string_lossy().replace('\\', "/");
                (path, c.added, c.deleted, c.commits)
            })
            .collect();
        rows.sort();
        rows
    }

    #[test]
    fn churn_sums_line_changes_over_history() {
        if !has_git() {
            return;
        }
        let repo = TempRepo::new("churn");
        repo.git(&["init", "-q"]);
        repo.write("crate/lib.rs", "one\ntwo\nthree\n");
        repo.write("gone.txt", "bye\n");
        repo.commit_all("first");
        repo.write("crate/lib.rs", "one\n2\nthree\nfour\n");
        repo.commit_all("second");
        repo.remove("gone.txt");
        repo.commit_all("third");

        assert_eq!(
            churn_rows(&repo.0),
            vec![
                ("crate/lib.rs".to_string(), 5, 1, 2),
                ("gone.txt".to_string(), 1, 1, 2),
            ]
        );
        assert_eq!(
            churn_rows(&repo.0.join("crate")),
            vec![("lib.rs".to_string(), 5, 1, 2)],
            "a subdirectory sees only its own files, relative to itself"
        );
    }

    #[test]
    fn status_counts_worktree_changes_by_kind() {
        if !has_git() {
            return;
        }
        let repo = TempRepo::new("status");
        repo.git(&["init", "-q"]);
        for name in ["clean.txt", "edited.txt", "gone.txt"] {
            repo.write(name, "body\n");
        }
        repo.write(".gitignore", "ignored.txt\n");
        repo.commit_all("first");
        repo.write("edited.txt", "a longer body\n");
        repo.remove("gone.txt");
        repo.write("ignored.txt", "x\n");
        repo.write("new/a.txt", "x\n");
        repo.write("new/b.txt", "x\n");

        let mut rows: Vec<_> = status(&repo.0)
            .into_iter()
            .map(|(path, s)| {
                let path = path.to_string_lossy().replace('\\', "/");
                (path, s.added, s.modified, s.deleted)
            })
            .collect();
        rows.sort();
        assert_eq!(
            rows,
            vec![
                ("edited.txt".to_string(), 0, 1, 0),
                ("gone.txt".to_string(), 0, 0, 1),
                ("new/a.txt".to_string(), 1, 0, 0),
                ("new/b.txt".to_string(), 1, 0, 0),
            ],
            "untracked files are listed one by one; clean and ignored ones are not"
        );
    }

    #[test]
    fn sha256_repositories_are_read_like_sha1_ones() {
        if !has_git() {
            return;
        }
        let repo = TempRepo::new("sha256");
        repo.git(&["init", "-q", "--object-format=sha256"]);
        repo.write("a.txt", "one\ntwo\n");
        repo.commit_all("first");
        repo.write("a.txt", "one\n2\nthree\n");
        repo.commit_all("second");

        assert!(is_repo(&repo.0));
        assert_eq!(head_short_hash(&repo.0).map(|hash| hash.len()), Some(7));
        assert_eq!(
            repo_files(&repo.0),
            (true, vec![PathBuf::from("a.txt")]),
            "the index is readable"
        );
        assert_eq!(churn_rows(&repo.0), vec![("a.txt".to_string(), 4, 1, 2)]);
        assert!(status(&repo.0).is_empty(), "a clean worktree");

        repo.write("a.txt", "a much longer body\n");
        repo.write("new.txt", "x\n");
        let status = status(&repo.0);
        assert_eq!(status.len(), 2);
        assert_eq!(status[Path::new("a.txt")].modified, 1);
        assert_eq!(status[Path::new("new.txt")].added, 1);
    }
}
