use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use globset::{Glob, GlobSet, GlobSetBuilder};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum OwnerPolicyError {
    #[error("invalid owner path glob '{pattern}': {source}")]
    InvalidGlob {
        pattern: String,
        #[source]
        source: globset::Error,
    },
}

/// Pure owner-pane isolation policy.
/// Fleet must never steer, prompt, close, or dispatch into an owner workspace or checkout.
/// Registered linked worktrees under `<owner-repo>/.worktrees/<name>` are agent space unless
/// that exact worktree path is also explicitly listed as an owner path.
#[derive(Debug, Clone)]
pub struct OwnerPolicy {
    workspaces: BTreeSet<String>,
    owner_roots: Vec<PathBuf>,
    owner_globs: GlobSet,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneContext<'a> {
    pub workspace_id: Option<&'a str>,
    pub cwd: Option<&'a Path>,
    pub foreground_cwd: Option<&'a Path>,
}

impl OwnerPolicy {
    pub fn new(
        workspaces: impl IntoIterator<Item = String>,
        owner_paths: impl IntoIterator<Item = String>,
    ) -> Result<Self, OwnerPolicyError> {
        let workspaces = workspaces.into_iter().collect();
        let mut owner_roots = Vec::new();
        let mut builder = GlobSetBuilder::new();
        for raw in owner_paths {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.contains('*') || trimmed.contains('?') || trimmed.contains('[') {
                let glob = Glob::new(trimmed).map_err(|source| OwnerPolicyError::InvalidGlob {
                    pattern: trimmed.to_owned(),
                    source,
                })?;
                builder.add(glob);
            } else {
                owner_roots.push(PathBuf::from(trimmed));
            }
        }
        let owner_globs = builder
            .build()
            .map_err(|source| OwnerPolicyError::InvalidGlob {
                pattern: "<globset>".to_owned(),
                source,
            })?;
        Ok(Self {
            workspaces,
            owner_roots,
            owner_globs,
        })
    }

    /// Evaluates whether `pane` is protected owner space.
    /// `is_registered_worktree(repo_root, worktree_dir)` must check Git's real worktree
    /// registry so a plain directory or symlink under `.worktrees/` cannot spoof agent space.
    pub fn is_owner_pane<F>(&self, pane: &PaneContext<'_>, is_registered_worktree: F) -> bool
    where
        F: Fn(&Path, &Path) -> bool,
    {
        if let Some(ws) = pane.workspace_id
            && self.workspaces.contains(ws)
        {
            return true;
        }
        for candidate in [pane.cwd, pane.foreground_cwd].into_iter().flatten() {
            if self.is_owner_path(candidate, &is_registered_worktree) {
                return true;
            }
        }
        false
    }

    pub fn is_owner_path<F>(&self, candidate: &Path, is_registered_worktree: &F) -> bool
    where
        F: Fn(&Path, &Path) -> bool,
    {
        if self.owner_globs.is_match(candidate) {
            return true;
        }
        let mut protected = false;
        for root in &self.owner_roots {
            if candidate == root {
                return true;
            }
            if let Ok(rel) = candidate.strip_prefix(root) {
                let mut comps = rel.components();
                let first = comps.next().map(std::path::Component::as_os_str);
                let second = comps.next().map(std::path::Component::as_os_str);
                if let (Some(dir), Some(wt_name)) = (first, second)
                    && dir == ".worktrees"
                {
                    let wt_path = root.join(dir).join(wt_name);
                    // Only registered linked worktrees are agent space, and an explicit
                    // owner_root matching the worktree still wins via the loop.
                    if is_registered_worktree(root, &wt_path) {
                        continue;
                    }
                }
                protected = true;
            }
        }
        protected
    }
}
