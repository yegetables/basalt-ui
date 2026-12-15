//! # basalt-gateway
//!
//! A tiny local HTTP gateway that exposes an `OpenAI`-compatible chat surface on
//! `127.0.0.1` and forwards traffic to whichever local inference engine happens
//! to be running. The gateway is intentionally dependency-light: it binds a
//! listener synchronously, hands it to a background thread that owns a small
//! multi-threaded Tokio runtime, and serves an Axum router with graceful
//! shutdown.
//!
//! Only the chat completions surface is proxied; there is no Anthropic or
//! Responses translation layer here.
//!
//! # Authentication
//!
//! The gateway can enforce a bearer API key allow-list on the OpenAI compatible
//! routes (`/v1/models` and `/v1/chat/completions`). `/health` always stays
//! open so local probes keep working. When no keys are configured the gateway
//! is wide open, which keeps single-user local setups frictionless. Keys can be
//! hot-reloaded through [`GatewayHandle::set_api_keys`] without restarting the
//! listener.

pub mod client;
pub mod telemetry;

pub use telemetry::{
    GatewayExportReport, GatewayKeyEntry, GatewayRequestRecord, GatewayRuntimeSnapshot,
    GatewaySummary, InFlightRequest,
};

use std::{
    net::{SocketAddr, TcpListener},
    path::PathBuf,
    sync::{Arc, mpsc},
    thread,
    time::Instant,
};

use axum::{
    Router,
    body::Body,
    extract::{ConnectInfo, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use futures_util::StreamExt;
use parking_lot::{Mutex, RwLock};
use tokio::sync::oneshot;

use crate::telemetry::{
    ResponseTelemetryObserver, TelemetryStore, now_unix_ms, parse_chat_request_meta,
};

/// Errors produced while bringing the gateway up.
#[derive(Debug, thiserror::Error)]
pub enum GatewayError {
    /// The local listener could not be bound.
    #[error("gateway bind error: {0}")]
    Bind(#[from] std::io::Error),
    /// The background runtime or worker thread could not be created.
    #[error("gateway runtime error: {0}")]
    Runtime(String),
}

/// A local engine the gateway should forward requests to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpstreamTarget {
    /// TCP port the engine is listening on.
    pub port: u16,
    /// Model identifier the engine advertises.
    pub model_name: String,
}

/// Forwarding target returned by a model host once a request's model is ready.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadyTarget {
    /// TCP port of the ready engine instance.
    pub port: u16,
    /// Canonical public alias of the ready model.
    pub model_name: String,
}

/// How the gateway should answer `GET /v1/models`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModelsView {
    /// Proxy the engine's own `/v1/models` response unchanged from this port.
    PassThrough {
        /// TCP port of the ready engine instance.
        port: u16,
    },
    /// Return a minimal static OpenAI model list containing only these aliases.
    Static {
        /// Public aliases that should appear in the list.
        aliases: Vec<String>,
    },
}

/// Failures produced while resolving or auto-loading the requested model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AutoLoadError {
    /// The request omitted the `model` field or sent an empty value.
    ModelRequired {
        /// Aliases the client can use right now.
        available: Vec<String>,
    },
    /// The requested alias is unknown or not enabled for automatic loading.
    UnknownModel {
        /// Raw requested model string.
        requested: String,
        /// Aliases the client can use right now.
        available: Vec<String>,
    },
    /// The running or currently loading model blocks this request.
    Conflict {
        /// Human-readable explanation.
        message: String,
    },
    /// Waiting for an in-progress load exceeded the host timeout.
    Timeout {
        /// Requested alias.
        alias: String,
        /// Timeout in seconds.
        timeout_secs: u64,
    },
    /// Launching or loading the model failed.
    LaunchFailed {
        /// Requested alias.
        alias: String,
        /// Underlying failure detail.
        message: String,
    },
}

impl AutoLoadError {
    /// HTTP status the gateway should return for this failure.
    #[must_use]
    pub fn status(&self) -> StatusCode {
        match self {
            Self::ModelRequired { .. } | Self::UnknownModel { .. } => StatusCode::BAD_REQUEST,
            Self::Conflict { .. } => StatusCode::CONFLICT,
            Self::Timeout { .. } => StatusCode::SERVICE_UNAVAILABLE,
            Self::LaunchFailed { .. } => StatusCode::BAD_GATEWAY,
        }
    }

    /// Stable OpenAI-style error `type` string.
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::ModelRequired { .. } => "invalid_request",
            Self::UnknownModel { .. } => "model_not_found",
            Self::Conflict { .. } => "model_conflict",
            Self::Timeout { .. } => "model_load_timeout",
            Self::LaunchFailed { .. } => "model_load_failed",
        }
    }

    /// Human-readable error message.
    #[must_use]
    pub fn message(&self) -> String {
        fn list(available: &[String]) -> String {
            if available.is_empty() {
                "(none)".to_owned()
            } else {
                available.join(", ")
            }
        }
        match self {
            Self::ModelRequired { available } => {
                format!("model is required; available aliases: {}", list(available))
            }
            Self::UnknownModel {
                requested,
                available,
            } => format!(
                "model '{requested}' is unknown or not enabled for auto-load; available aliases: {}",
                list(available)
            ),
            Self::Conflict { message } => message.clone(),
            Self::Timeout {
                alias,
                timeout_secs,
            } => format!("timed out after {timeout_secs}s waiting for model '{alias}' to load"),
            Self::LaunchFailed { alias, message } => {
                format!("failed to load model '{alias}': {message}")
            }
        }
    }
}

/// Callbacks implemented by the desktop app so the gateway can auto-load models on demand.
pub trait ModelHost: Send + Sync {
    /// Ensures the requested alias is ready to serve inference, blocking up to the host timeout.
    fn ensure_chat_ready(&self, requested_model: &str) -> Result<ReadyTarget, AutoLoadError>;

    /// Decides how `GET /v1/models` is answered for the current engine state.
    fn models_view(&self) -> ModelsView;

    /// Aliases currently usable by a client (running, loading, or auto-load enabled).
    fn available_aliases(&self) -> Vec<String>;

    /// Registers the start of a forwarded `/v1/chat/completions` request.
    fn note_chat_started(&self);

    /// Registers the completion of a `/v1/chat/completions` response.
    ///
    /// `success` is true only when the response was 2xx and reported positive prompt and
    /// completion token counts.
    fn note_chat_completed(&self, model_alias: Option<&str>, success: bool, unix_ms: u64);

    /// Registers a request that failed before an upstream response stream was observed.
    fn note_chat_aborted(&self);
}

/// Shared router state.
#[derive(Clone)]
struct AppState {
    host: String,
    port: u16,
    upstream: Arc<RwLock<Option<UpstreamTarget>>>,
    api_keys: Arc<RwLock<Vec<GatewayKeyEntry>>>,
    runtime_snapshot: Arc<RwLock<Option<GatewayRuntimeSnapshot>>>,
    telemetry: Arc<TelemetryStore>,
    model_host: Option<Arc<dyn ModelHost>>,
}

