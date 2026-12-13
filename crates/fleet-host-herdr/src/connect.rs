//! Persistent framed `hc connect` + `events.subscribe` transport behind `HerdrRunner`.
//!
//! Used by `fleet serve` to eliminate per-poll `hc` subprocess forks while keeping
//! `ProcessHerdrRunner` for one-shot CLI invocations.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use fleet_adapters::session_host::SessionHostError;

use crate::{HerdrRunner, ProcessHerdrRunner};

pub const FRAME_DATA: u8 = 0;
pub const FRAME_CREDIT: u8 = 1;
pub const FRAME_CLOSE: u8 = 2;
pub const FRAME_RESIZE: u8 = 3;
pub const FRAME_FOCUS: u8 = 4;

const HEADER_LEN: usize = 9;
const INITIAL_EVENT_CREDIT: u32 = 1 << 20;
const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(10);
/// Shorter timeout for `terminal.send` so a human draft (`draft_wait = 300s`) never freezes
/// `fleet serve`'s single-threaded poll loop.
const SEND_RPC_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RpcFallbackPolicy {
    /// Safe to retry via one-shot `hc` subprocess (read-only or idempotent control RPCs).
    AllowOneShotFallback,
    /// Never spawn a blocking one-shot `hc send` after an ambiguous RPC timeout/disconnect:
    /// doing so can stall `fleet serve` for `draft_wait` seconds and deliver duplicate wakes.
    NoDuplicateFallback,
}

fn rpc_fallback_policy(cmd: Option<&str>) -> RpcFallbackPolicy {
    match cmd {
        Some("send") => RpcFallbackPolicy::NoDuplicateFallback,
        _ => RpcFallbackPolicy::AllowOneShotFallback,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionState {
    Disconnected,
    Connected,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub channel: u32,
    pub kind: u8,
    pub payload: Vec<u8>,
}

/// Encodes one binary frame (`<u32 channel LE><u8 kind><u32 len LE><payload>`).
pub fn encode_frame(channel: u32, kind: u8, payload: &[u8]) -> Vec<u8> {
    let len = u32::try_from(payload.len()).unwrap_or(u32::MAX);
    let mut out = Vec::with_capacity(HEADER_LEN + payload.len());
    out.extend_from_slice(&channel.to_le_bytes());
    out.push(kind);
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(payload);
    out
}

/// Incremental binary frame decoder that buffers incomplete tails across reads.
#[derive(Debug, Default)]
pub struct FrameReader {
    buf: Vec<u8>,
}

impl FrameReader {
    pub fn push(&mut self, chunk: &[u8]) -> Vec<Frame> {
        self.buf.extend_from_slice(chunk);
        let mut frames = Vec::new();
        let mut at = 0;
        while self.buf.len().saturating_sub(at) >= HEADER_LEN {
            let ch = u32::from_le_bytes([
                self.buf[at],
                self.buf[at + 1],
                self.buf[at + 2],
                self.buf[at + 3],
            ]);
            let kind = self.buf[at + 4];
            let len = u32::from_le_bytes([
                self.buf[at + 5],
                self.buf[at + 6],
                self.buf[at + 7],
                self.buf[at + 8],
            ]) as usize;
            if self.buf.len().saturating_sub(at) < HEADER_LEN.saturating_add(len) {
                break;
            }
            let payload_start = at + HEADER_LEN;
            let payload_end = payload_start + len;
            frames.push(Frame {
                channel: ch,
                kind,
                payload: self.buf[payload_start..payload_end].to_vec(),
            });
            at = payload_end;
        }
        if at > 0 {
            self.buf.drain(..at);
        }
        frames
    }
}

/// Applies one `events.subscribe` event payload to the local terminal map.
/// Returns `true` if the terminal map changed.
pub fn apply_event(
    terminals: &mut BTreeMap<String, serde_json::Value>,
    params: &serde_json::Value,
) -> bool {
    let Some(ev_type) = params.get("type").and_then(serde_json::Value::as_str) else {
        return false;
    };
    let Some(address) = params.get("terminal").and_then(serde_json::Value::as_str) else {
        return false;
    };
    let data = params
        .get("data")
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}));

    match ev_type {
        "created" | "restarted" => {
            terminals.insert(address.to_owned(), data);
            return true;
        }
        "labels" => {
            if let Some(rec) = data.get("record")
                && rec.is_object()
            {
                terminals.insert(address.to_owned(), rec.clone());
                return true;
            }
            if let Some(t) = terminals.get_mut(address).and_then(|v| v.as_object_mut())
                && let Some(labels) = data.get("labels")
            {
                t.insert("labels".to_owned(), labels.clone());
                return true;
            }
            return false;
        }
        "removed" => return terminals.remove(address).is_some(),
        _ => {}
    }

    let Some(term) = terminals.get_mut(address).and_then(|v| v.as_object_mut()) else {
        return false;
    };
    let copy_keys = |term: &mut serde_json::Map<String, serde_json::Value>, keys: &[&str]| {
        if let Some(src) = data.as_object() {
            for &k in keys {
                if let Some(v) = src.get(k) {
                    term.insert(k.to_owned(), v.clone());
                }
            }
        }
    };
    match ev_type {
        "finished" | "lost" => {
            copy_keys(term, &["reason", "exit_code", "signal", "finished_ms"]);
            term.insert(
                "state".to_owned(),
                serde_json::Value::String(if ev_type == "lost" {
                    "live".to_owned()
                } else {
                    "finished".to_owned()
                }),
            );
            if ev_type == "lost" {
                term.insert("pid".to_owned(), serde_json::Value::Null);
            }
            term.remove("foreground");
            true
        }
        "status" => {
            copy_keys(term, &["status", "records", "reported"]);
            true
        }
        "turn" => {
            copy_keys(term, &["turn"]);
            true
        }
        "title" => {
            copy_keys(term, &["title"]);
            true
        }
        "keep" => {
            copy_keys(term, &["keep"]);
            true
        }
        "size" => {
            copy_keys(term, &["cols", "rows"]);
            true
        }
        "foreground" => {
            term.insert("foreground".to_owned(), data);
            true
        }
        _ => false,
    }
}

