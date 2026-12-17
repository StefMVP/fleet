//! Home-relative paths shared by the CLI, adapters and session hosts.

use std::path::PathBuf;

/// Tool directories under `$HOME` that fleet puts on `PATH` for jobs and agent panes,
/// in priority order: mise shims, user binaries, cargo, dotnet.
pub const HOME_TOOL_DIRS: &[&str] = &[
    ".local/share/mise/shims",
    ".local/bin",
    ".cargo/bin",
    ".dotnet",
];

/// Expand a leading `~` or `~/` with `$HOME`. Other paths return unchanged.
#[must_use]
pub fn expand_tilde(raw: &str) -> PathBuf {
    let home = std::env::var("HOME").ok();
    match (raw.strip_prefix("~/"), home) {
        (Some(rest), Some(home)) => PathBuf::from(home).join(rest),
        (None, Some(home)) if raw == "~" => PathBuf::from(home),
        _ => PathBuf::from(raw),
    }
}

/// Canonicalizes a repository name into a lowercase single-segment slug shared across
/// `fleet-store`, `fleet-job`, `fleet-cli`, and `~/.cache/fleet-git/`.
#[must_use]
pub fn canonical_repo_slug(raw: &str) -> String {
    let trimmed = raw.trim().to_ascii_lowercase();
    let stripped = trimmed.strip_suffix(".git").unwrap_or(&trimmed);
    let mut out = String::with_capacity(stripped.len());
    let mut prev_dash = false;
    for ch in stripped.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.') {
            out.push(ch);
            prev_dash = false;
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    let clean = out.trim_matches(|c| c == '-' || c == '.');
    if clean.is_empty() || clean.contains("..") {
        "repo".to_owned()
    } else {
        clean.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_repo_slug_lowercases_and_sanitizes_consistently() {
        assert_eq!(canonical_repo_slug("MixedCaseApp"), "mixedcaseapp");
        assert_eq!(canonical_repo_slug("mixedcaseapp"), "mixedcaseapp");
        assert_eq!(canonical_repo_slug("Acme/Shop.git"), "acme-shop");
        assert_eq!(canonical_repo_slug(".."), "repo");
        assert_eq!(canonical_repo_slug("../evil/path"), "evil-path");
    }

    #[test]
    fn tilde_expands_only_at_the_start() {
        let Ok(home) = std::env::var("HOME") else {
            return;
        };
        assert_eq!(expand_tilde("~/a/b"), PathBuf::from(&home).join("a/b"));
        assert_eq!(expand_tilde("~"), PathBuf::from(&home));
        assert_eq!(expand_tilde("/abs/~/x"), PathBuf::from("/abs/~/x"));
        assert_eq!(expand_tilde("~user/x"), PathBuf::from("~user/x"));
        assert_eq!(expand_tilde("rel"), PathBuf::from("rel"));
    }
}
