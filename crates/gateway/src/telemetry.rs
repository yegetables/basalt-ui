//! Gateway request telemetry, reproducible runtime snapshots, and JSON export.

use std::{
    collections::VecDeque,
    io::Write as _,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Maximum number of request records kept in memory for instant UI & export access.
const MAX_IN_MEMORY_RECORDS: usize = 5_000;

/// Named bearer API key entry used by the gateway to attribute per-key usage.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayKeyEntry {
    /// Human-readable label shown in the Monitor UI and export logs.
    pub name: String,
    /// Secret bearer token matched against `Authorization: Bearer <key>`.
    pub key: String,
}

/// Complete runtime configuration snapshot captured at the time a request was served,
/// allowing any exported request to be reproduced accurately later.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayRuntimeSnapshot {
    /// Gateway base endpoint (`http://<host>:<port>/v1`).
    pub gateway_endpoint: String,
    /// Upstream Basalt engine local port, if running.
    pub upstream_port: Option<u16>,
    /// Configured Basalt executable path.
    pub basalt_exe: String,
    /// Active `.basalt` model path, if selected.
    pub model_path: String,
    /// Effective CLI launch arguments used to start the engine.
    pub launch_args: String,
    /// Active launch preset name, if any.
    pub preset_name: Option<String>,
    /// Active Basalt JSON config file path, if any.
    pub config_path: Option<String>,
    /// Parsed contents of the active Basalt JSON config file, if any.
    pub config_json: Option<Value>,
}

/// Detailed telemetry record for a single request handled by the local gateway.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GatewayRequestRecord {
    /// Monotonically increasing sequence ID.
    pub id: u64,
    /// UTC wall-clock timestamp in milliseconds since Unix epoch.
    pub timestamp_unix_ms: u64,
    /// HTTP method (`GET`, `POST`).
    pub method: String,
    /// Request path (`/v1/chat/completions`, `/v1/models`, ...).
    pub path: String,
    /// HTTP response status code.
    pub status: u16,
    /// Whether the request asked for SSE streaming.
    pub stream: bool,
    /// Client IP address (`127.0.0.1`, `192.168.x.x`, etc.), when captured.
    #[serde(default)]
    pub remote_ip: Option<String>,
    /// Name of the API key that authenticated the request (`None` in open/no-key mode).
    pub api_key_name: Option<String>,
    /// Target model identifier, when present.
    pub model: Option<String>,
    /// Total end-to-end duration in milliseconds.
    pub duration_ms: u64,
    /// Time to first token / first SSE data chunk in milliseconds, when streaming.
    pub ttft_ms: Option<u64>,
    /// Prompt tokens reported by upstream.
    pub prompt_tokens: u64,
    /// Completion tokens reported by upstream (or estimated from streamed chunks).
    pub completion_tokens: u64,
    /// Cached prompt tokens reported by upstream.
    pub cached_tokens: u64,
    /// Effective prompt prefill speed in tokens per second, when available.
    #[serde(default)]
    pub prompt_tokens_per_sec: Option<f64>,
    /// Effective decode speed in tokens per second.
    pub tokens_per_sec: f64,
    /// Request parameters (`temperature`, `top_p`, `max_tokens`, `reasoning_effort`,
    /// `messages_count`, etc.) captured for reproducibility.
    pub request_params: Option<Value>,
    /// Error summary when `status >= 400` or upstream failed.
    pub error: Option<String>,
    /// Runtime & engine configuration snapshot active when this request ran.
    pub runtime_snapshot: Option<GatewayRuntimeSnapshot>,
}