struct SharedConn {
    state: Mutex<ConnectionState>,
    stdin: Mutex<Option<ChildStdin>>,
    child: Mutex<Option<Child>>,
    next_id: AtomicU64,
    replies: Mutex<BTreeMap<u64, mpsc::Sender<serde_json::Value>>>,
    terminals: Mutex<BTreeMap<String, serde_json::Value>>,
    event_channel: Mutex<Option<u32>>,
    seq: AtomicU64,
}

impl std::fmt::Debug for SharedConn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = self
            .state
            .lock()
            .map_or(ConnectionState::Disconnected, |s| *s);
        let term_count = self.terminals.lock().map_or(0, |t| t.len());
        f.debug_struct("SharedConn")
            .field("state", &state)
            .field("cached_terminals", &term_count)
            .finish_non_exhaustive()
    }
}

impl SharedConn {
    fn new() -> Self {
        Self {
            state: Mutex::new(ConnectionState::Disconnected),
            stdin: Mutex::new(None),
            child: Mutex::new(None),
            next_id: AtomicU64::new(1),
            replies: Mutex::new(BTreeMap::new()),
            terminals: Mutex::new(BTreeMap::new()),
            event_channel: Mutex::new(None),
            seq: AtomicU64::new(0),
        }
    }

    fn current_state(&self) -> ConnectionState {
        self.state
            .lock()
            .map_or(ConnectionState::Disconnected, |s| *s)
    }

    fn send_frame(&self, channel: u32, kind: u8, payload: &[u8]) -> Result<(), SessionHostError> {
        let frame = encode_frame(channel, kind, payload);
        let mut guard = self
            .stdin
            .lock()
            .map_err(|_| SessionHostError::Unavailable("stdin lock poisoned".to_owned()))?;
        let Some(ref mut stdin) = *guard else {
            return Err(SessionHostError::Unavailable(
                "hc connect stdin not open".to_owned(),
            ));
        };
        stdin
            .write_all(&frame)
            .and_then(|()| stdin.flush())
            .map_err(|e| SessionHostError::Unavailable(format!("hc connect write: {e}")))
    }

    fn send_credit(&self, channel: u32, bytes: u32) {
        let _ = self.send_frame(channel, FRAME_CREDIT, &bytes.to_le_bytes());
    }

