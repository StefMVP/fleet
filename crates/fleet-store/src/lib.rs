pub mod blobs;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use blobs::BlobStore;
pub use blobs::{BlobSweepStats, DEFAULT_BLOB_TTL_MS, MAX_INLINE_PREVIEW_BYTES};

use fleet_core::paths::canonical_repo_slug;
use fleet_core::scheduler::{BackendTelemetry, PlacementDecision, ResourceSample};
pub use fleet_core::signals::SignalDeliveryState;
use fleet_core::state::{AttemptId, JobRecord, JobState, LeaseEpoch, StateError};
use fleet_core::watch::{WatchError, WatchNotice, WatchRecord, WatchState};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use thiserror::Error;

const SCHEMA_SQL: &str = r"

CREATE TABLE IF NOT EXISTS jobs (
    id TEXT PRIMARY KEY,
    title TEXT NOT NULL,
    repo TEXT NOT NULL,
    branch TEXT NOT NULL,
    state TEXT NOT NULL,
    attempt INTEGER NOT NULL,
    lease_epoch INTEGER NOT NULL,
    session_id TEXT,
    backend TEXT,
    note TEXT,
    proof TEXT,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    finished_at_ms INTEGER,
    delivered_at_ms INTEGER,
    trace_id TEXT
);

CREATE TABLE IF NOT EXISTS events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    job_id TEXT NOT NULL,
    ts_ms INTEGER NOT NULL,
    kind TEXT NOT NULL,
    detail TEXT,
    emitted INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_events_pending ON events (emitted, id);