/// Aggregate gateway usage summary displayed at the top of the Monitor tab.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct GatewaySummary {
    /// Total recorded requests.
    pub total_requests: u64,
    /// Requests with HTTP 2xx status.
    pub success_requests: u64,
    /// Requests with HTTP 4xx/5xx status.
    pub error_requests: u64,
    /// Cumulative prompt tokens across all recorded requests.
    pub total_prompt_tokens: u64,
    /// Cumulative completion tokens across all recorded requests.
    pub total_completion_tokens: u64,
    /// Cumulative cached prompt tokens across all recorded requests.
    pub total_cached_tokens: u64,
    /// Most recent non-zero prompt prefill speed (`tok/s`).
    pub last_prompt_tokens_per_sec: Option<f64>,
    /// Most recent non-zero decode speed (`tok/s`).
    pub last_tokens_per_sec: Option<f64>,
}

impl GatewaySummary {
    /// Overall prompt cache hit ratio in percent (`0.0..=100.0`), when prompt tokens > 0.
    #[must_use]
    pub fn cache_hit_pct(&self) -> Option<f64> {
        if self.total_prompt_tokens == 0 {
            return None;
        }
        Some((self.total_cached_tokens as f64 / self.total_prompt_tokens as f64 * 100.0).min(100.0))
    }
}

/// Full JSON export payload produced by the Monitor tab's export action.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GatewayExportReport {
    /// Export timestamp in milliseconds since Unix epoch.
    pub exported_at_unix_ms: u64,
    /// Runtime configuration snapshot at export time.
    pub current_runtime_snapshot: Option<GatewayRuntimeSnapshot>,
    /// Aggregate summary across all exported requests.
    pub summary: GatewaySummary,
    /// Full chronological list of recorded requests (oldest to newest).
    pub requests: Vec<GatewayRequestRecord>,
}

/// Live snapshot of an inference request currently being processed by the local gateway.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InFlightRequest {
    /// Monotonic request ID (reused when finalized into [`GatewayRequestRecord`]).
    pub id: u64,
    /// UTC wall-clock start timestamp in milliseconds since Unix epoch.
    pub started_unix_ms: u64,
    /// HTTP method (`POST`).
    pub method: String,
    /// Request path (`/v1/chat/completions`).
    pub path: String,
    /// Client IP address (`127.0.0.1`, `192.168.x.x`, etc.).
    pub remote_ip: Option<String>,
    /// Target model identifier.
    pub model: String,
    /// Whether the request is SSE streaming.
    pub stream: bool,
    /// Approximate generated token/chunk count observed so far.
    pub est_output_tokens: u64,
    /// First token chunk timestamp (ms since Unix epoch) once streaming begins.
    pub first_token_unix_ms: Option<u64>,
}

/// Thread-safe in-memory + optional JSONL-backed telemetry store.
#[derive(Debug, Default)]
pub(crate) struct TelemetryStore {
    next_id: AtomicU64,
    records: RwLock<VecDeque<GatewayRequestRecord>>,
    in_flight: RwLock<Vec<InFlightRequest>>,
    log_path: RwLock<Option<PathBuf>>,
}

impl TelemetryStore {
    /// Configures a JSONL file path for durable append-only logging and loads any
    /// prior records into memory.
    pub(crate) fn set_log_path(&self, path: PathBuf) {
        if let Ok(raw) = std::fs::read_to_string(&path) {
            let mut records = self.records.write();
            let mut max_id = self.next_id.load(Ordering::Relaxed);
            for line in raw.lines() {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Ok(rec) = serde_json::from_str::<GatewayRequestRecord>(trimmed) {
                    max_id = max_id.max(rec.id);
                    if records.len() >= MAX_IN_MEMORY_RECORDS {
                        records.pop_front();
                    }
                    records.push_back(rec);
                }
            }
            drop(records);
            self.next_id.store(max_id, Ordering::Relaxed);
        }
        *self.log_path.write() = Some(path);
    }

    /// Allocates the next monotonically increasing record ID.
    pub(crate) fn alloc_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Registers a newly arrived inference request so UI panels immediately show live activity.
    pub(crate) fn begin_in_flight(&self, req: InFlightRequest) {
        self.in_flight.write().push(req);
    }