/// Handle to a running gateway.
///
/// Dropping the handle shuts the background runtime down.
#[derive(Debug)]
pub struct GatewayHandle {
    host: String,
    port: u16,
    upstream: Arc<RwLock<Option<UpstreamTarget>>>,
    api_keys: Arc<RwLock<Vec<GatewayKeyEntry>>>,
    runtime_snapshot: Arc<RwLock<Option<GatewayRuntimeSnapshot>>>,
    telemetry: Arc<TelemetryStore>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    thread_handle: Option<thread::JoinHandle<()>>,
}

impl GatewayHandle {
    /// Host the gateway is bound to.
    #[must_use]
    pub fn host(&self) -> &str {
        &self.host
    }

    /// Port the gateway is listening on.
    #[must_use]
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Point the gateway at a new engine, or clear it with `None`.
    pub fn set_upstream(&self, target: Option<UpstreamTarget>) {
        *self.upstream.write() = target;
    }

    /// Currently configured engine, if any.
    #[must_use]
    pub fn upstream(&self) -> Option<UpstreamTarget> {
        self.upstream.read().clone()
    }

    /// Currently configured bearer API keys.
    #[must_use]
    pub fn api_keys(&self) -> Vec<String> {
        self.api_keys.read().iter().map(|k| k.key.clone()).collect()
    }

    /// Hot-reload the bearer API key allow-list without restarting the gateway.
    ///
    /// Passing an empty list re-opens the protected routes for local access.
    pub fn set_api_keys(&self, keys: Vec<String>) {
        *self.api_keys.write() = keys
            .into_iter()
            .enumerate()
            .map(|(idx, key)| GatewayKeyEntry {
                name: format!("Key {}", idx + 1),
                key,
            })
            .collect();
    }

    /// Hot-reload named bearer API keys so per-key usage is attributed by label.
    pub fn set_named_api_keys(&self, keys: Vec<GatewayKeyEntry>) {
        *self.api_keys.write() = keys;
    }

    /// Updates the runtime configuration snapshot attached to every subsequent request record.
    pub fn set_runtime_snapshot(&self, snapshot: Option<GatewayRuntimeSnapshot>) {
        *self.runtime_snapshot.write() = snapshot;
    }

    /// Configures the durable JSONL log file for gateway request telemetry.
    pub fn set_telemetry_log_path(&self, path: PathBuf) {
        self.telemetry.set_log_path(path);
    }

    /// Returns up to `limit` most recent request records, newest first.
    #[must_use]
    pub fn recent_requests(&self, limit: usize) -> Vec<GatewayRequestRecord> {
        self.telemetry.recent(limit)
    }

    /// Returns all in-memory request records (oldest to newest) for time-window analytics.
    #[must_use]
    pub fn all_in_memory_requests(&self) -> Vec<GatewayRequestRecord> {
        self.telemetry.snapshot_all()
    }

    /// Returns all currently executing (in-flight) inference requests in real time.
    #[must_use]
    pub fn in_flight_requests(&self) -> Vec<InFlightRequest> {
        self.telemetry.snapshot_in_flight()
    }

    /// Returns `true` while at least one `/v1/chat/completions` request is still being processed.
    ///
    /// The desktop shell uses this to drive the native taskbar inference-progress indicator;
    /// both the built-in chat and external API clients flow through this gateway, so one query
    /// covers every inference trigger.
    #[must_use]
    pub fn has_in_flight_chat_requests(&self) -> bool {
        self.telemetry.has_in_flight_chat_requests()
    }

    /// Returns aggregate usage summary across recorded gateway requests.
    #[must_use]
    pub fn summary(&self) -> GatewaySummary {
        self.telemetry.summary()
    }

    /// Builds a complete reproducible JSON export report across all stored records.
    #[must_use]
    pub fn export_report(&self) -> GatewayExportReport {
        let snapshot = self.runtime_snapshot.read().clone();
        self.telemetry.build_export_report(snapshot)
    }

    /// Clears recorded gateway request history.
    pub fn clear_requests(&self) {
        self.telemetry.clear();
    }

    /// Ask the background runtime to shut down. Idempotent.
    pub fn shutdown(&mut self) {
        if let Some(sender) = self.shutdown_tx.take() {
            let _ = sender.send(());
        }
        if let Some(handle) = self.thread_handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for GatewayHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// JSON error body helper.
fn json_error(status: StatusCode, message: &str, kind: &str) -> Response {
    let body = format!(r#"{{"error":{{"message":"{message}","type":"{kind}"}}}}"#);
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        Body::from(body),
    )
        .into_response()
}

/// Copy a small allow-list of headers from an upstream response.
fn copy_headers(src: &HeaderMap) -> HeaderMap {
    let mut out = HeaderMap::new();
    for name in [header::CONTENT_TYPE, header::RETRY_AFTER] {
        if let Some(value) = src.get(&name) {
            out.insert(name, value.clone());
        }
    }
    out
}

/// Enforce the bearer API key allow-list, if one is configured.
///
/// Returns `Ok(Some(key_name))` when authenticated with a named key, `Ok(None)` when
/// open local access is enabled, or `Err(401 Response)` on failure.
fn check_auth(headers: &HeaderMap, state: &AppState) -> Result<Option<String>, Response> {
    let outcome = {
        let keys = state.api_keys.read();
        if keys.is_empty() {
            Ok(None)
        } else {
            let token = headers
                .get(header::AUTHORIZATION)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.strip_prefix("Bearer "))
                .map(str::trim);
            if let Some(tok) = token
                && let Some(matched) = keys
                    .iter()
                    .find(|entry| !entry.key.is_empty() && entry.key.as_str() == tok)
            {
                Ok(Some(matched.name.clone()))
            } else {
                Err(())
            }
        }
    };

    match outcome {
        Ok(name) => Ok(name),
        Err(()) => Err(json_error(
            StatusCode::UNAUTHORIZED,
            "Invalid or missing API key",
            "authentication_error",
        )),
    }
}

/// Filters out invalid fallback model labels such as executable filenames (`basalt.exe`).
fn sanitize_model_name(name: &str) -> Option<String> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.to_ascii_lowercase().ends_with(".exe") {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

/// Rewrites the request's top-level `model` field to the canonical alias when needed.
///
/// Aliases match case-insensitively, but the engine advertises the canonical alias from its
/// config, so forwarding the canonical spelling keeps the upstream model check satisfied.
fn rewrite_chat_model_body(body: &bytes::Bytes, canonical_alias: &str) -> bytes::Bytes {
    let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(body) else {
        return body.clone();
    };
    let Some(object) = value.as_object_mut() else {
        return body.clone();
    };
    if object.get("model").and_then(serde_json::Value::as_str) == Some(canonical_alias) {
        return body.clone();
    }
    object.insert(
        "model".to_owned(),
        serde_json::Value::String(canonical_alias.to_owned()),
    );
    serde_json::to_vec(&value).map_or_else(|_| body.clone(), bytes::Bytes::from)
}

/// Extracts the first advertised model ID from an OpenAI `/v1/models` JSON response body.
fn first_model_id_from_list_body(bytes: &[u8]) -> Option<String> {
    let parsed: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    let id = parsed
        .get("data")?
        .as_array()?
        .first()?
        .get("id")?
        .as_str()?;
    sanitize_model_name(id)
}

/// Records an immediate (non-streamed) gateway request or error.
#[expect(
    clippy::too_many_arguments,
    reason = "records a simple request outcome into the telemetry store"
)]
fn record_simple_request(
    state: &AppState,
    method: &str,
    path: &str,
    status: StatusCode,
    stream: bool,
    remote_ip: Option<String>,
    api_key_name: Option<String>,
    model: Option<String>,
    request_params: Option<serde_json::Value>,
    error: Option<String>,
    started: Instant,
) {
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    state.telemetry.push(GatewayRequestRecord {
        id: state.telemetry.alloc_id(),
        timestamp_unix_ms: now_unix_ms(),
        method: method.to_owned(),
        path: path.to_owned(),
        status: status.as_u16(),
        stream,
        remote_ip,
        api_key_name,
        model,
        duration_ms,
        ttft_ms: None,
        prompt_tokens: 0,
        completion_tokens: 0,
        cached_tokens: 0,
        prompt_tokens_per_sec: None,
        tokens_per_sec: 0.0,
        request_params,
        error,
        runtime_snapshot: state.runtime_snapshot.read().clone(),
    });
}

