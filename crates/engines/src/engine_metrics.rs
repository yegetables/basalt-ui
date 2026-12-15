//! Client and tolerant parsers for the Basalt engine's internal observability endpoints.
//!
//! Basalt 0.8.0+ exposes Prometheus text metrics on `GET /metrics`, a JSON status document on
//! `GET /v1/status`, and `POST /v1/cache/clear` to empty the conversation cache of loaded
//! models. Older engines answer 404 on these routes; callers treat that as an unsupported
//! capability rather than a fatal error.

use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::Value;
use thiserror::Error;

/// Timeout for scraping the engine metrics endpoint.
const METRICS_TIMEOUT: Duration = Duration::from_secs(3);
/// Timeout for the optional status document used to fill missing slot/capacity figures.
const STATUS_TIMEOUT: Duration = Duration::from_secs(2);
/// Timeout for clearing the conversation cache, which may wait for an in-flight request.
const CACHE_CLEAR_TIMEOUT: Duration = Duration::from_secs(60);

const M_QUEUE_TIME: &str = "basalt_request_queue_time_seconds";
const M_KV_REFUSED: &str = "basalt_kv_refused_total";
const M_PREEMPTIONS_TOTAL: &str = "basalt_preemptions_total";
const M_PREEMPTION_SECONDS_TOTAL: &str = "basalt_preemption_seconds_total";
const M_REQUESTS_PREEMPTED: &str = "basalt_requests_preempted";
const M_KV_USED: &str = "basalt_kv_cache_used_tokens";
const M_KV_CAPACITY: &str = "basalt_kv_cache_capacity_tokens";
const M_KV_USED_PEAK: &str = "basalt_kv_cache_used_tokens_peak";
const M_REQUEST_SLOTS: &str = "basalt_request_slots";
const M_REQUESTS_RUNNING: &str = "basalt_requests_running";
const M_REQUESTS_WAITING: &str = "basalt_requests_waiting";
const M_REQUESTS_RUNNING_PEAK: &str = "basalt_requests_running_peak";
const M_REQUESTS_WAITING_PEAK: &str = "basalt_requests_waiting_peak";

/// Errors returned while scraping engine metrics.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum EngineMetricsError {
    /// The endpoint is absent (HTTP 404); typical for engines older than 0.8.0.
    #[error("engine metrics endpoint is not available (HTTP {status})")]
    Unsupported {
        /// HTTP status code returned by the engine.
        status: u16,
    },
    /// The request exceeded its timeout.
    #[error("engine metrics request timed out")]
    Timeout,
    /// Transport-level failure such as connection refused or reset.
    #[error("engine metrics connection failed: {0}")]
    Network(String),
    /// Non-success HTTP response with the engine's response body.
    #[error("engine metrics HTTP {status}: {body}")]
    Http {
        /// HTTP status code returned by the engine.
        status: u16,
        /// Response body returned by the engine.
        body: String,
    },
    /// Client setup failure or malformed response.
    #[error("engine metrics client error: {0}")]
    Invalid(String),
}

impl EngineMetricsError {
    /// Returns true when the engine answered 404 for the metrics route.
    pub fn is_unsupported(&self) -> bool {
        matches!(self, Self::Unsupported { .. })
    }
}

/// One parsed Prometheus sample line.
#[derive(Debug, Clone, PartialEq)]
pub struct PrometheusSample {
    /// Metric name including suffixes such as `_bucket`, `_sum`, and `_count`.
    pub name: String,
    /// Label key/value pairs attached to the sample.
    pub labels: BTreeMap<String, String>,
    /// Sample value; may be NaN or infinite for valid Prometheus tokens.
    pub value: f64,
}

/// Aggregated engine runtime metrics shown on the Monitor page.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct EngineMetricsSnapshot {
    /// Number of queue-wait histogram samples (request count).
    pub queue_wait_count: Option<f64>,
    /// Sum of queue-wait durations in seconds.
    pub queue_wait_sum_seconds: Option<f64>,
    /// Mean queue-wait duration in seconds.
    pub queue_wait_avg_seconds: Option<f64>,
    /// Approximate p95 queue-wait duration from histogram buckets.
    pub queue_wait_p95_seconds: Option<f64>,
    /// KV refusals with reason admit.
    pub kv_refused_admit: Option<f64>,
    /// KV refusals with reason grow.
    pub kv_refused_grow: Option<f64>,
    /// Total KV refusals across all reasons.
    pub kv_refused_total: Option<f64>,
    /// Total preemption events since engine start.
    pub preemptions_total: Option<f64>,
    /// Total seconds requests spent preempted since engine start.
    pub preemption_seconds_total: Option<f64>,
    /// Requests preempted right now.
    pub requests_preempted: Option<f64>,
    /// Tokens currently held in the KV cache.
    pub kv_used_tokens: Option<f64>,
    /// KV cache token capacity, when reported by the model.
    pub kv_capacity_tokens: Option<f64>,
    /// KV cache utilization percentage (used / capacity).
    pub kv_utilization_pct: Option<f64>,
    /// High-water mark of KV cache used tokens.
    pub kv_used_peak_tokens: Option<f64>,
    /// Concurrent request slots.
    pub request_slots: Option<f64>,
    /// Requests running now.
    pub requests_running: Option<f64>,
    /// Requests waiting now.
    pub requests_waiting: Option<f64>,
    /// High-water mark of running requests.
    pub requests_running_peak: Option<f64>,
    /// High-water mark of waiting requests.
    pub requests_waiting_peak: Option<f64>,
}

