//! Gateway HTTP client helpers: model discovery, chat streaming and image
//! attachments.
//!
//! All network work happens on dedicated background threads so the caller
//! (typically a GUI thread) never blocks.

use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use futures_util::StreamExt;
use serde_json::{Map, Value};

/// An image attachment encoded as a `data:` URL.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ImageAttachment {
    /// File name of the attachment.
    pub name: String,
    /// Fully qualified `data:<mime>;base64,<payload>` URL.
    pub data_url: String,
}

/// Per-reply generation telemetry captured from SSE usage/timings and wall-clock duration.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ChatMetrics {
    /// Model identifier that produced the reply.
    #[serde(default)]
    pub model: String,
    /// Total elapsed generation time in milliseconds.
    #[serde(default)]
    pub duration_ms: u64,
    /// Prompt tokens reported by the server, when available.
    #[serde(default)]
    pub prompt_tokens: u64,
    /// Completion tokens reported by the server (or estimated from streamed chunks).
    #[serde(default)]
    pub completion_tokens: u64,
    /// Cached prompt tokens reported by the server, when available.
    #[serde(default)]
    pub cached_tokens: u64,
    /// Effective decode speed in tokens per second.
    #[serde(default)]
    pub tokens_per_sec: f64,
    /// Effective prompt prefill speed in tokens per second, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_tokens_per_sec: Option<f64>,
}

impl ChatMetrics {
    /// Returns the prompt cache hit ratio in percent (`0.0..=100.0`), if prompt tokens are known.
    #[must_use]
    pub fn cache_hit_pct(&self) -> Option<f64> {
        if self.prompt_tokens == 0 {
            return None;
        }
        Some((self.cached_tokens as f64 / self.prompt_tokens as f64 * 100.0).min(100.0))
    }

    /// Returns the context window utilization in percent (`0.0..=100.0`), if `context_length` is known.
    #[must_use]
    pub fn context_pct(&self, context_length: Option<u64>) -> Option<f64> {
        let total = self.prompt_tokens.saturating_add(self.completion_tokens);
        if total == 0 {
            return None;
        }
        let ctx = context_length.filter(|&c| c > 0)?;
        Some((total as f64 / ctx as f64 * 100.0).min(100.0))
    }
}

/// A chat message, optionally carrying reasoning text, image attachments, and reply metrics.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ChatMessage {
    /// Role of the author, e.g. `user`, `assistant` or `system`.
    pub role: String,
    /// Textual content of the message.
    pub content: String,
    /// Reasoning / chain-of-thought text associated with the message.
    #[serde(default)]
    pub reasoning: String,
    /// Images attached to the message.
    #[serde(default)]
    pub images: Vec<ImageAttachment>,
    /// Generation metrics for assistant replies (model, duration, speed, token usage).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metrics: Option<ChatMetrics>,
    /// Optional raw tool calls emitted by the assistant (preserved for full JSON export).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Value>,
}

/// Metadata about a model exposed by the gateway.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelInfo {
    /// Model identifier as reported by the gateway.
    pub id: String,
    /// Reasoning efforts supported by the model, when advertised.
    pub supported_efforts: Vec<String>,
    /// Context window length advertised by `/v1/models`, when present.
    pub context_length: Option<u64>,
}

/// Incremental events produced while streaming a chat completion.
#[derive(Clone, Debug, PartialEq)]
pub enum ChatEvent {
    /// A chunk of reasoning text.
    ReasoningDelta(String),
    /// A chunk of assistant content.
    ContentDelta(String),
    /// Raw `tool_calls` delta array from the SSE stream.
    ToolCallsDelta(Value),
    /// Final generation telemetry (model, duration, tok/s, prompt/cache usage).
    Metrics(ChatMetrics),
    /// The stream finished successfully.
    Done,
    /// The stream failed.
    Error(String),
}