CREATE TABLE IF NOT EXISTS resource_samples (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    repo TEXT NOT NULL,
    check_name TEXT NOT NULL,
    peak_memory_mb INTEGER NOT NULL,
    peak_cpus REAL NOT NULL,
    duration_secs INTEGER NOT NULL,
    oom_killed INTEGER NOT NULL DEFAULT 0,
    recorded_at_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_resource_samples_lookup
    ON resource_samples (repo, check_name, recorded_at_ms DESC);

CREATE TABLE IF NOT EXISTS sandbox_tasks (
    id TEXT PRIMARY KEY,
    repo TEXT NOT NULL,
    check_name TEXT NOT NULL,
    command_json TEXT NOT NULL,
    cpus INTEGER NOT NULL,
    memory_mb INTEGER NOT NULL,
    state TEXT NOT NULL,
    backend TEXT,
    sandbox_name TEXT,
    attempt INTEGER NOT NULL DEFAULT 0,
    exit_code INTEGER,
    stdout TEXT,
    stderr TEXT,
    stdout_blob TEXT,
    stderr_blob TEXT,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    trace_id TEXT,
    rev TEXT,
    owner_pid INTEGER
);
CREATE INDEX IF NOT EXISTS idx_sandbox_tasks_state ON sandbox_tasks (state, created_at_ms);
CREATE INDEX IF NOT EXISTS idx_sandbox_tasks_repo_check
    ON sandbox_tasks (repo, check_name, created_at_ms DESC);
CREATE INDEX IF NOT EXISTS idx_sandbox_tasks_created
    ON sandbox_tasks (created_at_ms DESC);

CREATE TABLE IF NOT EXISTS backend_state (
    name TEXT PRIMARY KEY,
    draining INTEGER NOT NULL DEFAULT 0,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS backend_warm_bases (
    backend TEXT NOT NULL,
    base_key TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    PRIMARY KEY (backend, base_key)
);

CREATE TABLE IF NOT EXISTS check_cache (
    repo TEXT NOT NULL,
    check_name TEXT NOT NULL,
    input_digest TEXT NOT NULL,
    stdout TEXT NOT NULL,
    stdout_blob TEXT,
    duration_ms INTEGER NOT NULL,
    backend TEXT NOT NULL,
    cached_at_ms INTEGER NOT NULL,
    hits INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (repo, check_name, input_digest)
);

CREATE TABLE IF NOT EXISTS schema_meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS watches (
    id TEXT PRIMARY KEY,
    kind TEXT NOT NULL,
    target TEXT NOT NULL,
    repo TEXT,
    session_id TEXT NOT NULL,
    state TEXT NOT NULL,
    detail TEXT,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    notified_at_ms INTEGER,
    stall_after_secs INTEGER NOT NULL DEFAULT 180
);
CREATE INDEX IF NOT EXISTS idx_watches_state ON watches (state, updated_at_ms);

CREATE TABLE IF NOT EXISTS leases (
    id TEXT PRIMARY KEY,
    backend TEXT NOT NULL,
    cpus INTEGER NOT NULL,
    memory_mb INTEGER NOT NULL,
    owner TEXT NOT NULL,
    pid INTEGER,
    created_at_ms INTEGER NOT NULL,
    expires_at_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_leases_backend_exp ON leases (backend, expires_at_ms);

CREATE TABLE IF NOT EXISTS signal_deliveries (
    session_id TEXT NOT NULL,
    event_id TEXT NOT NULL,
    state TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    error TEXT,
    owner_pid INTEGER,
    PRIMARY KEY (session_id, event_id)
);
CREATE INDEX IF NOT EXISTS idx_signal_deliveries_updated ON signal_deliveries (updated_at_ms);
";

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("state error: {0}")]
    State(#[from] StateError),
    #[error("watch error: {0}")]
    Watch(#[from] WatchError),
    #[error("job not found: {0}")]
    NotFound(String),
    #[error("corrupt stored job state: {0}")]
    CorruptState(String),
    #[error("concurrent update conflict: {0}")]
    Conflict(String),
    #[error("blob store I/O error: {0}")]
    BlobIo(String),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct BlobMigrationReport {
    pub already_migrated: bool,
    pub pruned_adhoc_cache_rows: usize,
    pub pruned_expired_cache_rows: usize,
    pub externalized_cache_rows: usize,
    pub externalized_task_rows: usize,
    pub swept_blobs: BlobSweepStats,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PruneReport {
    pub pruned_cache_rows: usize,
    pub cleared_task_blobs: usize,
    pub swept_blobs: BlobSweepStats,
}

#[derive(Debug)]
pub struct FleetStore {
    conn: Connection,
    blobs: BlobStore,
}

impl FleetStore {
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                StoreError::Sqlite(rusqlite::Error::ToSqlConversionFailure(Box::new(e)))
            })?;
        }
        let conn = Connection::open(path)?;
        init_schema(&conn)?;
        Ok(Self {
            conn,
            blobs: BlobStore::for_db_path(path),
        })
    }

    pub fn open_in_memory() -> Result<Self, StoreError> {
        let conn = Connection::open_in_memory()?;
        init_schema(&conn)?;
        Ok(Self {
            conn,
            blobs: BlobStore::in_memory(),
        })
    }

    fn store_optional_log(
        &self,
        raw: Option<&str>,
    ) -> Result<(Option<String>, Option<String>), StoreError> {
        match raw {
            None => Ok((None, None)),
            Some(text) => {
                let (preview, blob_ref) = self.blobs.put_text(text)?;
                Ok((Some(preview), blob_ref))
            }
        }
    }

    fn hydrate_optional_log(
        &self,
        inline: Option<String>,
        blob_ref: Option<String>,
    ) -> Result<Option<String>, StoreError> {
        if let Some(rel) = blob_ref
            && let Some(full) = self.blobs.get_text(&rel)?
        {
            return Ok(Some(full));
        }
        Ok(inline)
    }

    pub fn insert_job(&mut self, job: &JobRecord) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO jobs (
                id, title, repo, branch, state, attempt, lease_epoch,
                session_id, backend, note, proof,
                created_at_ms, updated_at_ms, finished_at_ms, delivered_at_ms, trace_id
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
            params![
                job.id,
                job.title,
                job.repo,
                job.branch,
                state_to_str(job.state),
                i64::try_from(job.attempt.0).unwrap_or(i64::MAX),
                i64::try_from(job.lease_epoch.0).unwrap_or(i64::MAX),
                job.session_id,
                job.backend,
                job.note,
                job.proof,
                job.created_at_ms,
                job.updated_at_ms,
                job.finished_at_ms,
                job.delivered_at_ms,
                job.trace_id,
            ],
        )?;
        tx.execute(
            "INSERT INTO events (job_id, ts_ms, kind, detail) VALUES (?1, ?2, 'created', ?3)",
            params![job.id, job.created_at_ms, job.title],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn get_job(&self, id: &str) -> Result<Option<JobRecord>, StoreError> {
        self.conn
            .query_row(
                "SELECT id, title, repo, branch, state, attempt, lease_epoch,
                        session_id, backend, note, proof,
                        created_at_ms, updated_at_ms, finished_at_ms, delivered_at_ms, trace_id
                 FROM jobs WHERE id = ?1",
                params![id],
                row_to_job,
            )
            .optional()?
            .transpose()
    }

    pub fn list_open_jobs(&self) -> Result<Vec<JobRecord>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, title, repo, branch, state, attempt, lease_epoch,
                    session_id, backend, note, proof,
                    created_at_ms, updated_at_ms, finished_at_ms, delivered_at_ms, trace_id
             FROM jobs WHERE state IN ('running', 'blocked', 'finished')
             ORDER BY updated_at_ms DESC",
        )?;
        let rows = stmt.query_map([], row_to_job)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row??);
        }
        Ok(out)
    }

    pub fn record_progress(
        &mut self,
        job_id: &str,
        attempt: AttemptId,
        epoch: LeaseEpoch,
        note: &str,
        now_ms: i64,
    ) -> Result<JobRecord, StoreError> {
        let tx = self.conn.transaction()?;
        let mut job = tx
            .query_row(
                "SELECT id, title, repo, branch, state, attempt, lease_epoch,
                        session_id, backend, note, proof,
                        created_at_ms, updated_at_ms, finished_at_ms, delivered_at_ms, trace_id
                 FROM jobs WHERE id = ?1",
                params![job_id],
                row_to_job,
            )
            .optional()?
            .transpose()?
            .ok_or_else(|| StoreError::NotFound(job_id.to_owned()))?;

        job.record_progress(attempt, epoch, note, now_ms)?;
        tx.execute(
            "UPDATE jobs SET note = ?1, updated_at_ms = ?2
             WHERE id = ?3 AND attempt = ?4 AND lease_epoch = ?5",
            params![
                job.note,
                job.updated_at_ms,
                job.id,
                i64::try_from(attempt.0).unwrap_or(i64::MAX),
                i64::try_from(epoch.0).unwrap_or(i64::MAX),
            ],
        )?;
        tx.execute(
            "INSERT INTO events (job_id, ts_ms, kind, detail) VALUES (?1, ?2, 'progress', ?3)",
            params![job.id, now_ms, note],
        )?;
        tx.commit()?;
        Ok(job)
    }

    pub fn start_next_attempt(
        &mut self,
        job_id: &str,
        session_id: Option<String>,
        backend: Option<String>,
        now_ms: i64,
    ) -> Result<JobRecord, StoreError> {
        let tx = self.conn.transaction()?;
        let mut job = tx
            .query_row(
                "SELECT id, title, repo, branch, state, attempt, lease_epoch,
                        session_id, backend, note, proof,
                        created_at_ms, updated_at_ms, finished_at_ms, delivered_at_ms, trace_id
                 FROM jobs WHERE id = ?1",
                params![job_id],
                row_to_job,
            )
            .optional()?
            .transpose()?
            .ok_or_else(|| StoreError::NotFound(job_id.to_owned()))?;

        let (attempt, epoch) = job.start_next_attempt(session_id, backend, now_ms);
        tx.execute(
            "UPDATE jobs
             SET state = ?1, attempt = ?2, lease_epoch = ?3,
                 session_id = ?4, backend = ?5, updated_at_ms = ?6
             WHERE id = ?7",
            params![
                state_to_str(job.state),
                i64::try_from(attempt.0).unwrap_or(i64::MAX),
                i64::try_from(epoch.0).unwrap_or(i64::MAX),
                job.session_id,
                job.backend,
                job.updated_at_ms,
                job.id,
            ],
        )?;
        tx.execute(
            "INSERT INTO events (job_id, ts_ms, kind, detail) VALUES (?1, ?2, 'attempt-started', ?3)",
            params![job.id, now_ms, format!("attempt={} epoch={}", attempt.0, epoch.0)],
        )?;
        tx.commit()?;
        Ok(job)
    }

    pub fn record_resource_sample(
        &self,
        repo: &str,
        check_name: &str,
        sample: &ResourceSample,
        recorded_at_ms: i64,
    ) -> Result<(), StoreError> {
        let canonical_repo = canonical_repo_slug(repo);
        self.conn.execute(
            "INSERT INTO resource_samples (
                repo, check_name, peak_memory_mb, peak_cpus, duration_secs, oom_killed, recorded_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                canonical_repo,
                check_name,
                i64::try_from(sample.peak_memory_mb).unwrap_or(i64::MAX),
                sample.peak_cpus,
                i64::try_from(sample.duration_secs).unwrap_or(i64::MAX),
                i64::from(sample.oom_killed),
                recorded_at_ms,
            ],
        )?;
        Ok(())
    }

    pub fn recent_resource_samples(
        &self,
        repo: &str,
        check_name: &str,
        limit: usize,
    ) -> Result<Vec<ResourceSample>, StoreError> {
        let canonical_repo = canonical_repo_slug(repo);
        let mut stmt = self.conn.prepare(
            "SELECT peak_memory_mb, peak_cpus, duration_secs, oom_killed
             FROM resource_samples
             WHERE repo = ?1 AND check_name = ?2
             ORDER BY recorded_at_ms DESC
             LIMIT ?3",
        )?;
        let rows = stmt.query_map(
            params![
                canonical_repo,
                check_name,
                i64::try_from(limit).unwrap_or(100)
            ],
            |row| {
                let peak_memory_mb = u64::try_from(row.get::<_, i64>(0)?.max(0)).unwrap_or(0);
                let peak_cpus: f64 = row.get(1)?;
                let duration_secs = u64::try_from(row.get::<_, i64>(2)?.max(0)).unwrap_or(0);
                let oom_killed = row.get::<_, i64>(3)? != 0;
                Ok(ResourceSample {
                    peak_memory_mb,
                    peak_cpus,
                    duration_secs,
                    oom_killed,
                })
            },
        )?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn list_sample_keys(&self) -> Result<Vec<(String, String)>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT DISTINCT repo, check_name
             FROM resource_samples
             ORDER BY repo ASC, check_name ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn latest_task_config(
        &self,
        repo: &str,
        check_name: &str,
    ) -> Result<Option<(u32, u64)>, StoreError> {
        let canonical_repo = canonical_repo_slug(repo);
        self.conn
            .query_row(
                "SELECT cpus, memory_mb
                 FROM sandbox_tasks
                 WHERE repo = ?1 AND check_name = ?2
                 ORDER BY created_at_ms DESC
                 LIMIT 1",
                params![canonical_repo, check_name],
                |row| {
                    let cpus = u32::try_from(row.get::<_, i64>(0)?.max(1)).unwrap_or(1);
                    let mem = u64::try_from(row.get::<_, i64>(1)?.max(256)).unwrap_or(256);
                    Ok((cpus, mem))
                },
            )
            .optional()
            .map_err(StoreError::from)
    }

    pub fn submit_sandbox_task(&mut self, task: &SandboxTaskRecord) -> Result<(), StoreError> {
        let canonical_repo = canonical_repo_slug(&task.repo);
        let cmd_json = serde_json::to_string(&task.command)
            .map_err(|e| StoreError::CorruptState(format!("encode command: {e}")))?;
        let (stored_stdout, stdout_blob) = self.store_optional_log(task.stdout.as_deref())?;
        let (stored_stderr, stderr_blob) = self.store_optional_log(task.stderr.as_deref())?;
        self.conn.execute(
            "INSERT INTO sandbox_tasks (
                id, repo, check_name, command_json, cpus, memory_mb,
                state, backend, sandbox_name, attempt, exit_code,
                stdout, stderr, stdout_blob, stderr_blob,
                created_at_ms, updated_at_ms, trace_id, rev, owner_pid
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)",
            params![
                task.id,
                canonical_repo,
                task.check_name,
                cmd_json,
                i64::from(task.cpus),
                i64::try_from(task.memory_mb).unwrap_or(i64::MAX),
                sandbox_task_state_to_str(task.state),
                task.backend,
                task.sandbox_name,
                i64::from(task.attempt),
                task.exit_code,
                stored_stdout,
                stored_stderr,
                stdout_blob,
                stderr_blob,
                task.created_at_ms,
                task.updated_at_ms,
                task.trace_id,
                task.rev,
                task.owner_pid.map(i64::from),
            ],
        )?;
        Ok(())
    }

    /// Atomically reads live active slot usage across all concurrent processes inside a
    /// `BEGIN IMMEDIATE` transaction, selects a backend via `select_fn`, and reserves the slot
    /// by persisting the task in `Starting` state before releasing the write lock.
    /// Prevents concurrent CLI callers from racing on stale telemetry and oversubscribing `max_jobs`.
    #[allow(clippy::too_many_lines)]
    pub fn reserve_sandbox_task<F>(
        &mut self,
        task: &mut SandboxTaskRecord,
        backends: &[BackendTelemetry],
        select_fn: F,
    ) -> Result<PlacementDecision, StoreError>
    where
        F: FnOnce(&[BackendTelemetry]) -> PlacementDecision,
    {
        task.repo = canonical_repo_slug(&task.repo);
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut live_usage: BTreeMap<String, (u32, u32, u64)> = BTreeMap::new();
        {
            let mut stmt = tx.prepare(
                "SELECT backend, COUNT(*), COALESCE(SUM(cpus), 0), COALESCE(SUM(memory_mb), 0)
                 FROM sandbox_tasks
                 WHERE state IN ('starting', 'running') AND backend IS NOT NULL
                 GROUP BY backend",
            )?;
            let rows = stmt.query_map([], |row| {
                let name: String = row.get(0)?;
                let jobs = u32::try_from(row.get::<_, i64>(1)?.max(0)).unwrap_or(u32::MAX);
                let cpus = u32::try_from(row.get::<_, i64>(2)?.max(0)).unwrap_or(u32::MAX);
                let mem = u64::try_from(row.get::<_, i64>(3)?.max(0)).unwrap_or(u64::MAX);
                Ok((name, (jobs, cpus, mem)))
            })?;
            for row in rows {
                let (name, usage) = row?;
                live_usage.insert(name, usage);
            }
        }
        {
            let mut stmt = tx.prepare(
                "SELECT backend, cpus, memory_mb, pid
                 FROM leases
                 WHERE expires_at_ms > ?1",
            )?;
            let rows = stmt.query_map(params![task.created_at_ms], |row| {
                let name: String = row.get(0)?;
                let cpus = u32::try_from(row.get::<_, i64>(1)?.max(0)).unwrap_or(u32::MAX);
                let mem = u64::try_from(row.get::<_, i64>(2)?.max(0)).unwrap_or(u64::MAX);
                let pid = row
                    .get::<_, Option<i64>>(3)?
                    .and_then(|v| u32::try_from(v).ok());
                Ok((name, cpus, mem, pid))
            })?;
            for row in rows {
                let (name, cpus, mem, pid) = row?;
                if pid.is_some_and(|p| !is_local_pid_alive(p)) {
                    continue;
                }
                let entry = live_usage.entry(name).or_insert((0, 0, 0));
                entry.0 = entry.0.saturating_add(1);
                entry.1 = entry.1.saturating_add(cpus);
                entry.2 = entry.2.saturating_add(mem);
            }
        }

        let live_backends: Vec<BackendTelemetry> = backends
            .iter()
            .cloned()
            .map(|mut b| {
                if let Some(&(jobs, cpus, mem)) = live_usage.get(&b.name) {
                    b.used_jobs = b.used_jobs.max(jobs);
                    b.used_cpus = b.used_cpus.max(cpus);
                    b.used_memory_mb = b.used_memory_mb.max(mem);
                }
                b
            })
            .collect();

        let decision = select_fn(&live_backends);
        if let Some(backend_name) = decision.selected.clone() {
            task.attempt = task.attempt.saturating_add(1);
            let sbx_name = format!("job-{}-a{}", task.id, task.attempt);
            task.state = SandboxTaskState::Starting;
            task.backend = Some(backend_name);
            task.sandbox_name = Some(sbx_name);
            let cmd_json = serde_json::to_string(&task.command)
                .map_err(|e| StoreError::CorruptState(format!("encode command: {e}")))?;
            let (stored_stdout, stdout_blob) = match task.stdout.as_deref() {
                None => (None, None),
                Some(text) => {
                    let (p, b) = self.blobs.put_text(text)?;
                    (Some(p), b)
                }
            };
            let (stored_stderr, stderr_blob) = match task.stderr.as_deref() {
                None => (None, None),
                Some(text) => {
                    let (p, b) = self.blobs.put_text(text)?;
                    (Some(p), b)
                }
            };
            tx.execute(
                "INSERT INTO sandbox_tasks (
                    id, repo, check_name, command_json, cpus, memory_mb,
                    state, backend, sandbox_name, attempt, exit_code,
                    stdout, stderr, stdout_blob, stderr_blob,
                    created_at_ms, updated_at_ms, trace_id, rev, owner_pid
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)",
                params![
                    task.id,
                    task.repo,
                    task.check_name,
                    cmd_json,
                    i64::from(task.cpus),
                    i64::try_from(task.memory_mb).unwrap_or(i64::MAX),
                    sandbox_task_state_to_str(task.state),
                    task.backend,
                    task.sandbox_name,
                    i64::from(task.attempt),
                    task.exit_code,
                    stored_stdout,
                    stored_stderr,
                    stdout_blob,
                    stderr_blob,
                    task.created_at_ms,
                    task.updated_at_ms,
                    task.trace_id,
                    task.rev,
                    task.owner_pid.map(i64::from),
                ],
            )?;
            tx.commit()?;
        }
        Ok(decision)
    }

    pub fn get_sandbox_task(&self, id: &str) -> Result<Option<SandboxTaskRecord>, StoreError> {
        let row = self
            .conn
            .query_row(
                "SELECT id, repo, check_name, command_json, cpus, memory_mb,
                        state, backend, sandbox_name, attempt, exit_code, stdout, stderr,
                        created_at_ms, updated_at_ms, trace_id, rev, owner_pid,
                        stdout_blob, stderr_blob
                 FROM sandbox_tasks WHERE id = ?1",
                params![id],
                |row| {
                    let parsed = row_to_sandbox_task(row)?;
                    let stdout_blob: Option<String> = row.get(18)?;
                    let stderr_blob: Option<String> = row.get(19)?;
                    Ok((parsed, stdout_blob, stderr_blob))
                },
            )
            .optional()?;
        let Some((parsed, stdout_blob, stderr_blob)) = row else {
            return Ok(None);
        };
        let mut task = parsed?;
        task.stdout = self.hydrate_optional_log(task.stdout, stdout_blob)?;
        task.stderr = self.hydrate_optional_log(task.stderr, stderr_blob)?;
        Ok(Some(task))
    }

    pub fn list_sandbox_tasks(&self) -> Result<Vec<SandboxTaskRecord>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, repo, check_name, command_json, cpus, memory_mb,
                    state, backend, sandbox_name, attempt, exit_code, stdout, stderr,
                    created_at_ms, updated_at_ms, trace_id, rev, owner_pid,
                    stdout_blob, stderr_blob
             FROM sandbox_tasks ORDER BY created_at_ms ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            let parsed = row_to_sandbox_task(row)?;
            let stdout_blob: Option<String> = row.get(18)?;
            let stderr_blob: Option<String> = row.get(19)?;
            Ok((parsed, stdout_blob, stderr_blob))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (parsed, stdout_blob, stderr_blob) = row?;
            let mut task = parsed?;
            task.stdout = self.hydrate_optional_log(task.stdout, stdout_blob)?;
            task.stderr = self.hydrate_optional_log(task.stderr, stderr_blob)?;
            out.push(task);
        }
        Ok(out)
    }

    /// Lists all active (`queued`, `starting`, `running`, `stopping`) sandbox tasks plus up to
    /// `recent_limit` most recent terminal tasks without loading log blobs, along with the total
    /// row count in `sandbox_tasks`.
    pub fn list_recent_sandbox_tasks_metadata(
        &self,
        recent_limit: usize,
    ) -> Result<(Vec<SandboxTaskRecord>, usize), StoreError> {
        let total: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM sandbox_tasks", [], |r| r.get(0))?;
        let total_usize = usize::try_from(total.max(0)).unwrap_or(0);
        let mut tasks = self.list_active_sandbox_tasks()?;
        let active_ids: BTreeSet<String> = tasks.iter().map(|t| t.id.clone()).collect();
        if recent_limit > 0 {
            let mut stmt = self.conn.prepare(
                "SELECT id, repo, check_name, command_json, cpus, memory_mb,
                        state, backend, sandbox_name, attempt, exit_code, NULL, NULL,
                        created_at_ms, updated_at_ms, trace_id, rev, owner_pid
                 FROM sandbox_tasks
                 WHERE state NOT IN ('queued', 'starting', 'running', 'stopping')
                 ORDER BY created_at_ms DESC
                 LIMIT ?1",
            )?;
            let rows = stmt.query_map(
                params![i64::try_from(recent_limit).unwrap_or(20)],
                row_to_sandbox_task,
            )?;
            let mut recent = Vec::new();
            for row in rows {
                let rec = row??;
                if !active_ids.contains(&rec.id) {
                    recent.push(rec);
                }
            }
            recent.reverse();
            tasks.extend(recent);
        }
        Ok((tasks, total_usize))
    }

    /// Lists only live (`queued`, `starting`, `running`, `stopping`) sandbox tasks using
    /// `idx_sandbox_tasks_state` and omitting historical `stdout`/`stderr` log blobs.
    pub fn list_active_sandbox_tasks(&self) -> Result<Vec<SandboxTaskRecord>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, repo, check_name, command_json, cpus, memory_mb,
                    state, backend, sandbox_name, attempt, exit_code, NULL, NULL,
                    created_at_ms, updated_at_ms, trace_id, rev, owner_pid
             FROM sandbox_tasks
             WHERE state IN ('queued', 'starting', 'running', 'stopping')
             ORDER BY created_at_ms ASC",
        )?;
        let rows = stmt.query_map([], row_to_sandbox_task)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row??);
        }
        Ok(out)
    }

    /// Lists all sandbox tasks without loading historical `stdout`/`stderr` log blobs.
    pub fn list_sandbox_tasks_metadata(&self) -> Result<Vec<SandboxTaskRecord>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, repo, check_name, command_json, cpus, memory_mb,
                    state, backend, sandbox_name, attempt, exit_code, NULL, NULL,
                    created_at_ms, updated_at_ms, trace_id, rev, owner_pid
             FROM sandbox_tasks ORDER BY created_at_ms ASC",
        )?;
        let rows = stmt.query_map([], row_to_sandbox_task)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row??);
        }
        Ok(out)
    }

    /// Counts queued sandbox tasks via `idx_sandbox_tasks_state` without scanning log blobs.
    pub fn count_queued_sandbox_tasks(&self) -> Result<usize, StoreError> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM sandbox_tasks WHERE state = 'queued'",
            [],
            |row| row.get(0),
        )?;
        Ok(usize::try_from(count.max(0)).unwrap_or(0))
    }

    /// Returns the most recent consecutive failed sandbox task IDs for an identical
    /// `(repo, check_name, rev)` tuple, stopping as soon as a `succeeded` task is reached.
    pub fn consecutive_failed_sandbox_tasks(
        &self,
        repo: &str,
        check_name: &str,
        rev: Option<&str>,
    ) -> Result<Vec<String>, StoreError> {
        let canonical_repo = canonical_repo_slug(repo);
        let mut stmt = self.conn.prepare(
            "SELECT id, state
             FROM sandbox_tasks
             WHERE repo = ?1
               AND check_name = ?2
               AND COALESCE(rev, '') = COALESCE(?3, '')
             ORDER BY created_at_ms DESC, rowid DESC",
        )?;
        let rows = stmt.query_map(params![canonical_repo, check_name, rev], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut failed_ids = Vec::new();
        for row in rows {
            let (id, state) = row?;
            match state.as_str() {
                "failed" => failed_ids.push(id),
                "succeeded" => break,
                _ => {}
            }
        }
        Ok(failed_ids)
    }

    pub fn update_sandbox_task(&mut self, task: &SandboxTaskRecord) -> Result<(), StoreError> {
        let (stored_stdout, stdout_blob) = self.store_optional_log(task.stdout.as_deref())?;
        let (stored_stderr, stderr_blob) = self.store_optional_log(task.stderr.as_deref())?;
        self.conn.execute(
            "UPDATE sandbox_tasks
             SET state = ?1, backend = ?2, sandbox_name = ?3, attempt = ?4,
                 exit_code = ?5, stdout = ?6, stderr = ?7,
                 stdout_blob = ?8, stderr_blob = ?9, updated_at_ms = ?10,
                 owner_pid = COALESCE(?11, owner_pid)
             WHERE id = ?12",
            params![
                sandbox_task_state_to_str(task.state),
                task.backend,
                task.sandbox_name,
                i64::from(task.attempt),
                task.exit_code,
                stored_stdout,
                stored_stderr,
                stdout_blob,
                stderr_blob,
                task.updated_at_ms,
                task.owner_pid.map(i64::from),
                task.id,
            ],
        )?;
        Ok(())
    }

    /// Refreshes `updated_at_ms` for an active (`starting` or `running`) sandbox task so
    /// watches observe continuous progress while the owning process is alive.
    pub fn heartbeat_sandbox_task(
        &mut self,
        task_id: &str,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        let changed = self.conn.execute(
            "UPDATE sandbox_tasks
             SET updated_at_ms = ?1
             WHERE id = ?2 AND state IN ('starting', 'running')",
            params![now_ms, task_id],
        )?;
        Ok(changed == 1)
    }

    pub fn transition_job(
        &mut self,
        job_id: &str,
        target: JobState,
        attempt: AttemptId,
        epoch: LeaseEpoch,
        proof: Option<&str>,
        now_ms: i64,
    ) -> Result<JobRecord, StoreError> {
        let tx = self.conn.transaction()?;
        let mut job = tx
            .query_row(
                "SELECT id, title, repo, branch, state, attempt, lease_epoch,
                        session_id, backend, note, proof,
                        created_at_ms, updated_at_ms, finished_at_ms, delivered_at_ms, trace_id
                 FROM jobs WHERE id = ?1",
                params![job_id],
                row_to_job,
            )
            .optional()?
            .transpose()?
            .ok_or_else(|| StoreError::NotFound(job_id.to_owned()))?;
        job.transition(target, attempt, epoch, proof, now_ms)?;
        tx.execute(
            "UPDATE jobs
             SET state = ?1, proof = ?2, note = ?3, updated_at_ms = ?4, finished_at_ms = ?5, delivered_at_ms = ?6
             WHERE id = ?7 AND attempt = ?8 AND lease_epoch = ?9",
            params![
                state_to_str(job.state),
                job.proof,
                job.note,
                job.updated_at_ms,
                job.finished_at_ms,
                job.delivered_at_ms,
                job.id,
                i64::try_from(attempt.0).unwrap_or(i64::MAX),
                i64::try_from(epoch.0).unwrap_or(i64::MAX),
            ],
        )?;
        tx.execute(
            "INSERT INTO events (job_id, ts_ms, kind, detail) VALUES (?1, ?2, ?3, ?4)",
            params![job.id, now_ms, state_to_str(target), proof],
        )?;
        tx.commit()?;
        Ok(job)
    }

    pub fn set_backend_draining(
        &self,
        backend: &str,
        draining: bool,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO backend_state (name, draining, updated_at_ms)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(name) DO UPDATE SET draining = excluded.draining, updated_at_ms = excluded.updated_at_ms",
            params![backend, i64::from(draining), now_ms],
        )?;
        Ok(())
    }

    pub fn draining_backends(&self) -> Result<std::collections::BTreeSet<String>, StoreError> {
        let mut stmt = self
            .conn
            .prepare("SELECT name FROM backend_state WHERE draining != 0")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = std::collections::BTreeSet::new();
        for row in rows {
            out.insert(row?);
        }
        Ok(out)
    }

    pub fn record_warm_base(
        &self,
        backend: &str,
        base_key: &str,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO backend_warm_bases (backend, base_key, updated_at_ms)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(backend, base_key) DO UPDATE SET updated_at_ms = excluded.updated_at_ms",
            params![backend, base_key, now_ms],
        )?;
        Ok(())
    }

    pub fn warm_bases_by_backend(
        &self,
    ) -> Result<std::collections::BTreeMap<String, std::collections::BTreeSet<String>>, StoreError>
    {
        let mut stmt = self
            .conn
            .prepare("SELECT backend, base_key FROM backend_warm_bases")?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut out: std::collections::BTreeMap<String, std::collections::BTreeSet<String>> =
            std::collections::BTreeMap::new();
        for row in rows {
            let (backend, key) = row?;
            out.entry(backend).or_default().insert(key);
        }
        Ok(out)
    }

    /// Stores a verified passing (`exit_code == 0`) check receipt keyed by exact `(repo, check_name, input_digest)`.
    pub fn put_check_cache(
        &self,
        entry: &CheckCacheEntry,
        exit_code: i32,
    ) -> Result<bool, StoreError> {
        if exit_code != 0 || entry.input_digest.trim().is_empty() {
            return Ok(false);
        }
        let canonical_repo = canonical_repo_slug(&entry.repo);
        let (stored_stdout, stdout_blob) = self.blobs.put_text(&entry.stdout)?;
        self.conn.execute(
            "INSERT INTO check_cache (
                repo, check_name, input_digest, stdout, stdout_blob, duration_ms, backend, cached_at_ms, hits
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0)
             ON CONFLICT(repo, check_name, input_digest) DO UPDATE SET
                stdout = excluded.stdout,
                stdout_blob = excluded.stdout_blob,
                duration_ms = excluded.duration_ms,
                backend = excluded.backend,
                cached_at_ms = excluded.cached_at_ms",
            params![
                canonical_repo,
                entry.check_name,
                entry.input_digest,
                stored_stdout,
                stdout_blob,
                i64::try_from(entry.duration_ms).unwrap_or(i64::MAX),
                entry.backend,
                entry.cached_at_ms,
            ],
        )?;
        Ok(true)
    }

    pub fn get_check_cache(
        &self,
        repo: &str,
        check_name: &str,
        input_digest: &str,
    ) -> Result<Option<CheckCacheEntry>, StoreError> {
        if input_digest.trim().is_empty() {
            return Ok(None);
        }
        let canonical_repo = canonical_repo_slug(repo);
        let found = self
            .conn
            .query_row(
                "SELECT repo, check_name, input_digest, stdout, stdout_blob, duration_ms, backend, cached_at_ms, hits
                 FROM check_cache
                 WHERE repo = ?1 AND check_name = ?2 AND input_digest = ?3",
                params![canonical_repo, check_name, input_digest],
                |row| {
                    let stdout_blob: Option<String> = row.get(4)?;
                    Ok((
                        CheckCacheEntry {
                            repo: row.get(0)?,
                            check_name: row.get(1)?,
                            input_digest: row.get(2)?,
                            stdout: row.get(3)?,
                            duration_ms: u64::try_from(row.get::<_, i64>(5)?.max(0)).unwrap_or(0),
                            backend: row.get(6)?,
                            cached_at_ms: row.get(7)?,
                            hits: u64::try_from(row.get::<_, i64>(8)?.max(0)).unwrap_or(0),
                        },
                        stdout_blob,
                    ))
                },
            )
            .optional()?;
        let Some((mut entry, stdout_blob)) = found else {
            return Ok(None);
        };
        if let Some(rel) = stdout_blob {
            if let Some(full) = self.blobs.get_text(&rel)? {
                entry.stdout = full;
            } else {
                // Externalized blob was garbage-collected; treat as cache miss and evict stale row.
                let _ = self.conn.execute(
                    "DELETE FROM check_cache
                     WHERE repo = ?1 AND check_name = ?2 AND input_digest = ?3",
                    params![canonical_repo, check_name, input_digest],
                );
                return Ok(None);
            }
        }
        let _ = self.conn.execute(
            "UPDATE check_cache SET hits = hits + 1
             WHERE repo = ?1 AND check_name = ?2 AND input_digest = ?3",
            params![canonical_repo, check_name, input_digest],
        );
        Ok(Some(entry))
    }

    pub fn needs_blob_migration(&self) -> Result<bool, StoreError> {
        let done: Option<String> = self
            .conn
            .query_row(
                "SELECT value FROM schema_meta WHERE key = 'blobs_migrated_v1'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        Ok(done.is_none())
    }

    fn collect_referenced_blobs(&self) -> Result<BTreeSet<String>, StoreError> {
        let mut referenced = BTreeSet::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT stdout_blob, stderr_blob FROM sandbox_tasks
                 WHERE stdout_blob IS NOT NULL OR stderr_blob IS NOT NULL",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                ))
            })?;
            for row in rows {
                let (out_b, err_b) = row?;
                if let Some(b) = out_b {
                    referenced.insert(b);
                }
                if let Some(b) = err_b {
                    referenced.insert(b);
                }
            }
        }
        {
            let mut stmt = self
                .conn
                .prepare("SELECT stdout_blob FROM check_cache WHERE stdout_blob IS NOT NULL")?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
            for row in rows {
                referenced.insert(row?);
            }
        }
        Ok(referenced)
    }

    /// One-time (or forced) migration of inline SQLite logs into zstd-compressed blob files,
    /// pruning legacy zero-hit `adhoc` `check_cache` bloat and expired entries, followed by
    /// WAL checkpoint and `VACUUM` so `fleet.db` reclaims disk space immediately.
    #[allow(clippy::too_many_lines)]
    pub fn migrate_inline_blobs(
        &mut self,
        now_ms: i64,
        ttl_ms: i64,
        force: bool,
    ) -> Result<BlobMigrationReport, StoreError> {
        if !force && !self.needs_blob_migration()? {
            return Ok(BlobMigrationReport {
                already_migrated: true,
                ..BlobMigrationReport::default()
            });
        }
        let cutoff = now_ms.saturating_sub(ttl_ms);

        // 1. Prune legacy zero-hit adhoc check_cache rows and expired check_cache rows.
        let pruned_adhoc_cache_rows = self.conn.execute(
            "DELETE FROM check_cache WHERE check_name = 'adhoc' AND hits = 0",
            [],
        )?;
        let pruned_expired_cache_rows = self.conn.execute(
            "DELETE FROM check_cache WHERE cached_at_ms < ?1",
            params![cutoff],
        )?;
        let mut report = BlobMigrationReport {
            pruned_adhoc_cache_rows,
            pruned_expired_cache_rows,
            ..BlobMigrationReport::default()
        };

        // 2. Externalize remaining large check_cache.stdout rows.
        let cache_rows: Vec<(String, String, String, String)> = {
            let mut stmt = self.conn.prepare(
                "SELECT repo, check_name, input_digest, stdout
                 FROM check_cache
                 WHERE stdout_blob IS NULL AND length(CAST(stdout AS BLOB)) > ?1",
            )?;
            let rows = stmt.query_map(
                params![i64::try_from(MAX_INLINE_PREVIEW_BYTES).unwrap_or(1024)],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r?);
            }
            out
        };
        if !cache_rows.is_empty() {
            let tx = self.conn.transaction()?;
            for (repo, check_name, digest, stdout) in cache_rows {
                let (preview, blob_ref) = self.blobs.put_text(&stdout)?;
                tx.execute(
                    "UPDATE check_cache SET stdout = ?1, stdout_blob = ?2
                     WHERE repo = ?3 AND check_name = ?4 AND input_digest = ?5",
                    params![preview, blob_ref, repo, check_name, digest],
                )?;
                report.externalized_cache_rows = report.externalized_cache_rows.saturating_add(1);
            }
            tx.commit()?;
        }

        // 3. Externalize large sandbox_tasks.stdout/stderr rows (recent ones keep blobs, expired ones keep preview only).
        let task_rows: Vec<(String, Option<String>, Option<String>, i64)> = {
            let mut stmt = self.conn.prepare(
                "SELECT id, stdout, stderr, updated_at_ms
                 FROM sandbox_tasks
                 WHERE (stdout_blob IS NULL AND stdout IS NOT NULL AND length(CAST(stdout AS BLOB)) > ?1)
                    OR (stderr_blob IS NULL AND stderr IS NOT NULL AND length(CAST(stderr AS BLOB)) > ?1)",
            )?;
            let rows = stmt.query_map(
                params![i64::try_from(MAX_INLINE_PREVIEW_BYTES).unwrap_or(1024)],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r?);
            }
            out
        };
        if !task_rows.is_empty() {
            let tx = self.conn.transaction()?;
            for (id, stdout, stderr, updated_at_ms) in task_rows {
                let keep_blob = updated_at_ms >= cutoff;
                let (new_out, out_blob) = match stdout.as_deref() {
                    None => (None, None),
                    Some(s) if keep_blob => {
                        let (p, b) = self.blobs.put_text(s)?;
                        (Some(p), b)
                    }
                    Some(s) => (Some(blobs::truncate_preview(s)), None),
                };
                let (new_err, err_blob) = match stderr.as_deref() {
                    None => (None, None),
                    Some(s) if keep_blob => {
                        let (p, b) = self.blobs.put_text(s)?;
                        (Some(p), b)
                    }
                    Some(s) => (Some(blobs::truncate_preview(s)), None),
                };
                tx.execute(
                    "UPDATE sandbox_tasks
                     SET stdout = ?1, stderr = ?2,
                         stdout_blob = COALESCE(?3, stdout_blob),
                         stderr_blob = COALESCE(?4, stderr_blob)
                     WHERE id = ?5",
                    params![new_out, new_err, out_blob, err_blob, id],
                )?;
                report.externalized_task_rows = report.externalized_task_rows.saturating_add(1);
            }
            tx.commit()?;
        }

        // 4. Mark migration complete, sweep unreferenced blobs, checkpoint WAL, and VACUUM.
        self.conn.execute(
            "INSERT INTO schema_meta (key, value) VALUES ('blobs_migrated_v1', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![now_ms.to_string()],
        )?;
        let referenced = self.collect_referenced_blobs()?;
        report.swept_blobs = self.blobs.sweep_unreferenced(&referenced)?;
        let _ = self.conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        self.conn.execute_batch("VACUUM;")?;
        let _ = self.conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
        Ok(report)
    }

    /// Garbage-collects expired `check_cache` rows, expired terminal `sandbox_tasks` blob refs,
    /// and unreferenced `.zst` blob files on disk.
    pub fn prune_expired_storage(
        &mut self,
        now_ms: i64,
        ttl_ms: i64,
    ) -> Result<PruneReport, StoreError> {
        let cutoff = now_ms.saturating_sub(ttl_ms);
        let pruned_cache_rows = self.conn.execute(
            "DELETE FROM check_cache WHERE cached_at_ms < ?1",
            params![cutoff],
        )?;
        let cleared_task_blobs = self.conn.execute(
            "UPDATE sandbox_tasks
             SET stdout_blob = NULL, stderr_blob = NULL
             WHERE updated_at_ms < ?1
               AND state NOT IN ('queued', 'starting', 'running', 'stopping')
               AND (stdout_blob IS NOT NULL OR stderr_blob IS NOT NULL)",
            params![cutoff],
        )?;
        let referenced = self.collect_referenced_blobs()?;
        let swept_blobs = self.blobs.sweep_unreferenced(&referenced)?;
        Ok(PruneReport {
            pruned_cache_rows,
            cleared_task_blobs,
            swept_blobs,
        })
    }

    pub fn check_cache_stats(&self) -> Result<(u64, u64, u64), StoreError> {
        let (entries, total_hits, saved_ms) = self.conn.query_row(
            "SELECT COUNT(*), COALESCE(SUM(hits), 0), COALESCE(SUM(hits * duration_ms), 0)
             FROM check_cache",
            [],
            |row| {
                Ok((
                    u64::try_from(row.get::<_, i64>(0)?.max(0)).unwrap_or(0),
                    u64::try_from(row.get::<_, i64>(1)?.max(0)).unwrap_or(0),
                    u64::try_from(row.get::<_, i64>(2)?.max(0)).unwrap_or(0),
                ))
            },
        )?;
        Ok((entries, total_hits, saved_ms))
    }

    pub fn insert_watch(&mut self, watch: &WatchRecord) -> Result<(), StoreError> {
        watch.validate()?;
        self.conn.execute(
            &format!(
                "INSERT INTO watches ({WATCH_COLUMNS})
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)"
            ),
            params![
                watch.id,
                watch.kind.as_str(),
                watch.target,
                watch.repo,
                watch.session_id,
                watch.state.as_str(),
                watch.detail,
                watch.created_at_ms,
                watch.updated_at_ms,
                watch.notice.settled_at_ms(),
                secs_to_sql(watch.stall_after_secs),
                watch.notice.as_str(),
                watch.progress_mark,
                watch.progress_at_ms,
                secs_to_sql(watch.expire_after_secs),
            ],
        )?;
        Ok(())
    }

    fn query_watches(
        &self,
        filter: &str,
        args: &[&dyn rusqlite::ToSql],
    ) -> Result<Vec<WatchRecord>, StoreError> {
        let mut stmt = self
            .conn
            .prepare(&format!("SELECT {WATCH_COLUMNS} FROM watches {filter}"))?;
        let rows = stmt.query_map(args, row_to_watch)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row??);
        }
        Ok(out)
    }

    pub fn get_watch(&self, id: &str) -> Result<Option<WatchRecord>, StoreError> {
        Ok(self
            .query_watches("WHERE id = ?1", &[&id])?
            .into_iter()
            .next())
    }

    /// Lists open (`active` or `stalled`) watches, or every watch when `open_only` is false.
    pub fn list_watches(&self, open_only: bool) -> Result<Vec<WatchRecord>, StoreError> {
        let filter = if open_only {
            format!(
                "WHERE state IN ({}) ORDER BY created_at_ms ASC, id ASC",
                WatchState::open_sql_list()
            )
        } else {
            "ORDER BY created_at_ms ASC, id ASC".to_owned()
        };
        self.query_watches(&filter, &[])
    }

    /// Watches that owe the session an undelivered wake.
    pub fn list_pending_notice_watches(&self) -> Result<Vec<WatchRecord>, StoreError> {
        self.query_watches(
            "WHERE notice = ?1 ORDER BY updated_at_ms ASC, id ASC",
            &[&WatchNotice::Pending.as_str()],
        )
    }

    pub fn list_open_watches_for_session(
        &self,
        session_id: &str,
    ) -> Result<Vec<WatchRecord>, StoreError> {
        self.query_watches(
            &format!(
                "WHERE session_id = ?1 AND state IN ({}) ORDER BY created_at_ms ASC, id ASC",
                WatchState::open_sql_list()
            ),
            &[&session_id],
        )
    }

    /// Compare-and-set write: stores `next` only if the row still has `before`'s state and
    /// notice. Returns false when another writer (for example `fleet watch cancel`) won.
    pub fn save_watch_if_unchanged(
        &mut self,
        next: &WatchRecord,
        before: &WatchRecord,
    ) -> Result<bool, StoreError> {
        next.validate()?;
        let changed = self.conn.execute(
            "UPDATE watches
             SET state = ?1, notice = ?2, notified_at_ms = ?3, detail = ?4,
                 progress_mark = ?5, progress_at_ms = ?6, updated_at_ms = ?7
             WHERE id = ?8 AND state = ?9 AND notice = ?10",
            params![
                next.state.as_str(),
                next.notice.as_str(),
                next.notice.settled_at_ms(),
                next.detail,
                next.progress_mark,
                next.progress_at_ms,
                next.updated_at_ms,
                next.id,
                before.state.as_str(),
                before.notice.as_str(),
            ],
        )?;
        Ok(changed == 1)
    }

    /// Loads a watch, applies one transition, and stores it with compare-and-set.
    pub fn transition_watch(
        &mut self,
        id: &str,
        next: WatchState,
        detail: Option<String>,
        now_ms: i64,
    ) -> Result<WatchRecord, StoreError> {
        let before = self
            .get_watch(id)?
            .ok_or_else(|| StoreError::NotFound(id.to_owned()))?;
        let mut after = before.clone();
        after.transition(next, detail, now_ms)?;
        if self.save_watch_if_unchanged(&after, &before)? {
            Ok(after)
        } else {
            Err(StoreError::Conflict(format!(
                "watch '{id}' changed during {} -> {next}",
                before.state
            )))
        }
    }

    pub fn acquire_lease(&self, lease: &LeaseRecord) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO leases (id, backend, cpus, memory_mb, owner, pid, created_at_ms, expires_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                lease.id,
                lease.backend,
                i64::from(lease.cpus),
                i64::try_from(lease.memory_mb).unwrap_or(i64::MAX),
                lease.owner,
                lease.pid.map(i64::from),
                lease.created_at_ms,
                lease.expires_at_ms,
            ],
        )?;
        Ok(())
    }

    pub fn release_lease(&self, id: &str) -> Result<bool, StoreError> {
        let changed = self
            .conn
            .execute("DELETE FROM leases WHERE id = ?1", params![id])?;
        Ok(changed > 0)
    }

    pub fn reap_stale_leases(
        &self,
        now_ms: i64,
        is_pid_alive: impl Fn(u32) -> bool,
    ) -> Result<Vec<String>, StoreError> {
        let mut stmt = self
            .conn
            .prepare("SELECT id, pid, expires_at_ms FROM leases")?;
        let rows = stmt.query_map([], |row| {
            let id: String = row.get(0)?;
            let pid = row
                .get::<_, Option<i64>>(1)?
                .and_then(|v| u32::try_from(v).ok());
            let expires_at_ms: i64 = row.get(2)?;
            Ok((id, pid, expires_at_ms))
        })?;
        let mut stale = Vec::new();
        for row in rows {
            let (id, pid, expires_at_ms) = row?;
            if expires_at_ms <= now_ms || pid.is_some_and(|p| !is_pid_alive(p)) {
                stale.push(id);
            }
        }
        drop(stmt);
        for id in &stale {
            let _ = self
                .conn
                .execute("DELETE FROM leases WHERE id = ?1", params![id])?;
        }
        Ok(stale)
    }

    pub fn list_active_leases(
        &self,
        now_ms: i64,
        is_pid_alive: impl Fn(u32) -> bool,
    ) -> Result<Vec<LeaseRecord>, StoreError> {
        let _ = self.reap_stale_leases(now_ms, is_pid_alive)?;
        let mut stmt = self.conn.prepare(
            "SELECT id, backend, cpus, memory_mb, owner, pid, created_at_ms, expires_at_ms
             FROM leases
             ORDER BY created_at_ms ASC, id ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(LeaseRecord {
                id: row.get(0)?,
                backend: row.get(1)?,
                cpus: u32::try_from(row.get::<_, i64>(2)?.max(0)).unwrap_or(u32::MAX),
                memory_mb: u64::try_from(row.get::<_, i64>(3)?.max(0)).unwrap_or(u64::MAX),
                owner: row.get(4)?,
                pid: row
                    .get::<_, Option<i64>>(5)?
                    .and_then(|v| u32::try_from(v).ok()),
                created_at_ms: row.get(6)?,
                expires_at_ms: row.get(7)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn active_lease_usage_by_backend(
        &self,
        now_ms: i64,
        is_pid_alive: impl Fn(u32) -> bool,
    ) -> Result<BTreeMap<String, (u32, u32, u64)>, StoreError> {
        let active = self.list_active_leases(now_ms, is_pid_alive)?;
        let mut out: BTreeMap<String, (u32, u32, u64)> = BTreeMap::new();
        for lease in active {
            let entry = out.entry(lease.backend).or_insert((0, 0, 0));
            entry.0 = entry.0.saturating_add(1);
            entry.1 = entry.1.saturating_add(lease.cpus);
            entry.2 = entry.2.saturating_add(lease.memory_mb);
        }
        Ok(out)
    }

    /// Atomically claims `(session_id, event_id)` as `InFlight` before calling
    /// `SessionHost::send_signal`, pruning entries older than `SIGNAL_RETENTION_MS`.
    /// Immediately reclaims any prior `InFlight` claim whose recorded `owner_pid` is dead.
    pub fn claim_signal_delivery(
        &mut self,
        session_id: &str,
        event_id: &str,
        now_ms: i64,
    ) -> Result<SignalClaimOutcome, StoreError> {
        self.claim_signal_delivery_with_owner(
            session_id,
            event_id,
            now_ms,
            Some(std::process::id()),
            SIGNAL_IN_FLIGHT_STALE_MS,
            SIGNAL_RETENTION_MS,
            is_local_pid_alive,
        )
    }

    /// Configurable-window variant of `claim_signal_delivery` for deterministic tests.
    pub fn claim_signal_delivery_with_windows(
        &mut self,
        session_id: &str,
        event_id: &str,
        now_ms: i64,
        stale_in_flight_ms: i64,
        retention_ms: i64,
    ) -> Result<SignalClaimOutcome, StoreError> {
        self.claim_signal_delivery_with_owner(
            session_id,
            event_id,
            now_ms,
            Some(std::process::id()),
            stale_in_flight_ms,
            retention_ms,
            is_local_pid_alive,
        )
    }

    /// Full explicit-ownership claim method with injected `is_pid_alive` seam so both live
    /// restarts and hermetic simulations reclaim crashed `InFlight` senders immediately.
    #[allow(clippy::too_many_arguments)]
    pub fn claim_signal_delivery_with_owner<F>(
        &mut self,
        session_id: &str,
        event_id: &str,
        now_ms: i64,
        owner_pid: Option<u32>,
        stale_in_flight_ms: i64,
        retention_ms: i64,
        is_pid_alive: F,
    ) -> Result<SignalClaimOutcome, StoreError>
    where
        F: Fn(u32) -> bool,
    {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let prune_cutoff = now_ms.saturating_sub(retention_ms);
        tx.execute(
            "DELETE FROM signal_deliveries WHERE updated_at_ms < ?1",
            params![prune_cutoff],
        )?;

        let existing: Option<(String, i64, Option<i64>)> = tx
            .query_row(
                "SELECT state, updated_at_ms, owner_pid
                 FROM signal_deliveries
                 WHERE session_id = ?1 AND event_id = ?2",
                params![session_id, event_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;

        let outcome = match existing {
            None => {
                tx.execute(
                    "INSERT INTO signal_deliveries
                        (session_id, event_id, state, created_at_ms, updated_at_ms, error, owner_pid)
                     VALUES (?1, ?2, ?3, ?4, ?4, NULL, ?5)",
                    params![
                        session_id,
                        event_id,
                        SignalDeliveryState::InFlight.as_str(),
                        now_ms,
                        owner_pid.map(i64::from),
                    ],
                )?;
                SignalClaimOutcome::Claimed
            }
            Some((state_raw, updated_at_ms, prior_pid_raw)) => {
                let existing_state = state_raw
                    .parse::<SignalDeliveryState>()
                    .map_err(StoreError::CorruptState)?;
                let prior_pid = prior_pid_raw.and_then(|v| u32::try_from(v).ok());
                let prior_owner_dead = prior_pid.is_some_and(|pid| !is_pid_alive(pid));
                match existing_state {
                    SignalDeliveryState::Delivered => SignalClaimOutcome::DuplicateSuppressed {
                        existing_state: SignalDeliveryState::Delivered,
                        claimed_at_ms: updated_at_ms,
                    },
                    SignalDeliveryState::InFlight
                        if !prior_owner_dead
                            && now_ms.saturating_sub(updated_at_ms) < stale_in_flight_ms =>
                    {
                        SignalClaimOutcome::DuplicateSuppressed {
                            existing_state: SignalDeliveryState::InFlight,
                            claimed_at_ms: updated_at_ms,
                        }
                    }
                    SignalDeliveryState::InFlight | SignalDeliveryState::Failed => {
                        tx.execute(
                            "UPDATE signal_deliveries
                             SET state = ?1, updated_at_ms = ?2, error = NULL, owner_pid = ?3
                             WHERE session_id = ?4 AND event_id = ?5",
                            params![
                                SignalDeliveryState::InFlight.as_str(),
                                now_ms,
                                owner_pid.map(i64::from),
                                session_id,
                                event_id,
                            ],
                        )?;
                        SignalClaimOutcome::Claimed
                    }
                }
            }
        };
        tx.commit()?;
        Ok(outcome)
    }

    /// Returns `true` when `landd` already delivered a wake signal for `submission_id` to
    /// `session_id` (matching `land:<scope>:<submission_id>:<status>`). Used by `WatchEngine`
    /// to avoid double-waking a session that also registered a `land` watch.
    pub fn has_delivered_land_signal(
        &self,
        session_id: &str,
        submission_id: &str,
    ) -> Result<bool, StoreError> {
        let trimmed = submission_id.trim();
        if trimmed.is_empty() {
            return Ok(false);
        }
        let pattern = format!("land:%:{trimmed}:%");
        let found: Option<i64> = self
            .conn
            .query_row(
                "SELECT 1 FROM signal_deliveries
                 WHERE session_id = ?1 AND state = ?2 AND event_id LIKE ?3
                 LIMIT 1",
                params![session_id, SignalDeliveryState::Delivered.as_str(), pattern],
                |row| row.get(0),
            )
            .optional()?;
        Ok(found.is_some())
    }

    /// Marks a previously claimed `(session_id, event_id)` delivery as `Delivered`.
    pub fn mark_signal_delivered(
        &mut self,
        session_id: &str,
        event_id: &str,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        let changed = self.conn.execute(
            "UPDATE signal_deliveries
             SET state = ?1, updated_at_ms = ?2, error = NULL
             WHERE session_id = ?3 AND event_id = ?4",
            params![
                SignalDeliveryState::Delivered.as_str(),
                now_ms,
                session_id,
                event_id,
            ],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!("{session_id}:{event_id}")));
        }
        Ok(())
    }

    /// Marks an `InFlight` delivery as `Failed` after a deterministic pre-delivery error.
    /// Never downgrades an already-`Delivered` row.
    pub fn mark_signal_failed(
        &mut self,
        session_id: &str,
        event_id: &str,
        error: &str,
        now_ms: i64,
    ) -> Result<bool, StoreError> {
        let changed = self.conn.execute(
            "UPDATE signal_deliveries
             SET state = ?1, updated_at_ms = ?2, error = ?3
             WHERE session_id = ?4 AND event_id = ?5 AND state = ?6",
            params![
                SignalDeliveryState::Failed.as_str(),
                now_ms,
                error,
                session_id,
                event_id,
                SignalDeliveryState::InFlight.as_str(),
            ],
        )?;
        Ok(changed == 1)
    }

    /// Looks up a signal delivery record by `(session_id, event_id)`.
    pub fn get_signal_delivery(
        &self,
        session_id: &str,
        event_id: &str,
    ) -> Result<Option<SignalDeliveryRecord>, StoreError> {
        self.conn
            .query_row(
                "SELECT session_id, event_id, state, created_at_ms, updated_at_ms, error
                 FROM signal_deliveries
                 WHERE session_id = ?1 AND event_id = ?2",
                params![session_id, event_id],
                row_to_signal_delivery,
            )
            .optional()?
            .transpose()
    }

    /// Deletes signal delivery entries whose `updated_at_ms` is older than `now_ms - retention_ms`.
    pub fn prune_signal_deliveries(
        &mut self,
        now_ms: i64,
        retention_ms: i64,
    ) -> Result<usize, StoreError> {
        let cutoff = now_ms.saturating_sub(retention_ms);
        let deleted = self.conn.execute(
            "DELETE FROM signal_deliveries WHERE updated_at_ms < ?1",
            params![cutoff],
        )?;
        Ok(deleted)
    }
}

/// How long an `InFlight` signal delivery suppresses retries before being considered stale (10 min).
pub const SIGNAL_IN_FLIGHT_STALE_MS: i64 = 10 * 60 * 1000;

/// Retention window for signal delivery dedup entries before pruning (7 days).
pub const SIGNAL_RETENTION_MS: i64 = 7 * 24 * 60 * 60 * 1000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignalClaimOutcome {
    Claimed,
    DuplicateSuppressed {
        existing_state: SignalDeliveryState,
        claimed_at_ms: i64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SignalDeliveryRecord {
    pub session_id: String,
    pub event_id: String,
    pub state: SignalDeliveryState,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub error: Option<String>,
}

fn row_to_signal_delivery(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<Result<SignalDeliveryRecord, StoreError>> {
    let session_id: String = row.get(0)?;
    let event_id: String = row.get(1)?;
    let state_raw: String = row.get(2)?;
    let created_at_ms: i64 = row.get(3)?;
    let updated_at_ms: i64 = row.get(4)?;
    let error: Option<String> = row.get(5)?;
    let parsed = state_raw
        .parse::<SignalDeliveryState>()
        .map_err(StoreError::CorruptState)
        .map(|state| SignalDeliveryRecord {
            session_id,
            event_id,
            state,
            created_at_ms,
            updated_at_ms,
            error,
        });
    Ok(parsed)
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LeaseRecord {
    pub id: String,
    pub backend: String,
    pub cpus: u32,
    pub memory_mb: u64,
    pub owner: String,
    pub pid: Option<u32>,
    pub created_at_ms: i64,
    pub expires_at_ms: i64,
}

/// Checks whether a local process ID is still alive without using `unsafe`.
pub fn is_local_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    Path::new(&format!("/proc/{pid}")).exists()
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CheckCacheEntry {
    pub repo: String,
    pub check_name: String,
    pub input_digest: String,
    pub stdout: String,
    pub duration_ms: u64,
    pub backend: String,
    pub cached_at_ms: i64,
    pub hits: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SandboxTaskState {
    Queued,
    Starting,
    Running,
    Stopping,
    Succeeded,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SandboxTaskRecord {
    pub id: String,
    pub repo: String,
    pub check_name: String,
    pub command: Vec<String>,
    pub cpus: u32,
    pub memory_mb: u64,
    pub state: SandboxTaskState,
    pub backend: Option<String>,
    pub sandbox_name: Option<String>,
    pub attempt: u32,
    pub exit_code: Option<i32>,
    pub stdout: Option<String>,
    pub stderr: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rev: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_pid: Option<u32>,
}

const fn sandbox_task_state_to_str(state: SandboxTaskState) -> &'static str {
    match state {
        SandboxTaskState::Queued => "queued",
        SandboxTaskState::Starting => "starting",
        SandboxTaskState::Running => "running",
        SandboxTaskState::Stopping => "stopping",
        SandboxTaskState::Succeeded => "succeeded",
        SandboxTaskState::Failed => "failed",
        SandboxTaskState::Cancelled => "cancelled",
    }
}

fn str_to_sandbox_task_state(s: &str) -> Result<SandboxTaskState, StoreError> {
    match s {
        "queued" => Ok(SandboxTaskState::Queued),
        "starting" => Ok(SandboxTaskState::Starting),
        "running" => Ok(SandboxTaskState::Running),
        "stopping" => Ok(SandboxTaskState::Stopping),
        "succeeded" => Ok(SandboxTaskState::Succeeded),
        "failed" => Ok(SandboxTaskState::Failed),
        "cancelled" => Ok(SandboxTaskState::Cancelled),
        other => Err(StoreError::CorruptState(other.to_owned())),
    }
}

fn row_to_sandbox_task(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<Result<SandboxTaskRecord, StoreError>> {
    let cmd_raw: String = row.get(3)?;
    let state_raw: String = row.get(6)?;
    let cpus_raw: i64 = row.get(4)?;
    let mem_raw: i64 = row.get(5)?;
    let att_raw: i64 = row.get(9)?;
    let parsed = (|| -> Result<SandboxTaskRecord, StoreError> {
        let command: Vec<String> = serde_json::from_str(&cmd_raw)
            .map_err(|e| StoreError::CorruptState(format!("decode command: {e}")))?;
        let state = str_to_sandbox_task_state(&state_raw)?;
        Ok(SandboxTaskRecord {
            id: row.get(0)?,
            repo: row.get(1)?,
            check_name: row.get(2)?,
            command,
            cpus: u32::try_from(cpus_raw.max(0)).unwrap_or(1),
            memory_mb: u64::try_from(mem_raw.max(0)).unwrap_or(512),
            state,
            backend: row.get(7)?,
            sandbox_name: row.get(8)?,
            attempt: u32::try_from(att_raw.max(0)).unwrap_or(0),
            exit_code: row.get(10)?,
            stdout: row.get(11)?,
            stderr: row.get(12)?,
            created_at_ms: row.get(13)?,
            updated_at_ms: row.get(14)?,
            trace_id: row.get(15)?,
            rev: row.get(16)?,
            owner_pid: row
                .get::<_, Option<i64>>(17)?
                .and_then(|v| u32::try_from(v).ok()),
        })
    })();
    Ok(parsed)
}

const fn state_to_str(state: JobState) -> &'static str {
    match state {
        JobState::Running => "running",
        JobState::Blocked => "blocked",
        JobState::Finished => "finished",
        JobState::Delivered => "delivered",
        JobState::Dropped => "dropped",
        JobState::Orphaned => "orphaned",
    }
}

fn str_to_state(s: &str) -> Result<JobState, StoreError> {
    match s {
        "running" => Ok(JobState::Running),
        "blocked" => Ok(JobState::Blocked),
        "finished" => Ok(JobState::Finished),
        "delivered" => Ok(JobState::Delivered),
        "dropped" => Ok(JobState::Dropped),
        "orphaned" => Ok(JobState::Orphaned),
        other => Err(StoreError::CorruptState(other.to_owned())),
    }
}

fn row_to_job(row: &rusqlite::Row<'_>) -> rusqlite::Result<Result<JobRecord, StoreError>> {
    let state_raw: String = row.get(4)?;
    let attempt_raw: i64 = row.get(5)?;
    let epoch_raw: i64 = row.get(6)?;
    let job = match str_to_state(&state_raw) {
        Ok(state) => Ok(JobRecord {
            id: row.get(0)?,
            title: row.get(1)?,
            repo: row.get(2)?,
            branch: row.get(3)?,
            state,
            attempt: AttemptId(u64::try_from(attempt_raw.max(0)).unwrap_or(0)),
            lease_epoch: LeaseEpoch(u64::try_from(epoch_raw.max(0)).unwrap_or(0)),
            session_id: row.get(7)?,
            backend: row.get(8)?,
            note: row.get(9)?,
            proof: row.get(10)?,
            created_at_ms: row.get(11)?,
            updated_at_ms: row.get(12)?,
            finished_at_ms: row.get(13)?,
            delivered_at_ms: row.get(14)?,
            trace_id: row.get(15)?,
        }),
        Err(err) => Err(err),
    };
    Ok(job)
}

fn has_column(conn: &Connection, table: &str, column: &str) -> Result<bool, StoreError> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;
    for row in rows {
        if row? == column {
            return Ok(true);
        }
    }
    Ok(false)
}

fn migrate_schema(conn: &Connection) -> Result<(), StoreError> {
    if !has_column(conn, "jobs", "trace_id")? {
        conn.execute("ALTER TABLE jobs ADD COLUMN trace_id TEXT", [])?;
    }
    if !has_column(conn, "sandbox_tasks", "trace_id")? {
        conn.execute("ALTER TABLE sandbox_tasks ADD COLUMN trace_id TEXT", [])?;
    }
    if !has_column(conn, "sandbox_tasks", "rev")? {
        conn.execute("ALTER TABLE sandbox_tasks ADD COLUMN rev TEXT", [])?;
    }
    if !has_column(conn, "sandbox_tasks", "stdout_blob")? {
        conn.execute("ALTER TABLE sandbox_tasks ADD COLUMN stdout_blob TEXT", [])?;
    }
    if !has_column(conn, "sandbox_tasks", "stderr_blob")? {
        conn.execute("ALTER TABLE sandbox_tasks ADD COLUMN stderr_blob TEXT", [])?;
    }
    if !has_column(conn, "sandbox_tasks", "owner_pid")? {
        conn.execute("ALTER TABLE sandbox_tasks ADD COLUMN owner_pid INTEGER", [])?;
    }
    if !has_column(conn, "signal_deliveries", "owner_pid")? {
        conn.execute(
            "ALTER TABLE signal_deliveries ADD COLUMN owner_pid INTEGER",
            [],
        )?;
    }
    if !has_column(conn, "check_cache", "stdout_blob")? {
        conn.execute("ALTER TABLE check_cache ADD COLUMN stdout_blob TEXT", [])?;
    }
    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_sandbox_tasks_created ON sandbox_tasks (created_at_ms DESC)",
        [],
    )?;
    if !has_column(conn, "watches", "notice")? {
        migrate_watch_notice(conn)?;
    }
    Ok(())
}

/// Creates the schema and runs every migration under one write lock. Concurrent first opens
/// of a fresh DB (for example `fleet batch` workers) then serialize: the busy handler covers
/// `BEGIN IMMEDIATE`, while an autocommit read-to-write upgrade in WAL mode fails at once.
fn init_schema(conn: &Connection) -> Result<(), StoreError> {
    conn.busy_timeout(std::time::Duration::from_secs(15))?;
    enable_wal(conn)?;
    conn.execute_batch("PRAGMA foreign_keys = ON;")?;
    conn.execute_batch("BEGIN IMMEDIATE")?;
    let applied = conn
        .execute_batch(SCHEMA_SQL)
        .map_err(StoreError::from)
        .and_then(|()| migrate_schema(conn));
    match applied {
        Ok(()) => conn.execute_batch("COMMIT")?,
        Err(err) => {
            let _ = conn.execute_batch("ROLLBACK");
            return Err(err);
        }
    }
    Ok(())
}

/// Bounded retries for the WAL switch: 250 x 20 ms = 5 s.
const WAL_SWITCH_ATTEMPTS: u32 = 250;

/// Switching a fresh file to WAL needs an exclusive lock, and SQLite reports BUSY for it
/// without calling the busy handler. The mode is persistent, so a retry after the winner's
/// switch is a no-op.
fn enable_wal(conn: &Connection) -> Result<(), StoreError> {
    let mut attempt = 1;
    loop {
        match conn.query_row("PRAGMA journal_mode = WAL", [], |r| r.get::<_, String>(0)) {
            Ok(_) => return Ok(()),
            Err(rusqlite::Error::SqliteFailure(e, _))
                if e.code == rusqlite::ErrorCode::DatabaseBusy && attempt < WAL_SWITCH_ATTEMPTS =>
            {
                attempt += 1;
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(e) => return Err(e.into()),
        }
    }
}

/// One-shot upgrade to explicit watch notices. Legacy `stalled` rows were terminal (the old
/// engine stopped polling them), so they become `expired`; `notified_at_ms` becomes the notice.
fn migrate_watch_notice(conn: &Connection) -> Result<(), StoreError> {
    conn.execute_batch(&format!(
        "ALTER TABLE watches ADD COLUMN notice TEXT NOT NULL DEFAULT 'not-due';
         ALTER TABLE watches ADD COLUMN progress_mark TEXT;
         ALTER TABLE watches ADD COLUMN progress_at_ms INTEGER NOT NULL DEFAULT 0;
         ALTER TABLE watches ADD COLUMN expire_after_secs INTEGER NOT NULL DEFAULT {expire};
         UPDATE watches SET state = 'expired' WHERE state = 'stalled';
         UPDATE watches SET
             notice = CASE
                 WHEN state IN ('completed', 'failed', 'expired') AND notified_at_ms IS NOT NULL
                     THEN 'delivered'
                 WHEN state IN ('completed', 'failed', 'expired') THEN 'pending'
                 ELSE 'not-due'
             END,
             notified_at_ms = CASE
                 WHEN state IN ('completed', 'failed', 'expired') THEN notified_at_ms
                 ELSE NULL
             END,
             progress_at_ms = updated_at_ms;
         CREATE INDEX IF NOT EXISTS idx_watches_notice ON watches (notice);",
        expire = fleet_core::watch::DEFAULT_EXPIRE_SECS,
    ))?;
    Ok(())
}

const WATCH_COLUMNS: &str = "id, kind, target, repo, session_id, state, detail, created_at_ms, \
    updated_at_ms, notified_at_ms, stall_after_secs, notice, progress_mark, progress_at_ms, \
    expire_after_secs";

fn secs_to_sql(secs: u64) -> i64 {
    i64::try_from(secs).unwrap_or(i64::MAX)
}

fn sql_to_secs(raw: i64) -> u64 {
    u64::try_from(raw.max(1)).unwrap_or(1)
}

fn row_to_watch(row: &rusqlite::Row<'_>) -> rusqlite::Result<Result<WatchRecord, StoreError>> {
    let kind_raw: String = row.get(1)?;
    let state_raw: String = row.get(5)?;
    let notified_at_ms: Option<i64> = row.get(9)?;
    let notice_raw: String = row.get(11)?;
    let corrupt = |e: WatchError| StoreError::CorruptState(e.to_string());
    let parsed = (|| -> Result<WatchRecord, StoreError> {
        let record = WatchRecord {
            id: row.get(0)?,
            kind: kind_raw.parse().map_err(corrupt)?,
            target: row.get(2)?,
            repo: row.get(3)?,
            session_id: row.get(4)?,
            state: state_raw.parse().map_err(corrupt)?,
            notice: WatchNotice::from_parts(&notice_raw, notified_at_ms).map_err(corrupt)?,
            detail: row.get(6)?,
            progress_mark: row.get(12)?,
            created_at_ms: row.get(7)?,
            updated_at_ms: row.get(8)?,
            progress_at_ms: row.get(13)?,
            stall_after_secs: sql_to_secs(row.get(10)?),
            expire_after_secs: sql_to_secs(row.get(14)?),
        };
        record.validate().map_err(corrupt)?;
        Ok(record)
    })();
    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use fleet_core::scheduler::{SizingVerdict, recommend_sizing};

    use super::*;

    /// Regression: `fleet batch` starts several processes on one fresh DB. Each saw the notice
    /// column missing and ran the migration, so the later ones failed with
    /// "duplicate column name: notice".
    #[test]
    fn concurrent_open_of_fresh_db_migrates_once() -> Result<(), Box<dyn std::error::Error>> {
        const OPENERS: usize = 8;
        for round in 0..10 {
            let dir = tempfile::tempdir()?;
            let path = dir.path().join(format!("fleet-{round}.db"));
            let barrier = std::sync::Barrier::new(OPENERS);
            let failures: Vec<String> = std::thread::scope(|scope| {
                let handles: Vec<_> = (0..OPENERS)
                    .map(|_| {
                        scope.spawn(|| {
                            barrier.wait();
                            FleetStore::open(&path).err().map(|e| e.to_string())
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .filter_map(|h| h.join().ok().flatten())
                    .collect()
            });
            assert_eq!(failures, Vec::<String>::new(), "round {round}");
            assert_eq!(FleetStore::open(&path)?.list_watches(false)?, Vec::new());
        }
        Ok(())
    }

    /// Rows copied from the live `~/.local/state/fleet/fleet.db` before the notice migration.
    #[test]
    fn legacy_watch_rows_migrate_to_explicit_notice() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("fleet.db");
        {
            let conn = Connection::open(&path)?;
            conn.execute_batch(
                "CREATE TABLE watches (
                    id TEXT PRIMARY KEY, kind TEXT NOT NULL, target TEXT NOT NULL, repo TEXT,
                    session_id TEXT NOT NULL, state TEXT NOT NULL, detail TEXT,
                    created_at_ms INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL,
                    notified_at_ms INTEGER, stall_after_secs INTEGER NOT NULL DEFAULT 180);
                 INSERT INTO watches VALUES ('w-gh-run-1796784770365-2009994', 'gh-run',
                    '48216549977', 'acme-org/platform', 't6hm', 'stalled',
                    'no progress for 180s', 1796784770365, 1796784955830, 1796784955830, 180);
                 INSERT INTO watches VALUES ('w-gh-run-1796583430508-1849634', 'gh-run',
                    '47688304174', NULL, 't633', 'cancelled', 'cancelled', 1796583430508,
                    1796583635163, NULL, 600);
                 INSERT INTO watches VALUES ('w-done-unnotified', 'gh-run', '1', NULL, 't1',
                    'completed', 'conclusion=success', 10, 20, NULL, 180);",
            )?;
        }
        for _ in 0..2 {
            let store = FleetStore::open(&path)?;
            let stalled = store
                .get_watch("w-gh-run-1796784770365-2009994")?
                .ok_or("missing stalled row")?;
            assert_eq!(stalled.state, WatchState::Expired);
            assert_eq!(
                stalled.notice,
                WatchNotice::Delivered {
                    at_ms: 1_796_784_955_830
                }
            );
            assert_eq!(stalled.progress_at_ms, 1_796_784_955_830);
            let cancelled = store
                .get_watch("w-gh-run-1796583430508-1849634")?
                .ok_or("missing cancelled row")?;
            assert_eq!(
                (cancelled.state, cancelled.notice),
                (WatchState::Cancelled, WatchNotice::NotDue)
            );
            assert!(
                store.list_watches(true)?.is_empty(),
                "no legacy row reopens"
            );
            let pending: Vec<String> = store
                .list_pending_notice_watches()?
                .into_iter()
                .map(|w| w.id)
                .collect();
            assert_eq!(pending, vec!["w-done-unnotified".to_owned()]);
        }
        Ok(())
    }

    #[test]
    fn sqlite_enforces_attempt_fencing_across_reopen() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("fleet.db");

        {
            let mut store = FleetStore::open(&db)?;
            let job = JobRecord::new("fix-1", "Fix login", "org/app", "fix/login", 1_000);
            store.insert_job(&job)?;
            let updated = store.start_next_attempt(
                "fix-1",
                Some("tmux:1".to_owned()),
                Some("worker-a".to_owned()),
                2_000,
            )?;
            assert_eq!(updated.attempt, AttemptId(2));
            assert_eq!(updated.lease_epoch, LeaseEpoch(2));

            // Stale worker from attempt 1 must be fenced out at the SQLite boundary.
            let stale = store.record_progress("fix-1", AttemptId(1), LeaseEpoch(1), "stale", 2_500);
            assert!(matches!(
                stale,
                Err(StoreError::State(StateError::StaleAttempt {
                    expected: 2,
                    actual: 1
                }))
            ));
        }

        // Reopen persisted WAL database and confirm fresh attempt succeeds.
        let mut reopened = FleetStore::open(&db)?;
        let ok =
            reopened.record_progress("fix-1", AttemptId(2), LeaseEpoch(2), "tests green", 3_000)?;
        assert_eq!(ok.note.as_deref(), Some("tests green"));
        assert_eq!(reopened.list_open_jobs()?.len(), 1);
        Ok(())
    }

    #[test]
    fn resource_samples_persist_and_feed_right_sizing() -> Result<(), Box<dyn std::error::Error>> {
        let store = FleetStore::open_in_memory()?;
        for i in 0..6_i64 {
            store.record_resource_sample(
                "org/app",
                "unit",
                &ResourceSample {
                    peak_memory_mb: 900,
                    peak_cpus: 1.0,
                    duration_secs: 45,
                    oom_killed: false,
                },
                10_000 + i * 1_000,
            )?;
        }
        let samples = store.recent_resource_samples("org/app", "unit", 20)?;
        assert_eq!(samples.len(), 6);
        let verdict = recommend_sizing(4, 8_192, &samples);
        assert!(matches!(
            verdict,
            SizingVerdict::Oversized {
                reclaimable_memory_mb,
                ..
            } if reclaimable_memory_mb >= 4_096
        ));
        Ok(())
    }

    #[test]
    fn concurrent_reserve_stripes_across_backends_and_never_oversubscribes()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::collections::BTreeSet;
        use std::sync::{Arc, Barrier};

        use fleet_core::config::ThroughputConfig;
        use fleet_core::scheduler::{PlacementRequest, Priority, select_backend};

        let dir = tempfile::tempdir()?;
        let db = dir.path().join("concurrent.db");
        let _init = FleetStore::open(&db)?;
        let mk = |name: &str, cpus: u32, max_jobs: u32| BackendTelemetry {
            name: name.to_owned(),
            availability: fleet_core::scheduler::BackendAvailability::Online,
            role: fleet_core::scheduler::BackendRole::Primary,
            budget_cpus: cpus,
            used_cpus: 0,
            budget_memory_mb: 57_344,
            used_memory_mb: 0,
            used_jobs: 0,
            max_jobs: Some(max_jobs),
            host_reserve_mb: 4_096,
            total_memory_mb: 64_000,
            available_memory_mb: 50_000,
            starting_unresident_mb: 0,
            cpu_pct: 5.0,
            load1: 0.5,
            load5: 0.5,
            load15: 0.5,
            cpu_pressure: 0.0,
            memory_pressure: 0.0,
            io_pressure: 0.0,
            disk_total_mb: 1_000_000,
            disk_free_mb: 500_000,
            temp_c: Some(50.0),
            temp_crit_c: Some(105.0),
            temp_warn_c: None,
            temp_crit_override_c: None,
            throttle_count: Some(0),
            ssh_rtt_ms: Some(45),
            capabilities: BTreeSet::from(["docker".to_owned(), "kvm".to_owned()]),
            warm_bases: BTreeSet::new(),
        };
        let backends = Arc::new(vec![mk("worker-a", 16, 6), mk("worker-b", 32, 8)]);
        let barrier = Arc::new(Barrier::new(12));
        let handles: Vec<_> = (0..12_usize)
            .map(|i| {
                let (db_path, bks, bar) = (db.clone(), Arc::clone(&backends), Arc::clone(&barrier));
                std::thread::spawn(move || -> Result<String, String> {
                    let mut store = FleetStore::open(&db_path).map_err(|e| e.to_string())?;
                    let mut task = SandboxTaskRecord {
                        id: format!("conc-{i}"),
                        repo: "load".to_owned(),
                        check_name: "probe".to_owned(),
                        command: vec!["true".to_owned()],
                        cpus: 2,
                        memory_mb: 1_024,
                        state: SandboxTaskState::Queued,
                        backend: None,
                        sandbox_name: None,
                        attempt: 0,
                        exit_code: None,
                        stdout: None,
                        stderr: None,
                        created_at_ms: 1_000,
                        updated_at_ms: 1_000,
                        trace_id: None,
                        rev: None,
                        owner_pid: None,
                    };
                    let req = PlacementRequest {
                        cpus: 2,
                        memory_mb: 1_024,
                        base_key: None,
                        required_capabilities: BTreeSet::new(),
                        priority: Priority::Interactive,
                        queued_secs: 0,
                        pinned_backend: None,
                    };
                    let limits = ThroughputConfig::default();
                    bar.wait();
                    let dec = store
                        .reserve_sandbox_task(&mut task, &bks, |live| {
                            select_backend(live, &req, &limits)
                        })
                        .map_err(|e| e.to_string())?;
                    dec.selected.ok_or_else(|| "not admitted".to_owned())
                })
            })
            .collect();
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for h in handles {
            let chosen = h.join().map_err(|_| "thread panic")??;
            *counts.entry(chosen).or_default() += 1;
        }
        let (m1, m2) = (
            counts.get("worker-a").copied().unwrap_or(0),
            counts.get("worker-b").copied().unwrap_or(0),
        );
        assert_eq!(m1 + m2, 12);
        assert!(m1 <= 6 && m2 <= 8 && m1 >= 4 && m2 >= 4, "got {counts:?}");
        Ok(())
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn leases_reap_expired_and_dead_pid_and_count_toward_reservation()
    -> Result<(), Box<dyn std::error::Error>> {
        use fleet_core::config::ThroughputConfig;
        use fleet_core::scheduler::{PlacementRequest, Priority, select_backend};
        use std::collections::BTreeSet;

        let mut store = FleetStore::open_in_memory()?;
        let live_lease = LeaseRecord {
            id: "lease-live".to_owned(),
            backend: "worker-b".to_owned(),
            cpus: 28,
            memory_mb: 80_000,
            owner: "land-verify".to_owned(),
            pid: Some(std::process::id()),
            created_at_ms: 1_000,
            expires_at_ms: 100_000,
        };
        let expired_lease = LeaseRecord {
            id: "lease-expired".to_owned(),
            backend: "worker-a".to_owned(),
            cpus: 16,
            memory_mb: 64_000,
            owner: "old-verify".to_owned(),
            pid: None,
            created_at_ms: 500,
            expires_at_ms: 900,
        };
        let dead_pid_lease = LeaseRecord {
            id: "lease-dead".to_owned(),
            backend: "worker-a".to_owned(),
            cpus: 16,
            memory_mb: 64_000,
            owner: "crashed-verify".to_owned(),
            pid: Some(999_999_991),
            created_at_ms: 1_000,
            expires_at_ms: 100_000,
        };
        store.acquire_lease(&live_lease)?;
        store.acquire_lease(&expired_lease)?;
        store.acquire_lease(&dead_pid_lease)?;

        let active = store.list_active_leases(2_000, |p| p == std::process::id())?;
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].id, "lease-live");

        let usage = store.active_lease_usage_by_backend(2_000, |p| p == std::process::id())?;
        assert_eq!(usage.get("worker-b"), Some(&(1, 28, 80_000)));
        assert!(!usage.contains_key("worker-a"));

        let mk = |name: &str, cpus: u32| BackendTelemetry {
            name: name.to_owned(),
            availability: fleet_core::scheduler::BackendAvailability::Online,
            role: fleet_core::scheduler::BackendRole::Primary,
            budget_cpus: cpus,
            used_cpus: 0,
            budget_memory_mb: 98_304,
            used_memory_mb: 0,
            used_jobs: 0,
            max_jobs: Some(8),
            host_reserve_mb: 4_096,
            total_memory_mb: 128_000,
            available_memory_mb: 98_304,
            starting_unresident_mb: 0,
            cpu_pct: 4.0,
            load1: 0.5,
            load5: 0.5,
            load15: 0.5,
            cpu_pressure: 0.0,
            memory_pressure: 0.0,
            io_pressure: 0.0,
            disk_total_mb: 1_000_000,
            disk_free_mb: 500_000,
            temp_c: Some(50.0),
            temp_crit_c: Some(105.0),
            temp_warn_c: None,
            temp_crit_override_c: None,
            throttle_count: Some(0),
            ssh_rtt_ms: Some(45),
            capabilities: BTreeSet::new(),
            warm_bases: BTreeSet::new(),
        };
        let backends = vec![mk("worker-a", 16), mk("worker-b", 32)];
        let mut task = SandboxTaskRecord {
            id: "task-with-lease".to_owned(),
            repo: "demo".to_owned(),
            check_name: "test".to_owned(),
            command: vec!["true".to_owned()],
            cpus: 8,
            memory_mb: 8_192,
            state: SandboxTaskState::Queued,
            backend: None,
            sandbox_name: None,
            attempt: 0,
            exit_code: None,
            stdout: None,
            stderr: None,
            created_at_ms: 2_000,
            updated_at_ms: 2_000,
            trace_id: None,
            rev: None,
            owner_pid: None,
        };
        let req = PlacementRequest {
            cpus: 8,
            memory_mb: 8_192,
            base_key: None,
            required_capabilities: BTreeSet::new(),
            priority: Priority::Interactive,
            queued_secs: 0,
            pinned_backend: None,
        };
        let limits = ThroughputConfig::default();
        // worker-b has 28/32 CPUs leased, so an 8c task must route to worker-a!
        let dec = store.reserve_sandbox_task(&mut task, &backends, |live| {
            select_backend(live, &req, &limits)
        })?;
        assert_eq!(dec.selected.as_deref(), Some("worker-a"));

        assert!(store.release_lease("lease-live")?);
        assert!(!store.release_lease("lease-live")?);
        assert_eq!(store.list_active_leases(2_000, |_| true)?.len(), 0);
        Ok(())
    }

    #[test]
    fn idempotent_trace_id_migration_and_consecutive_failure_tracking()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("legacy.db");

        // Create a legacy DB WITHOUT trace_id or rev columns.
        {
            let conn = Connection::open(&db)?;
            conn.execute_batch(
                "CREATE TABLE jobs (
                    id TEXT PRIMARY KEY,
                    title TEXT NOT NULL,
                    repo TEXT NOT NULL,
                    branch TEXT NOT NULL,
                    state TEXT NOT NULL,
                    attempt INTEGER NOT NULL,
                    lease_epoch INTEGER NOT NULL,
                    session_id TEXT,
                    backend TEXT,
                    note TEXT,
                    proof TEXT,
                    created_at_ms INTEGER NOT NULL,
                    updated_at_ms INTEGER NOT NULL,
                    finished_at_ms INTEGER,
                    delivered_at_ms INTEGER
                );
                CREATE TABLE sandbox_tasks (
                    id TEXT PRIMARY KEY,
                    repo TEXT NOT NULL,
                    check_name TEXT NOT NULL,
                    command_json TEXT NOT NULL,
                    cpus INTEGER NOT NULL,
                    memory_mb INTEGER NOT NULL,
                    state TEXT NOT NULL,
                    backend TEXT,
                    sandbox_name TEXT,
                    attempt INTEGER NOT NULL DEFAULT 0,
                    exit_code INTEGER,
                    stdout TEXT,
                    stderr TEXT,
                    created_at_ms INTEGER NOT NULL,
                    updated_at_ms INTEGER NOT NULL
                );",
            )?;
        }

        // Open twice to verify migration is idempotent.
        {
            let _first = FleetStore::open(&db)?;
        }
        let mut store = FleetStore::open(&db)?;

        let mut job = JobRecord::new("j-trace", "Trace test", "org/app", "main", 1_000);
        job.trace_id = Some("tr-123".to_owned());
        store.insert_job(&job)?;
        let loaded_job = store.get_job("j-trace")?.ok_or("missing job")?;
        assert_eq!(loaded_job.trace_id.as_deref(), Some("tr-123"));

        let mk_task =
            |id: &str, state: SandboxTaskState, rev: Option<&str>, ts: i64| SandboxTaskRecord {
                id: id.to_owned(),
                repo: "org/app".to_owned(),
                check_name: "clippy".to_owned(),
                command: vec!["true".to_owned()],
                cpus: 2,
                memory_mb: 1024,
                state,
                backend: Some("local".to_owned()),
                sandbox_name: None,
                attempt: 1,
                exit_code: Some(i32::from(state != SandboxTaskState::Succeeded)),
                stdout: None,
                stderr: None,
                created_at_ms: ts,
                updated_at_ms: ts,
                trace_id: Some("tr-123".to_owned()),
                rev: rev.map(ToOwned::to_owned),
                owner_pid: None,
            };

        store.submit_sandbox_task(&mk_task("t1", SandboxTaskState::Failed, Some("sha1"), 100))?;
        store.submit_sandbox_task(&mk_task("t2", SandboxTaskState::Failed, Some("sha1"), 200))?;
        assert_eq!(
            store.consecutive_failed_sandbox_tasks("org/app", "clippy", Some("sha1"))?,
            vec!["t2".to_owned(), "t1".to_owned()]
        );
        assert_eq!(
            store.consecutive_failed_sandbox_tasks("org/app", "clippy", Some("sha2"))?,
            Vec::<String>::new()
        );

        // Passing run resets streak.
        store.submit_sandbox_task(&mk_task(
            "t3",
            SandboxTaskState::Succeeded,
            Some("sha1"),
            300,
        ))?;
        assert_eq!(
            store.consecutive_failed_sandbox_tasks("org/app", "clippy", Some("sha1"))?,
            Vec::<String>::new()
        );
        Ok(())
    }

    #[test]
    fn signal_delivery_lifecycle_in_flight_delivered_failed_and_pruning()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("fleet.db");
        let t0: i64 = 1_797_078_400_000;

        {
            let mut store = FleetStore::open(&path)?;
            assert_eq!(
                store.claim_signal_delivery("t73z", "land:58:done", t0)?,
                SignalClaimOutcome::Claimed
            );
            let rec = store
                .get_signal_delivery("t73z", "land:58:done")?
                .ok_or("missing in-flight record")?;
            assert_eq!(rec.state, SignalDeliveryState::InFlight);
            assert_eq!(rec.created_at_ms, t0);

            // Retry while InFlight (e.g. caller killed at 10s, retried at 12s) is suppressed.
            assert_eq!(
                store.claim_signal_delivery("t73z", "land:58:done", t0 + 12_000)?,
                SignalClaimOutcome::DuplicateSuppressed {
                    existing_state: SignalDeliveryState::InFlight,
                    claimed_at_ms: t0,
                }
            );
        }

        // Reopen persisted SQLite DB (simulating a brand-new `fleet signal` process after kill).
        let mut store = FleetStore::open(&path)?;
        assert_eq!(
            store.claim_signal_delivery("t73z", "land:58:done", t0 + 24_000)?,
            SignalClaimOutcome::DuplicateSuppressed {
                existing_state: SignalDeliveryState::InFlight,
                claimed_at_ms: t0,
            }
        );

        // Mark delivered: permanently suppresses duplicates even past the InFlight stale window.
        store.mark_signal_delivered("t73z", "land:58:done", t0 + 25_000)?;
        assert_eq!(
            store.claim_signal_delivery(
                "t73z",
                "land:58:done",
                t0 + SIGNAL_IN_FLIGHT_STALE_MS + 60_000
            )?,
            SignalClaimOutcome::DuplicateSuppressed {
                existing_state: SignalDeliveryState::Delivered,
                claimed_at_ms: t0 + 25_000,
            }
        );

        // Late failure cannot downgrade an already-Delivered row.
        assert!(!store.mark_signal_failed("t73z", "land:58:done", "late err", t0 + 30_000)?);
        let delivered = store
            .get_signal_delivery("t73z", "land:58:done")?
            .ok_or("missing delivered record")?;
        assert_eq!(delivered.state, SignalDeliveryState::Delivered);

        // Different session_id with same event_id is independent.
        assert_eq!(
            store.claim_signal_delivery("t99a", "land:58:done", t0 + 30_000)?,
            SignalClaimOutcome::Claimed
        );
        // Different event_id with same session_id is independent.
        assert_eq!(
            store.claim_signal_delivery("t73z", "land:59:done", t0 + 30_000)?,
            SignalClaimOutcome::Claimed
        );

        // Deterministic pre-delivery error transitions InFlight -> Failed and allows retry.
        assert!(store.mark_signal_failed(
            "t73z",
            "land:59:done",
            "session not found",
            t0 + 31_000
        )?);
        let failed = store
            .get_signal_delivery("t73z", "land:59:done")?
            .ok_or("missing failed record")?;
        assert_eq!(failed.state, SignalDeliveryState::Failed);
        assert_eq!(failed.error.as_deref(), Some("session not found"));
        assert_eq!(
            store.claim_signal_delivery("t73z", "land:59:done", t0 + 32_000)?,
            SignalClaimOutcome::Claimed
        );

        // Stale InFlight beyond SIGNAL_IN_FLIGHT_STALE_MS (10m) can be reclaimed.
        assert_eq!(
            store.claim_signal_delivery(
                "t99a",
                "land:58:done",
                t0 + 30_000 + SIGNAL_IN_FLIGHT_STALE_MS
            )?,
            SignalClaimOutcome::Claimed
        );

        // Pruning deletes entries older than SIGNAL_RETENTION_MS (7d) and keeps recent ones.
        let prune_time = t0 + SIGNAL_RETENTION_MS + 100_000;
        let pruned = store.prune_signal_deliveries(prune_time, SIGNAL_RETENTION_MS)?;
        assert_eq!(pruned, 2);
        assert!(store.get_signal_delivery("t73z", "land:58:done")?.is_none());
        assert!(store.get_signal_delivery("t73z", "land:59:done")?.is_none());
        assert!(store.get_signal_delivery("t99a", "land:58:done")?.is_some());
        Ok(())
    }

    #[test]
    fn legacy_db_migrates_safely_to_add_signal_deliveries() -> Result<(), Box<dyn std::error::Error>>
    {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("legacy.db");
        {
            let conn = Connection::open(&path)?;
            conn.execute_batch(
                "CREATE TABLE jobs (
                    id TEXT PRIMARY KEY, title TEXT NOT NULL, repo TEXT NOT NULL,
                    branch TEXT NOT NULL, state TEXT NOT NULL, attempt INTEGER NOT NULL,
                    lease_epoch INTEGER NOT NULL, session_id TEXT, backend TEXT,
                    note TEXT, proof TEXT, created_at_ms INTEGER NOT NULL,
                    updated_at_ms INTEGER NOT NULL, finished_at_ms INTEGER,
                    delivered_at_ms INTEGER
                );
                INSERT INTO jobs VALUES (
                    'j1', 'Existing job', 'org/app', 'main', 'running', 1, 1,
                    't1', 'local', NULL, NULL, 100, 100, NULL, NULL
                );",
            )?;
        }

        let mut store = FleetStore::open(&path)?;
        let existing = store
            .get_job("j1")?
            .ok_or("legacy job missing after migration")?;
        assert_eq!(existing.title, "Existing job");
        assert_eq!(
            store.claim_signal_delivery("t1", "ev-migrated", 5_000)?,
            SignalClaimOutcome::Claimed
        );
        store.mark_signal_delivered("t1", "ev-migrated", 5_100)?;
        assert_eq!(
            store.claim_signal_delivery("t1", "ev-migrated", 6_000)?,
            SignalClaimOutcome::DuplicateSuppressed {
                existing_state: SignalDeliveryState::Delivered,
                claimed_at_ms: 5_100,
            }
        );
        Ok(())
    }

    #[test]
    fn concurrent_signal_claims_allow_only_one_winner() -> Result<(), Box<dyn std::error::Error>> {
        const WORKERS: usize = 8;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("concurrent-signal.db");
        let _init = FleetStore::open(&path)?;
        let barrier = std::sync::Barrier::new(WORKERS);

        let outcomes: Vec<SignalClaimOutcome> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..WORKERS)
                .map(|_| {
                    scope.spawn(|| -> Result<SignalClaimOutcome, StoreError> {
                        let mut store = FleetStore::open(&path)?;
                        barrier.wait();
                        store.claim_signal_delivery("t73z", "land:58:done", 100_000)
                    })
                })
                .collect();
            handles
                .into_iter()
                .filter_map(|h| h.join().ok().and_then(Result::ok))
                .collect()
        });

        assert_eq!(outcomes.len(), WORKERS);
        let claimed = outcomes
            .iter()
            .filter(|o| matches!(o, SignalClaimOutcome::Claimed))
            .count();
        let suppressed = outcomes
            .iter()
            .filter(|o| {
                matches!(
                    o,
                    SignalClaimOutcome::DuplicateSuppressed {
                        existing_state: SignalDeliveryState::InFlight,
                        ..
                    }
                )
            })
            .count();
        assert_eq!(claimed, 1, "exactly one concurrent caller may claim");
        assert_eq!(suppressed, WORKERS - 1);
        Ok(())
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn active_sandbox_queries_use_indexes_omit_blobs_and_truncate_large_logs()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut store = FleetStore::open_in_memory()?;
        let big_log = format!("{}{}", "é".repeat(40_000), "tail-marker");
        let done = SandboxTaskRecord {
            id: "done-big".to_owned(),
            repo: "demo".to_owned(),
            check_name: "bench".to_owned(),
            command: vec!["true".to_owned()],
            cpus: 4,
            memory_mb: 4096,
            state: SandboxTaskState::Succeeded,
            backend: Some("mini2".to_owned()),
            sandbox_name: Some("job-done-big-a1".to_owned()),
            attempt: 1,
            exit_code: Some(0),
            stdout: Some(big_log),
            stderr: None,
            created_at_ms: 1_000,
            updated_at_ms: 2_000,
            trace_id: None,
            rev: None,
            owner_pid: None,
        };
        let running = SandboxTaskRecord {
            id: "live-1".to_owned(),
            state: SandboxTaskState::Running,
            stdout: Some("live-out".to_owned()),
            created_at_ms: 2_000,
            updated_at_ms: 2_000,
            ..done.clone()
        };
        let queued = SandboxTaskRecord {
            id: "queued-1".to_owned(),
            state: SandboxTaskState::Queued,
            backend: None,
            sandbox_name: None,
            stdout: None,
            created_at_ms: 3_000,
            updated_at_ms: 3_000,
            ..done.clone()
        };
        store.submit_sandbox_task(&done)?;
        store.submit_sandbox_task(&running)?;
        store.submit_sandbox_task(&queued)?;

        // Raw SQLite row keeps only a bounded 1 KiB preview + blob ref, while get_sandbox_task
        // transparently decompresses the full UTF-8 log from the zstd blob store.
        let (raw_preview, raw_blob): (Option<String>, Option<String>) = store.conn.query_row(
            "SELECT stdout, stdout_blob FROM sandbox_tasks WHERE id = 'done-big'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let preview_str = raw_preview.as_deref().unwrap_or("");
        assert!(preview_str.starts_with("[... externalized "));
        assert!(preview_str.ends_with("tail-marker"));
        assert!(preview_str.len() <= MAX_INLINE_PREVIEW_BYTES + 64);
        assert!(raw_blob.is_some());

        let persisted = store
            .get_sandbox_task("done-big")?
            .ok_or("missing done-big")?;
        let out = persisted.stdout.as_deref().unwrap_or("");
        assert!(out.len() > 80_000);
        assert!(out.ends_with("tail-marker"));

        // Recent metadata query returns active + bounded terminal rows without blobs.
        let (recent, total) = store.list_recent_sandbox_tasks_metadata(1)?;
        assert_eq!(total, 3);
        assert_eq!(recent.len(), 3);
        assert!(
            recent
                .iter()
                .all(|t| t.stdout.is_none() && t.stderr.is_none())
        );

        // TTL GC clears expired terminal blob refs and sweeps unreferenced blobs; preview remains.
        let prune =
            store.prune_expired_storage(2_000 + DEFAULT_BLOB_TTL_MS + 1, DEFAULT_BLOB_TTL_MS)?;
        assert_eq!(prune.cleared_task_blobs, 1);
        assert_eq!(prune.swept_blobs.removed_files, 1);
        let after_gc = store
            .get_sandbox_task("done-big")?
            .ok_or("missing done-big after gc")?;
        assert!(
            after_gc
                .stdout
                .as_deref()
                .is_some_and(|s| s.starts_with("[... externalized "))
        );

        // Active query returns only queued/starting/running/stopping and omits log blobs.
        let active = store.list_active_sandbox_tasks()?;
        let active_ids: Vec<&str> = active.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(active_ids, vec!["live-1", "queued-1"]);
        assert!(
            active
                .iter()
                .all(|t| t.stdout.is_none() && t.stderr.is_none())
        );
        assert_eq!(store.count_queued_sandbox_tasks()?, 1);

        // Metadata query returns all rows without loading stdout/stderr blobs.
        let meta = store.list_sandbox_tasks_metadata()?;
        assert_eq!(meta.len(), 3);
        assert!(
            meta.iter()
                .all(|t| t.stdout.is_none() && t.stderr.is_none())
        );

        // Verify SQLite uses our composite indexes for both hot paths.
        let plan_state: String = store.conn.query_row(
            "EXPLAIN QUERY PLAN SELECT id FROM sandbox_tasks WHERE state IN ('queued','starting','running','stopping')",
            [],
            |r| r.get(3),
        )?;
        assert!(
            plan_state.contains("idx_sandbox_tasks_state"),
            "expected idx_sandbox_tasks_state in plan: {plan_state}"
        );
        let plan_cfg: String = store.conn.query_row(
            "EXPLAIN QUERY PLAN SELECT cpus, memory_mb FROM sandbox_tasks WHERE repo = 'demo' AND check_name = 'bench' ORDER BY created_at_ms DESC LIMIT 1",
            [],
            |r| r.get(3),
        )?;
        assert!(
            plan_cfg.contains("idx_sandbox_tasks_repo_check"),
            "expected idx_sandbox_tasks_repo_check in plan: {plan_cfg}"
        );
        Ok(())
    }

    #[test]
    fn dead_owner_signal_claim_is_reclaimed_immediately_and_live_owner_preserved()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut store = FleetStore::open_in_memory()?;

        // First caller claims in-flight under PID 4242.
        let c1 = store.claim_signal_delivery_with_owner(
            "t1",
            "land:demo:99:merged",
            1_000,
            Some(4242),
            600_000,
            86_400_000,
            |_| true,
        )?;
        assert_eq!(c1, SignalClaimOutcome::Claimed);

        // While PID 4242 is alive and within stale window, second caller sees InFlight.
        let c2 = store.claim_signal_delivery_with_owner(
            "t1",
            "land:demo:99:merged",
            5_000,
            Some(4243),
            600_000,
            86_400_000,
            |pid| pid == 4242,
        )?;
        assert_eq!(
            c2,
            SignalClaimOutcome::DuplicateSuppressed {
                existing_state: SignalDeliveryState::InFlight,
                claimed_at_ms: 1_000,
            }
        );

        // Once PID 4242 is dead (e.g. killed on timeout), retry reclaims immediately.
        let c3 = store.claim_signal_delivery_with_owner(
            "t1",
            "land:demo:99:merged",
            6_000,
            Some(4244),
            600_000,
            86_400_000,
            |_| false,
        )?;
        assert_eq!(c3, SignalClaimOutcome::Claimed);

        // Before mark_delivered, land signal is not yet delivered.
        assert!(!store.has_delivered_land_signal("t1", "99")?);

        store.mark_signal_delivered("t1", "land:demo:99:merged", 6_500)?;
        assert!(store.has_delivered_land_signal("t1", "99")?);
        assert!(!store.has_delivered_land_signal("t1", "100")?);
        assert!(!store.has_delivered_land_signal("t2", "99")?);
        Ok(())
    }

    #[test]
    fn heartbeat_sandbox_task_updates_only_active_tasks() -> Result<(), Box<dyn std::error::Error>>
    {
        let mut store = FleetStore::open_in_memory()?;
        let active = SandboxTaskRecord {
            id: "hb-active".to_owned(),
            repo: "demo".to_owned(),
            rev: Some("abc".to_owned()),
            command: vec!["cargo".to_owned(), "test".to_owned()],
            check_name: "test".to_owned(),
            backend: Some("worker-1".to_owned()),
            sandbox_name: Some("job-hb-active-a1".to_owned()),
            state: SandboxTaskState::Running,
            attempt: 1,
            cpus: 2,
            memory_mb: 1024,
            exit_code: None,
            stdout: None,
            stderr: None,
            trace_id: None,
            owner_pid: Some(1234),
            created_at_ms: 1_000,
            updated_at_ms: 1_000,
        };
        store.submit_sandbox_task(&active)?;
        assert!(store.heartbeat_sandbox_task("hb-active", 31_000)?);
        let refreshed = store
            .get_sandbox_task("hb-active")?
            .ok_or("missing hb-active")?;
        assert_eq!(refreshed.updated_at_ms, 31_000);
        assert_eq!(refreshed.owner_pid, Some(1234));

        // Terminal task is not modified by heartbeat.
        let mut done = refreshed;
        done.state = SandboxTaskState::Succeeded;
        done.updated_at_ms = 40_000;
        store.update_sandbox_task(&done)?;
        assert!(!store.heartbeat_sandbox_task("hb-active", 70_000)?);
        let final_row = store
            .get_sandbox_task("hb-active")?
            .ok_or("missing hb-active")?;
        assert_eq!(final_row.updated_at_ms, 40_000);
        Ok(())
    }

    #[test]
    fn canonical_repo_identity_unifies_check_cache_and_resource_samples_across_case_variants()
    -> Result<(), Box<dyn std::error::Error>> {
        let store = FleetStore::open_in_memory()?;
        store.put_check_cache(
            &CheckCacheEntry {
                repo: "MixedCaseApp".to_owned(),
                check_name: "dotnet-test".to_owned(),
                input_digest: "tree:abc:cmd:123".to_owned(),
                stdout: "all green\n".to_owned(),
                duration_ms: 420,
                backend: "mini1".to_owned(),
                cached_at_ms: 1_000,
                hits: 0,
            },
            0,
        )?;
        let hit = store
            .get_check_cache("mixedcaseapp", "dotnet-test", "tree:abc:cmd:123")?
            .ok_or("expected case-insensitive canonical check_cache hit")?;
        assert_eq!(hit.repo, "mixedcaseapp");
        assert_eq!(hit.stdout, "all green\n");

        store.record_resource_sample(
            "MixedCaseApp",
            "sim-eval",
            &ResourceSample {
                peak_memory_mb: 8192,
                peak_cpus: 4.0,
                duration_secs: 60,
                oom_killed: true,
            },
            2_000,
        )?;
        let samples = store.recent_resource_samples("mixedcaseapp", "sim-eval", 10)?;
        assert_eq!(samples.len(), 1);
        assert_eq!(samples[0].peak_memory_mb, 8192);
        assert!(samples[0].oom_killed);
        Ok(())
    }
}