impl EngineMetricsSnapshot {
    /// Parses Prometheus text and aggregates the supported Basalt metrics.
    pub fn from_prometheus(text: &str) -> Self {
        let samples = parse_prometheus(text);
        Self::from_samples(&samples)
    }

    /// Aggregates already-parsed samples into a snapshot.
    pub fn from_samples(samples: &[PrometheusSample]) -> Self {
        let mut snapshot = Self::default();

        let mut bucket_pairs: Vec<(f64, f64)> = Vec::new();
        let mut count_total: Option<f64> = None;
        let mut sum_total: Option<f64> = None;
        let mut admit: Option<f64> = None;
        let mut grow: Option<f64> = None;
        let mut refused_total: Option<f64> = None;

        for sample in samples {
            if !sample.value.is_finite() {
                continue;
            }
            match sample.name.as_str() {
                name if name == format!("{M_QUEUE_TIME}_count") => {
                    add_optional(&mut count_total, sample.value);
                }
                name if name == format!("{M_QUEUE_TIME}_sum") => {
                    add_optional(&mut sum_total, sample.value);
                }
                name if name == format!("{M_QUEUE_TIME}_bucket") => {
                    if let Some(le) = sample
                        .labels
                        .get("le")
                        .and_then(|raw| parse_prom_value(raw.trim()))
                        .filter(|value| !value.is_nan())
                    {
                        add_bucket(&mut bucket_pairs, le, sample.value);
                    }
                }
                M_KV_REFUSED => {
                    add_optional(&mut refused_total, sample.value);
                    match sample.labels.get("reason").map(String::as_str) {
                        Some("admit") => add_optional(&mut admit, sample.value),
                        Some("grow") => add_optional(&mut grow, sample.value),
                        _ => {}
                    }
                }
                M_PREEMPTIONS_TOTAL => add_optional(&mut snapshot.preemptions_total, sample.value),
                M_PREEMPTION_SECONDS_TOTAL => {
                    add_optional(&mut snapshot.preemption_seconds_total, sample.value);
                }
                M_REQUESTS_PREEMPTED => {
                    add_optional(&mut snapshot.requests_preempted, sample.value);
                }
                M_KV_USED => add_optional(&mut snapshot.kv_used_tokens, sample.value),
                M_KV_CAPACITY => add_optional(&mut snapshot.kv_capacity_tokens, sample.value),
                M_KV_USED_PEAK => add_optional(&mut snapshot.kv_used_peak_tokens, sample.value),
                M_REQUEST_SLOTS => add_optional(&mut snapshot.request_slots, sample.value),
                M_REQUESTS_RUNNING => add_optional(&mut snapshot.requests_running, sample.value),
                M_REQUESTS_WAITING => add_optional(&mut snapshot.requests_waiting, sample.value),
                M_REQUESTS_RUNNING_PEAK => {
                    add_optional(&mut snapshot.requests_running_peak, sample.value);
                }
                M_REQUESTS_WAITING_PEAK => {
                    add_optional(&mut snapshot.requests_waiting_peak, sample.value);
                }
                _ => {}
            }
        }

        snapshot.queue_wait_count = count_total;
        snapshot.queue_wait_sum_seconds = sum_total;
        snapshot.queue_wait_avg_seconds = match (count_total, sum_total) {
            (Some(count), Some(sum)) if count > 0.0 => Some(sum / count),
            _ => None,
        };
        snapshot.queue_wait_p95_seconds = histogram_quantile(0.95, &bucket_pairs, count_total);
        snapshot.kv_refused_admit = admit;
        snapshot.kv_refused_grow = grow;
        snapshot.kv_refused_total = refused_total;
        snapshot.recompute_derived();
        snapshot
    }