    fn disconnect(&self) {
        if let Ok(mut st) = self.state.lock() {
            *st = ConnectionState::Disconnected;
        }
        if let Ok(mut stdin) = self.stdin.lock() {
            *stdin = None;
        }
        if let Ok(mut ch) = self.event_channel.lock() {
            *ch = None;
        }
        if let Ok(mut replies) = self.replies.lock() {
            let pending = std::mem::take(&mut *replies);
            for (_, tx) in pending {
                let _ = tx.send(serde_json::json!({
                    "error": { "message": "hc connect session closed" }
                }));
            }
        }
        if let Ok(mut child_slot) = self.child.lock()
            && let Some(mut child) = child_slot.take()
        {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn call_rpc(
        &self,
        method: &str,
        params: &serde_json::Value,
        timeout: Duration,
    ) -> Result<serde_json::Value, SessionHostError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        {
            let mut replies = self
                .replies
                .lock()
                .map_err(|_| SessionHostError::Unavailable("replies lock poisoned".to_owned()))?;
            replies.insert(id, tx);
        }
        let req = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let payload = serde_json::to_vec(&req)
            .map_err(|e| SessionHostError::Protocol(format!("encode rpc {method}: {e}")))?;
        if let Err(err) = self.send_frame(0, FRAME_DATA, &payload) {
            if let Ok(mut replies) = self.replies.lock() {
                replies.remove(&id);
            }
            self.disconnect();
            return Err(err);
        }
        let Ok(msg) = rx.recv_timeout(timeout) else {
            if let Ok(mut replies) = self.replies.lock() {
                replies.remove(&id);
            }
            self.disconnect();
            return Err(SessionHostError::Unavailable(format!(
                "hc connect {method}: timed out waiting for reply"
            )));
        };
        if let Some(err) = msg.get("error") {
            let message = err
                .get("message")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("herdr-core rpc error")
                .to_owned();
            if message.to_ascii_lowercase().contains("not found") {
                return Err(SessionHostError::NotFound(message));
            }
            return Err(SessionHostError::Protocol(message));
        }
        Ok(msg
            .get("result")
            .cloned()
            .unwrap_or(serde_json::Value::Null))
    }

    fn handle_event_chunk(&self, bytes: &[u8], tail: &mut String) {
        let text = format!("{tail}{}", String::from_utf8_lossy(bytes));
        let mut lines: Vec<&str> = text.split('\n').collect();
        lines.pop().unwrap_or_default().clone_into(tail);
        for line in lines {
            if line.trim().is_empty() {
                continue;
            }
            let Ok(msg) = serde_json::from_str::<serde_json::Value>(line) else {
                continue;
            };
            let method = msg.get("method").and_then(serde_json::Value::as_str);
            let params = msg
                .get("params")
                .cloned()
                .unwrap_or_else(|| serde_json::json!({}));
            match method {
                Some("missed") => {
                    if let Ok(mut terms) = self.terminals.lock() {
                        terms.clear();
                        if let Some(arr) = params.get("terminals").and_then(|v| v.as_array()) {
                            for t in arr {
                                if let Some(addr) =
                                    t.get("address").and_then(serde_json::Value::as_str)
                                {
                                    terms.insert(addr.to_owned(), t.clone());
                                }
                            }
                        }
                    }
                    if let Some(s) = params.get("seq").and_then(serde_json::Value::as_u64) {
                        self.seq.store(s, Ordering::Relaxed);
                    }
                }
                Some("event") => {
                    let ev_seq = params.get("seq").and_then(serde_json::Value::as_u64);
                    let cur_seq = self.seq.load(Ordering::Relaxed);
                    if let Some(s) = ev_seq {
                        if s <= cur_seq {
                            continue;
                        }
                        self.seq.store(s, Ordering::Relaxed);
                    }
                    if params.get("type").and_then(serde_json::Value::as_str) != Some("doc")
                        && let Ok(mut terms) = self.terminals.lock()
                    {
                        let _ = apply_event(&mut terms, &params);
                    }
                }
                _ => {}
            }
        }
    }
}

/// Persistent framed `hc connect` + `events.subscribe` runner for `fleet serve`.
/// Falls back to `ProcessHerdrRunner` for `herdr-app` commands, `hc run`, or when `hc connect`
/// is temporarily unavailable.
#[derive(Debug)]
pub struct ConnectedHerdrRunner {
    core_bin: String,
    fallback: ProcessHerdrRunner,
    conn: Arc<SharedConn>,
    connect_lock: Mutex<()>,
    rpc_timeout: Duration,
    send_timeout: Duration,
}

impl Drop for ConnectedHerdrRunner {
    fn drop(&mut self) {
        self.conn.disconnect();
    }
}

impl ConnectedHerdrRunner {
    pub fn new(core_bin: impl Into<String>, app_bin: impl Into<String>) -> Self {
        Self::with_timeouts(core_bin, app_bin, DEFAULT_RPC_TIMEOUT, SEND_RPC_TIMEOUT)
    }

