use thiserror::Error;

/// Known value-taking flags accepted by `fleet job run` (and `job run`).
pub const JOB_RUN_VALUE_FLAGS: &[&str] = &[
    "--id",
    "--repo",
    "--check",
    "--backend",
    "--workdir",
    "--git-mirror",
    "--git-repo",
    "--rev",
    "--git-base",
    "--base",
    "--cache-key",
    "--cpus",
    "--memory-mb",
    "--timeout-secs",
    "--cap",
];

/// Known boolean / help flags accepted by `fleet job run` (and `job run`).
pub const JOB_RUN_BOOL_FLAGS: &[&str] = &[
    "--auto-size",
    "--no-auto-size",
    "--dry-run",
    "--force",
    "--json",
    "-h",
    "--help",
    "-V",
    "--version",
];

/// Retired legacy `job run` flags with actionable migration guidance.
pub const RETIRED_JOB_RUN_FLAGS: &[(&str, &str)] = &[
    (
        "--profile",
        "use explicit `--cpus <N> --memory-mb <MB>` (and optional `--auto-size`) instead",
    ),
    (
        "--skip-precheck",
        "implicit prechecks are retired; use `--check <NAME>`, `--cap <CAP>`, and `--dry-run`",
    ),
    (
        "--ref",
        "use `--workdir <PATH>` and `--repo <NAME>` instead",
    ),
    (
        "--detach",
        "use `fleet serve` for background execution or `fleet spawn` / `fleet watch` for agent sessions",
    ),
    (
        "--key",
        "use `--cache-key <DIGEST>` for check caching or `--base <KEY>` for warm-base locality",
    ),
];

const CURRENT_FLAGS_SUMMARY: &str = "current flags: --cpus, --memory-mb, --repo, --check, --cap, --workdir, --git-mirror, --rev, --git-base, --base, --cache-key, --backend, --timeout-secs, --auto-size, --dry-run, --json";

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum JobRunFlagError {
    #[error(
        "retired flag '{flag}' is no longer supported on `fleet job run`: {hint} ({CURRENT_FLAGS_SUMMARY})"
    )]
    RetiredFlag { flag: String, hint: &'static str },
    #[error(
        "unknown flag '{flag}' before `--` on `fleet job run`; leading `-*` tokens are rejected before `--` so typos never execute remotely. Pass `--` before <COMMAND> if the executable starts with `-` ({CURRENT_FLAGS_SUMMARY})"
    )]
    UnknownLeadingFlag { flag: String },
}

/// Validates arguments passed after `fleet job run` (or `job run`).
///
/// Any leading `-*` argument before an explicit `--` separator that is not a recognized
/// `fleet job run` flag is rejected immediately so retired or misspelled flags are never
/// swallowed into `<COMMAND>` and executed remotely.
pub fn validate_job_run_args(args: &[String]) -> Result<(), JobRunFlagError> {
    let mut idx = 0;
    while idx < args.len() {
        let tok = args[idx].as_str();
        if tok == "--" {
            return Ok(());
        }
        if !tok.starts_with('-') {
            // Reached the positional <COMMAND> executable; trailing command flags are allowed.
            return Ok(());
        }
        if JOB_RUN_BOOL_FLAGS.contains(&tok) {
            idx += 1;
            continue;
        }
        let flag_name = tok.split_once('=').map_or(tok, |(name, _)| name);
        if JOB_RUN_VALUE_FLAGS.contains(&flag_name) {
            if tok.contains('=') {
                idx += 1;
            } else {
                idx += 2;
            }
            continue;
        }
        if let Some((_, hint)) = RETIRED_JOB_RUN_FLAGS
            .iter()
            .find(|(retired, _)| *retired == flag_name)
        {
            return Err(JobRunFlagError::RetiredFlag {
                flag: flag_name.to_owned(),
                hint,
            });
        }
        return Err(JobRunFlagError::UnknownLeadingFlag {
            flag: tok.to_owned(),
        });
    }
    Ok(())
}

/// Validates a full rewritten CLI argv (`["fleet", "job", "run", ...]`).
/// Returns `Ok(())` for any subcommand other than `job run`.
pub fn validate_cli_argv(argv: &[String]) -> Result<(), JobRunFlagError> {
    if argv.len() >= 3 && argv[1] == "job" && argv[2] == "run" {
        validate_job_run_args(&argv[3..])
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ss(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn rejects_retired_profile_and_skip_precheck_flags() {
        let err = validate_job_run_args(&ss(&[
            "--profile",
            "small",
            "--skip-precheck",
            "--",
            "bash",
            "-c",
            "echo hi",
        ]))
        .err();
        assert!(matches!(
            err,
            Some(JobRunFlagError::RetiredFlag { ref flag, .. }) if flag == "--profile"
        ));
        let msg = err.map_or_else(String::new, |e| e.to_string());
        assert!(msg.contains("--cpus"));
        assert!(msg.contains("--memory-mb"));
        assert!(msg.contains("--workdir"));
        assert!(msg.contains("--cap"));
    }

    #[test]
    fn rejects_all_retired_flags() {
        for &(flag, _) in RETIRED_JOB_RUN_FLAGS {
            let err = validate_job_run_args(&ss(&[flag, "x", "bash"])).err();
            assert!(
                matches!(err, Some(JobRunFlagError::RetiredFlag { flag: ref f, .. }) if f == flag),
                "expected RetiredFlag for {flag}, got {err:?}"
            );
        }
    }

    #[test]
    fn accepts_valid_flags_and_command_flags() {
        assert!(
            validate_job_run_args(&ss(&[
                "--cpus",
                "4",
                "--memory-mb=4096",
                "--cap",
                "docker",
                "--cap",
                "kvm",
                "--dry-run",
                "--",
                "bash",
                "-c",
                "echo ok",
            ]))
            .is_ok()
        );
        assert!(validate_job_run_args(&ss(&["--cpus", "2", "bash", "-c", "echo ok"])).is_ok());
        assert!(validate_job_run_args(&ss(&["--", "-weird-cmd", "--profile"])).is_ok());
    }

    #[test]
    fn rejects_unknown_leading_hyphen_tokens_before_separator() {
        assert!(matches!(
            validate_job_run_args(&ss(&["--bogus", "bash"])),
            Err(JobRunFlagError::UnknownLeadingFlag { .. })
        ));
        assert!(matches!(
            validate_job_run_args(&ss(&["-x", "bash"])),
            Err(JobRunFlagError::UnknownLeadingFlag { .. })
        ));
        assert!(matches!(
            validate_job_run_args(&ss(&["-", "bash"])),
            Err(JobRunFlagError::UnknownLeadingFlag { .. })
        ));
    }
}