    /// Merges optional slot/capacity figures from the engine `/v1/status` JSON document.
    ///
    /// Unknown fields are ignored; only values still missing from `/metrics` are filled.
    pub fn merge_status_json(&mut self, status: &Value) {
        if self.request_slots.is_none() {
            self.request_slots = status
                .get("request_slots")
                .and_then(json_f64)
                .or_else(|| status.get("slots").and_then(json_f64))
                .or_else(|| {
                    let models = status.get("models")?.as_array()?;
                    let mut total = 0.0;
                    let mut found = false;
                    for model in models {
                        if let Some(slots) = model
                            .get("request_slots")
                            .and_then(json_f64)
                            .or_else(|| model.get("slots").and_then(json_f64))
                        {
                            total += slots;
                            found = true;
                        }
                    }
                    found.then_some(total)
                });
        }
        if self.kv_capacity_tokens.is_none() {
            self.kv_capacity_tokens = status
                .get("context")
                .and_then(|context| context.get("elastic_kv_ceiling"))
                .and_then(json_f64)
                .or_else(|| status.get("elastic_kv_ceiling").and_then(json_f64));
        }
        self.recompute_derived();
    }

    fn recompute_derived(&mut self) {
        self.kv_utilization_pct = match (self.kv_used_tokens, self.kv_capacity_tokens) {
            (Some(used), Some(capacity)) if capacity > 0.0 => Some(used / capacity * 100.0),
            _ => None,
        };
    }
}

/// Parses Prometheus text exposition format, ignoring comments, blank lines, and malformed lines.
pub fn parse_prometheus(text: &str) -> Vec<PrometheusSample> {
    text.lines().filter_map(parse_prometheus_line).collect()
}

fn parse_prometheus_line(line: &str) -> Option<PrometheusSample> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    let name_end = trimmed
        .find(|ch: char| ch == '{' || ch.is_whitespace())
        .unwrap_or(trimmed.len());
    if name_end == 0 {
        return None;
    }
    let name = &trimmed[..name_end];
    if !is_valid_metric_name(name) {
        return None;
    }
    let mut rest = &trimmed[name_end..];
    let mut labels = BTreeMap::new();
    if let Some(after_brace) = rest.strip_prefix('{') {
        let (parsed_labels, consumed) = parse_labels(after_brace)?;
        labels = parsed_labels;
        rest = &after_brace[consumed..];
    }
    let rest = rest.trim_start();
    let value_token = rest.split_whitespace().next()?;
    let value = parse_prom_value(value_token)?;
    Some(PrometheusSample {
        name: name.to_owned(),
        labels,
        value,
    })
}

fn is_valid_metric_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_' || first == ':')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == ':')
}

/// Parses label pairs after an opening brace, returning the labels and consumed byte count.
fn parse_labels(input: &str) -> Option<(BTreeMap<String, String>, usize)> {
    let mut labels = BTreeMap::new();
    let mut chars = input.char_indices().peekable();
    loop {
        while matches!(chars.peek(), Some((_, ch)) if ch.is_whitespace() || *ch == ',') {
            chars.next();
        }
        let (start, first) = chars.next()?;
        if first == '}' {
            return Some((labels, start + 1));
        }
        if !(first.is_ascii_alphabetic() || first == '_') {
            return None;
        }
        let mut name = String::new();
        name.push(first);
        let mut saw_equals = false;
        for (_, ch) in chars.by_ref() {
            if ch == '=' {
                saw_equals = true;
                break;
            }
            if ch.is_whitespace() {
                continue;
            }
            if !(ch.is_ascii_alphanumeric() || ch == '_') {
                return None;
            }
            name.push(ch);
        }
        if !saw_equals {
            return None;
        }
        let quote = loop {
            match chars.next() {
                Some((_, ch)) if ch.is_whitespace() => {}
                Some((_, ch)) => break ch,
                None => return None,
            }
        };
        if quote != '"' {
            return None;
        }
        let mut value = String::new();
        let mut closed = false;
        while let Some((_, ch)) = chars.next() {
            match ch {
                '\\' => {
                    let (_, escaped) = chars.next()?;
                    match escaped {
                        'n' => value.push('\n'),
                        't' => value.push('\t'),
                        '"' => value.push('"'),
                        '\\' => value.push('\\'),
                        other => {
                            value.push('\\');
                            value.push(other);
                        }
                    }
                }
                '"' => {
                    closed = true;
                    break;
                }
                other => value.push(other),
            }
        }
        if !closed {
            return None;
        }
        labels.insert(name, value);
    }
}