    /// Updates live output chunk count & first-token timestamp for an active in-flight request.
    pub(crate) fn touch_in_flight(&self, id: u64, est_tokens: u64, has_first_token: bool) {
        let mut active = self.in_flight.write();
        if let Some(entry) = active.iter_mut().find(|r| r.id == id) {
            entry.est_output_tokens = est_tokens;
            if has_first_token && entry.first_token_unix_ms.is_none() {
                entry.first_token_unix_ms = Some(now_unix_ms());
            }
        }
    }

    /// Removes a completed or aborted request from the active in-flight list.
    pub(crate) fn end_in_flight(&self, id: u64) {
        self.in_flight.write().retain(|r| r.id != id);
    }

    /// Returns a snapshot of all currently active in-flight inference requests.
    pub(crate) fn snapshot_in_flight(&self) -> Vec<InFlightRequest> {
        self.in_flight.read().clone()
    }

    /// Returns `true` while at least one `/v1/chat/completions` request is still in flight.
    pub(crate) fn has_in_flight_chat_requests(&self) -> bool {
        self.in_flight
            .read()
            .iter()
            .any(|req| req.path == "/v1/chat/completions")
    }

    /// Stores a finalized request record in memory and appends it to the JSONL log if configured.
    pub(crate) fn push(&self, record: GatewayRequestRecord) {
        let log_path = self.log_path.read().clone();
        if let Some(path) = log_path {
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if let Ok(line) = serde_json::to_string(&record)
                && let Ok(mut file) = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&path)
            {
                let _ = writeln!(file, "{line}");
            }
        }
        let mut records = self.records.write();
        if records.len() >= MAX_IN_MEMORY_RECORDS {
            records.pop_front();
        }
        records.push_back(record);
    }

    /// Returns up to `limit` most recent records, newest first.
    pub(crate) fn recent(&self, limit: usize) -> Vec<GatewayRequestRecord> {
        let records = self.records.read();
        records.iter().rev().take(limit).cloned().collect()
    }

    /// Returns all records currently held in memory (oldest to newest).
    pub(crate) fn snapshot_all(&self) -> Vec<GatewayRequestRecord> {
        self.records.read().iter().cloned().collect()
    }

    /// Returns all records (reading full JSONL history if available, otherwise in-memory list).
    pub(crate) fn all(&self) -> Vec<GatewayRequestRecord> {
        let log_path = self.log_path.read().clone();
        if let Some(path) = log_path
            && let Ok(raw) = std::fs::read_to_string(&path)
        {
            let parsed: Vec<GatewayRequestRecord> = raw
                .lines()
                .filter_map(|line| serde_json::from_str::<GatewayRequestRecord>(line.trim()).ok())
                .collect();
            if !parsed.is_empty() {
                return parsed;
            }
        }
        self.records.read().iter().cloned().collect()
    }

    /// Clears in-memory records and truncates the JSONL log file when configured.
    pub(crate) fn clear(&self) {
        self.records.write().clear();
        let path = self.log_path.read().clone();
        if let Some(path) = path {
            let _ = std::fs::write(path, "");
        }
    }

    /// Computes aggregate statistics across in-memory records.
    pub(crate) fn summary(&self) -> GatewaySummary {
        let records = self.records.read();
        summarize_records(records.iter())
    }

    /// Builds a complete reproducible JSON export report across all stored records.
    pub(crate) fn build_export_report(
        &self,
        current_runtime_snapshot: Option<GatewayRuntimeSnapshot>,
    ) -> GatewayExportReport {
        let requests = self.all();
        let summary = summarize_records(requests.iter());
        GatewayExportReport {
            exported_at_unix_ms: now_unix_ms(),
            current_runtime_snapshot,
            summary,
            requests,
        }
    }
}