    pub fn with_timeouts(
        core_bin: impl Into<String>,
        app_bin: impl Into<String>,
        rpc_timeout: Duration,
        send_timeout: Duration,
    ) -> Self {
        let core = core_bin.into();
        let fallback = ProcessHerdrRunner::new(core.clone(), app_bin);
        Self {
            core_bin: core,
            fallback,
            conn: Arc::new(SharedConn::new()),
            connect_lock: Mutex::new(()),
            rpc_timeout,
            send_timeout,
        }
    }

    pub fn connection_state(&self) -> ConnectionState {
        self.conn.current_state()
    }

    #[allow(clippy::too_many_lines)]
    fn ensure_connected(&self) -> Result<(), SessionHostError> {
        if self.conn.current_state() == ConnectionState::Connected {
            return Ok(());
        }
        let _guard = self
            .connect_lock
            .lock()
            .map_err(|_| SessionHostError::Unavailable("connect lock poisoned".to_owned()))?;
        if self.conn.current_state() == ConnectionState::Connected {
            return Ok(());
        }
        self.conn.disconnect();

        let mut child = Command::new(&self.core_bin)
            .arg("connect")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| {
                SessionHostError::Unavailable(format!("{} connect: {e}", self.core_bin))
            })?;

        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| SessionHostError::Unavailable("hc connect missing stdin".to_owned()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| SessionHostError::Unavailable("hc connect missing stdout".to_owned()))?;

        let hello = "{\"jsonrpc\":\"2.0\",\"id\":0,\"method\":\"hello\",\"params\":{\"generation\":1,\"framed\":true}}\n";
        stdin
            .write_all(hello.as_bytes())
            .and_then(|()| stdin.flush())
            .map_err(|e| SessionHostError::Unavailable(format!("hc connect hello write: {e}")))?;

        let mut reader = BufReader::new(stdout);
        let mut hello_line = String::new();
        let n = reader
            .read_line(&mut hello_line)
            .map_err(|e| SessionHostError::Unavailable(format!("hc connect hello read: {e}")))?;
        if n == 0 {
            let _ = child.kill();
            let _ = child.wait();
            return Err(SessionHostError::Unavailable(
                "hc connect closed before hello reply".to_owned(),
            ));
        }
        let hello_val: serde_json::Value = serde_json::from_str(hello_line.trim())
            .map_err(|e| SessionHostError::Protocol(format!("invalid hc connect hello: {e}")))?;
        if hello_val.get("error").is_some() {
            let _ = child.kill();
            let _ = child.wait();
            return Err(SessionHostError::Protocol(format!(
                "hc connect hello rejected: {hello_val}"
            )));
        }

        {
            let mut slot = self
                .conn
                .stdin
                .lock()
                .map_err(|_| SessionHostError::Unavailable("stdin lock poisoned".to_owned()))?;
            *slot = Some(stdin);
        }
        {
            let mut slot = self
                .conn
                .child
                .lock()
                .map_err(|_| SessionHostError::Unavailable("child lock poisoned".to_owned()))?;
            *slot = Some(child);
        }

        let shared = Arc::clone(&self.conn);
        std::thread::Builder::new()
            .name("fleet-hc-connect-reader".to_owned())
            .spawn(move || reader_loop(reader, &shared))
            .map_err(|e| {
                self.conn.disconnect();
                SessionHostError::Unavailable(format!("spawn hc connect reader: {e}"))
            })?;