fn parse_prom_value(token: &str) -> Option<f64> {
    match token {
        "NaN" | "nan" | "NAN" => Some(f64::NAN),
        "+Inf" | "Inf" | "+inf" | "inf" | "Infinity" | "+Infinity" => Some(f64::INFINITY),
        "-Inf" | "-inf" | "-Infinity" => Some(f64::NEG_INFINITY),
        other => other.parse::<f64>().ok(),
    }
}

fn add_optional(slot: &mut Option<f64>, value: f64) {
    if !value.is_finite() {
        return;
    }
    *slot = Some(slot.unwrap_or(0.0) + value);
}

fn add_bucket(buckets: &mut Vec<(f64, f64)>, le: f64, value: f64) {
    if !le.is_finite() && le != f64::INFINITY {
        return;
    }
    if let Some(entry) = buckets
        .iter_mut()
        .find(|(bound, _)| bound.to_bits() == le.to_bits())
    {
        entry.1 += value;
    } else {
        buckets.push((le, value));
    }
}

fn histogram_quantile(
    quantile: f64,
    buckets: &[(f64, f64)],
    reported_count: Option<f64>,
) -> Option<f64> {
    if buckets.is_empty() {
        return None;
    }
    let mut sorted = buckets.to_vec();
    sorted.sort_by(|a, b| a.0.total_cmp(&b.0));
    let total = reported_count
        .filter(|count| *count > 0.0)
        .or_else(|| sorted.last().map(|(_, count)| *count))
        .filter(|count| *count > 0.0)?;
    let target = quantile * total;
    let mut prev_bound: f64 = 0.0;
    let mut prev_count: f64 = 0.0;
    for (bound, count) in sorted {
        if count >= target {
            if bound == f64::INFINITY {
                return prev_bound.is_finite().then_some(prev_bound);
            }
            let span = count - prev_count;
            if span <= 0.0 {
                return Some(bound);
            }
            let ratio = ((target - prev_count) / span).clamp(0.0, 1.0);
            return Some(prev_bound + (bound - prev_bound) * ratio);
        }
        prev_bound = bound;
        prev_count = count;
    }
    None
}

fn json_f64(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| {
            value
                .as_str()
                .and_then(|raw| raw.trim().parse::<f64>().ok())
        })
        .filter(|number| number.is_finite())
}

fn json_u64(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| {
        value
            .as_f64()
            .filter(|number| number.is_finite() && *number >= 0.0)
            .map(|number| number as u64)
    })
}

/// Response of `POST /v1/cache/clear` with totals and per-model figures.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CacheClearResponse {
    /// Engine status string (normally "ok").
    pub status: Option<String>,
    /// Total cleared conversations across loaded models.
    pub conversations: Option<u64>,
    /// Total RAM tier size cleared, in MiB.
    pub ram_mib: Option<f64>,
    /// Total disk tier conversations cleared.
    pub disk_conversations: Option<u64>,
    /// Total disk tier size cleared, in MiB.
    pub disk_mib: Option<f64>,
    /// Per-model figures parsed from the response.
    pub models: Vec<CacheClearModel>,
    /// Original response body preserved verbatim for display and diagnostics.
    pub raw_body: String,
}

/// Per-model cache clear figures from `POST /v1/cache/clear`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CacheClearModel {
    /// Model name when present in the response.
    pub name: Option<String>,
    /// Cleared conversations for this model.
    pub conversations: Option<u64>,
    /// RAM tier size cleared for this model, in MiB.
    pub ram_mib: Option<f64>,
    /// Disk tier conversations cleared for this model.
    pub disk_conversations: Option<u64>,
    /// Disk tier size cleared for this model, in MiB.
    pub disk_mib: Option<f64>,
}

impl CacheClearResponse {
    /// Parses a cache clear JSON body; unknown fields are ignored.
    pub fn from_json_body(body: &str) -> Result<Self, String> {
        let value: Value =
            serde_json::from_str(body).map_err(|err| format!("invalid JSON: {err}"))?;
        let object = value
            .as_object()
            .ok_or_else(|| "expected a JSON object".to_owned())?;
        let status = object
            .get("status")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let models = object
            .get("models")
            .and_then(Value::as_array)
            .map_or_default(|entries| entries.iter().filter_map(parse_cache_clear_model).collect());
        Ok(Self {
            status,
            conversations: object.get("conversations").and_then(json_u64),
            ram_mib: object.get("ram_mib").and_then(json_f64),
            disk_conversations: object.get("disk_conversations").and_then(json_u64),
            disk_mib: object.get("disk_mib").and_then(json_f64),
            models,
            raw_body: body.to_owned(),
        })
    }
}