/// Computes a [`GatewaySummary`] over any iterator of records.
fn summarize_records<'a>(iter: impl Iterator<Item = &'a GatewayRequestRecord>) -> GatewaySummary {
    let mut summary = GatewaySummary::default();
    for rec in iter {
        summary.total_requests = summary.total_requests.saturating_add(1);
        if (200..300).contains(&rec.status) {
            summary.success_requests = summary.success_requests.saturating_add(1);
        } else {
            summary.error_requests = summary.error_requests.saturating_add(1);
        }
        summary.total_prompt_tokens = summary
            .total_prompt_tokens
            .saturating_add(rec.prompt_tokens);
        summary.total_completion_tokens = summary
            .total_completion_tokens
            .saturating_add(rec.completion_tokens);
        summary.total_cached_tokens = summary
            .total_cached_tokens
            .saturating_add(rec.cached_tokens);
        if let Some(pp) = rec.prompt_tokens_per_sec
            && pp > 0.0
        {
            summary.last_prompt_tokens_per_sec = Some(pp);
        }
        if rec.tokens_per_sec > 0.0 {
            summary.last_tokens_per_sec = Some(rec.tokens_per_sec);
        }
    }
    summary
}

/// Returns current UTC timestamp in milliseconds since Unix epoch.
#[must_use]
pub(crate) fn now_unix_ms() -> u64 {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    u64::try_from(ms).unwrap_or(u64::MAX)
}

/// Extracted metadata from a `/v1/chat/completions` JSON request body.
pub(crate) struct ParsedChatRequestMeta {
    pub(crate) model: Option<String>,
    pub(crate) stream: bool,
    pub(crate) request_params: Option<Value>,
}

/// Inspects a `/v1/chat/completions` request body without mutating the forwarded bytes.
///
/// Captures all sampling/control parameters plus `messages_count` and `has_images` while
/// omitting raw message bodies so exported logs stay concise and avoid multi-MB base64 blobs.
#[must_use]
pub(crate) fn parse_chat_request_meta(body: &[u8]) -> ParsedChatRequestMeta {
    let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(body) else {
        return ParsedChatRequestMeta {
            model: None,
            stream: false,
            request_params: None,
        };
    };
    let model = map
        .get("model")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let stream = map.get("stream").and_then(Value::as_bool).unwrap_or(false);

    let mut params = Map::new();
    for (k, v) in &map {
        if k == "messages" {
            if let Some(arr) = v.as_array() {
                params.insert("messages_count".to_owned(), Value::from(arr.len()));
                let has_images = arr.iter().any(|m| {
                    m.get("content")
                        .and_then(Value::as_array)
                        .is_some_and(|parts| {
                            parts
                                .iter()
                                .any(|p| p.get("type").and_then(Value::as_str) == Some("image_url"))
                        })
                });
                if has_images {
                    params.insert("has_images".to_owned(), Value::Bool(true));
                }
            }
            continue;
        }
        params.insert(k.clone(), v.clone());
    }

    ParsedChatRequestMeta {
        model,
        stream,
        request_params: Some(Value::Object(params)),
    }
}

/// Stateful observer attached to a proxied `/v1/chat/completions` byte stream.
///
/// Records TTFT on the first payload chunk, extracts final usage/timings from either SSE
/// `data:` frames or a non-streaming JSON body, and commits the finalized record on `Drop`.
pub(crate) struct ResponseTelemetryObserver {
    store: Arc<TelemetryStore>,
    id: u64,
    timestamp_unix_ms: u64,
    started: Instant,
    method: String,
    path: String,
    status: u16,
    stream: bool,
    remote_ip: Option<String>,
    api_key_name: Option<String>,
    model: Option<String>,
    completion_alias: Option<String>,
    host: Option<Arc<dyn crate::ModelHost>>,
    request_params: Option<Value>,
    runtime_snapshot: Option<GatewayRuntimeSnapshot>,
    ttft_ms: Option<u64>,
    prompt_tokens: u64,
    completion_tokens: u64,
    cached_tokens: u64,
    fallback_chunks: u64,
    server_tps: Option<f64>,
    server_prompt_tps: Option<f64>,
    error: Option<String>,
    sse_buffer: String,
    non_stream_buf: Vec<u8>,
    committed: bool,
}