/// `GET /health`
async fn health(State(state): State<AppState>) -> Response {
    let upstream = state.upstream.read().clone();
    let model = upstream.as_ref().map(|target| target.model_name.clone());
    let ready = usize::from(upstream.is_some());
    let body = format!(
        r#"{{"status":"ok","gateway_host":"{}","gateway_port":{},"upstream_ready":{},"model":{}}}"#,
        state.host,
        state.port,
        ready,
        match &model {
            Some(name) => format!("\"{name}\""),
            None => "null".to_owned(),
        }
    );
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        Body::from(body),
    )
        .into_response()
}

/// Builds the minimal static `/v1/models` payload for idle/starting engine states.
fn static_models_body(aliases: &[String]) -> String {
    const MODELS_CREATED_UNIX_SECS: u64 = 1_767_225_600;
    let data: Vec<serde_json::Value> = aliases
        .iter()
        .map(|alias| {
            serde_json::json!({
                "id": alias,
                "object": "model",
                "created": MODELS_CREATED_UNIX_SECS,
                "owned_by": "basalt-ui",
            })
        })
        .collect();
    serde_json::json!({ "object": "list", "data": data }).to_string()
}

/// Proxies an engine's raw `/v1/models` body without rewriting it.
async fn proxy_list_models(
    state: &AppState,
    port: u16,
    hint_model: Option<String>,
    remote_ip: Option<String>,
    api_key_name: Option<String>,
    started: Instant,
) -> Response {
    let url = format!("http://127.0.0.1:{port}/v1/models");
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());
    match client.get(url).send().await {
        Ok(upstream) => {
            let status = upstream.status();
            let headers = copy_headers(upstream.headers());
            let (body, resolved_model) = match upstream.bytes().await {
                Ok(bytes) => {
                    let real_model = first_model_id_from_list_body(&bytes);
                    if let Some(ref id) = real_model
                        && let Some(slot) = state.upstream.write().as_mut()
                        && slot.port == port
                    {
                        slot.model_name.clone_from(id);
                    }
                    let model_for_log = real_model.or_else(|| hint_model.clone());
                    (Body::from(bytes), model_for_log)
                }
                Err(error) => {
                    let msg = format!("upstream body read failed: {error}");
                    record_simple_request(
                        state,
                        "GET",
                        "/v1/models",
                        StatusCode::BAD_GATEWAY,
                        false,
                        remote_ip,
                        api_key_name,
                        hint_model,
                        None,
                        Some(msg.clone()),
                        started,
                    );
                    return json_error(StatusCode::BAD_GATEWAY, &msg, "upstream_error");
                }
            };
            record_simple_request(
                state,
                "GET",
                "/v1/models",
                status,
                false,
                remote_ip,
                api_key_name,
                resolved_model,
                None,
                None,
                started,
            );
            let mut builder = axum::http::Response::builder().status(status);
            for (name, value) in &headers {
                builder = builder.header(name, value);
            }
            builder.body(body).unwrap_or_else(|_| {
                json_error(
                    StatusCode::BAD_GATEWAY,
                    "header build failed",
                    "upstream_error",
                )
            })
        }
        Err(error) => {
            let msg = format!("upstream unreachable: {error}");
            record_simple_request(
                state,
                "GET",
                "/v1/models",
                StatusCode::BAD_GATEWAY,
                false,
                remote_ip,
                api_key_name,
                hint_model,
                None,
                Some(msg.clone()),
                started,
            );
            json_error(StatusCode::BAD_GATEWAY, &msg, "upstream_error")
        }
    }
}

