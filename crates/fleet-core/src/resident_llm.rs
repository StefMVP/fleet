use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::ResidentLlmConfig;

const DEFAULT_CLUSTER_STATE_REL: &str = "Work/local-ai/state/cluster.json";
const SMALL_FILE_THRESHOLD_BYTES: u64 = 256 * 1024;
const TAIL_CHUNK_BYTES: usize = 256 * 1024;
const MAX_TAIL_SCAN_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResidentLlmSource {
    ResidentLlm,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResidentLlmEndpoint {
    pub endpoint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub source: ResidentLlmSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
}

/// Resolves the local cluster state path from env (`FLEET_LOCAL_LLM_STATE_PATH`),
/// `fleet.toml` (`[resident_llm] state_path`), or the default `~/Work/local-ai/state/cluster.json`.
pub fn resolve_state_path(cfg: &ResidentLlmConfig) -> PathBuf {
    if let Ok(env_path) = std::env::var("FLEET_LOCAL_LLM_STATE_PATH") {
        let trimmed = env_path.trim();
        if !trimmed.is_empty() {
            return expand_tilde(trimmed);
        }
    }
    if let Some(configured) = cfg.state_path.as_deref().map(str::trim)
        && !configured.is_empty()
    {
        return expand_tilde(configured);
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_owned());
    PathBuf::from(home).join(DEFAULT_CLUSTER_STATE_REL)
}

/// Resolves the optional local profiles directory for active profile metadata lookup.
pub fn resolve_profiles_dir(cfg: &ResidentLlmConfig, state_path: &Path) -> Option<PathBuf> {
    if let Ok(env_dir) = std::env::var("FLEET_LOCAL_LLM_PROFILES_DIR") {
        let trimmed = env_dir.trim();
        if !trimmed.is_empty() {
            return Some(expand_tilde(trimmed));
        }
    }
    if let Some(configured) = cfg.profiles_dir.as_deref().map(str::trim)
        && !configured.is_empty()
    {
        return Some(expand_tilde(configured));
    }
    state_path
        .parent()
        .and_then(Path::parent)
        .map(|root| root.join("profiles"))
}

/// Zero-delay local disk probe for an active resident LLM endpoint.
///
/// Strictly reads local files on disk only — zero SSH probes, zero network calls,
/// zero `spark switch` calls, and zero hardcoded model names or model-name regexes.
/// Fails open silently to `None` when the state file is missing, unreadable, corrupt,
/// or running a non-LLM profile.
pub fn detect_resident_llm(cfg: &ResidentLlmConfig) -> Option<ResidentLlmEndpoint> {
    if !cfg.enabled {
        return None;
    }
    let state_path = resolve_state_path(cfg);
    let profiles_dir = resolve_profiles_dir(cfg, &state_path);
    detect_resident_llm_from_paths(&state_path, profiles_dir.as_deref())
}

/// Pure path-based entrypoint for tests and deterministic callers.
pub fn detect_resident_llm_from_paths(
    state_path: &Path,
    profiles_dir: Option<&Path>,
) -> Option<ResidentLlmEndpoint> {
    let meta = std::fs::metadata(state_path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let file_len = meta.len();

    if file_len <= SMALL_FILE_THRESHOLD_BYTES {
        let raw = std::fs::read(state_path).ok()?;
        let val: Value = serde_json::from_slice(&raw).ok()?;
        if let Some(found) = extract_llm_from_json_value(&val) {
            return Some(found);
        }
        let profile = val
            .get("profile")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let (Some(profile_name), Some(pdir)) = (profile, profiles_dir) {
            return detect_llm_from_profile_yaml(pdir, profile_name);
        }
        return None;
    }

    // Large state file fast-path (e.g. 22MB cluster.json with historical imports):
    // scan backward from EOF in bounded chunks for the top-level `"profile"` key
    // without allocating or parsing the full JSON document.
    let profile_name = extract_top_level_profile_fast(state_path, file_len)?;
    let pdir = profiles_dir?;
    detect_llm_from_profile_yaml(pdir, &profile_name)
}

fn extract_top_level_profile_fast(path: &Path, file_len: u64) -> Option<String> {
    const NEEDLE: &[u8] = b"\n  \"profile\":";
    const OVERLAP: usize = 64;

    let mut file = File::open(path).ok()?;
    let mut end = file_len;
    let mut scanned = 0_u64;
    let mut buf = vec![0_u8; TAIL_CHUNK_BYTES + OVERLAP];

    while end > 0 && scanned < MAX_TAIL_SCAN_BYTES {
        let read_len = usize::try_from(end.min(TAIL_CHUNK_BYTES as u64)).ok()?;
        let start = end - read_len as u64;
        let window_len =
            usize::try_from((file_len - start).min((read_len + OVERLAP) as u64)).ok()?;

        file.seek(SeekFrom::Start(start)).ok()?;
        let slice = &mut buf[..window_len];
        file.read_exact(slice).ok()?;

        if let Some(pos) = rfind_subslice(slice, NEEDLE) {
            let after = &slice[pos + NEEDLE.len()..];
            if let Some(profile) = parse_json_string_after_colon(after) {
                return Some(profile);
            }
        }

        end = start;
        scanned = scanned.saturating_add(read_len as u64);
    }
    None
}

fn rfind_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    let nlen = needle.len();
    if nlen == 0 || nlen > haystack.len() {
        return None;
    }
    // Reverse Boyer-Moore-Horspool skip table keyed by the first byte of the window.
    let mut skip = [nlen; 256];
    for (idx, &b) in needle.iter().enumerate().skip(1) {
        skip[usize::from(b)] = idx;
    }
    let mut pos = haystack.len() - nlen;
    loop {
        if haystack[pos] == needle[0] && &haystack[pos..pos + nlen] == needle {
            return Some(pos);
        }
        let step = skip[usize::from(haystack[pos])];
        if pos < step {
            return None;
        }
        pos -= step;
    }
}

fn parse_json_string_after_colon(bytes: &[u8]) -> Option<String> {
    let mut idx = 0;
    while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
        idx += 1;
    }
    if idx >= bytes.len() || bytes[idx] != b'"' {
        return None;
    }
    idx += 1;
    let start = idx;
    while idx < bytes.len() && bytes[idx] != b'"' {
        if bytes[idx] == b'\\' {
            return None;
        }
        idx += 1;
    }
    if idx >= bytes.len() {
        return None;
    }
    let val = std::str::from_utf8(&bytes[start..idx]).ok()?.trim();
    (!val.is_empty()).then(|| val.to_owned())
}

