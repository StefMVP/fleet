use std::path::{Path, PathBuf};
use std::time::Duration;

use fleet_adapters::transport::Transport;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum SourceError {
    #[error("git source error: {0}")]
    Git(String),
}

/// Packages a commit from `repo_dir` into a self-contained Git bundle (for transfer to
/// isolated sandboxes or remote hosts without exposing credentials or ambient remotes).
pub fn create_bundle(
    repo_dir: &Path,
    git_ref: &str,
    dest_bundle: &Path,
) -> Result<PathBuf, SourceError> {
    if let Some(parent) = dest_bundle.parent() {
        std::fs::create_dir_all(parent).map_err(|e| SourceError::Git(e.to_string()))?;
    }
    let repo_s = repo_dir.to_string_lossy();
    let dest_s = dest_bundle.to_string_lossy();
    let out = Transport::Local
        .run(
            &["git", "-C", &repo_s, "bundle", "create", &dest_s, git_ref],
            None,
            None,
            Duration::from_secs(60),
        )
        .map_err(|e| SourceError::Git(e.to_string()))?;
    if out.code != 0 {
        return Err(SourceError::Git(out.stderr.trim().to_owned()));
    }
    Ok(dest_bundle.to_path_buf())
}

/// Restores a clean working checkout from a Git bundle into `dest_dir`.
pub fn clone_from_bundle(bundle: &Path, dest_dir: &Path) -> Result<PathBuf, SourceError> {
    let bundle_s = bundle.to_string_lossy();
    let dest_s = dest_dir.to_string_lossy();
    let out = Transport::Local
        .run(
            &["git", "clone", "-q", &bundle_s, &dest_s],
            None,
            None,
            Duration::from_secs(60),
        )
        .map_err(|e| SourceError::Git(e.to_string()))?;
    if out.code != 0 {
        return Err(SourceError::Git(out.stderr.trim().to_owned()));
    }
    Ok(dest_dir.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn real_git_bundle_roundtrip_preserves_commit_tree() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let src = dir.path().join("src");
        let bundle = dir.path().join("out/repo.bundle");
        let restored = dir.path().join("restored");
        std::fs::create_dir_all(&src)?;
        std::fs::write(src.join("hello.txt"), "fleet-bundle-proof\n")?;

        let src_s = src.to_string_lossy().into_owned();
        for args in [
            vec!["git", "-C", &src_s, "init", "-q"],
            vec!["git", "-C", &src_s, "add", "hello.txt"],
            vec![
                "git",
                "-C",
                &src_s,
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-qm",
                "Initial",
            ],
        ] {
            let out = Transport::Local.run(&args, None, None, Duration::from_secs(10))?;
            assert_eq!(out.code, 0, "git failed: {}", out.stderr);
        }

        let _ = create_bundle(&src, "HEAD", &bundle)?;
        let _ = clone_from_bundle(&bundle, &restored)?;
        assert_eq!(
            std::fs::read_to_string(restored.join("hello.txt"))?,
            "fleet-bundle-proof\n"
        );
        Ok(())
    }
}