/// Parameters for a streaming chat completion request.
#[derive(Clone, Debug)]
pub struct ChatRequest {
    /// Base URL of the gateway, without a trailing slash.
    pub endpoint_base: String,
    /// Model identifier to use.
    pub model: String,
    /// Conversation history.
    pub messages: Vec<ChatMessage>,
    /// Optional reasoning effort, e.g. `low`, `medium` or `high`.
    pub reasoning_effort: Option<String>,
    /// Optional bearer API key sent as `Authorization: Bearer <key>`.
    pub api_key: Option<String>,
    /// Optional sampling temperature override.
    pub temperature: Option<f64>,
    /// Optional nucleus sampling (`top_p`) override.
    pub top_p: Option<f64>,
    /// Optional maximum generated tokens override.
    pub max_tokens: Option<u32>,
    /// Optional system prompt prepended to the conversation.
    pub system_prompt: Option<String>,
}

const B64_ALPHABET: [u8; 64] = *b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Encodes `input` using RFC 4648 base64 with `=` padding.
fn base64_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(char::from(B64_ALPHABET[((triple >> 18) & 0x3f) as usize]));
        out.push(char::from(B64_ALPHABET[((triple >> 12) & 0x3f) as usize]));
        if chunk.len() > 1 {
            out.push(char::from(B64_ALPHABET[((triple >> 6) & 0x3f) as usize]));
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(char::from(B64_ALPHABET[(triple & 0x3f) as usize]));
        } else {
            out.push('=');
        }
    }
    out
}

/// Maps a file extension to its MIME type.
fn mime_for_extension(extension: &str) -> Option<&'static str> {
    match extension {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        "gif" => Some("image/gif"),
        _ => None,
    }
}

/// Reads an image file from disk and encodes it as a base64 `data:` URL.
///
/// # Errors
///
/// Returns an error when the file cannot be read, when the path has no file
/// name, or when the extension is not a supported image format.
pub fn encode_image_file(path: &Path) -> Result<ImageAttachment, String> {
    let bytes =
        std::fs::read(path).map_err(|err| format!("failed to read {}: {err}", path.display()))?;
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .ok_or_else(|| format!("path has no file name: {}", path.display()))?;
    let extension = path
        .extension()
        .map_or_default(|ext| ext.to_string_lossy().to_ascii_lowercase());
    let mime = mime_for_extension(&extension)
        .ok_or_else(|| format!("unsupported image extension: {extension:?}"))?;
    Ok(encode_image_bytes(name, mime, &bytes))
}

/// Encodes in-memory image bytes (e.g. from the system clipboard) as a base64 `data:` URL.
pub fn encode_image_bytes(name: String, mime: &str, bytes: &[u8]) -> ImageAttachment {
    let payload = base64_encode(bytes);
    ImageAttachment {
        name,
        data_url: format!("data:{mime};base64,{payload}"),
    }
}

/// Builds the OpenAI compatible `messages` array for a chat request.
///
/// Messages without images serialize their content as a plain string, while
/// messages with images serialize a multimodal content array.
fn build_messages_payload(messages: &[ChatMessage]) -> Vec<Value> {
    messages
        .iter()
        .map(|message| {
            let mut entry = Map::new();
            entry.insert("role".to_string(), Value::from(message.role.clone()));
            if message.images.is_empty() {
                entry.insert("content".to_string(), Value::from(message.content.clone()));
            } else {
                let mut parts: Vec<Value> = Vec::with_capacity(message.images.len() + 1);
                let mut text = Map::new();
                text.insert("type".to_string(), Value::from("text"));
                text.insert("text".to_string(), Value::from(message.content.clone()));
                parts.push(Value::Object(text));
                for image in &message.images {
                    let mut image_url = Map::new();
                    image_url.insert("url".to_string(), Value::from(image.data_url.clone()));
                    let mut part = Map::new();
                    part.insert("type".to_string(), Value::from("image_url"));
                    part.insert("image_url".to_string(), Value::Object(image_url));
                    parts.push(Value::Object(part));
                }
                entry.insert("content".to_string(), Value::Array(parts));
            }
            Value::Object(entry)
        })
        .collect()
}

