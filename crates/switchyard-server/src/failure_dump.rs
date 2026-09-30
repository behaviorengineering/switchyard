// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! TraceID-keyed JSON failure dumps for operator and agent troubleshooting.

use std::env;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use parking_lot::Mutex;
use serde::Serialize;
use switchyard_llm_client::attempt_log::UpstreamAttemptRecord;

const DEFAULT_DUMP_DIR: &str = "logs/inference-failures";
const DEFAULT_MAX_FILES: usize = 20;
const DEFAULT_MAX_AGE_HOURS: u64 = 48;

#[derive(Clone)]
pub struct FailureDumpConfig {
    pub dir: PathBuf,
    pub max_files: usize,
    pub max_age_hours: u64,
}

impl FailureDumpConfig {
    pub fn from_env() -> Self {
        let dir = env::var("SWITCHYARD_FAILURE_DUMP_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from(DEFAULT_DUMP_DIR));
        let max_files = env::var("SWITCHYARD_FAILURE_DUMP_MAX_FILES")
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|n| *n > 0)
            .unwrap_or(DEFAULT_MAX_FILES);
        let max_age_hours = env::var("SWITCHYARD_FAILURE_DUMP_MAX_AGE_HOURS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(DEFAULT_MAX_AGE_HOURS);
        Self {
            dir,
            max_files,
            max_age_hours,
        }
    }
}

static STORE: OnceLock<Mutex<FailureDumpConfig>> = OnceLock::new();

fn store() -> &'static Mutex<FailureDumpConfig> {
    STORE.get_or_init(|| Mutex::new(FailureDumpConfig::from_env()))
}

/// Overrides the dump directory (integration tests and local debugging).
pub fn configure_failure_dump_dir(dir: PathBuf) {
    let cfg = FailureDumpConfig {
        dir,
        max_files: DEFAULT_MAX_FILES,
        max_age_hours: DEFAULT_MAX_AGE_HOURS,
    };
    if let Some(lock) = STORE.get() {
        *lock.lock() = cfg;
    } else {
        STORE.get_or_init(|| Mutex::new(cfg));
    }
}

#[derive(Serialize)]
pub struct FailureDumpDocument {
    pub trace_id: String,
    pub dumped_at: String,
    pub reason: String,
    pub route_model: String,
    pub attempt_count: usize,
    pub attempts: Vec<UpstreamAttemptRecord>,
}

pub fn write_upstream_exhausted(
    trace_id: &str,
    route_model: &str,
    attempts: Vec<UpstreamAttemptRecord>,
) {
    let cfg = store().lock().clone();
    if trace_id.is_empty() {
        return;
    }
    let doc = FailureDumpDocument {
        trace_id: trace_id.to_string(),
        dumped_at: rfc3339_now(),
        reason: "upstream_exhausted".to_string(),
        route_model: route_model.to_string(),
        attempt_count: attempts.len(),
        attempts,
    };
    if let Err(error) = write_document(&cfg, &doc) {
        tracing::warn!(%error, trace_id, "failure dump write failed");
    }
}

fn write_document(cfg: &FailureDumpConfig, doc: &FailureDumpDocument) -> io::Result<()> {
    fs::create_dir_all(&cfg.dir)?;
    let path = cfg.dir.join(format!("{}.json", doc.trace_id));
    let tmp = path.with_extension("json.tmp");
    let body = serde_json::to_vec_pretty(doc)?;
    fs::write(&tmp, body)?;
    fs::rename(tmp, path)?;
    prune(&cfg)?;
    Ok(())
}

fn prune(cfg: &FailureDumpConfig) -> io::Result<()> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(&cfg.dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let modified = entry.metadata()?.modified()?;
        entries.push((path, modified));
    }
    let max_age = std::time::Duration::from_secs(cfg.max_age_hours * 3600);
    let now = SystemTime::now();
    entries.retain(|(path, modified)| {
        if now.duration_since(*modified).unwrap_or_default() > max_age {
            let _ = fs::remove_file(path);
            return false;
        }
        true
    });
    if entries.len() <= cfg.max_files {
        return Ok(());
    }
    entries.sort_by_key(|(_, modified)| *modified);
    let remove = entries.len() - cfg.max_files;
    for (path, _) in entries.into_iter().take(remove) {
        let _ = fs::remove_file(path);
    }
    Ok(())
}

fn rfc3339_now() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // Seconds resolution is enough for dump ordering; agents care about attempts.
    format!("{secs}")
}

pub fn read_dump(trace_id: &str) -> io::Result<Vec<u8>> {
    let cfg = store().lock().clone();
    if cfg.dir.as_os_str().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "failure dumps disabled",
        ));
    }
    let path = cfg.dir.join(format!("{}.json", trace_id));
    fs::read(path)
}

pub fn validate_trace_id(raw: &str) -> Option<String> {
    let id = raw.trim().to_ascii_lowercase();
    if id.len() != 32 {
        return None;
    }
    if !id.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    Some(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_trace_id_hex() {
        assert!(validate_trace_id("2efd44e46ff342b49d070a2a3ba933e5").is_some());
        assert!(validate_trace_id("not-hex").is_none());
    }

    #[test]
    fn write_document_persists_trace_json() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = FailureDumpConfig {
            dir: dir.path().to_path_buf(),
            max_files: DEFAULT_MAX_FILES,
            max_age_hours: DEFAULT_MAX_AGE_HOURS,
        };
        let trace_id = "2efd44e46ff342b49d070a2a3ba933e5";
        let doc = FailureDumpDocument {
            trace_id: trace_id.to_string(),
            dumped_at: "0".to_string(),
            reason: "upstream_exhausted".to_string(),
            route_model: "router/test".to_string(),
            attempt_count: 1,
            attempts: vec![UpstreamAttemptRecord {
                attempt: 1,
                http_status: Some(429),
                will_retry: true,
                retry_delay_ms: 250,
                model: "cf_local/@cf/test".to_string(),
            }],
        };
        write_document(&cfg, &doc).expect("write");
        let body = fs::read(cfg.dir.join(format!("{trace_id}.json"))).expect("read");
        let parsed: serde_json::Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(parsed["reason"], "upstream_exhausted");
        assert_eq!(parsed["attempts"][0]["http_status"], 429);
    }
}

pub async fn get_failure_dump(trace_id: String) -> Response {
    let Some(trace_id) = validate_trace_id(&trace_id) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": "invalid trace_id"})),
        )
            .into_response();
    };
    match read_dump(&trace_id) {
        Ok(body) => (
            StatusCode::OK,
            [(axum::http::header::CONTENT_TYPE, "application/json")],
            body,
        )
            .into_response(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "not found"})),
        )
            .into_response(),
        Err(error) if error.kind() == io::ErrorKind::Unsupported => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({"error": "failure dumps disabled"})),
        )
            .into_response(),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({"error": error.to_string()})),
        )
            .into_response(),
    }
}