        let sub = self.conn.call_rpc(
            "events.subscribe",
            &serde_json::json!({}),
            DEFAULT_RPC_TIMEOUT,
        )?;
        let ev_ch = sub
            .get("channel")
            .and_then(serde_json::Value::as_u64)
            .and_then(|c| u32::try_from(c).ok())
            .ok_or_else(|| {
                self.conn.disconnect();
                SessionHostError::Protocol("events.subscribe missing channel".to_owned())
            })?;
        let seq = sub
            .get("seq")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        self.conn.seq.store(seq, Ordering::Relaxed);
        if let Ok(mut ch_slot) = self.conn.event_channel.lock() {
            *ch_slot = Some(ev_ch);
        }
        if let Ok(mut terms) = self.conn.terminals.lock() {
            terms.clear();
            if let Some(arr) = sub.get("terminals").and_then(serde_json::Value::as_array) {
                for t in arr {
                    if let Some(addr) = t.get("address").and_then(serde_json::Value::as_str) {
                        terms.insert(addr.to_owned(), t.clone());
                    }
                }
            }
        }
        self.conn.send_credit(ev_ch, INITIAL_EVENT_CREDIT);
        if let Ok(mut st) = self.conn.state.lock() {
            *st = ConnectionState::Connected;
        }
        Ok(())
    }

    #[allow(clippy::too_many_lines)]
    fn dispatch_connected(&self, args: &[String]) -> Result<Option<String>, SessionHostError> {
        match args.first().map(String::as_str) {
            Some("ls") => {
                let include_all = args.iter().any(|a| a == "--all");
                let terms: Vec<serde_json::Value> = {
                    let guard = self.conn.terminals.lock().map_err(|_| {
                        SessionHostError::Unavailable("terminals lock poisoned".to_owned())
                    })?;
                    guard
                        .values()
                        .filter(|t| {
                            include_all
                                || matches!(
                                    t.get("state").and_then(serde_json::Value::as_str),
                                    None | Some("" | "live")
                                )
                        })
                        .cloned()
                        .collect()
                };
                let json = serde_json::to_string(&serde_json::json!({ "terminals": terms }))
                    .map_err(|e| SessionHostError::Protocol(format!("encode ls JSON: {e}")))?;
                Ok(Some(json))
            }
            Some("get") => {
                let Some(tid) = args.get(1) else {
                    return Ok(None);
                };
                let res = self.conn.call_rpc(
                    "terminal.get",
                    &serde_json::json!({ "terminal": tid }),
                    self.rpc_timeout,
                )?;
                let json = serde_json::to_string(&res)
                    .map_err(|e| SessionHostError::Protocol(format!("encode get JSON: {e}")))?;
                Ok(Some(json))
            }
            Some("label") => {
                let Some(tid) = args.get(1) else {
                    return Ok(None);
                };
                let mut labels = serde_json::Map::new();
                for pair in args.iter().skip(2) {
                    if let Some((k, v)) = pair.split_once('=') {
                        labels.insert(k.to_owned(), serde_json::Value::String(v.to_owned()));
                    }
                }
                let res = self.conn.call_rpc(
                    "terminal.label",
                    &serde_json::json!({ "terminal": tid, "labels": labels }),
                    self.rpc_timeout,
                )?;
                Ok(Some(res.to_string()))
            }
            Some("send") => {
                let (Some(tid), Some(text)) = (args.get(1), args.get(2)) else {
                    return Ok(None);
                };
                let res = self.conn.call_rpc(
                    "terminal.send",
                    &serde_json::json!({ "terminal": tid, "text": text }),
                    self.send_timeout,
                )?;
                Ok(Some(res.to_string()))
            }
            Some("read") => {
                let Some(tid) = args.get(1) else {
                    return Ok(None);
                };
                let lines = args
                    .windows(2)
                    .find(|w| w[0] == "--lines")
                    .and_then(|w| w[1].parse::<u64>().ok())
                    .unwrap_or(30);
                let res = self.conn.call_rpc(
                    "terminal.read",
                    &serde_json::json!({ "terminal": tid, "lines": lines }),
                    DEFAULT_RPC_TIMEOUT,
                )?;
                let text = res
                    .get("text")
                    .or_else(|| res.get("screen"))
                    .and_then(serde_json::Value::as_str)
                    .map_or_else(|| res.to_string(), str::to_owned);
                Ok(Some(text))
            }
            Some("kill") => {
                let Some(tid) = args.get(1) else {
                    return Ok(None);
                };
                let res = self.conn.call_rpc(
                    "terminal.kill",
                    &serde_json::json!({ "terminal": tid }),
                    DEFAULT_RPC_TIMEOUT,
                )?;
                Ok(Some(res.to_string()))
            }
            Some("rm") => {
                let Some(tid) = args.get(1) else {
                    return Ok(None);
                };
                let res = self.conn.call_rpc(
                    "terminal.rm",
                    &serde_json::json!({ "terminal": tid }),
                    DEFAULT_RPC_TIMEOUT,
                )?;
                Ok(Some(res.to_string()))
            }
            _ => Ok(None),
        }
    }
}

