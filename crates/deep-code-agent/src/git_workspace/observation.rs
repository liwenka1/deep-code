//! Git-visible primary source at an observation point, including unstaged and
//! untracked files. All staging below happens in the existing private Git view.
use std::collections::BTreeSet;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::{IsolatedGit, IsolatedGitError, checked, line, output};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceBaseline {
    pub head: Option<String>,
    pub tree: String,
    pub dirty_paths: Vec<String>,
    pub paths_truncated: bool,
}

impl WorkspaceBaseline {
    pub(crate) fn capture(root: &Path) -> Option<Self> {
        Self::observe(root, true).ok()
    }

    pub(crate) fn sample_tree(root: &Path) -> Option<String> {
        Self::observe(root, false).ok().map(|s| s.tree)
    }

    pub(crate) async fn tree(root: &Path) -> Option<String> {
        let root = root.to_owned();
        tokio::task::spawn_blocking(move || Self::sample_tree(&root))
            .await
            .ok()
            .flatten()
    }

    fn observe(root: &Path, list_dirty: bool) -> Result<Self, IsolatedGitError> {
        // A task opened below the top level cannot describe its sibling sources.
        if root.join(".git").symlink_metadata().is_err() {
            return Err(IsolatedGitError::NotARepository);
        }
        let repo = IsolatedGit::with_limits(root, true)?;
        let mut dirty = BTreeSet::new();
        let mut collect = || -> Result<(), IsolatedGitError> {
            let bytes = checked(output(repo.command().args([
                "diff",
                "--cached",
                "--name-only",
                "--no-renames",
                "--no-ext-diff",
                "--ignore-submodules=dirty",
                "-z",
                repo.diff_base(),
                "--",
                ".",
                ":(exclude).deep-code",
            ]))?)?;
            for path in bytes.split(|b| *b == 0).filter(|p| !p.is_empty()) {
                dirty.insert(String::from_utf8_lossy(path).into_owned());
            }
            Ok(())
        };
        // Take the staged delta before overlaying the worktree, so a staged
        // edit subsequently reverted ONLY in the worktree still shows up.
        if list_dirty {
            collect()?;
        }
        checked(repo.stage_all()?)?;
        if list_dirty {
            collect()?;
        }
        let oid = |args: &[&str]| -> Result<String, IsolatedGitError> {
            let bytes = checked(output(repo.command().args(args))?)?;
            Ok(String::from_utf8_lossy(line(&bytes)).into_owned())
        };
        Ok(Self {
            head: if list_dirty && repo.has_head() {
                Some(oid(&["rev-parse", "HEAD"])?)
            } else {
                None
            },
            tree: oid(&["write-tree"])?,
            paths_truncated: dirty.len() > 32,
            dirty_paths: dirty.into_iter().take(32).collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, process::Command};

    #[tokio::test]
    async fn workspace_observation_includes_local_changes_and_fingerprints_untracked_sources() {
        let repo = tempfile::tempdir().unwrap();
        let root = repo.path().canonicalize().unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .current_dir(&root)
                .args([
                    "-c",
                    "user.name=Fixture",
                    "-c",
                    "user.email=test@example.invalid",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}");
            out.stdout
        };
        git(&["init", "-q"]);
        fs::write(root.join("price.js"), "old").unwrap();
        fs::write(root.join(".gitignore"), "dist/\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "base"]);
        fs::write(root.join("price.js"), "staged").unwrap();
        git(&["add", "price.js"]);
        fs::write(root.join("price.js"), "old").unwrap();
        fs::write(root.join("local.js"), "local").unwrap();
        let index = git(&["ls-files", "--stage"]);
        let observed = WorkspaceBaseline::capture(&root).unwrap();
        assert_eq!(observed.dirty_paths, ["local.js", "price.js"]);
        assert_eq!(
            observed.head.unwrap(),
            String::from_utf8(git(&["rev-parse", "HEAD"]))
                .unwrap()
                .trim()
        );
        for dir in [".deep-code", "dist"] {
            fs::create_dir(root.join(dir)).unwrap();
            fs::write(root.join(dir).join("noise"), "artifact").unwrap();
        }
        assert_eq!(WorkspaceBaseline::tree(&root).await.unwrap(), observed.tree);
        fs::write(root.join("local.js"), "other").unwrap();
        assert_ne!(WorkspaceBaseline::tree(&root).await.unwrap(), observed.tree);
        assert_eq!(git(&["ls-files", "--stage"]), index);
    }
}