fn extract_llm_from_json_value(val: &Value) -> Option<ResidentLlmEndpoint> {
    let profile = val
        .get("profile")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    // 1. Direct top-level capability/type object
    if let Some(found) = extract_llm_from_object(val, profile.as_deref()) {
        return Some(found);
    }

    // 2. Named collections (`services`, `endpoints`, `instances`, `active_services`)
    for key in ["services", "endpoints", "instances", "active_services"] {
        if let Some(container) = val.get(key) {
            match container {
                Value::Array(items) => {
                    for item in items {
                        if let Some(found) = extract_llm_from_object(item, profile.as_deref()) {
                            return Some(found);
                        }
                    }
                }
                Value::Object(map) => {
                    for item in map.values() {
                        if let Some(found) = extract_llm_from_object(item, profile.as_deref()) {
                            return Some(found);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    // 3. Generic `settings.dash.<node>` with `llmMonitoring: true` and active `llmPorts`
    if let Some(dash) = val
        .get("settings")
        .and_then(|s| s.get("dash"))
        .and_then(Value::as_object)
    {
        for (node, info) in dash {
            if let Some(found) = extract_from_dash_node(node, info, profile.as_deref()) {
                return Some(found);
            }
        }
    }

    None
}

fn extract_llm_from_object(obj: &Value, profile: Option<&str>) -> Option<ResidentLlmEndpoint> {
    let map = obj.as_object()?;
    if !is_active_status(map.get("status").and_then(Value::as_str)) {
        return None;
    }

    let is_llm = is_llm_tag(map.get("type").and_then(Value::as_str))
        || is_llm_tag(map.get("role").and_then(Value::as_str))
        || is_llm_tag(map.get("kind").and_then(Value::as_str))
        || has_llm_capability(map.get("capabilities"));

    if is_llm {
        let endpoint = extract_endpoint_str(map)?;
        let model = map
            .get("model")
            .or_else(|| map.get("served_model"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        return Some(ResidentLlmEndpoint {
            endpoint,
            model,
            source: ResidentLlmSource::ResidentLlm,
            profile: profile.map(ToOwned::to_owned),
        });
    }

    extract_from_dash_node("localhost", obj, profile)
}

fn extract_from_dash_node(
    default_host: &str,
    info: &Value,
    profile: Option<&str>,
) -> Option<ResidentLlmEndpoint> {
    let map = info.as_object()?;
    let monitoring = map
        .get("llmMonitoring")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !monitoring {
        return None;
    }
    let port = map
        .get("llmPorts")
        .and_then(Value::as_array)
        .and_then(|arr| arr.iter().find_map(Value::as_u64))?;
    if port == 0 || port > u64::from(u16::MAX) {
        return None;
    }
    let endpoint = extract_endpoint_str(map).unwrap_or_else(|| {
        let host = map
            .get("host")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(default_host);
        format!("http://{host}:{port}/v1")
    });
    Some(ResidentLlmEndpoint {
        endpoint,
        model: map
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned),
        source: ResidentLlmSource::ResidentLlm,
        profile: profile.map(ToOwned::to_owned),
    })
}

fn is_active_status(status: Option<&str>) -> bool {
    let Some(s) = status.map(str::trim) else {
        return true;
    };
    !matches!(
        s.to_ascii_lowercase().as_str(),
        "stopped" | "failed" | "inactive" | "disabled" | "off" | "cancelled" | "unverified"
    )
}

fn is_llm_tag(raw: Option<&str>) -> bool {
    raw.map(str::trim)
        .is_some_and(|s| s.eq_ignore_ascii_case("llm"))
}

fn has_llm_capability(val: Option<&Value>) -> bool {
    val.and_then(Value::as_array).is_some_and(|arr| {
        arr.iter()
            .filter_map(Value::as_str)
            .any(|cap| cap.trim().eq_ignore_ascii_case("llm"))
    })
}

fn extract_endpoint_str(map: &serde_json::Map<String, Value>) -> Option<String> {
    for key in ["endpoint", "base_url", "baseURL", "url"] {
        if let Some(raw) = map.get(key).and_then(Value::as_str) {
            let trimmed = raw.trim();
            if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

fn detect_llm_from_profile_yaml(
    profiles_dir: &Path,
    profile_name: &str,
) -> Option<ResidentLlmEndpoint> {
    if profile_name.contains('/') || profile_name.contains('\\') || profile_name.contains("..") {
        return None;
    }
    let yaml_path = profiles_dir.join(format!("{profile_name}.yaml"));
    let raw = std::fs::read_to_string(&yaml_path)
        .or_else(|_| std::fs::read_to_string(profiles_dir.join(format!("{profile_name}.yml"))))
        .ok()?;
    parse_llm_profile_yaml(&raw, profile_name)
}

fn parse_llm_profile_yaml(raw: &str, profile_name: &str) -> Option<ResidentLlmEndpoint> {
    let mut has_llm_marker = false;
    let mut llm_monitoring = false;
    let mut llm_port: Option<u16> = None;
    let mut endpoint: Option<String> = None;
    let mut model: Option<String> = None;
    let mut in_capabilities = false;
    let mut in_llm_ports = false;

    for line in raw.lines() {
        let stripped = strip_yaml_comment(line).trim();
        if stripped.is_empty() {
            continue;
        }
        if in_capabilities {
            if let Some(item) = stripped.strip_prefix('-') {
                let cap = unquote_yaml_scalar(item.trim());
                if cap.eq_ignore_ascii_case("llm") {
                    has_llm_marker = true;
                }
                continue;
            }
            in_capabilities = false;
        }
        if in_llm_ports {
            if let Some(item) = stripped.strip_prefix('-') {
                if llm_port.is_none()
                    && let Ok(p) = unquote_yaml_scalar(item.trim()).parse::<u16>()
                    && p > 0
                {
                    llm_port = Some(p);
                }
                continue;
            }
            in_llm_ports = false;
        }

        let clean = stripped.strip_prefix("- ").unwrap_or(stripped);
        let Some((key_raw, val_raw)) = clean.split_once(':') else {
            continue;
        };
        let key = key_raw.trim();
        let val = val_raw.trim();

        match key {
            "type" | "role" | "kind" => {
                if unquote_yaml_scalar(val).eq_ignore_ascii_case("llm") {
                    has_llm_marker = true;
                }
            }
            "capabilities" => {
                if val.is_empty() {
                    in_capabilities = true;
                } else if parse_inline_yaml_list(val)
                    .iter()
                    .any(|cap| cap.eq_ignore_ascii_case("llm"))
                {
                    has_llm_marker = true;
                }
            }
            "llmMonitoring" | "llm_monitoring" => {
                if unquote_yaml_scalar(val).eq_ignore_ascii_case("true") {
                    llm_monitoring = true;
                }
            }
            "llmPorts" | "llm_ports" => {
                if val.is_empty() {
                    in_llm_ports = true;
                } else if llm_port.is_none() {
                    llm_port = parse_inline_yaml_list(val)
                        .into_iter()
                        .find_map(|item| item.parse::<u16>().ok().filter(|&p| p > 0));
                }
            }
            "endpoint" | "baseURL" | "base_url" => {
                let candidate = unquote_yaml_scalar(val);
                if endpoint.is_none()
                    && (candidate.starts_with("http://") || candidate.starts_with("https://"))
                {
                    endpoint = Some(candidate);
                }
            }
            "model" | "served_model" => {
                let candidate = unquote_yaml_scalar(val);
                if model.is_none() && !candidate.is_empty() && candidate != "null" {
                    model = Some(candidate);
                }
            }
            _ => {}
        }
    }

    let llm_active = has_llm_marker || (llm_monitoring && llm_port.is_some());
    if !llm_active {
        return None;
    }

    let resolved_endpoint =
        endpoint.or_else(|| llm_port.map(|p| format!("http://127.0.0.1:{p}/v1")))?;
    Some(ResidentLlmEndpoint {
        endpoint: resolved_endpoint,
        model,
        source: ResidentLlmSource::ResidentLlm,
        profile: Some(profile_name.to_owned()),
    })
}

fn strip_yaml_comment(line: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    for (idx, ch) in line.char_indices() {
        match ch {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            '#' if !in_single && !in_double => return &line[..idx],
            _ => {}
        }
    }
    line
}

fn unquote_yaml_scalar(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
    {
        return trimmed[1..trimmed.len() - 1].trim().to_owned();
    }
    trimmed.to_owned()
}

fn parse_inline_yaml_list(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    let inner = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    inner
        .split(',')
        .map(unquote_yaml_scalar)
        .filter(|s| !s.is_empty())
        .collect()
}

fn expand_tilde(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/") {
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_owned());
        return PathBuf::from(home).join(rest);
    }
    if raw == "~" {
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_owned());
        return PathBuf::from(home);
    }
    PathBuf::from(raw)
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    #[test]
    fn missing_or_corrupt_state_file_fails_open_to_none() -> Result<(), Box<dyn std::error::Error>>
    {
        let dir = tempfile::tempdir()?;
        let missing = dir.path().join("does-not-exist.json");
        assert!(detect_resident_llm_from_paths(&missing, None).is_none());

        let corrupt = dir.path().join("corrupt.json");
        std::fs::write(&corrupt, b"{not valid json!!!")?;
        assert!(detect_resident_llm_from_paths(&corrupt, None).is_none());
        Ok(())
    }

    #[test]
    fn generic_type_llm_fixture_returns_endpoint_for_arbitrary_model_name()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let state = dir.path().join("cluster.json");
        std::fs::write(
            &state,
            r#"{
                "profile": "custom-profile",
                "services": [
                    {
                        "type": "llm",
                        "endpoint": "http://10.0.0.7:8888/v1",
                        "model": "arbitrary-unseen-model-xyz-999",
                        "status": "running"
                    }
                ]
            }"#,
        )?;

        let found = detect_resident_llm_from_paths(&state, None)
            .ok_or("expected generic type=llm fixture to resolve")?;
        assert_eq!(found.endpoint, "http://10.0.0.7:8888/v1");
        assert_eq!(
            found.model.as_deref(),
            Some("arbitrary-unseen-model-xyz-999")
        );
        assert_eq!(found.source, ResidentLlmSource::ResidentLlm);
        assert_eq!(found.profile.as_deref(), Some("custom-profile"));
        Ok(())
    }

    #[test]
    fn profile_yaml_capabilities_and_llm_monitoring_detect_generically()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let profiles = dir.path().join("profiles");
        std::fs::create_dir_all(&profiles)?;
        let state = dir.path().join("cluster.json");

        // Profile with capabilities: [llm]
        std::fs::write(&state, r#"{"profile": "generic-cap-profile"}"#)?;
        std::fs::write(
            profiles.join("generic-cap-profile.yaml"),
            "name: generic-cap-profile\nswitch:\n  capabilities: [text, llm]\n  endpoint: http://10.0.0.7:8041/v1\n  model: totally-new-model-v9\n",
        )?;
        let found = detect_resident_llm_from_paths(&state, Some(&profiles))
            .ok_or("expected capabilities=[llm] profile to resolve")?;
        assert_eq!(found.endpoint, "http://10.0.0.7:8041/v1");
        assert_eq!(found.model.as_deref(), Some("totally-new-model-v9"));

        // Non-LLM profile (studio-4 / twin-lab) returns None
        std::fs::write(&state, r#"{"profile": "twin-lab"}"#)?;
        std::fs::write(
            profiles.join("twin-lab.yaml"),
            "name: twin-lab\nswitch:\n  capabilities: [vision, harvest]\n  instances: []\n",
        )?;
        assert!(detect_resident_llm_from_paths(&state, Some(&profiles)).is_none());

        // Dash llmMonitoring + llmPorts fixture
        std::fs::write(
            &state,
            r#"{
                "profile": "dash-llm",
                "settings": {
                    "dash": {
                        "spark1": {
                            "host": "10.0.0.7",
                            "llmMonitoring": true,
                            "llmPorts": [8020]
                        }
                    }
                }
            }"#,
        )?;
        let dash_found = detect_resident_llm_from_paths(&state, Some(&profiles))
            .ok_or("expected llmMonitoring+llmPorts to resolve")?;
        assert_eq!(dash_found.endpoint, "http://10.0.0.7:8020/v1");
        Ok(())
    }

    #[test]
    fn large_twin_lab_cluster_json_returns_none_fast() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let profiles = dir.path().join("profiles");
        std::fs::create_dir_all(&profiles)?;
        std::fs::write(
            profiles.join("twin-lab.yaml"),
            "name: twin-lab\nswitch:\n  instances: []\n",
        )?;

        // Synthetic 4MB cluster.json mimicking live twin-lab layout
        let state = dir.path().join("cluster.json");
        let mut big = String::with_capacity(4_200_000);
        big.push_str("{\n  \"imports\": {\n    \"blob\": \"");
        for _ in 0..40_000 {
            big.push_str("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef");
        }
        big.push_str("\"\n  },\n  \"profile\": \"twin-lab\",\n  \"revision\": 65016\n}\n");
        std::fs::write(&state, big)?;

        let started = Instant::now();
        let found = detect_resident_llm_from_paths(&state, Some(&profiles));
        let elapsed = started.elapsed();
        assert!(found.is_none());
        assert!(
            elapsed.as_millis() < 50,
            "expected fast tail scan, took {elapsed:?}"
        );
        Ok(())
    }

    #[test]
    fn live_cluster_json_returns_none_under_1ms_in_release() {
        let Ok(home) = std::env::var("HOME") else {
            return;
        };
        let state = PathBuf::from(&home).join("Work/local-ai/state/cluster.json");
        let profiles = PathBuf::from(&home).join("Work/local-ai/profiles");
        if !state.is_file() || !profiles.is_dir() {
            return;
        }
        // Warm page cache once, then measure 50 iterations.
        let _ = detect_resident_llm_from_paths(&state, Some(&profiles));
        let started = Instant::now();
        let mut found = None;
        for _ in 0..50 {
            found = detect_resident_llm_from_paths(&state, Some(&profiles));
        }
        let avg_us = started.elapsed().as_micros() / 50;
        assert!(found.is_none());
        #[cfg(not(debug_assertions))]
        assert!(
            avg_us < 1_000,
            "expected <1000us per live cluster.json probe, got {avg_us}us"
        );
        #[cfg(debug_assertions)]
        assert!(
            avg_us < 50_000,
            "expected <50ms in debug mode, got {avg_us}us"
        );
    }
}