fn reader_loop<R: Read>(mut reader: BufReader<R>, shared: &SharedConn) {
    let mut framer = FrameReader::default();
    let mut event_tail = String::new();
    let mut buf = [0_u8; 8192];
    while let Ok(n) = reader.read(&mut buf) {
        if n == 0 {
            break;
        }
        for frame in framer.push(&buf[..n]) {
            if frame.channel == 0 {
                if let Ok(msg) = serde_json::from_slice::<serde_json::Value>(&frame.payload)
                    && let Some(id) = msg.get("id").and_then(serde_json::Value::as_u64)
                    && let Ok(mut replies) = shared.replies.lock()
                    && let Some(tx) = replies.remove(&id)
                {
                    let _ = tx.send(msg);
                }
                continue;
            }
            let ev_ch = shared.event_channel.lock().ok().and_then(|g| *g);
            if Some(frame.channel) == ev_ch && frame.kind == FRAME_DATA {
                let credit = u32::try_from(frame.payload.len()).unwrap_or(u32::MAX);
                shared.send_credit(frame.channel, credit);
                shared.handle_event_chunk(&frame.payload, &mut event_tail);
            }
        }
    }
    shared.disconnect();
}

impl HerdrRunner for ConnectedHerdrRunner {
    fn run_core(&self, args: &[String]) -> Result<String, SessionHostError> {
        if matches!(
            args.first().map(String::as_str),
            Some("ls" | "get" | "label" | "send" | "read" | "kill" | "rm")
        ) && self.ensure_connected().is_ok()
        {
            match self.dispatch_connected(args) {
                Ok(Some(out)) => return Ok(out),
                Ok(None) => {}
                Err(SessionHostError::NotFound(msg)) => {
                    return Err(SessionHostError::NotFound(msg));
                }
                Err(err) => {
                    self.conn.disconnect();
                    match rpc_fallback_policy(args.first().map(String::as_str)) {
                        RpcFallbackPolicy::NoDuplicateFallback => return Err(err),
                        RpcFallbackPolicy::AllowOneShotFallback => {}
                    }
                }
            }
        }
        self.fallback.run_core(args)
    }

    fn run_app(&self, args: &[String]) -> Result<String, SessionHostError> {
        self.fallback.run_app(args)
    }