impl ResponseTelemetryObserver {
    /// Creates a new observer for an in-flight proxied response.
    #[expect(
        clippy::too_many_arguments,
        reason = "constructs an in-flight telemetry observer from request metadata"
    )]
    pub(crate) fn new(
        store: Arc<TelemetryStore>,
        id: u64,
        method: String,
        path: String,
        status: u16,
        stream: bool,
        remote_ip: Option<String>,
        api_key_name: Option<String>,
        model: Option<String>,
        request_params: Option<Value>,
        runtime_snapshot: Option<GatewayRuntimeSnapshot>,
        started: Instant,
        host: Option<Arc<dyn crate::ModelHost>>,
    ) -> Self {
        Self {
            store,
            id,
            timestamp_unix_ms: now_unix_ms(),
            started,
            method,
            path,
            status,
            stream,
            remote_ip,
            api_key_name,
            completion_alias: model.clone(),
            model,
            host,
            request_params,
            runtime_snapshot,
            ttft_ms: None,
            prompt_tokens: 0,
            completion_tokens: 0,
            cached_tokens: 0,
            fallback_chunks: 0,
            server_tps: None,
            server_prompt_tps: None,
            error: None,
            sse_buffer: String::new(),
            non_stream_buf: Vec::new(),
            committed: false,
        }
    }

    /// Feeds a chunk of upstream response bytes into the observer.
    pub(crate) fn observe_chunk(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        if self.ttft_ms.is_none() {
            let ms = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX);
            self.ttft_ms = Some(ms);
        }
        if self.stream {
            self.sse_buffer.push_str(&String::from_utf8_lossy(bytes));
            while let Some(pos) = self.sse_buffer.find('\n') {
                let line: String = self.sse_buffer.drain(..=pos).collect();
                let trimmed = line.trim();
                if let Some(payload) = trimmed.strip_prefix("data:").map(str::trim_start)
                    && !payload.is_empty()
                    && payload != "[DONE]"
                {
                    self.observe_json_payload(payload);
                }
            }
        } else if self.non_stream_buf.len() < 256 * 1024 {
            let remaining = (256usize * 1024).saturating_sub(self.non_stream_buf.len());
            self.non_stream_buf
                .extend_from_slice(&bytes[..bytes.len().min(remaining)]);
        }
    }

    /// Records a stream transport error.
    pub(crate) fn observe_error(&mut self, message: String) {
        self.error = Some(message);
    }

    fn observe_json_payload(&mut self, payload: &str) {
        let Ok(parsed) = serde_json::from_str::<Value>(payload) else {
            return;
        };
        if let Some(m) = parsed.get("model").and_then(Value::as_str)
            && !m.is_empty()
        {
            self.model = Some(m.to_owned());
        }
        if let Some(delta) = parsed
            .get("choices")
            .and_then(|c| c.get(0))
            .and_then(|c| c.get("delta"))
        {
            let has_text = delta
                .get("content")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
                || delta
                    .get("reasoning_content")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty());
            if has_text {
                self.fallback_chunks = self.fallback_chunks.saturating_add(1);
                self.store
                    .touch_in_flight(self.id, self.fallback_chunks, true);
            }
        }
        if let Some(usage) = parsed.get("usage") {
            if let Some(v) = usage.get("prompt_tokens").and_then(Value::as_u64) {
                self.prompt_tokens = v;
            }
            if let Some(v) = usage.get("completion_tokens").and_then(Value::as_u64) {
                self.completion_tokens = v;
            }
            if let Some(v) = usage
                .get("prompt_tokens_details")
                .and_then(|d| d.get("cached_tokens"))
                .and_then(Value::as_u64)
                .or_else(|| usage.get("cached_tokens").and_then(Value::as_u64))
            {
                self.cached_tokens = v;
            }
        }
        if let Some(timings) = parsed.get("timings") {
            if let Some(tps) = timings.get("predicted_per_second").and_then(Value::as_f64)
                && tps.is_finite()
                && tps > 0.0
            {
                self.server_tps = Some(tps);
            }
            if let Some(pp) = timings.get("prompt_per_second").and_then(Value::as_f64)
                && pp.is_finite()
                && pp > 0.0
            {
                self.server_prompt_tps = Some(pp);
            }
        }
    }

    /// Commits the finalized record to [`TelemetryStore`] once.
    pub(crate) fn commit(&mut self) {
        if self.committed {
            return;
        }
        self.committed = true;
        self.store.end_in_flight(self.id);

        if !self.stream && !self.non_stream_buf.is_empty() {
            let body_str = String::from_utf8_lossy(&self.non_stream_buf).into_owned();
            self.observe_json_payload(&body_str);
            if self.status >= 400 && self.error.is_none() {
                self.error = Some(body_str.chars().take(240).collect());
            }
        } else if self.stream && !self.sse_buffer.trim().is_empty() {
            let tail = std::mem::take(&mut self.sse_buffer);
            if let Some(payload) = tail.trim().strip_prefix("data:").map(str::trim_start)
                && !payload.is_empty()
                && payload != "[DONE]"
            {
                self.observe_json_payload(payload);
            }
        }

        let is_chat = self.path == "/v1/chat/completions";
        let success = (200..300).contains(&self.status)
            && self.prompt_tokens > 0
            && self.completion_tokens > 0;
        let duration_ms = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let completion_tokens = if self.completion_tokens > 0 {
            self.completion_tokens
        } else {
            self.fallback_chunks
        };
        let tokens_per_sec = self.server_tps.unwrap_or_else(|| {
            if duration_ms == 0 || completion_tokens == 0 {
                0.0
            } else {
                completion_tokens as f64 / (duration_ms as f64 / 1000.0)
            }
        });

        let prompt_tokens_per_sec = self.server_prompt_tps.or_else(|| {
            let ttft = self.ttft_ms?;
            if self.prompt_tokens > 0 && ttft > 0 {
                Some(self.prompt_tokens as f64 / (ttft as f64 / 1000.0))
            } else {
                None
            }
        });

        self.store.push(GatewayRequestRecord {
            id: self.id,
            timestamp_unix_ms: self.timestamp_unix_ms,
            method: std::mem::take(&mut self.method),
            path: std::mem::take(&mut self.path),
            status: self.status,
            stream: self.stream,
            remote_ip: self.remote_ip.take(),
            api_key_name: self.api_key_name.take(),
            model: self.model.take(),
            duration_ms,
            ttft_ms: self.ttft_ms,
            prompt_tokens: self.prompt_tokens,
            completion_tokens,
            cached_tokens: self.cached_tokens,
            prompt_tokens_per_sec,
            tokens_per_sec,
            request_params: self.request_params.take(),
            error: self.error.take(),
            runtime_snapshot: self.runtime_snapshot.take(),
        });
        if is_chat && let Some(host) = self.host.take() {
            host.note_chat_completed(self.completion_alias.as_deref(), success, now_unix_ms());
        }
    }
}