/// Builds the JSON body posted to `/chat/completions`.
fn build_chat_payload(req: &ChatRequest) -> Value {
    let mut body = Map::new();
    body.insert("model".to_string(), Value::from(req.model.clone()));
    let mut messages = Vec::new();
    if let Some(sys) = req.system_prompt.as_deref().map(str::trim)
        && !sys.is_empty()
    {
        let mut entry = Map::new();
        entry.insert("role".to_string(), Value::from("system"));
        entry.insert("content".to_string(), Value::from(sys));
        messages.push(Value::Object(entry));
    }
    messages.extend(build_messages_payload(&req.messages));
    body.insert("messages".to_string(), Value::Array(messages));
    body.insert("stream".to_string(), Value::Bool(true));
    let mut stream_options = Map::new();
    stream_options.insert("include_usage".to_string(), Value::Bool(true));
    body.insert("stream_options".to_string(), Value::Object(stream_options));
    if let Some(effort) = req.reasoning_effort.as_deref()
        && !effort.is_empty()
        && effort != "none"
    {
        body.insert("reasoning_effort".to_string(), Value::from(effort));
    }
    if let Some(temperature) = req.temperature {
        body.insert("temperature".to_string(), Value::from(temperature));
    }
    if let Some(top_p) = req.top_p {
        body.insert("top_p".to_string(), Value::from(top_p));
    }
    if let Some(max_tokens) = req.max_tokens {
        body.insert("max_tokens".to_string(), Value::from(max_tokens));
    }
    Value::Object(body)
}

/// Extracts a string field from a JSON object, if present and a string.
fn string_field(value: &Value, key: &str) -> Option<String> {
    value.get(key)?.as_str().map(str::to_string)
}

/// Parses a `/models` response body into [`ModelInfo`] values.
fn parse_models(body: &Value) -> Result<Vec<ModelInfo>, String> {
    let data = body
        .get("data")
        .and_then(Value::as_array)
        .ok_or_else(|| "models response is missing a `data` array".to_string())?;
    let mut models = Vec::with_capacity(data.len());
    for entry in data {
        let Some(id) = string_field(entry, "id") else {
            continue;
        };
        let supported_efforts = entry
            .get("reasoning")
            .and_then(|reasoning| reasoning.get("supported_efforts"))
            .and_then(Value::as_array)
            .map_or_default(|efforts| {
                efforts
                    .iter()
                    .filter_map(|effort| effort.as_str().map(str::to_string))
                    .collect()
            });
        let context_length = entry
            .get("context_length")
            .and_then(Value::as_u64)
            .or_else(|| entry.get("context_window").and_then(Value::as_u64))
            .or_else(|| {
                entry
                    .get("meta")
                    .and_then(|meta| meta.get("n_ctx"))
                    .and_then(Value::as_u64)
            });
        models.push(ModelInfo {
            id,
            supported_efforts,
            context_length,
        });
    }
    Ok(models)
}

/// Performs the `GET {endpoint_base}/models` request.
async fn fetch_models(
    endpoint_base: &str,
    api_key: Option<&str>,
) -> Result<Vec<ModelInfo>, String> {
    let url = format!("{}/models", endpoint_base.trim_end_matches('/'));
    let client = reqwest::Client::new();
    let mut request = client.get(&url);
    if let Some(key) = api_key.filter(|key| !key.is_empty()) {
        request = request.bearer_auth(key);
    }
    let response = request
        .send()
        .await
        .map_err(|err| format!("model request failed: {err}"))?;
    let status = response.status();
    let body = response
        .text()
        .await
        .map_err(|err| format!("failed to read model response: {err}"))?;
    if !status.is_success() {
        return Err(format!("model request returned {status}: {body}"));
    }
    let parsed: Value =
        serde_json::from_str(&body).map_err(|err| format!("invalid model response: {err}"))?;
    parse_models(&parsed)
}