/// `GET /v1/models`
async fn list_models(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    let started = Instant::now();
    let remote_ip = Some(peer.ip().to_string());
    let api_key_name = match check_auth(&headers, &state) {
        Ok(name) => name,
        Err(response) => {
            record_simple_request(
                &state,
                "GET",
                "/v1/models",
                StatusCode::UNAUTHORIZED,
                false,
                remote_ip,
                None,
                None,
                None,
                Some("Invalid or missing API key".to_owned()),
                started,
            );
            return response;
        }
    };

    if let Some(host) = state.model_host.clone() {
        match host.models_view() {
            ModelsView::PassThrough { port } => {
                let hint = host
                    .available_aliases()
                    .into_iter()
                    .next()
                    .and_then(|alias| sanitize_model_name(&alias));
                return proxy_list_models(&state, port, hint, remote_ip, api_key_name, started)
                    .await;
            }
            ModelsView::Static { aliases } => {
                let body = static_models_body(&aliases);
                record_simple_request(
                    &state,
                    "GET",
                    "/v1/models",
                    StatusCode::OK,
                    false,
                    remote_ip,
                    api_key_name,
                    aliases.first().cloned(),
                    None,
                    None,
                    started,
                );
                return (
                    StatusCode::OK,
                    [(header::CONTENT_TYPE, "application/json")],
                    Body::from(body),
                )
                    .into_response();
            }
        }
    }

    let Some(target) = state.upstream.read().clone() else {
        record_simple_request(
            &state,
            "GET",
            "/v1/models",
            StatusCode::OK,
            false,
            remote_ip,
            api_key_name,
            None,
            None,
            None,
            started,
        );
        return (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/json")],
            Body::from(r#"{"object":"list","data":[]}"#),
        )
            .into_response();
    };

    proxy_list_models(
        &state,
        target.port,
        sanitize_model_name(&target.model_name),
        remote_ip,
        api_key_name,
        started,
    )
    .await
}

/// `POST /v1/chat/completions`
#[expect(
    clippy::too_many_lines,
    reason = "handles auth, request inspection, upstream streaming proxy, and telemetry observer"
)]
async fn chat_completions(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: axum::extract::Request,
) -> Response {
    let started = Instant::now();
    let remote_ip = Some(peer.ip().to_string());
    let (parts, body) = request.into_parts();
    let api_key_name = match check_auth(&parts.headers, &state) {
        Ok(name) => name,
        Err(response) => {
            record_simple_request(
                &state,
                "POST",
                "/v1/chat/completions",
                StatusCode::UNAUTHORIZED,
                false,
                remote_ip,
                None,
                None,
                None,
                Some("Invalid or missing API key".to_owned()),
                started,
            );
            return response;
        }
    };

    let body_bytes = match axum::body::to_bytes(body, usize::MAX).await {
        Ok(bytes) => bytes,
        Err(error) => {
            let msg = format!("body read failed: {error}");
            record_simple_request(
                &state,
                "POST",
                "/v1/chat/completions",
                StatusCode::BAD_REQUEST,
                false,
                remote_ip,
                api_key_name,
                None,
                None,
                Some(msg.clone()),
                started,
            );
            return json_error(StatusCode::BAD_REQUEST, &msg, "invalid_request");
        }
    };
    let meta = parse_chat_request_meta(&body_bytes);

    let (target, effective_model, host) = if let Some(host) = state.model_host.clone() {
        let requested = meta.model.clone().unwrap_or_default();
        if requested.is_empty() {
            let error = AutoLoadError::ModelRequired {
                available: host.available_aliases(),
            };
            let status = error.status();
            let msg = error.message();
            record_simple_request(
                &state,
                "POST",
                "/v1/chat/completions",
                status,
                meta.stream,
                remote_ip,
                api_key_name,
                meta.model.clone(),
                meta.request_params.clone(),
                Some(msg.clone()),
                started,
            );
            return json_error(status, &msg, error.kind());
        }
        let waiter = Arc::clone(&host);
        let wait_model = requested.clone();
        let ready = match tokio::task::spawn_blocking(move || waiter.ensure_chat_ready(&wait_model))
            .await
        {
            Ok(result) => result,
            Err(error) => Err(AutoLoadError::LaunchFailed {
                alias: requested.clone(),
                message: format!("auto-load worker failed: {error}"),
            }),
        };
        match ready {
            Ok(ready) => {
                let target = UpstreamTarget {
                    port: ready.port,
                    model_name: ready.model_name.clone(),
                };
                *state.upstream.write() = Some(target.clone());
                (target, Some(ready.model_name), Some(host))
            }
            Err(error) => {
                let status = error.status();
                let msg = error.message();
                record_simple_request(
                    &state,
                    "POST",
                    "/v1/chat/completions",
                    status,
                    meta.stream,
                    remote_ip,
                    api_key_name,
                    Some(requested),
                    meta.request_params.clone(),
                    Some(msg.clone()),
                    started,
                );
                return json_error(status, &msg, error.kind());
            }
        }
    } else {
        let Some(target) = state.upstream.read().clone() else {
            record_simple_request(
                &state,
                "POST",
                "/v1/chat/completions",
                StatusCode::SERVICE_UNAVAILABLE,
                meta.stream,
                remote_ip,
                api_key_name,
                meta.model.clone(),
                meta.request_params.clone(),
                Some("Basalt engine is not running".to_owned()),
                started,
            );
            return json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Basalt engine is not running",
                "service_unavailable",
            );
        };
        let effective_model = meta
            .model
            .clone()
            .or_else(|| sanitize_model_name(&target.model_name));
        (target, effective_model, None)
    };
    if let Some(host) = &host {
        host.note_chat_started();
    }
    let req_id = state.telemetry.alloc_id();
    state.telemetry.begin_in_flight(InFlightRequest {
        id: req_id,
        started_unix_ms: now_unix_ms(),
        method: "POST".to_owned(),
        path: "/v1/chat/completions".to_owned(),
        remote_ip: remote_ip.clone(),
        model: effective_model
            .clone()
            .unwrap_or_else(|| "local-model".to_owned()),
        stream: meta.stream,
        est_output_tokens: 0,
        first_token_unix_ms: None,
    });

    let url = format!("http://127.0.0.1:{}/v1/chat/completions", target.port);
    let forward_body = if host.is_some() {
        rewrite_chat_model_body(&body_bytes, &target.model_name)
    } else {
        body_bytes
    };
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());
    let upstream = match client
        .post(&url)
        .header(header::CONTENT_TYPE, "application/json")
        .body(forward_body)
        .send()
        .await
    {
        Ok(response) => response,
        Err(error) => {
            state.telemetry.end_in_flight(req_id);
            if let Some(host) = &host {
                host.note_chat_aborted();
            }
            let msg = format!("upstream unreachable: {error}");
            record_simple_request(
                &state,
                "POST",
                "/v1/chat/completions",
                StatusCode::BAD_GATEWAY,
                meta.stream,
                remote_ip,
                api_key_name,
                effective_model,
                meta.request_params,
                Some(msg.clone()),
                started,
            );
            return json_error(StatusCode::BAD_GATEWAY, &msg, "upstream_error");
        }
    };

    let status = upstream.status();
    let headers = copy_headers(upstream.headers());
    let observer = Arc::new(Mutex::new(ResponseTelemetryObserver::new(
        Arc::clone(&state.telemetry),
        req_id,
        "POST".to_owned(),
        "/v1/chat/completions".to_owned(),
        status.as_u16(),
        meta.stream,
        remote_ip,
        api_key_name,
        effective_model,
        meta.request_params,
        state.runtime_snapshot.read().clone(),
        started,
        host,
    )));
    let stream = upstream.bytes_stream().map(move |chunk| match chunk {
        Ok(bytes) => {
            observer.lock().observe_chunk(&bytes);
            Ok(bytes)
        }
        Err(error) => {
            let msg = format!("upstream stream error: {error}");
            observer.lock().observe_error(msg.clone());
            Err(std::io::Error::other(msg))
        }
    });

    let mut builder = axum::http::Response::builder().status(status);
    for (name, value) in &headers {
        builder = builder.header(name, value);
    }
    builder.body(Body::from_stream(stream)).unwrap_or_else(|_| {
        (
            StatusCode::BAD_GATEWAY,
            [(header::CONTENT_TYPE, "application/json")],
            Body::from(r#"{"error":{"message":"header build failed","type":"upstream_error"}}"#),
        )
            .into_response()
    })
}

/// Build the gateway router.
fn router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/v1/models", get(list_models))
        .route("/v1/chat/completions", post(chat_completions))
        .with_state(state)
}

/// Bind a listener on `127.0.0.1` and start serving in the background.
///
/// Passing `0` lets the OS pick an ephemeral port; the chosen port is available
/// from [`GatewayHandle::port`]. No API keys are configured, so the OpenAI
/// compatible routes stay open for local access.
///
/// # Errors
///
/// Returns [`GatewayError::Bind`] when the listener cannot be bound, or
/// [`GatewayError::Runtime`] when the background thread cannot be spawned.
pub fn start_gateway(bind_port: u16) -> Result<GatewayHandle, GatewayError> {
    start_gateway_on("127.0.0.1", bind_port, Vec::new())
}