impl Drop for ResponseTelemetryObserver {
    fn drop(&mut self) {
        self.commit();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_chat_request_meta_omitting_raw_messages() {
        let raw = br#"{
            "model": "qwen4-35b",
            "stream": true,
            "temperature": 0.6,
            "max_tokens": 1024,
            "messages": [
                {"role": "user", "content": [{"type": "text", "text": "hi"}, {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAA"}}]}
            ]
        }"#;
        let meta = parse_chat_request_meta(raw);
        assert_eq!(meta.model.as_deref(), Some("qwen4-35b"));
        assert!(meta.stream);
        let params = meta.request_params.expect("params object");
        assert_eq!(params["temperature"], 0.6);
        assert_eq!(params["max_tokens"], 1024);
        assert_eq!(params["messages_count"], 1);
        assert_eq!(params["has_images"], true);
        assert!(params.get("messages").is_none());
    }

    #[test]
    fn telemetry_store_summarizes_and_exports_with_runtime_snapshot() {
        let store = Arc::new(TelemetryStore::default());
        let snapshot = GatewayRuntimeSnapshot {
            gateway_endpoint: "http://127.0.0.1:15554/v1".to_owned(),
            upstream_port: Some(15555),
            basalt_exe: "basalt.exe".to_owned(),
            model_path: "model.basalt".to_owned(),
            launch_args: "serve --config cfg.json".to_owned(),
            preset_name: Some("default".to_owned()),
            config_path: Some("cfg.json".to_owned()),
            config_json: Some(serde_json::json!({"version": 2})),
        };
        let in_flight_id = store.alloc_id();
        store.begin_in_flight(InFlightRequest {
            id: in_flight_id,
            started_unix_ms: now_unix_ms(),
            method: "POST".to_owned(),
            path: "/v1/chat/completions".to_owned(),
            remote_ip: Some("192.168.1.50".to_owned()),
            model: "qwen4".to_owned(),
            stream: true,
            est_output_tokens: 0,
            first_token_unix_ms: None,
        });
        assert_eq!(store.snapshot_in_flight().len(), 1);
        let mut obs = ResponseTelemetryObserver::new(
            Arc::clone(&store),
            in_flight_id,
            "POST".to_owned(),
            "/v1/chat/completions".to_owned(),
            200,
            true,
            Some("192.168.1.50".to_owned()),
            Some("MyKey".to_owned()),
            Some("qwen4".to_owned()),
            Some(serde_json::json!({"temperature": 0.7})),
            Some(snapshot.clone()),
            Instant::now(),
            None,
        );
        obs.observe_chunk(
            b"data: {\"model\":\"qwen4\",\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\
              data: {\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":20,\"prompt_tokens_details\":{\"cached_tokens\":80}},\"timings\":{\"predicted_per_second\":85.5}}\n\
              data: [DONE]\n",
        );
        drop(obs);
        assert!(store.snapshot_in_flight().is_empty());

        let recent = store.recent(50);
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].api_key_name.as_deref(), Some("MyKey"));
        assert_eq!(recent[0].prompt_tokens, 100);
        assert_eq!(recent[0].completion_tokens, 20);
        assert_eq!(recent[0].cached_tokens, 80);
        assert!((recent[0].tokens_per_sec - 85.5).abs() < 0.01);
        assert_eq!(recent[0].runtime_snapshot, Some(snapshot.clone()));

        let report = store.build_export_report(Some(snapshot));
        assert_eq!(report.summary.total_requests, 1);
        assert_eq!(report.summary.success_requests, 1);
        assert!((report.summary.cache_hit_pct().unwrap_or(0.0) - 80.0).abs() < 0.01);
        assert_eq!(report.requests.len(), 1);
    }

    #[test]
    fn has_in_flight_chat_requests_tracks_chat_path_only() {
        let store = TelemetryStore::default();
        assert!(!store.has_in_flight_chat_requests());

        let chat_id = store.alloc_id();
        store.begin_in_flight(InFlightRequest {
            id: chat_id,
            started_unix_ms: now_unix_ms(),
            method: "POST".to_owned(),
            path: "/v1/chat/completions".to_owned(),
            remote_ip: None,
            model: "qwen4".to_owned(),
            stream: true,
            est_output_tokens: 0,
            first_token_unix_ms: None,
        });
        assert!(store.has_in_flight_chat_requests());

        // A non-chat route in flight neither lights up nor clears the chat indicator.
        let models_id = store.alloc_id();
        store.begin_in_flight(InFlightRequest {
            id: models_id,
            started_unix_ms: now_unix_ms(),
            method: "GET".to_owned(),
            path: "/v1/models".to_owned(),
            remote_ip: None,
            model: String::new(),
            stream: false,
            est_output_tokens: 0,
            first_token_unix_ms: None,
        });
        store.end_in_flight(chat_id);
        assert!(!store.has_in_flight_chat_requests());
        assert_eq!(store.snapshot_in_flight().len(), 1);

        store.end_in_flight(models_id);
        assert!(store.snapshot_in_flight().is_empty());
    }
}