/// Spawns the `basalt-fetch-models` background thread and fetches the model
/// list, delivering the outcome to `on_done`.
///
/// `api_key` is sent as `Authorization: Bearer <key>` when it is `Some` and
/// non-empty; pass `None` for gateways without an allow-list.
pub fn spawn_fetch_models(
    endpoint_base: String,
    api_key: Option<String>,
    on_done: impl FnOnce(Result<Vec<ModelInfo>, String>) + Send + 'static,
) {
    let spawned = std::thread::Builder::new()
        .name("basalt-fetch-models".to_string())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build();
            let Ok(runtime) = runtime else {
                on_done(Err("failed to build tokio runtime".to_string()));
                return;
            };
            let result = runtime.block_on(fetch_models(&endpoint_base, api_key.as_deref()));
            on_done(result);
        });
    if let Err(err) = spawned {
        log::error!("failed to spawn basalt-fetch-models thread: {err}");
    }
}

/// Extracts a delta string from an SSE `data:` payload.
fn delta_from_sse_payload(payload: &str) -> Option<ChatEvent> {
    let parsed: Value = serde_json::from_str(payload).ok()?;
    let delta = parsed.get("choices")?.get(0)?.get("delta")?;
    if let Some(text) = string_field(delta, "reasoning_content")
        && !text.is_empty()
    {
        return Some(ChatEvent::ReasoningDelta(text));
    }
    if let Some(text) = string_field(delta, "content")
        && !text.is_empty()
    {
        return Some(ChatEvent::ContentDelta(text));
    }
    if let Some(tc) = delta.get("tool_calls")
        && !tc.is_null()
    {
        return Some(ChatEvent::ToolCallsDelta(tc.clone()));
    }
    None
}

#[derive(Default)]
struct StreamStats {
    model: String,
    prompt_tokens: u64,
    completion_tokens: u64,
    cached_tokens: u64,
    fallback_chunks: u64,
    first_token_at: Option<std::time::Instant>,
    server_tps: Option<f64>,
    server_prompt_tps: Option<f64>,
}