    fn sleep(&self, dur: Duration) {
        std::thread::sleep(dur);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_reader_reassembles_split_and_back_to_back_frames() {
        let f1 = encode_frame(0, FRAME_DATA, b"{\"id\":1}");
        let f2 = encode_frame(7, FRAME_CREDIT, &4096_u32.to_le_bytes());
        let mut combined = Vec::new();
        combined.extend_from_slice(&f1);
        combined.extend_from_slice(&f2);

        let mut reader = FrameReader::default();
        let mut decoded = Vec::new();
        for chunk in combined.chunks(3) {
            decoded.extend(reader.push(chunk));
        }
        assert_eq!(decoded.len(), 2);
        assert_eq!(decoded[0].channel, 0);
        assert_eq!(decoded[0].kind, FRAME_DATA);
        assert_eq!(decoded[0].payload, b"{\"id\":1}");
        assert_eq!(decoded[1].channel, 7);
        assert_eq!(decoded[1].kind, FRAME_CREDIT);
        assert_eq!(decoded[1].payload, 4096_u32.to_le_bytes());
    }

    #[test]
    fn apply_event_tracks_terminal_lifecycle_and_labels() {
        let mut terms = BTreeMap::new();
        assert!(apply_event(
            &mut terms,
            &serde_json::json!({
                "type": "created",
                "terminal": "t1",
                "data": {"address": "t1", "state": "live", "labels": {}}
            })
        ));
        assert!(apply_event(
            &mut terms,
            &serde_json::json!({
                "type": "labels",
                "terminal": "t1",
                "data": {"labels": {"herdr.space": "sp1"}}
            })
        ));
        assert_eq!(terms["t1"]["labels"]["herdr.space"], "sp1");

        assert!(apply_event(
            &mut terms,
            &serde_json::json!({
                "type": "finished",
                "terminal": "t1",
                "data": {"exit_code": 0, "reason": "exited"}
            })
        ));
        assert_eq!(terms["t1"]["state"], "finished");
        assert_eq!(terms["t1"]["exit_code"], 0);

        assert!(apply_event(
            &mut terms,
            &serde_json::json!({
                "type": "removed",
                "terminal": "t1"
            })
        ));
        assert!(terms.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn connected_runner_forbids_oneshot_send_fallback_on_rpc_timeout_but_allows_read_fallback()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;

        struct DirGuard(std::path::PathBuf);
        impl Drop for DirGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let dir = std::env::temp_dir().join(format!(
            "fleet-connect-boundary-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir)?;
        let _guard = DirGuard(dir.clone());

        let send_fallback_marker = dir.join("oneshot-send-called");
        let get_fallback_marker = dir.join("oneshot-get-called");
        let fake_hc = dir.join("fake-hc.py");
        let script = format!(
            r#"#!/usr/bin/env python3
import json, pathlib, struct, sys

send_marker = pathlib.Path({send_marker:?})
get_marker = pathlib.Path({get_marker:?})
args = sys.argv[1:]

if args and args[0] == "connect":
    hello = sys.stdin.buffer.readline()
    if not hello:
        sys.exit(0)
    sys.stdout.buffer.write(b'{{"jsonrpc":"2.0","id":0,"result":{{"ok":true}}}}\n')
    sys.stdout.buffer.flush()
    while True:
        hdr = sys.stdin.buffer.read(9)
        if len(hdr) < 9:
            break
        channel, kind, length = struct.unpack("<IBI", hdr)
        payload = sys.stdin.buffer.read(length)
        if channel == 0 and kind == 0:
            msg = json.loads(payload.decode())
            mid = msg.get("id")
            method = msg.get("method")
            if method == "events.subscribe":
                resp = json.dumps({{"jsonrpc":"2.0","id":mid,"result":{{"channel":1,"seq":1}}}}).encode()
                sys.stdout.buffer.write(struct.pack("<IBI", 0, 0, len(resp)) + resp)
                sys.stdout.buffer.flush()
            elif method == "terminal.ls":
                resp = json.dumps({{"jsonrpc":"2.0","id":mid,"result":{{"terminals":[]}}}}).encode()
                sys.stdout.buffer.write(struct.pack("<IBI", 0, 0, len(resp)) + resp)
                sys.stdout.buffer.flush()
            elif method in ("terminal.send", "terminal.get"):
                # Intentionally stall until client RPC timeout fires.
                pass
    sys.exit(0)

if args and args[0] == "send":
    send_marker.write_text("called")
    print("{{}}")
elif args and args[0] == "get":
    get_marker.write_text("called")
    print(json.dumps({{"address": args[1], "state": "live", "labels": {{}}}}))
else:
    print("{{}}")
"#,
            send_marker = send_fallback_marker.to_string_lossy(),
            get_marker = get_fallback_marker.to_string_lossy(),
        );
        std::fs::write(&fake_hc, script)?;
        let mut perms = std::fs::metadata(&fake_hc)?.permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&fake_hc, perms)?;

        let runner = ConnectedHerdrRunner::with_timeouts(
            fake_hc.to_string_lossy().into_owned(),
            "herdr-app",
            Duration::from_millis(200),
            Duration::from_millis(200),
        );

        // 1. terminal.send timeout MUST return Unavailable and NEVER invoke one-shot `hc send`.
        let send_res = runner.run_core(&["send".to_owned(), "t1".to_owned(), "wake".to_owned()]);
        assert!(
            matches!(send_res, Err(SessionHostError::Unavailable(_))),
            "expected Unavailable on timed-out terminal.send, got {send_res:?}"
        );
        assert!(
            !send_fallback_marker.exists(),
            "timed-out terminal.send must never fall back to one-shot hc send"
        );

        // 2. terminal.get timeout reconnects and falls back to one-shot `hc get` cleanly.
        let get_res = runner.run_core(&["get".to_owned(), "t1".to_owned(), "--json".to_owned()])?;
        assert!(
            get_res.contains("\"t1\""),
            "unexpected get output: {get_res}"
        );
        assert!(
            get_fallback_marker.exists(),
            "read-only get timeout should use one-shot fallback"
        );
        Ok(())
    }
}
