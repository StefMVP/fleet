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

#[cfg(test)]
mod tests {
    use super::*;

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