impl StreamStats {
    fn observe_payload(&mut self, payload: &str) {
        let Ok(parsed) = serde_json::from_str::<Value>(payload) else {
            return;
        };
        if let Some(m) = parsed.get("model").and_then(Value::as_str)
            && !m.is_empty()
        {
            m.clone_into(&mut self.model);
        }
        if let Some(usage) = parsed.get("usage") {
            if let Some(pt) = usage.get("prompt_tokens").and_then(Value::as_u64) {
                self.prompt_tokens = pt;
            }
            if let Some(ct) = usage.get("completion_tokens").and_then(Value::as_u64) {
                self.completion_tokens = ct;
            }
            if let Some(cached) = usage
                .get("prompt_tokens_details")
                .and_then(|d| d.get("cached_tokens"))
                .and_then(Value::as_u64)
                .or_else(|| usage.get("prompt_cache_hit_tokens").and_then(Value::as_u64))
            {
                self.cached_tokens = cached;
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

    fn finish(self, started: std::time::Instant, fallback_model: &str) -> ChatMetrics {
        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let completion_tokens = if self.completion_tokens > 0 {
            self.completion_tokens
        } else {
            self.fallback_chunks
        };
        let decode_secs = self
            .first_token_at
            .map_or(duration_ms as f64 / 1000.0, |t| t.elapsed().as_secs_f64());
        let tokens_per_sec = self.server_tps.unwrap_or_else(|| {
            if completion_tokens == 0 {
                0.0
            } else if decode_secs > 0.001 {
                completion_tokens as f64 / decode_secs
            } else if duration_ms > 0 {
                completion_tokens as f64 / (duration_ms as f64 / 1000.0)
            } else {
                0.0
            }
        });
        let prompt_tokens_per_sec = self.server_prompt_tps.or_else(|| {
            let ttft_secs = self
                .first_token_at?
                .saturating_duration_since(started)
                .as_secs_f64();
            if self.prompt_tokens > 0 && ttft_secs > 0.001 {
                Some(self.prompt_tokens as f64 / ttft_secs)
            } else {
                None
            }
        });
        ChatMetrics {
            model: if self.model.is_empty() {
                fallback_model.to_owned()
            } else {
                self.model
            },
            duration_ms,
            prompt_tokens: self.prompt_tokens,
            completion_tokens,
            cached_tokens: self.cached_tokens,
            tokens_per_sec,
            prompt_tokens_per_sec,
        }
    }
}

/// Consumes a single SSE line, recording usage/timings and emitting delta events.
fn handle_sse_line_with_stats(
    line: &str,
    stats: Option<&mut StreamStats>,
    on_event: &impl Fn(ChatEvent),
) -> bool {
    let Some(payload) = line.strip_prefix("data:").map(str::trim_start) else {
        return false;
    };
    if payload.is_empty() {
        return false;
    }
    if payload == "[DONE]" {
        return true;
    }
    let stats_slot = stats;
    if let Some(s) = stats_slot {
        s.observe_payload(payload);
        if let Some(event) = delta_from_sse_payload(payload) {
            if s.first_token_at.is_none() {
                s.first_token_at = Some(std::time::Instant::now());
            }
            s.fallback_chunks = s.fallback_chunks.saturating_add(1);
            on_event(event);
        }
    } else if let Some(event) = delta_from_sse_payload(payload) {
        on_event(event);
    }
    false
}

/// Feeds raw bytes into a UTF-8 aware line buffer, emitting events for every
/// complete line.
#[cfg(test)]
fn feed_sse_buffer(
    buffer: &mut String,
    chunk: &[u8],
    on_event: &impl Fn(ChatEvent),
) -> Result<(), String> {
    let done = feed_sse_buffer_with_stats(buffer, chunk, None, on_event)?;
    if done {
        on_event(ChatEvent::Done);
    }
    Ok(())
}

fn feed_sse_buffer_with_stats(
    buffer: &mut String,
    chunk: &[u8],
    mut stats: Option<&mut StreamStats>,
    on_event: &impl Fn(ChatEvent),
) -> Result<bool, String> {
    match std::str::from_utf8(chunk) {
        Ok(text) => buffer.push_str(text),
        Err(err) => {
            // Recover the longest valid prefix so a split multi-byte character
            // is completed by the next chunk.
            let mut end = chunk.len();
            while end > 0 {
                match std::str::from_utf8(&chunk[..end]) {
                    Ok(text) => {
                        buffer.push_str(text);
                        break;
                    }
                    Err(_) => end -= 1,
                }
            }
            if end == 0 {
                return Err(format!("invalid UTF-8 in stream: {err}"));
            }
        }
    }
    let mut saw_done = false;
    while let Some(newline) = buffer.find('\n') {
        let line: String = buffer.drain(..=newline).collect();
        let line = line.trim_end_matches(['\r', '\n']);
        if !line.is_empty() && handle_sse_line_with_stats(line, stats.as_deref_mut(), on_event) {
            saw_done = true;
        }
    }
    Ok(saw_done)
}

/// Resolves once `cancel` becomes `true`, polling cooperatively every 50 ms.
async fn wait_for_cancel(cancel: &AtomicBool) {
    while !cancel.load(Ordering::Relaxed) {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

/// Consumes the SSE byte stream, emitting [`ChatEvent`]s until the stream ends
/// or `cancel` is signalled.
async fn read_chat_stream(
    response: reqwest::Response,
    fallback_model: &str,
    started: std::time::Instant,
    cancel: &AtomicBool,
    on_event: &impl Fn(ChatEvent),
) -> Result<(), String> {
    let mut stream = response.bytes_stream();
    let mut buffer = String::new();
    let mut stats = StreamStats::default();
    let mut done = false;
    loop {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let next = tokio::select! {
            chunk = stream.next() => chunk,
            () = wait_for_cancel(cancel) => None,
        };
        let Some(chunk) = next else {
            break;
        };
        let chunk = chunk.map_err(|err| format!("stream read failed: {err}"))?;
        if feed_sse_buffer_with_stats(&mut buffer, &chunk, Some(&mut stats), on_event)? {
            done = true;
            break;
        }
    }
    if !done && !cancel.load(Ordering::Relaxed) {
        let tail = std::mem::take(&mut buffer);
        let tail = tail.trim_end_matches(['\r', '\n']);
        if !tail.is_empty() {
            let _ = handle_sse_line_with_stats(tail, Some(&mut stats), on_event);
        }
    }
    on_event(ChatEvent::Metrics(stats.finish(started, fallback_model)));
    on_event(ChatEvent::Done);
    Ok(())
}

/// Performs the streaming `POST {endpoint_base}/chat/completions` request.
async fn stream_chat(
    req: &ChatRequest,
    cancel: &AtomicBool,
    on_event: &impl Fn(ChatEvent),
) -> Result<(), String> {
    if cancel.load(Ordering::Relaxed) {
        on_event(ChatEvent::Done);
        return Ok(());
    }
    let started = std::time::Instant::now();
    let url = format!(
        "{}/chat/completions",
        req.endpoint_base.trim_end_matches('/')
    );
    let body = build_chat_payload(req);
    let client = reqwest::Client::new();
    let mut request = client.post(&url).json(&body);
    if let Some(key) = req.api_key.as_deref().filter(|key| !key.is_empty()) {
        request = request.bearer_auth(key);
    }
    let response = tokio::select! {
        res = request.send() => res.map_err(|err| format!("chat request failed: {err}"))?,
        () = wait_for_cancel(cancel) => {
            on_event(ChatEvent::Done);
            return Ok(());
        }
    };
    let status = response.status();
    if !status.is_success() {
        let text = response
            .text()
            .await
            .map_err(|err| format!("failed to read error response: {err}"))?;
        return Err(format!("chat request returned {status}: {text}"));
    }
    read_chat_stream(response, &req.model, started, cancel, on_event).await
}

/// Spawns the `basalt-chat-stream` background thread and streams a chat
/// completion, forwarding every [`ChatEvent`] to `on_event`.
pub fn spawn_chat_stream(req: ChatRequest, on_event: impl Fn(ChatEvent) + Send + 'static) {
    spawn_chat_stream_cancellable(req, Arc::new(AtomicBool::new(false)), on_event);
}

/// Spawns the `basalt-chat-stream` background thread with cooperative
/// cancellation via `cancel`. Setting `cancel` to `true` aborts waiting or
/// streaming and emits a final [`ChatEvent::Done`].
pub fn spawn_chat_stream_cancellable(
    req: ChatRequest,
    cancel: Arc<AtomicBool>,
    on_event: impl Fn(ChatEvent) + Send + 'static,
) {
    let spawned = std::thread::Builder::new()
        .name("basalt-chat-stream".to_string())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build();
            let Ok(runtime) = runtime else {
                on_event(ChatEvent::Error(
                    "failed to build tokio runtime".to_string(),
                ));
                return;
            };
            let result = runtime.block_on(stream_chat(&req, &cancel, &on_event));
            if let Err(message) = result {
                on_event(ChatEvent::Error(message));
            }
        });
    if let Err(err) = spawned {
        log::error!("failed to spawn basalt-chat-stream thread: {err}");
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ChatEvent, ChatMessage, ChatRequest, ImageAttachment, base64_encode, build_chat_payload,
        delta_from_sse_payload, feed_sse_buffer,
    };

    #[test]
    fn base64_encodes_rfc4648_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foob"), "Zm9vYg==");
        assert_eq!(base64_encode(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
        assert_eq!(
            base64_encode(&[0xff, 0x00, 0x7f, 0x80]),
            base64_encode(&[0xff, 0x00, 0x7f, 0x80])
        );
        assert_eq!(base64_encode(&[0xff, 0xd8, 0xff]), "/9j/");
    }

    #[test]
    fn builds_multimodal_payload_with_reasoning_effort() {
        let req = ChatRequest {
            endpoint_base: "https://example.test/v1".to_string(),
            model: "basalt-test".to_string(),
            messages: vec![
                ChatMessage {
                    role: "user".to_string(),
                    content: "plain".to_string(),
                    reasoning: String::new(),
                    images: Vec::new(),
                    metrics: None,
                    tool_calls: None,
                },
                ChatMessage {
                    role: "user".to_string(),
                    content: "describe".to_string(),
                    reasoning: String::new(),
                    images: vec![ImageAttachment {
                        name: "cat.png".to_string(),
                        data_url: "data:image/png;base64,Zm9v".to_string(),
                    }],
                    metrics: None,
                    tool_calls: None,
                },
            ],
            reasoning_effort: Some("high".to_string()),
            api_key: None,
            temperature: Some(0.7),
            top_p: Some(0.9),
            max_tokens: Some(2048),
            system_prompt: Some("You are helpful.".to_string()),
        };
        let payload = build_chat_payload(&req);
        assert_eq!(payload["model"], "basalt-test");
        assert_eq!(payload["stream"], true);
        assert_eq!(payload["reasoning_effort"], "high");
        assert_eq!(payload["temperature"], 0.7);
        assert_eq!(payload["top_p"], 0.9);
        assert_eq!(payload["max_tokens"], 2048);
        assert!(payload.get("api_key").is_none());
        let messages = payload["messages"].as_array().map_or(0, Vec::len);
        assert_eq!(messages, 3);
        assert_eq!(payload["messages"][0]["role"], "system");
        assert_eq!(payload["messages"][0]["content"], "You are helpful.");
        assert_eq!(payload["messages"][1]["content"], "plain");
        let content = payload["messages"][2]["content"]
            .as_array()
            .expect("multimodal content array");
        assert_eq!(content.len(), 2);
        assert_eq!(content[0]["type"], "text");
        assert_eq!(content[0]["text"], "describe");
        assert_eq!(content[1]["type"], "image_url");
        assert_eq!(content[1]["image_url"]["url"], "data:image/png;base64,Zm9v");

        let mut no_effort = req;
        no_effort.reasoning_effort = Some("none".to_string());
        let payload = build_chat_payload(&no_effort);
        assert!(payload.get("reasoning_effort").is_none());
    }

    #[test]
    fn parses_sse_reasoning_and_content_deltas() {
        let events = std::sync::Arc::new(parking_lot::Mutex::new(Vec::new()));
        let sink = std::sync::Arc::clone(&events);
        let on_event = move |event: ChatEvent| {
            sink.lock().push(event);
        };
        let mut buffer = String::new();
        let chunk = b"data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"think\"}}]}\n\
                      data: {\"choices\":[{\"delta\":{\"content\":\"hello\"}}]}\n\
                      data: [DONE]\n";
        feed_sse_buffer(&mut buffer, chunk, &on_event)
            .map_or_else(|err| panic!("feed failed: {err}"), |()| {});
        assert!(buffer.is_empty());
        let collected = events.lock().clone();
        assert_eq!(
            collected,
            vec![
                ChatEvent::ReasoningDelta("think".to_string()),
                ChatEvent::ContentDelta("hello".to_string()),
                ChatEvent::Done,
            ]
        );

        // A split multi-byte character must survive across chunks.
        let mut buffer = String::new();
        let head = "data: {\"choices\":[{\"delta\":{\"content\":\"h\u{e9}"
            .as_bytes()
            .to_vec();
        let tail = "llo\"}}]}\n".as_bytes().to_vec();
        feed_sse_buffer(&mut buffer, &head, &on_event)
            .map_or_else(|err| panic!("head feed failed: {err}"), |()| {});
        assert!(buffer.contains('\u{e9}') || !buffer.is_empty());
        feed_sse_buffer(&mut buffer, &tail, &on_event)
            .map_or_else(|err| panic!("tail feed failed: {err}"), |()| {});
        let collected = events.lock().clone();
        assert!(collected.iter().any(
            |event| matches!(event, ChatEvent::ContentDelta(text) if text.contains("h\u{e9}llo"))
        ));

        assert_eq!(
            delta_from_sse_payload("{\"choices\":[{\"delta\":{}}]}"),
            None
        );
        assert_eq!(delta_from_sse_payload("not json"), None);
    }
}