/// Bind `host:port` and start serving in the background.
///
/// Passing `0` as the port lets the OS pick an ephemeral port; the chosen port
/// is available from [`GatewayHandle::port`]. `api_keys` seeds the bearer API
/// key allow-list; an empty list leaves the OpenAI compatible routes open.
///
/// # Errors
///
/// Returns [`GatewayError::Bind`] when the listener cannot be bound, or
/// [`GatewayError::Runtime`] when the background thread cannot be spawned.
pub fn start_gateway_on(
    host: &str,
    bind_port: u16,
    api_keys: Vec<String>,
) -> Result<GatewayHandle, GatewayError> {
    start_gateway_on_with_host(host, bind_port, api_keys, None)
}

/// Bind \`host:port\` with an optional desktop-side model host for auto-loading and
/// state-aware \`/v1/models\` responses.
///
/// # Errors
///
/// Returns [`GatewayError::Bind`] when the listener cannot be bound, or
/// [`GatewayError::Runtime`] when the background thread cannot be spawned.
pub fn start_gateway_on_with_host(
    host: &str,
    bind_port: u16,
    api_keys: Vec<String>,
    model_host: Option<Arc<dyn ModelHost>>,
) -> Result<GatewayHandle, GatewayError> {
    let listener = TcpListener::bind((host, bind_port))?;
    let port = listener.local_addr()?.port();
    listener.set_nonblocking(true)?;

    let upstream: Arc<RwLock<Option<UpstreamTarget>>> = Arc::new(RwLock::new(None));
    let keys: Arc<RwLock<Vec<GatewayKeyEntry>>> = Arc::new(RwLock::new(
        api_keys
            .into_iter()
            .enumerate()
            .map(|(idx, key)| GatewayKeyEntry {
                name: format!("Key {}", idx + 1),
                key,
            })
            .collect(),
    ));
    let runtime_snapshot: Arc<RwLock<Option<GatewayRuntimeSnapshot>>> = Arc::new(RwLock::new(None));
    let telemetry = Arc::new(TelemetryStore::default());
    let state = AppState {
        host: host.to_owned(),
        port,
        upstream: Arc::clone(&upstream),
        api_keys: Arc::clone(&keys),
        runtime_snapshot: Arc::clone(&runtime_snapshot),
        telemetry: Arc::clone(&telemetry),
        model_host,
    };

    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();

    let thread = thread::Builder::new().name("basalt-gateway".to_owned());
    let handle = thread
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .thread_name("basalt-gateway-worker")
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    let _ = ready_tx.send(Err(format!("runtime build failed: {error}")));
                    return;
                }
            };

            runtime.block_on(async move {
                let tokio_listener = match tokio::net::TcpListener::from_std(listener) {
                    Ok(listener) => listener,
                    Err(error) => {
                        let _ = ready_tx.send(Err(format!("listener conversion failed: {error}")));
                        return;
                    }
                };

                let app = router(state);
                let _ = ready_tx.send(Ok(()));
                let served = axum::serve(
                    tokio_listener,
                    app.into_make_service_with_connect_info::<SocketAddr>(),
                )
                .with_graceful_shutdown(async move {
                    let _ = shutdown_rx.await;
                });

                if let Err(error) = served.await {
                    log::error!("gateway serve error: {error}");
                }
            });
        })
        .map_err(|error| GatewayError::Runtime(format!("thread spawn failed: {error}")))?;

    match ready_rx.recv() {
        Ok(Ok(())) => {}
        Ok(Err(message)) => {
            let _ = handle.join();
            return Err(GatewayError::Runtime(message));
        }
        Err(error) => {
            let _ = handle.join();
            return Err(GatewayError::Runtime(format!(
                "gateway thread died: {error}"
            )));
        }
    }

    Ok(GatewayHandle {
        host: host.to_owned(),
        port,
        upstream,
        api_keys: keys,
        runtime_snapshot,
        telemetry,
        shutdown_tx: Some(shutdown_tx),
        thread_handle: Some(handle),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::Body,
        http::{HeaderValue, StatusCode, header},
        response::Response,
        routing::get,
    };
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    /// Start a mock engine that serves `/v1/models` and streams SSE chat chunks.
    async fn spawn_mock() -> (u16, tokio::task::JoinHandle<()>) {
        async fn models() -> Response {
            (
                StatusCode::OK,
                [(header::CONTENT_TYPE, "application/json")],
                Body::from(r#"{"object":"list","data":[{"id":"mock-model"}]}"#),
            )
                .into_response()
        }

        async fn chat() -> Response {
            let stream = futures_util::stream::iter(vec![
                Ok::<_, std::io::Error>(
                    "data: {\"choices\":[{\"delta\":{\"content\":\"he\"}}]}\n\n".to_owned(),
                ),
                Ok("data: {\"choices\":[{\"delta\":{\"content\":\"llo\"}}]}\n\n".to_owned()),
                Ok("data: [DONE]\n\n".to_owned()),
            ]);
            let builder = axum::http::Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "text/event-stream")
                .header(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
            builder
                .body(Body::from_stream(stream))
                .unwrap_or_else(|_| Response::new(Body::empty()))
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("mock bind");
        let port = listener.local_addr().expect("mock addr").port();
        let app = Router::new()
            .route("/v1/models", get(models))
            .route("/v1/chat/completions", post(chat));
        let handle = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("mock serve");
        });
        (port, handle)
    }

    async fn read_all(stream: &mut TcpStream) -> String {
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await.expect("read");
        String::from_utf8_lossy(&buf).into_owned()
    }

    async fn send_raw(port: u16, request: &str) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("connect");
        stream.write_all(request.as_bytes()).await.expect("write");
        stream.flush().await.expect("flush");
        read_all(&mut stream).await
    }

    #[tokio::test]
    async fn models_returns_empty_list_when_idle() {
        let (port, mock) = spawn_mock().await;
        let mut gateway = start_gateway(0).expect("gateway");
        gateway.set_upstream(Some(UpstreamTarget {
            port,
            model_name: "mock-model".to_owned(),
        }));
        gateway.set_upstream(None);

        let mut stream = TcpStream::connect(("127.0.0.1", gateway.port()))
            .await
            .expect("connect");
        stream
            .write_all(b"GET /v1/models HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .expect("write");
        stream.flush().await.expect("flush");
        let body = read_all(&mut stream).await;

        assert!(body.starts_with("HTTP/1.1 200"), "{body}");
        assert!(body.contains(r#"{"object":"list","data":[]}"#), "{body}");

        gateway.shutdown();
        mock.abort();
    }

    #[tokio::test]
    async fn chat_returns_503_when_idle() {
        let mut gateway = start_gateway(0).expect("gateway");
        assert_eq!(gateway.upstream(), None);

        let mut stream = TcpStream::connect(("127.0.0.1", gateway.port()))
            .await
            .expect("connect");
        let request = "POST /v1/chat/completions HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
        stream.write_all(request.as_bytes()).await.expect("write");
        stream.flush().await.expect("flush");
        let body = read_all(&mut stream).await;

        assert!(body.starts_with("HTTP/1.1 503"), "{body}");
        assert!(body.contains("Basalt engine is not running"), "{body}");
        assert!(body.contains("service_unavailable"), "{body}");

        gateway.shutdown();
    }

    #[tokio::test]
    async fn proxies_models_and_streaming_chat_to_mock_upstream() {
        let (port, mock) = spawn_mock().await;
        let mut gateway = start_gateway(0).expect("gateway");
        gateway.set_upstream(Some(UpstreamTarget {
            port,
            model_name: "mock-model".to_owned(),
        }));
        assert_eq!(gateway.upstream().map(|t| t.port), Some(port));

        // health reports readiness
        let mut stream = TcpStream::connect(("127.0.0.1", gateway.port()))
            .await
            .expect("connect");
        stream
            .write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .expect("write");
        stream.flush().await.expect("flush");
        let health = read_all(&mut stream).await;
        assert!(health.contains(r#""upstream_ready":1"#), "{health}");
        assert!(health.contains(r#""model":"mock-model""#), "{health}");

        // models proxy
        let mut stream = TcpStream::connect(("127.0.0.1", gateway.port()))
            .await
            .expect("connect");
        stream
            .write_all(b"GET /v1/models HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .expect("write");
        stream.flush().await.expect("flush");
        let models = read_all(&mut stream).await;
        assert!(models.starts_with("HTTP/1.1 200"), "{models}");
        assert!(models.contains("mock-model"), "{models}");

        // streaming chat proxy
        let mut stream = TcpStream::connect(("127.0.0.1", gateway.port()))
            .await
            .expect("connect");
        let request = "POST /v1/chat/completions HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}";
        stream.write_all(request.as_bytes()).await.expect("write");
        stream.flush().await.expect("flush");
        let chat = read_all(&mut stream).await;
        assert!(chat.starts_with("HTTP/1.1 200"), "{chat}");
        assert!(chat.contains("text/event-stream"), "{chat}");
        assert!(chat.contains("data: [DONE]"), "{chat}");
        assert!(chat.contains(r#""content":"he""#), "{chat}");

        gateway.shutdown();
        let _ = tokio::time::timeout(Duration::from_millis(500), mock).await;
    }

    #[tokio::test]
    async fn enforces_bearer_api_key_when_configured() {
        let (port, mock) = spawn_mock().await;
        let mut gateway =
            start_gateway_on("127.0.0.1", 0, vec!["sk-basalt-secret".to_owned()]).expect("gateway");
        gateway.set_upstream(Some(UpstreamTarget {
            port,
            model_name: "mock-model".to_owned(),
        }));
        assert_eq!(gateway.host(), "127.0.0.1");
        assert_eq!(gateway.api_keys(), vec!["sk-basalt-secret".to_owned()]);

        // /health stays open even with keys configured.
        let health = send_raw(
            gateway.port(),
            "GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(health.starts_with("HTTP/1.1 200"), "{health}");

        // /v1/models without a key is rejected.
        let anonymous = send_raw(
            gateway.port(),
            "GET /v1/models HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(anonymous.starts_with("HTTP/1.1 401"), "{anonymous}");
        assert!(
            anonymous.contains("Invalid or missing API key"),
            "{anonymous}"
        );
        assert!(anonymous.contains("authentication_error"), "{anonymous}");

        // /v1/models with the wrong key is rejected.
        let wrong = send_raw(
            gateway.port(),
            "GET /v1/models HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer nope\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(wrong.starts_with("HTTP/1.1 401"), "{wrong}");

        // /v1/models with the right key succeeds.
        let authorized = send_raw(
            gateway.port(),
            "GET /v1/models HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer sk-basalt-secret\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(authorized.starts_with("HTTP/1.1 200"), "{authorized}");
        assert!(authorized.contains("mock-model"), "{authorized}");

        // /v1/chat/completions is protected too.
        let chat = send_raw(
            gateway.port(),
            "POST /v1/chat/completions HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
        )
        .await;
        assert!(chat.starts_with("HTTP/1.1 401"), "{chat}");

        // Hot-reloading an empty allow-list re-opens the routes immediately.
        gateway.set_api_keys(Vec::new());
        assert!(gateway.api_keys().is_empty());
        let reopened = send_raw(
            gateway.port(),
            "GET /v1/models HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(reopened.starts_with("HTTP/1.1 200"), "{reopened}");
        assert!(reopened.contains("mock-model"), "{reopened}");

        gateway.shutdown();
        mock.abort();
    }

    #[tokio::test]
    async fn in_flight_chat_tracking_spans_external_requests() {
        // Mock upstream that holds the response open briefly so the in-flight window stays
        // observable while an external (non-built-in-chat) client drives the request directly.
        async fn slow_chat() -> Response {
            tokio::time::sleep(Duration::from_millis(400)).await;
            let stream = futures_util::stream::iter(vec![
                Ok::<_, std::io::Error>(
                    "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n".to_owned(),
                ),
                Ok("data: [DONE]\n\n".to_owned()),
            ]);
            let builder = axum::http::Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "text/event-stream");
            builder
                .body(Body::from_stream(stream))
                .unwrap_or_else(|_| Response::new(Body::empty()))
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("mock bind");
        let mock_port = listener.local_addr().expect("mock addr").port();
        let app = Router::new().route("/v1/chat/completions", post(slow_chat));
        let mock = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("mock serve");
        });

        let mut gateway = start_gateway(0).expect("gateway");
        gateway.set_upstream(Some(UpstreamTarget {
            port: mock_port,
            model_name: "mock-model".to_owned(),
        }));
        assert!(!gateway.has_in_flight_chat_requests());

        // The external client sends a chat request over a raw socket, exactly like a
        // third-party OpenAI-compatible caller hitting the local gateway.
        let mut stream = TcpStream::connect(("127.0.0.1", gateway.port()))
            .await
            .expect("connect");
        stream
            .write_all(
                b"POST /v1/chat/completions HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
            )
            .await
            .expect("write");
        stream.flush().await.expect("flush");

        for _ in 0..80 {
            if gateway.has_in_flight_chat_requests() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            gateway.has_in_flight_chat_requests(),
            "external chat request must be tracked in flight"
        );
        assert_eq!(gateway.in_flight_requests().len(), 1);

        // Reading the response to completion finalizes the request and clears the flag.
        let body = read_all(&mut stream).await;
        assert!(body.contains("data: [DONE]"), "{body}");
        for _ in 0..80 {
            if !gateway.has_in_flight_chat_requests() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(!gateway.has_in_flight_chat_requests());
        assert!(gateway.in_flight_requests().is_empty());

        gateway.shutdown();
        let _ = tokio::time::timeout(Duration::from_millis(500), mock).await;
    }

    #[test]
    fn drop_shuts_gateway_down() {
        let port = {
            let gateway = start_gateway(0).expect("gateway");
            gateway.port()
        };
        // Listener should be released once the handle is dropped.
        let rebind = TcpListener::bind(("127.0.0.1", port));
        assert!(rebind.is_ok());
    }

    #[derive(Clone, Default)]
    struct MockHostState {
        view: Option<ModelsView>,
        aliases: Vec<String>,
        ensure_result: Option<Result<ReadyTarget, AutoLoadError>>,
        started: u32,
        aborted: u32,
        completed: Vec<(Option<String>, bool)>,
    }

    #[derive(Clone)]
    struct MockHost {
        state: Arc<Mutex<MockHostState>>,
    }

    impl MockHost {
        fn new() -> Self {
            Self {
                state: Arc::new(Mutex::new(MockHostState::default())),
            }
        }

        fn set_view(&self, view: ModelsView, aliases: Vec<String>) {
            let mut state = self.state.lock();
            state.view = Some(view);
            state.aliases = aliases;
        }

        fn set_ensure(&self, result: Result<ReadyTarget, AutoLoadError>) {
            self.state.lock().ensure_result = Some(result);
        }
    }

    impl ModelHost for MockHost {
        fn ensure_chat_ready(&self, _requested_model: &str) -> Result<ReadyTarget, AutoLoadError> {
            self.state.lock().ensure_result.clone().unwrap_or_else(|| {
                Err(AutoLoadError::Conflict {
                    message: "no mock ensure result".to_owned(),
                })
            })
        }

        fn models_view(&self) -> ModelsView {
            self.state
                .lock()
                .view
                .clone()
                .unwrap_or_else(|| ModelsView::Static {
                    aliases: self.state.lock().aliases.clone(),
                })
        }

        fn available_aliases(&self) -> Vec<String> {
            self.state.lock().aliases.clone()
        }

        fn note_chat_started(&self) {
            self.state.lock().started += 1;
        }

        fn note_chat_completed(&self, model_alias: Option<&str>, success: bool, _unix_ms: u64) {
            self.state
                .lock()
                .completed
                .push((model_alias.map(str::to_owned), success));
        }

        fn note_chat_aborted(&self) {
            self.state.lock().aborted += 1;
        }
    }

    #[derive(Clone)]
    struct CaptureMockState {
        sink: Arc<Mutex<Option<Vec<u8>>>>,
        status: StatusCode,
        body: &'static str,
    }

    async fn spawn_capture_mock() -> (
        u16,
        Arc<Mutex<Option<Vec<u8>>>>,
        tokio::task::JoinHandle<()>,
    ) {
        spawn_capture_mock_with(
            StatusCode::OK,
            r#"{"id":"chatcmpl-1","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":2,"total_tokens":7}}"#,
        )
        .await
    }

    async fn spawn_capture_mock_with(
        status: StatusCode,
        response_body: &'static str,
    ) -> (
        u16,
        Arc<Mutex<Option<Vec<u8>>>>,
        tokio::task::JoinHandle<()>,
    ) {
        async fn chat_capture(
            axum::extract::State(state): axum::extract::State<CaptureMockState>,
            body: axum::body::Bytes,
        ) -> Response {
            *state.sink.lock() = Some(body.to_vec());
            (
                state.status,
                [(header::CONTENT_TYPE, "application/json")],
                Body::from(state.body),
            )
                .into_response()
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("capture mock bind");
        let port = listener.local_addr().expect("capture mock addr").port();
        let sink: Arc<Mutex<Option<Vec<u8>>>> = Arc::new(Mutex::new(None));
        let app = Router::new()
            .route("/v1/chat/completions", post(chat_capture))
            .with_state(CaptureMockState {
                sink: Arc::clone(&sink),
                status,
                body: response_body,
            });
        let handle = tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("capture mock serve");
        });
        (port, sink, handle)
    }

    async fn spawn_models_mock(body: &'static str) -> (u16, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("models mock bind");
        let port = listener.local_addr().expect("models mock addr").port();
        let app = Router::new().route(
            "/v1/models",
            get(move || async move {
                (
                    StatusCode::OK,
                    [(header::CONTENT_TYPE, "application/json")],
                    Body::from(body),
                )
            }),
        );
        let handle = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("models mock serve");
        });
        (port, handle)
    }

    fn chat_request_for(body: &str) -> String {
        format!(
            "POST /v1/chat/completions HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        )
    }

    async fn wait_for_completed(host: &MockHost, count: usize) {
        for _ in 0..60 {
            if host.state.lock().completed.len() >= count {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn model_host_drives_models_errors_canonical_rewrite_and_success_callback() {
        let (mock_port, sink, mock) = spawn_capture_mock().await;
        let host = MockHost::new();
        host.set_view(
            ModelsView::Static {
                aliases: vec!["qwen4".to_owned(), "llama3".to_owned()],
            },
            vec!["qwen4".to_owned()],
        );
        let host_for_gateway: Arc<dyn ModelHost> = Arc::new(host.clone());
        let mut gateway =
            start_gateway_on_with_host("127.0.0.1", 0, Vec::new(), Some(host_for_gateway))
                .expect("gateway");
        let port = gateway.port();

        // Idle /v1/models returns only enabled aliases in the minimal OpenAI shape.
        let models = send_raw(
            port,
            "GET /v1/models HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(models.starts_with("HTTP/1.1 200"), "{models}");
        assert!(models.contains(r#""id":"qwen4""#), "{models}");
        assert!(models.contains(r#""id":"llama3""#), "{models}");
        assert!(models.contains(r#""owned_by":"basalt-ui""#), "{models}");
        assert!(!models.contains("x_basalt"), "{models}");
        assert!(!models.contains("context_length"), "{models}");
        assert!(!models.contains("model_path"), "{models}");

        // Missing model is a 400 that lists available aliases.
        let missing = send_raw(
            port,
            "POST /v1/chat/completions HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
        )
        .await;
        assert!(missing.starts_with("HTTP/1.1 400"), "{missing}");
        assert!(missing.contains("available aliases: qwen4"), "{missing}");

        // Unknown model is a 400 with the available alias list too.
        host.set_ensure(Err(AutoLoadError::UnknownModel {
            requested: "gpt-4o".to_owned(),
            available: vec!["qwen4".to_owned()],
        }));
        let unknown_body = r#"{"model":"gpt-4o","messages":[]}"#;
        let unknown_req = format!(
            "POST /v1/chat/completions HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            unknown_body.len(),
            unknown_body
        );
        let unknown = send_raw(port, &unknown_req).await;
        assert!(unknown.starts_with("HTTP/1.1 400"), "{unknown}");
        assert!(unknown.contains("available aliases: qwen4"), "{unknown}");

        // Host conflict maps to 409 with explicit error type.
        host.set_ensure(Err(AutoLoadError::Conflict {
            message: "model 'other' is currently loading".to_owned(),
        }));
        let conflict = send_raw(port, &unknown_req).await;
        assert!(conflict.starts_with("HTTP/1.1 409"), "{conflict}");
        assert!(conflict.contains("model_conflict"), "{conflict}");
        assert!(conflict.contains("currently loading"), "{conflict}");

        // Auto-load success: request alias matches case-insensitively, body model is rewritten to
        // the canonical alias, and the success callback sees both token counts.
        host.set_ensure(Ok(ReadyTarget {
            port: mock_port,
            model_name: "Qwen4".to_owned(),
        }));
        let chat_body = r#"{"model":"QWEN4","messages":[{"role":"user","content":"hi"}]}"#;
        let chat_req = format!(
            "POST /v1/chat/completions HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            chat_body.len(),
            chat_body
        );
        let chat = send_raw(port, &chat_req).await;
        assert!(chat.starts_with("HTTP/1.1 200"), "{chat}");
        let captured: serde_json::Value =
            serde_json::from_slice(sink.lock().as_deref().expect("captured body"))
                .expect("captured JSON");
        assert_eq!(captured["model"], "Qwen4");
        assert_eq!(gateway.summary().total_requests, 5);

        // Give the body stream a moment to drop and commit its observer callback.
        for _ in 0..40 {
            if !host.state.lock().completed.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        {
            let state = host.state.lock();
            assert_eq!(state.started, 1);
            assert_eq!(state.aborted, 0);
            assert_eq!(state.completed, vec![(Some("Qwen4".to_owned()), true)]);
        }

        gateway.shutdown();
        mock.abort();
    }

    #[tokio::test]
    #[expect(
        clippy::too_many_lines,
        clippy::significant_drop_tightening,
        reason = "covers timeout, launch failure, raw models pass-through, and token criteria"
    )]
    async fn model_host_maps_load_failures_passes_ready_models_raw_and_flags_non_success_tokens() {
        let host = MockHost::new();
        host.set_view(
            ModelsView::Static {
                aliases: vec!["qwen4".to_owned()],
            },
            vec!["qwen4".to_owned()],
        );
        let host_for_gateway: Arc<dyn ModelHost> = Arc::new(host.clone());
        let mut gateway =
            start_gateway_on_with_host("127.0.0.1", 0, Vec::new(), Some(host_for_gateway))
                .expect("gateway");
        let port = gateway.port();
        let chat_body = r#"{"model":"qwen4","messages":[{"role":"user","content":"hi"}]}"#;
        let chat_req = chat_request_for(chat_body);

        // Timeout from the host maps to 503 and records telemetry with the error.
        host.set_ensure(Err(AutoLoadError::Timeout {
            alias: "qwen4".to_owned(),
            timeout_secs: 180,
        }));
        let timeout = send_raw(port, &chat_req).await;
        assert!(timeout.starts_with("HTTP/1.1 503"), "{timeout}");
        assert!(timeout.contains("model_load_timeout"), "{timeout}");
        assert!(timeout.contains("timed out after 180s"), "{timeout}");
        let record = gateway.recent_requests(1).remove(0);
        assert_eq!(record.path, "/v1/chat/completions");
        assert_eq!(record.status, 503);
        assert_eq!(record.model.as_deref(), Some("qwen4"));
        assert!(
            record
                .error
                .as_deref()
                .is_some_and(|error| error.contains("timed out after 180s"))
        );

        // Launch failure maps to 502 and records telemetry.
        host.set_ensure(Err(AutoLoadError::LaunchFailed {
            alias: "qwen4".to_owned(),
            message: "spawn exploded".to_owned(),
        }));
        let failed = send_raw(port, &chat_req).await;
        assert!(failed.starts_with("HTTP/1.1 502"), "{failed}");
        assert!(failed.contains("model_load_failed"), "{failed}");
        assert!(failed.contains("spawn exploded"), "{failed}");
        let record = gateway.recent_requests(1).remove(0);
        assert_eq!(record.status, 502);
        assert!(
            record
                .error
                .as_deref()
                .is_some_and(|error| error.contains("spawn exploded"))
        );
        {
            let state = host.state.lock();
            assert_eq!(state.started, 0, "failed requests must not count in flight");
            assert_eq!(state.aborted, 0);
            assert!(state.completed.is_empty());
        }

        // Ready state proxies the engine's /v1/models body completely unchanged.
        let raw_models = r#"{"object":"list","custom":"keep-me","data":[{"id":"Qwen4","context_length":123,"supported_efforts":["low","high"],"x_basalt":{"schema_version":7}}]}"#;
        let (models_port, models_mock) = spawn_models_mock(raw_models).await;
        host.set_view(
            ModelsView::PassThrough { port: models_port },
            vec!["Qwen4".to_owned()],
        );
        let models = send_raw(
            port,
            "GET /v1/models HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(models.starts_with("HTTP/1.1 200"), "{models}");
        assert!(models.contains(raw_models), "{models}");
        assert!(!models.contains(r#""owned_by":"basalt-ui""#), "{models}");
        let health = send_raw(
            port,
            "GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(health.starts_with("HTTP/1.1 200"), "{health}");
        {
            let state = host.state.lock();
            assert_eq!(
                state.started, 0,
                "models/health probes are not chat activity"
            );
            assert!(state.completed.is_empty());
            assert_eq!(state.aborted, 0);
        }

        // 2xx with zero completion tokens is NOT a successful token-producing request.
        let (zero_port, _zero_sink, zero_mock) = spawn_capture_mock_with(
            StatusCode::OK,
            r#"{"id":"chatcmpl-zero","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"length"}],"usage":{"prompt_tokens":5,"completion_tokens":0,"total_tokens":5}}"#,
        )
        .await;
        host.set_ensure(Ok(ReadyTarget {
            port: zero_port,
            model_name: "qwen4".to_owned(),
        }));
        let zero = send_raw(port, &chat_req).await;
        assert!(zero.starts_with("HTTP/1.1 200"), "{zero}");
        wait_for_completed(&host, 1).await;
        {
            let state = host.state.lock();
            assert_eq!(state.started, 1);
            assert_eq!(state.completed, vec![(Some("qwen4".to_owned()), false)]);
            assert_eq!(state.aborted, 0);
        }

        // Non-2xx upstream responses are never successful, even with positive token counts.
        let (error_port, _error_sink, error_mock) = spawn_capture_mock_with(
            StatusCode::INTERNAL_SERVER_ERROR,
            r#"{"error":{"message":"boom"},"usage":{"prompt_tokens":5,"completion_tokens":2}}"#,
        )
        .await;
        host.set_ensure(Ok(ReadyTarget {
            port: error_port,
            model_name: "qwen4".to_owned(),
        }));
        let error_response = send_raw(port, &chat_req).await;
        assert!(
            error_response.starts_with("HTTP/1.1 500"),
            "{error_response}"
        );
        wait_for_completed(&host, 2).await;
        {
            let state = host.state.lock();
            assert_eq!(state.started, 2);
            assert_eq!(
                state.completed,
                vec![
                    (Some("qwen4".to_owned()), false),
                    (Some("qwen4".to_owned()), false),
                ]
            );
            assert_eq!(state.aborted, 0);
        }

        gateway.shutdown();
        models_mock.abort();
        zero_mock.abort();
        error_mock.abort();
    }
}