fn parse_cache_clear_model(value: &Value) -> Option<CacheClearModel> {
    let object = value.as_object()?;
    let name = ["model_name", "model", "name", "id"]
        .into_iter()
        .find_map(|key| object.get(key).and_then(Value::as_str))
        .filter(|name| !name.is_empty())
        .map(ToOwned::to_owned);
    Some(CacheClearModel {
        name,
        conversations: object.get("conversations").and_then(json_u64),
        ram_mib: object.get("ram_mib").and_then(json_f64),
        disk_conversations: object.get("disk_conversations").and_then(json_u64),
        disk_mib: object.get("disk_mib").and_then(json_f64),
    })
}

/// Fetches `/metrics` and merges optional slot/capacity figures from `/v1/status`.
pub fn fetch_engine_metrics(base_url: &str) -> Result<EngineMetricsSnapshot, EngineMetricsError> {
    let base = base_url.trim_end_matches('/');
    let runtime = build_runtime()?;
    runtime.block_on(async move {
        let client = reqwest::Client::builder()
            .user_agent("basalt-ui-monitor/0.1")
            .connect_timeout(Duration::from_secs(2))
            .timeout(METRICS_TIMEOUT)
            .build()
            .map_err(|err| EngineMetricsError::Invalid(err.to_string()))?;
        let url = format!("{base}/metrics?format=prometheus");
        let response = client
            .get(&url)
            .header("Accept", "text/plain")
            .send()
            .await
            .map_err(map_reqwest_error)?;
        let status = response.status();
        let body = response.text().await.map_err(map_reqwest_error)?;
        if status.as_u16() == 404 {
            return Err(EngineMetricsError::Unsupported { status: 404 });
        }
        if !status.is_success() {
            return Err(EngineMetricsError::Http {
                status: status.as_u16(),
                body: truncate_body(&body),
            });
        }
        let mut snapshot = EngineMetricsSnapshot::from_prometheus(&body);
        let status_url = format!("{base}/v1/status");
        if let Ok(status_response) = client
            .get(&status_url)
            .header("Accept", "application/json")
            .timeout(STATUS_TIMEOUT)
            .send()
            .await
            && status_response.status().is_success()
            && let Ok(value) = status_response.json::<Value>().await
        {
            snapshot.merge_status_json(&value);
        }
        Ok(snapshot)
    })
}

/// Empties the conversation cache of loaded models via `POST /v1/cache/clear`.
///
/// Returns a readable error containing the HTTP status and raw engine response on failure.
pub fn clear_conversation_cache(base_url: &str) -> Result<CacheClearResponse, String> {
    let base = base_url.trim_end_matches('/');
    let runtime = build_runtime().map_err(|err| err.to_string())?;
    runtime.block_on(async move {
        let client = reqwest::Client::builder()
            .user_agent("basalt-ui-monitor/0.1")
            .connect_timeout(Duration::from_secs(3))
            .timeout(CACHE_CLEAR_TIMEOUT)
            .build()
            .map_err(|err| format!("failed to build HTTP client: {err}"))?;
        let url = format!("{base}/v1/cache/clear");
        let response = client
            .post(&url)
            .header("Content-Type", "application/json")
            .body("{}")
            .send()
            .await
            .map_err(|err| {
                if err.is_timeout() {
                    format!(
                        "POST {url} timed out after {}s",
                        CACHE_CLEAR_TIMEOUT.as_secs()
                    )
                } else {
                    format!("POST {url} failed: {err}")
                }
            })?;
        let status = response.status();
        let body = response
            .text()
            .await
            .map_err(|err| format!("failed to read engine response: {err}"))?;
        if !status.is_success() {
            return Err(format!("HTTP {}: {}", status.as_u16(), body.trim()));
        }
        CacheClearResponse::from_json_body(&body)
            .map_err(|err| format!("HTTP {}: {err}; body: {}", status.as_u16(), body.trim()))
    })
}

fn build_runtime() -> Result<tokio::runtime::Runtime, EngineMetricsError> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| EngineMetricsError::Invalid(format!("failed to build tokio runtime: {err}")))
}

fn map_reqwest_error(err: reqwest::Error) -> EngineMetricsError {
    if err.is_timeout() && !err.is_connect() {
        EngineMetricsError::Timeout
    } else {
        EngineMetricsError::Network(err.to_string())
    }
}

fn truncate_body(body: &str) -> String {
    const MAX_CHARS: usize = 512;
    let trimmed = body.trim();
    if trimmed.chars().count() <= MAX_CHARS {
        return trimmed.to_owned();
    }
    let mut out: String = trimmed.chars().take(MAX_CHARS).collect();
    out.push_str("...");
    out
}

#[cfg(test)]
mod tests;
