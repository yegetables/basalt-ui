//! Chat tab for basalt-app — a native GPUI interface inspired by DeepSeek chat-demo.
//!
//! The pane provides a multi-session sidebar, a live model filter, a streaming
//! SSE reply view with a collapsible reasoning block, and a single unified
//! composer box that accepts pasted or picked image attachments.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use gpui::prelude::FluentBuilder;
use gpui::{
    AnyElement, AppContext, Context, Div, Entity, FontWeight, InteractiveElement, IntoElement,
    MouseButton, MouseDownEvent, ParentElement, Pixels, Point, Render, ScrollHandle, SharedString,
    StatefulInteractiveElement, Styled, Window, deferred, div, point,
};
use parking_lot::Mutex;
use rust_i18n::t;

use basalt_gateway::client::{
    ChatEvent, ChatMessage, ChatMetrics, ChatRequest, ImageAttachment, ModelInfo,
    encode_image_bytes, encode_image_file, spawn_chat_stream_cancellable, spawn_fetch_models,
};
use basalt_platform::dialog::{spawn_pick_image_files, spawn_save_json_file};
use basalt_platform::paths::profile_dir;
use basalt_ui::components::{
    Button, ButtonSize, ButtonVariant, Card, NavItem, SegmentOption, segmented_track,
};
use basalt_ui::text_input::TextInput;
use basalt_ui::theme;

/// A saved reusable system prompt preset persisted in `profile/system_prompts.json`.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct SystemPromptPreset {
    /// Human-readable preset name.
    name: String,
    /// System prompt text applied when selected.
    content: String,
}

/// Per-session persisted inference & thinking settings (survives restarts independently per chat).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(crate) struct SessionSettings {
    /// Selected model ID for this session.
    pub model: Option<String>,
    /// Reasoning effort level (`none`, `low`, `medium`, `high`, `xhigh`, `max`).
    pub reasoning_effort: String,
    /// Whether thinking blocks are expanded/visible.
    pub show_thinking: bool,
    /// Optional temperature override text.
    pub temperature: String,
    /// Optional `top_p` override text.
    pub top_p: String,
    /// Optional `max_tokens` override text.
    pub max_tokens: String,
    /// Optional system prompt text.
    pub system_prompt: String,
    /// Active system prompt preset name, if one was applied.
    pub active_system_preset: Option<String>,
}

impl Default for SessionSettings {
    fn default() -> Self {
        Self {
            model: None,
            reasoning_effort: String::from("none"),
            show_thinking: true,
            temperature: String::new(),
            top_p: String::new(),
            max_tokens: String::new(),
            system_prompt: String::new(),
            active_system_preset: None,
        }
    }
}

/// Which mini action icon on a reply card is currently hovered (for displaying its short tooltip).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReplyAction {
    Fork,
    Copy,
    Regen,
}

/// A chat session containing a list of messages and independent persisted settings.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct ChatSession {
    /// Unique session identifier.
    pub id: u64,
    /// Human-readable session title.
    pub title: String,
    /// Per-session thinking, model, and sampling configuration.
    #[serde(default)]
    pub settings: SessionSettings,
    /// Messages in this session.
    pub messages: Vec<ChatMessage>,
}

/// Tooltip view showing the full title of a collapsed-sidebar session icon.
struct SessionTitleTooltip {
    /// Full session title rendered inside the tooltip bubble.
    title: SharedString,
}

impl Render for SessionTitleTooltip {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .max_w(theme::s_32() * 8.0)
            .px(theme::s_8())
            .py(theme::s_4())
            .bg(theme::overlay())
            .border(theme::border_1())
            .border_color(theme::line())
            .rounded(theme::r_6())
            .shadow(theme::elev_2())
            .child(
                theme::type_detail(div())
                    .text_color(theme::text())
                    .child(self.title.clone()),
            )
    }
}

/// Internal state for streaming updates.
struct StreamUpdate {
    /// Session ID receiving the update.
    session_id: u64,
    /// Event from the stream.
    event: ChatEvent,
}

/// Reasoning effort levels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) enum ReasoningEffort {
    /// No reasoning.
    #[default]
    None,
    /// Low effort.
    Low,
    /// Medium effort.
    Medium,
    /// High effort.
    High,
    /// Extra high effort.
    XHigh,
    /// Maximum effort.
    Max,
}

impl ReasoningEffort {
    /// Returns the string representation for the API.
    fn as_str(&self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::Low => Some("low"),
            Self::Medium => Some("medium"),
            Self::High => Some("high"),
            Self::XHigh => Some("xhigh"),
            Self::Max => Some("max"),
        }
    }

    /// Returns the label for UI display.
    fn label(&self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
        }
    }

    /// Parses a persisted effort string back into [`ReasoningEffort`].
    fn from_str_lossy(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "low" => Self::Low,
            "medium" => Self::Medium,
            "high" => Self::High,
            "xhigh" => Self::XHigh,
            "max" => Self::Max,
            _ => Self::None,
        }
    }
}

/// Which collapsible composer settings panel is currently expanded.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ComposerPopover {
    /// All panels collapsed (default compact state).
    #[default]
    None,
    /// Model search & switcher panel.
    Models,
    /// Reasoning effort & thinking visibility panel.
    Thinking,
    /// Sampling parameters & system prompt panel.
    Params,
}

/// Chat pane implementing the main chat interface.
pub(crate) struct ChatPane {
    /// Current endpoint base URL.
    endpoint_base: String,
    /// Optional Bearer API key used when authenticating against the local gateway.
    api_key: Option<String>,
    /// All chat sessions.
    sessions: Vec<ChatSession>,
    /// Currently active session index.
    active_session: usize,
    /// Available models from the gateway.
    models: Vec<ModelInfo>,
    /// Filter text for model search.
    model_filter: String,
    /// Selected model ID.
    selected_model: Option<String>,
    /// Current reasoning effort.
    reasoning_effort: ReasoningEffort,
    /// Whether to show reasoning blocks.
    show_thinking: bool,
    /// Currently expanded composer settings panel (collapsed by default).
    open_popover: ComposerPopover,
    /// Latest generation telemetry shown in the composer status bar.
    last_metrics: Option<ChatMetrics>,
    /// Pending image attachments for the next message.
    pending_images: Vec<ImageAttachment>,
    /// Input entity for the model filter.
    model_filter_input: Entity<TextInput>,
    /// Input entity for the unified composer prompt.
    prompt_input: Entity<TextInput>,
    /// Input entity for optional sampling temperature override.
    temp_input: Entity<TextInput>,
    /// Input entity for optional `top_p` override.
    top_p_input: Entity<TextInput>,
    /// Input entity for optional `max_tokens` override.
    max_tokens_input: Entity<TextInput>,
    /// Input entity for optional system prompt override.
    system_prompt_input: Entity<TextInput>,
    /// Input entity for naming a new system prompt preset.
    system_preset_name_input: Entity<TextInput>,
    /// Saved system prompt presets persisted to `profile/system_prompts.json`.
    system_prompt_presets: Vec<SystemPromptPreset>,
    /// Active system prompt preset name, if one is selected.
    active_system_preset: Option<String>,
    /// Scroll handle for the message feed.
    messages_scroll: ScrollHandle,
    /// Shared stream update channel.
    stream_rx: Arc<Mutex<Vec<StreamUpdate>>>,
    /// Cancellation flag for the currently active stream, if any.
    stream_cancel: Option<Arc<AtomicBool>>,
    /// Pending model list delivered by a background fetch.
    pending_models: Arc<Mutex<Option<Vec<ModelInfo>>>>,
    /// Image paths delivered by the native file picker.
    pending_image_files: Arc<Mutex<Vec<PathBuf>>>,
    /// Whether a chat stream is in progress.
    is_streaming: bool,
    /// Message index currently hovered by the pointer (reveals mini icon actions).
    hovered_msg_idx: Option<usize>,
    /// Specific mini icon hovered on a reply card (reveals short label tooltip).
    hovered_action: Option<(usize, ReplyAction)>,
    /// Session index whose right-click context menu is currently open.
    context_menu_session: Option<usize>,
    context_menu_pos: Option<Point<Pixels>>,
    sidebar_collapsed: bool,
    /// Session index currently being renamed inline.
    renaming_session: Option<usize>,
    /// Text input used when renaming a session inline.
    session_rename_input: Entity<TextInput>,
    /// Transient status notice (e.g. copied session ID or exported JSON path).
    session_notice: Option<String>,
    /// Export notice delivered by background file-save thread.
    pending_export_notice: Arc<Mutex<Option<String>>>,
}

impl ChatPane {
    /// Creates a new ChatPane instance.
    #[expect(clippy::too_many_lines, reason = "wires inputs and the polling loop")]
    pub(crate) fn new(
        endpoint_base: String,
        api_key: Option<String>,
        cx: &mut Context<Self>,
    ) -> Self {
        let sessions = load_sessions().unwrap_or_else(|| {
            vec![ChatSession {
                id: 1,
                title: String::from("New Chat"),
                settings: SessionSettings::default(),
                messages: Vec::new(),
            }]
        });
        let initial_settings = sessions[0].settings.clone();

        let model_filter_input = cx.new(|cx| {
            TextInput::new(
                "filter",
                "",
                t!("chat.model_filter_placeholder").into_owned(),
                cx,
            )
        });
        let prompt_input = cx.new(|cx| {
            TextInput::new("prompt", "", t!("chat.input_placeholder").into_owned(), cx)
                .with_image_paste(true)
                .with_multiline(true)
                .with_borderless(true)
        });
        let temp_input = cx.new(|cx| {
            TextInput::new(
                "chat-param-temp",
                initial_settings.temperature.clone(),
                "0.7",
                cx,
            )
        });
        let top_p_input = cx.new(|cx| {
            TextInput::new(
                "chat-param-top-p",
                initial_settings.top_p.clone(),
                "0.95",
                cx,
            )
        });
        let max_tokens_input = cx.new(|cx| {
            TextInput::new(
                "chat-param-max-tokens",
                initial_settings.max_tokens.clone(),
                "4096",
                cx,
            )
        });
        let system_prompt_input = cx.new(|cx| {
            TextInput::new(
                "chat-param-system",
                initial_settings.system_prompt.clone(),
                t!("chat.system_prompt_placeholder").into_owned(),
                cx,
            )
        });
        let system_preset_name_input = cx.new(|cx| {
            TextInput::new(
                "chat-sys-preset-name",
                "",
                t!("chat.sys_preset_name_placeholder").into_owned(),
                cx,
            )
        });
        let session_rename_input = cx.new(|cx| {
            TextInput::new(
                "chat-session-rename",
                "",
                t!("chat.rename_placeholder").into_owned(),
                cx,
            )
        });
        let system_prompt_presets = load_system_prompt_presets();

        let stream_rx = Arc::new(Mutex::new(Vec::new()));
        let stream_rx_clone = Arc::clone(&stream_rx);
        let pending_models: Arc<Mutex<Option<Vec<ModelInfo>>>> = Arc::new(Mutex::new(None));
        let pending_models_clone = Arc::clone(&pending_models);
        let pending_image_files: Arc<Mutex<Vec<PathBuf>>> = Arc::new(Mutex::new(Vec::new()));
        let pending_image_files_clone = Arc::clone(&pending_image_files);
        let pending_export_notice: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let pending_export_notice_clone = Arc::clone(&pending_export_notice);

        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(200))
                    .await;
                let ok = this
                    .update(cx, |pane, cx| {
                        let mut dirty = false;

                        let fetched = pending_models_clone.lock().take();
                        if let Some(models) = fetched {
                            if pane.selected_model.is_none()
                                && let Some(first) = models.first()
                            {
                                pane.selected_model = Some(first.id.clone());
                            }
                            pane.models = models;
                            dirty = true;
                        }

                        let (pasted_images, pasted_paths, submitted) =
                            pane.prompt_input.update(cx, |input, _| {
                                (
                                    input.take_pasted_images(),
                                    input.take_pasted_image_paths(),
                                    input.take_submitted(),
                                )
                            });
                        for image in pasted_images {
                            pane.pending_images.push(encode_image_bytes(
                                image.name,
                                image.mime,
                                &image.bytes,
                            ));
                            dirty = true;
                        }
                        let picked_files: Vec<PathBuf> =
                            std::mem::take(&mut *pending_image_files_clone.lock());
                        for path in pasted_paths.into_iter().chain(picked_files) {
                            if let Ok(attachment) = encode_image_file(&path) {
                                pane.pending_images.push(attachment);
                                dirty = true;
                            }
                        }

                        let batch: Vec<StreamUpdate> = {
                            let mut guard = stream_rx_clone.lock();
                            if guard.is_empty() {
                                Vec::new()
                            } else {
                                guard.drain(..).collect()
                            }
                        };
                        if !batch.is_empty() {
                            for update in batch {
                                pane.apply_stream_update(update);
                            }
                            dirty = true;
                        }

                        if pane.renaming_session.is_some()
                            && pane
                                .session_rename_input
                                .update(cx, |input, _| input.take_submitted())
                        {
                            pane.commit_rename_session(cx);
                            dirty = true;
                        }

                        let export_msg = pending_export_notice_clone.lock().take();
                        if let Some(msg) = export_msg {
                            pane.session_notice = Some(msg);
                            dirty = true;
                        }

                        if submitted {
                            pane.send_message(cx);
                            dirty = true;
                        }

                        if dirty {
                            cx.notify();
                        }
                    })
                    .is_ok();
                if !ok {
                    break;
                }
            }
        })
        .detach();

        let models_sink = Arc::clone(&pending_models);
        spawn_fetch_models(endpoint_base.clone(), api_key.clone(), move |result| {
            if let Ok(models) = result {
                *models_sink.lock() = Some(models);
            }
        });

        Self {
            endpoint_base,
            api_key,
            sessions,
            active_session: 0,
            models: Vec::new(),
            model_filter: String::new(),
            selected_model: initial_settings.model,
            reasoning_effort: ReasoningEffort::from_str_lossy(&initial_settings.reasoning_effort),
            show_thinking: initial_settings.show_thinking,
            open_popover: ComposerPopover::None,
            last_metrics: None,
            pending_images: Vec::new(),
            model_filter_input,
            prompt_input,
            temp_input,
            top_p_input,
            max_tokens_input,
            system_prompt_input,
            system_preset_name_input,
            system_prompt_presets,
            active_system_preset: initial_settings.active_system_preset,
            messages_scroll: ScrollHandle::new(),
            stream_rx,
            stream_cancel: None,
            pending_models,
            pending_image_files,
            is_streaming: false,
            hovered_msg_idx: None,
            hovered_action: None,
            context_menu_session: None,
            context_menu_pos: None,
            sidebar_collapsed: false,
            renaming_session: None,
            session_rename_input,
            session_notice: None,
            pending_export_notice,
        }
    }

    /// Sets the endpoint base URL and refetches models.
    pub(crate) fn set_endpoint(&mut self, endpoint_base: String, cx: &mut Context<Self>) {
        self.set_endpoint_and_key(endpoint_base, self.api_key.clone(), cx);
    }

    /// Sets both the endpoint base URL and Bearer API key, then refetches models.
    pub(crate) fn set_endpoint_and_key(
        &mut self,
        endpoint_base: String,
        api_key: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.endpoint_base.clone_from(&endpoint_base);
        self.api_key.clone_from(&api_key);
        self.models.clear();
        self.selected_model = None;
        let models_sink = Arc::clone(&self.pending_models);
        spawn_fetch_models(endpoint_base, api_key, move |result| {
            if let Ok(models) = result {
                *models_sink.lock() = Some(models);
            }
        });
        cx.notify();
    }

    /// Applies a stream update to the appropriate session.
    fn apply_stream_update(&mut self, update: StreamUpdate) {
        let Some(session) = self
            .sessions
            .iter_mut()
            .find(|candidate| candidate.id == update.session_id)
        else {
            return;
        };

        match update.event {
            ChatEvent::ReasoningDelta(text) => {
                if let Some(msg) = session.messages.last_mut() {
                    msg.reasoning.push_str(&text);
                }
            }
            ChatEvent::ContentDelta(text) => {
                if let Some(msg) = session.messages.last_mut() {
                    msg.content.push_str(&text);
                }
            }
            ChatEvent::ToolCallsDelta(tc) => {
                if let Some(msg) = session.messages.last_mut() {
                    match &mut msg.tool_calls {
                        Some(serde_json::Value::Array(arr)) => {
                            if let serde_json::Value::Array(more) = tc {
                                arr.extend(more);
                            } else {
                                arr.push(tc);
                            }
                        }
                        _ => {
                            msg.tool_calls = Some(tc);
                        }
                    }
                }
            }
            ChatEvent::Metrics(metrics) => {
                if let Some(msg) = session.messages.last_mut() {
                    msg.metrics = Some(metrics.clone());
                }
                self.last_metrics = Some(metrics);
            }
            ChatEvent::Done => {
                self.is_streaming = false;
                self.stream_cancel = None;
                save_sessions(&self.sessions);
            }
            ChatEvent::Error(text) => {
                if let Some(msg) = session.messages.last_mut() {
                    let _ = write!(msg.content, "\n\nError: {text}");
                }
                self.is_streaming = false;
                self.stream_cancel = None;
            }
        }
    }

    /// Captures the current composer & thinking settings into the active session and persists.
    fn capture_active_settings(&mut self, cx: &Context<Self>) {
        let settings = SessionSettings {
            model: self.selected_model.clone(),
            reasoning_effort: self.reasoning_effort.label().to_owned(),
            show_thinking: self.show_thinking,
            temperature: self.temp_input.read(cx).text().trim().to_owned(),
            top_p: self.top_p_input.read(cx).text().trim().to_owned(),
            max_tokens: self.max_tokens_input.read(cx).text().trim().to_owned(),
            system_prompt: self.system_prompt_input.read(cx).text().trim().to_owned(),
            active_system_preset: self.active_system_preset.clone(),
        };
        if let Some(session) = self.sessions.get_mut(self.active_session) {
            session.settings = settings;
        }
        save_sessions(&self.sessions);
    }

    /// Restores the active session's persisted settings into the composer & thinking controls.
    fn restore_active_settings(&mut self, cx: &mut Context<Self>) {
        let Some(settings) = self
            .sessions
            .get(self.active_session)
            .map(|s| s.settings.clone())
        else {
            return;
        };
        if settings.model.is_some() {
            self.selected_model = settings.model;
        }
        self.reasoning_effort = ReasoningEffort::from_str_lossy(&settings.reasoning_effort);
        self.show_thinking = settings.show_thinking;
        self.active_system_preset = settings.active_system_preset;
        self.temp_input
            .update(cx, |i, cx| i.set_text(settings.temperature, cx));
        self.top_p_input
            .update(cx, |i, cx| i.set_text(settings.top_p, cx));
        self.max_tokens_input
            .update(cx, |i, cx| i.set_text(settings.max_tokens, cx));
        self.system_prompt_input
            .update(cx, |i, cx| i.set_text(settings.system_prompt, cx));
    }

    /// Creates a new chat session, inheriting the current session's settings as a starting point.
    fn new_session(&mut self, cx: &mut Context<Self>) {
        self.capture_active_settings(cx);
        let inherited = self
            .sessions
            .get(self.active_session)
            .map_or_default(|s| s.settings.clone());
        let next_id = self.sessions.iter().map(|s| s.id).max().unwrap_or(0) + 1;
        self.sessions.push(ChatSession {
            id: next_id,
            title: String::from("New Chat"),
            settings: inherited,
            messages: Vec::new(),
        });
        self.active_session = self.sessions.len() - 1;
        self.context_menu_session = None;
        self.renaming_session = None;
        save_sessions(&self.sessions);
        cx.notify();
    }

    /// Deletes the currently active session.
    fn delete_session(&mut self, cx: &mut Context<Self>) {
        if self.sessions.len() > 1 {
            self.sessions.remove(self.active_session);
            if self.active_session >= self.sessions.len() {
                self.active_session = self.sessions.len() - 1;
            }
            self.context_menu_session = None;
            self.renaming_session = None;
            self.restore_active_settings(cx);
            save_sessions(&self.sessions);
            cx.notify();
        }
    }

    /// Switches to a different session, saving the outgoing session's settings and restoring the target's.
    fn switch_session(&mut self, index: usize, cx: &mut Context<Self>) {
        if index < self.sessions.len() {
            self.capture_active_settings(cx);
            self.active_session = index;
            self.context_menu_session = None;
            self.renaming_session = None;
            self.restore_active_settings(cx);
            cx.notify();
        }
    }

    /// Starts inline renaming for the session at `index`.
    fn begin_rename_session(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(current_title) = self.sessions.get(index).map(|s| s.title.clone()) else {
            return;
        };
        self.context_menu_session = None;
        self.renaming_session = Some(index);
        self.session_rename_input
            .update(cx, |i, cx| i.set_text(current_title, cx));
        cx.notify();
    }

    /// Commits the inline rename for `renaming_session`.
    fn commit_rename_session(&mut self, cx: &mut Context<Self>) {
        let Some(idx) = self.renaming_session.take() else {
            return;
        };
        let next_title = self.session_rename_input.read(cx).text().trim().to_owned();
        if !next_title.is_empty()
            && let Some(session) = self.sessions.get_mut(idx)
        {
            session.title = next_title;
            save_sessions(&self.sessions);
        }
        cx.notify();
    }

    /// Copies the session's numeric ID (matching `profile/chats.json`) to the clipboard.
    fn copy_session_id(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(id) = self.sessions.get(index).map(|s| s.id) else {
            return;
        };
        cx.write_to_clipboard(gpui::ClipboardItem::new_string(id.to_string()));
        self.context_menu_session = None;
        self.session_notice = Some(format!("{}: {id}", t!("chat.copied_session_id")));
        cx.notify();
    }

    /// Exports the full session (metadata, per-session settings, messages, reasoning, tool_calls, metrics)
    /// to a user-chosen JSON file off the UI thread.
    fn export_session_json(&mut self, index: usize, cx: &mut Context<Self>) {
        self.capture_active_settings(cx);
        let Some(session) = self.sessions.get(index).cloned() else {
            return;
        };
        self.context_menu_session = None;
        let default_name = format!("basalt-chat-{}.json", session.id);
        let title = t!("chat.export_dialog_title").into_owned();
        let ok_prefix = t!("chat.exported_notice").into_owned();
        let err_prefix = t!("chat.export_failed_notice").into_owned();
        let sink = Arc::clone(&self.pending_export_notice);
        let initial_dir = profile_dir().ok();
        spawn_save_json_file(title, default_name, initial_dir, move |picked| {
            let Some(dest) = picked else {
                return;
            };
            let result = serde_json::to_string_pretty(&session)
                .map_err(|e| std::io::Error::other(e.to_string()))
                .and_then(|json| std::fs::write(&dest, json));
            let msg = match result {
                Ok(()) => format!("{ok_prefix} {}", dest.display()),
                Err(err) => format!("{err_prefix}: {err}"),
            };
            *sink.lock() = Some(msg);
        });
        cx.notify();
    }

    /// Selects a model by id.
    fn select_model(&mut self, model_id: String, cx: &mut Context<Self>) {
        self.selected_model = Some(model_id);
        self.capture_active_settings(cx);
        cx.notify();
    }

    /// Toggles the visibility of reasoning blocks.
    fn toggle_thinking(&mut self, cx: &mut Context<Self>) {
        self.show_thinking = !self.show_thinking;
        self.capture_active_settings(cx);
        cx.notify();
    }

    /// Removes a single pending image attachment by index.
    fn remove_image(&mut self, index: usize, cx: &mut Context<Self>) {
        if index < self.pending_images.len() {
            self.pending_images.remove(index);
            cx.notify();
        }
    }

    /// Opens the native image picker without blocking the UI thread.
    fn pick_images(&self, cx: &mut Context<Self>) {
        let sink = Arc::clone(&self.pending_image_files);
        spawn_pick_image_files(t!("chat.attach_image").to_string(), move |paths| {
            sink.lock().extend(paths);
        });
        cx.notify();
    }

    /// Sends the current prompt as a chat message.
    fn send_message(&mut self, cx: &mut Context<Self>) {
        if self.is_streaming {
            return;
        }

        let prompt = self.prompt_input.read(cx).text().trim().to_owned();
        if prompt.is_empty() && self.pending_images.is_empty() {
            return;
        }

        let images = std::mem::take(&mut self.pending_images);

        if self.sessions[self.active_session].title == "New Chat" && !prompt.is_empty() {
            let short: String = prompt.chars().take(24).collect();
            self.sessions[self.active_session].title = short;
        }

        // Add user message.
        let user_msg = ChatMessage {
            role: String::from("user"),
            content: prompt,
            reasoning: String::new(),
            images,
            metrics: None,
            tool_calls: None,
        };
        self.sessions[self.active_session].messages.push(user_msg);

        // Add placeholder assistant message.
        self.sessions[self.active_session]
            .messages
            .push(ChatMessage {
                role: String::from("assistant"),
                content: String::new(),
                reasoning: String::new(),
                images: Vec::new(),
                metrics: None,
                tool_calls: None,
            });

        self.prompt_input
            .update(cx, |input, cx| input.set_text("", cx));
        self.start_stream(cx);
    }

    /// Launches a cancellable SSE completion stream for the active session,
    /// assuming the trailing message is the empty assistant placeholder.
    fn start_stream(&mut self, cx: &mut Context<Self>) {
        let session_id = self.sessions[self.active_session].id;
        let model = self.selected_model.clone().unwrap_or_default();

        let all_msgs = &self.sessions[self.active_session].messages;
        let send_len = all_msgs
            .last()
            .filter(|m| m.role == "assistant" && m.content.is_empty())
            .map_or(all_msgs.len(), |_| all_msgs.len().saturating_sub(1));
        let history = all_msgs[..send_len].to_vec();

        let temperature = self.temp_input.read(cx).text().trim().parse::<f64>().ok();
        let top_p = self.top_p_input.read(cx).text().trim().parse::<f64>().ok();
        let max_tokens = self
            .max_tokens_input
            .read(cx)
            .text()
            .trim()
            .parse::<u32>()
            .ok();
        let system_prompt = {
            let text = self.system_prompt_input.read(cx).text().trim().to_owned();
            if text.is_empty() { None } else { Some(text) }
        };

        let cancel = Arc::new(AtomicBool::new(false));
        self.stream_cancel = Some(Arc::clone(&cancel));
        self.is_streaming = true;
        self.capture_active_settings(cx);

        let request = ChatRequest {
            endpoint_base: self.endpoint_base.clone(),
            model,
            messages: history,
            reasoning_effort: self.reasoning_effort.as_str().map(String::from),
            api_key: self.api_key.clone(),
            temperature,
            top_p,
            max_tokens,
            system_prompt,
        };

        let stream_rx = Arc::clone(&self.stream_rx);
        spawn_chat_stream_cancellable(request, cancel, move |event| {
            stream_rx.lock().push(StreamUpdate { session_id, event });
        });

        cx.notify();
    }

    /// Aborts the currently streaming assistant response.
    fn stop_generation(&mut self, cx: &mut Context<Self>) {
        if let Some(cancel) = self.stream_cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        self.is_streaming = false;
        save_sessions(&self.sessions);
        cx.notify();
    }

    /// Regenerates the assistant reply at `msg_idx`, discarding subsequent turns.
    fn regenerate_at(&mut self, msg_idx: usize, cx: &mut Context<Self>) {
        if self.is_streaming {
            return;
        }
        let Some(session) = self.sessions.get_mut(self.active_session) else {
            return;
        };
        if msg_idx >= session.messages.len() || session.messages[msg_idx].role != "assistant" {
            return;
        }
        session.messages.truncate(msg_idx);
        session.messages.push(ChatMessage {
            role: String::from("assistant"),
            content: String::new(),
            reasoning: String::new(),
            images: Vec::new(),
            metrics: None,
            tool_calls: None,
        });
        self.start_stream(cx);
    }

    /// Clones the active session up to and including `msg_idx` into a new branched session.
    fn fork_at(&mut self, msg_idx: usize, cx: &mut Context<Self>) {
        if self.is_streaming {
            return;
        }
        self.capture_active_settings(cx);
        let Some(current) = self.sessions.get(self.active_session) else {
            return;
        };
        if msg_idx >= current.messages.len() {
            return;
        }
        let next_id = self.sessions.iter().map(|s| s.id).max().unwrap_or(0) + 1;
        let forked = ChatSession {
            id: next_id,
            title: format!("{} ({})", current.title, t!("chat.fork_suffix")),
            settings: current.settings.clone(),
            messages: current.messages[..=msg_idx].to_vec(),
        };
        self.sessions.push(forked);
        self.active_session = self.sessions.len() - 1;
        save_sessions(&self.sessions);
        cx.notify();
    }

    /// Clears all sampling parameter overrides back to engine defaults.
    fn reset_params(&mut self, cx: &mut Context<Self>) {
        self.temp_input.update(cx, |i, cx| i.set_text("", cx));
        self.top_p_input.update(cx, |i, cx| i.set_text("", cx));
        self.max_tokens_input.update(cx, |i, cx| i.set_text("", cx));
        self.system_prompt_input
            .update(cx, |i, cx| i.set_text("", cx));
        self.active_system_preset = None;
        self.capture_active_settings(cx);
        cx.notify();
    }

    /// Applies a saved system prompt preset by index into the system prompt input.
    fn apply_system_preset(&mut self, idx: usize, cx: &mut Context<Self>) {
        let Some(preset) = self.system_prompt_presets.get(idx).cloned() else {
            return;
        };
        self.system_prompt_input
            .update(cx, |i, cx| i.set_text(preset.content, cx));
        self.active_system_preset = Some(preset.name);
        self.capture_active_settings(cx);
        cx.notify();
    }

    /// Saves or updates a system prompt preset from the current system prompt text.
    fn save_system_preset(&mut self, cx: &mut Context<Self>) {
        let name = self
            .system_preset_name_input
            .read(cx)
            .text()
            .trim()
            .to_owned();
        let content = self.system_prompt_input.read(cx).text().trim().to_owned();
        if name.is_empty() || content.is_empty() {
            return;
        }
        if let Some(existing) = self
            .system_prompt_presets
            .iter_mut()
            .find(|p| p.name == name)
        {
            existing.content = content;
        } else {
            self.system_prompt_presets.push(SystemPromptPreset {
                name: name.clone(),
                content,
            });
        }
        self.active_system_preset = Some(name);
        self.system_preset_name_input
            .update(cx, |i, cx| i.set_text("", cx));
        save_system_prompt_presets(&self.system_prompt_presets);
        cx.notify();
    }

    /// Deletes the currently active system prompt preset.
    fn delete_active_system_preset(&mut self, cx: &mut Context<Self>) {
        let Some(active) = self.active_system_preset.take() else {
            return;
        };
        self.system_prompt_presets.retain(|p| p.name != active);
        save_system_prompt_presets(&self.system_prompt_presets);
        cx.notify();
    }

    /// Returns filtered models based on the current filter.
    fn filtered_models(&self) -> Vec<&ModelInfo> {
        if self.model_filter.is_empty() {
            self.models.iter().collect()
        } else {
            let needle = self.model_filter.to_lowercase();
            self.models
                .iter()
                .filter(|m| m.id.to_lowercase().contains(&needle))
                .collect()
        }
    }
}

impl Render for ChatPane {
    fn render(&mut self, window: &mut gpui::Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .relative()
            .flex()
            .flex_row()
            .w_full()
            .h_full()
            .bg(theme::paper())
            .child(self.render_sidebar(cx))
            .child(self.render_main_area(cx))
            .child(self.render_session_context_menu_overlay(window, cx))
    }
}

impl ChatPane {
    fn render_session_context_menu_overlay(
        &self,
        window: &gpui::Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(idx) = self.context_menu_session else {
            return div().into_any_element();
        };
        let vp = window.viewport_size();
        let raw = self
            .context_menu_pos
            .unwrap_or_else(|| point(theme::s_32() * 4.0, theme::s_32() * 4.0));
        let menu_w = theme::s_32() * 5.0;
        let menu_h = theme::s_32() * 3.5;
        let pos_x = raw
            .x
            .clamp(theme::s_8(), (vp.width - menu_w).max(theme::s_8()));
        let pos_y = raw
            .y
            .clamp(theme::s_8(), (vp.height - menu_h).max(theme::s_8()));

        deferred(
            div()
                .id("chat-session-ctx-backdrop")
                .occlude()
                .absolute()
                .inset_0()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _ev, _w, cx| {
                        this.context_menu_session = None;
                        cx.notify();
                    }),
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(|this, _ev, _w, cx| {
                        this.context_menu_session = None;
                        cx.notify();
                    }),
                )
                .child(
                    div()
                        .id("chat-session-ctx-popup")
                        .occlude()
                        .absolute()
                        .left(pos_x)
                        .top(pos_y)
                        .w(menu_w)
                        .flex()
                        .flex_col()
                        .gap(theme::s_2())
                        .p(theme::s_6())
                        .bg(theme::card())
                        .border(theme::border_1())
                        .border_color(theme::line())
                        .rounded(theme::r_8())
                        .shadow(theme::elev_2())
                        .on_mouse_down(MouseButton::Left, |_ev, _w, cx| {
                            cx.stop_propagation();
                        })
                        .on_mouse_down(MouseButton::Right, |_ev, _w, cx| {
                            cx.stop_propagation();
                        })
                        .child(
                            div()
                                .id(format!("ctx-rename-{idx}"))
                                .px(theme::s_8())
                                .py(theme::s_6())
                                .rounded(theme::r_6())
                                .cursor_pointer()
                                .hover(|s| s.bg(theme::wash()))
                                .on_click(cx.listener(move |this, _ev, _w, cx| {
                                    this.begin_rename_session(idx, cx);
                                }))
                                .child(
                                    theme::type_detail(div())
                                        .child(t!("chat.ctx_rename").into_owned()),
                                ),
                        )
                        .child(
                            div()
                                .id(format!("ctx-copy-id-{idx}"))
                                .px(theme::s_8())
                                .py(theme::s_6())
                                .rounded(theme::r_6())
                                .cursor_pointer()
                                .hover(|s| s.bg(theme::wash()))
                                .on_click(cx.listener(move |this, _ev, _w, cx| {
                                    this.copy_session_id(idx, cx);
                                }))
                                .child(
                                    theme::type_detail(div())
                                        .child(t!("chat.ctx_copy_id").into_owned()),
                                ),
                        ),
                ),
        )
        .with_priority(1)
        .into_any_element()
    }
    /// Renders the left sidebar with compact header buttons (`+` / `×`) and right-click session menu.
    #[expect(
        clippy::too_many_lines,
        reason = "renders compact session header, session list, inline rename box, and right-click menu"
    )]
    fn render_sidebar(&mut self, cx: &mut Context<Self>) -> AnyElement {
        if self.sidebar_collapsed {
            let rail = div()
                .w(theme::sidebar_w_collapsed())
                .h_full()
                .flex()
                .flex_col()
                .items_center()
                .gap(theme::s_4())
                .px(theme::s_6())
                .py(theme::s_8())
                .bg(theme::surface())
                .border_r(theme::border_1())
                .border_color(theme::line())
                .child(
                    div()
                        .id("chat-sidebar-expand")
                        .flex()
                        .items_center()
                        .justify_center()
                        .w(theme::h_ctl())
                        .h(theme::h_ctl())
                        .rounded(theme::r_8())
                        .text_size(theme::fs_12())
                        .text_color(theme::text_muted())
                        .cursor_pointer()
                        .hover(|s| s.bg(theme::wash_strong()).text_color(theme::text()))
                        .on_click(cx.listener(|this, _ev, _w, cx| {
                            this.sidebar_collapsed = false;
                            cx.notify();
                        }))
                        .child("▶"),
                )
                .child(
                    div()
                        .id("new-chat-mini-collapsed")
                        .flex()
                        .items_center()
                        .justify_center()
                        .w(theme::h_ctl())
                        .h(theme::h_ctl())
                        .rounded(theme::r_8())
                        .text_size(theme::fs_14())
                        .font_weight(FontWeight::BOLD)
                        .text_color(theme::text_muted())
                        .cursor_pointer()
                        .hover(|s| s.bg(theme::wash_strong()).text_color(theme::text()))
                        .on_click(cx.listener(|this, _ev, _w, cx| {
                            this.new_session(cx);
                        }))
                        .child("+"),
                )
                .child(div().w_full().h(theme::border_1()).bg(theme::line()));

            let mut session_rail = div()
                .id("chat-session-rail-scroll")
                .flex_1()
                .min_h_0()
                .w_full()
                .flex()
                .flex_col()
                .items_center()
                .gap(theme::s_4())
                .overflow_y_scroll();

            for (idx, session) in self.sessions.iter().enumerate() {
                let is_active = idx == self.active_session;
                let badge: String = session
                    .title
                    .trim()
                    .chars()
                    .next()
                    .map_or_else(|| String::from("?"), |c| c.to_uppercase().collect());
                let tooltip_title: SharedString = session.title.clone().into();
                let mut icon = div()
                    .id(format!("session-mini-{}", session.id))
                    .flex()
                    .items_center()
                    .justify_center()
                    .w(theme::h_ctl())
                    .h(theme::h_ctl())
                    .rounded(theme::R_FULL)
                    .border(theme::border_1())
                    .border_color(if is_active {
                        theme::signal_line()
                    } else {
                        theme::line()
                    })
                    .text_size(theme::fs_13())
                    .font_weight(theme::FW_STRONG)
                    .text_color(if is_active {
                        theme::text()
                    } else {
                        theme::text_muted()
                    })
                    .bg(if is_active {
                        theme::wash_strong()
                    } else {
                        theme::card()
                    })
                    .child(badge)
                    .cursor_pointer()
                    .tooltip(move |_window, cx| {
                        cx.new(|_| SessionTitleTooltip {
                            title: tooltip_title.clone(),
                        })
                        .into()
                    })
                    .on_click(cx.listener(move |this, _ev, _w, cx| {
                        this.switch_session(idx, cx);
                    }));
                if !is_active {
                    icon = icon.hover(|s| s.bg(theme::wash_strong()).text_color(theme::text()));
                }
                session_rail = session_rail.child(icon);
            }

            return rail.child(session_rail).into_any_element();
        }

        let can_delete = self.sessions.len() > 1;
        let header = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .px(theme::s_12())
            .py(theme::s_8())
            .border_b(theme::border_1())
            .border_color(theme::line())
            .child(
                div()
                    .text_size(theme::fs_12())
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme::text_muted())
                    .child(t!("chat.sessions_title")),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(theme::s_4())
                    .child(
                        div()
                            .id("chat-sidebar-collapse")
                            .px(theme::s_6())
                            .py(theme::s_2())
                            .rounded(theme::r_4())
                            .text_size(theme::fs_11())
                            .text_color(theme::text_muted())
                            .cursor_pointer()
                            .hover(|s| s.bg(theme::wash_strong()).text_color(theme::text()))
                            .on_click(cx.listener(|this, _ev, _w, cx| {
                                this.sidebar_collapsed = true;
                                this.context_menu_session = None;
                                cx.notify();
                            }))
                            .child("◀"),
                    )
                    .child(
                        div()
                            .id("new-chat-mini")
                            .px(theme::s_6())
                            .py(theme::s_2())
                            .rounded(theme::r_4())
                            .text_size(theme::fs_13())
                            .text_color(theme::text_muted())
                            .cursor_pointer()
                            .hover(|s| s.bg(theme::wash_strong()).text_color(theme::text()))
                            .on_click(cx.listener(|this, _ev, _w, cx| {
                                this.new_session(cx);
                            }))
                            .child("+"),
                    )
                    .child(
                        div()
                            .id("delete-session-mini")
                            .px(theme::s_6())
                            .py(theme::s_2())
                            .rounded(theme::r_4())
                            .text_size(theme::fs_13())
                            .text_color(if can_delete {
                                theme::text_muted()
                            } else {
                                theme::text_subtle()
                            })
                            .when(can_delete, |el| {
                                el.cursor_pointer()
                                    .hover(|s| {
                                        s.bg(theme::wash_strong()).text_color(theme::danger())
                                    })
                                    .on_click(cx.listener(|this, _ev, _w, cx| {
                                        this.delete_session(cx);
                                    }))
                            })
                            .child("×"),
                    ),
            );

        let mut list = div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap(theme::s_2())
            .p(theme::s_6());

        for (idx, session) in self.sessions.iter().enumerate() {
            let is_active = idx == self.active_session;
            let is_renaming = self.renaming_session == Some(idx);

            let mut item_col = div().flex().flex_col().gap(theme::s_4());
            if is_renaming {
                item_col = item_col.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(theme::s_4())
                        .px(theme::s_4())
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(self.session_rename_input.clone()),
                        )
                        .child(
                            Button::new("btn-session-rename-ok", t!("chat.rename_save"))
                                .variant(ButtonVariant::Primary)
                                .size(ButtonSize::Small)
                                .on_click(cx.listener(|this, _ev, _w, cx| {
                                    this.commit_rename_session(cx);
                                })),
                        ),
                );
            } else {
                item_col = item_col.child(
                    div()
                        .id(format!("session-wrap-{}", session.id))
                        .on_mouse_down(
                            MouseButton::Right,
                            cx.listener(move |this, ev: &MouseDownEvent, _w, cx| {
                                this.context_menu_session = Some(idx);
                                this.context_menu_pos = Some(ev.position);
                                cx.notify();
                            }),
                        )
                        .child(
                            NavItem::new(
                                format!("session-{}", session.id),
                                session.title.clone(),
                                is_active,
                            )
                            .tooltip(session.title.clone())
                            .on_click(cx.listener(
                                move |this, _event, _window, cx| {
                                    this.switch_session(idx, cx);
                                },
                            )),
                        ),
                );
            }

            list = list.child(item_col);
        }

        div()
            .w(theme::sidebar_w())
            .h_full()
            .flex()
            .flex_col()
            .bg(theme::surface())
            .border_r(theme::border_1())
            .border_color(theme::line())
            .child(header)
            .child(list)
            .into_any_element()
    }

    /// Renders the main chat area.
    fn render_main_area(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let live_filter = self.model_filter_input.read(cx).text().trim().to_owned();
        if self.model_filter != live_filter {
            self.model_filter = live_filter;
        }
        let messages = self
            .sessions
            .get(self.active_session)
            .map_or_default(|s| s.messages.clone());

        div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .h_full()
            .child(self.render_top_row(cx))
            .child(self.render_message_feed(&messages, cx))
            .child(self.render_composer(cx))
            .into_any_element()
    }

    /// Renders a minimal top bar with the active session title, optional notice, and Export JSON action.
    fn render_top_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let title = self
            .sessions
            .get(self.active_session)
            .map_or_else(|| t!("chat.title").into_owned(), |s| s.title.clone());
        let title_tooltip: SharedString = title.clone().into();
        let active_idx = self.active_session;

        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .w_full()
            .min_w_0()
            .px(theme::s_12())
            .py(theme::s_8())
            .gap(theme::s_8())
            .border_b(theme::border_1())
            .border_color(theme::line())
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(theme::s_8())
                    .flex_1()
                    .min_w_0()
                    .child(
                        theme::type_detail(div())
                            .id("chat-active-title")
                            .min_w_0()
                            .overflow_hidden()
                            .truncate()
                            .font_weight(FontWeight::SEMIBOLD)
                            .tooltip(move |_window, cx| {
                                cx.new(|_| SessionTitleTooltip {
                                    title: title_tooltip.clone(),
                                })
                                .into()
                            })
                            .child(title),
                    )
                    .when_some(self.session_notice.as_ref(), |row, note| {
                        row.child(
                            theme::type_caption(div())
                                .text_color(theme::text_muted())
                                .child(note.clone()),
                        )
                    }),
            )
            .child(
                div().flex_shrink_0().child(
                    Button::new("btn-export-active-chat", t!("chat.ctx_export_json"))
                        .variant(ButtonVariant::Standard)
                        .size(ButtonSize::Small)
                        .on_click(cx.listener(move |this, _ev, _w, cx| {
                            this.export_session_json(active_idx, cx);
                        })),
                ),
            )
            .into_any_element()
    }

    /// Renders the scrollable message feed.
    fn render_message_feed(&self, messages: &[ChatMessage], cx: &mut Context<Self>) -> AnyElement {
        if messages.is_empty() {
            return div()
                .flex_1()
                .min_h_0()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .text_size(theme::fs_14())
                        .text_color(theme::text_muted())
                        .child(t!("chat.empty_hint")),
                )
                .into_any_element();
        }

        div()
            .id("chat-messages-scroll")
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_y_scroll()
            .track_scroll(&self.messages_scroll)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .w_full()
                    .p(theme::s_12())
                    .gap(theme::s_12())
                    .children(
                        messages
                            .iter()
                            .enumerate()
                            .map(|(idx, msg)| self.render_message(msg, idx, cx)),
                    ),
            )
            .into_any_element()
    }

    /// Renders a single message with Markdown/code-block formatting and per-reply actions.
    #[expect(
        clippy::too_many_lines,
        reason = "message card with reasoning, markdown blocks, metrics, and action buttons"
    )]
    fn render_message(
        &self,
        msg: &ChatMessage,
        msg_idx: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let is_user = msg.role == "user";
        let is_assistant = msg.role == "assistant";
        let role_label = if is_user {
            t!("chat.role_user").into_owned()
        } else if is_assistant {
            msg.metrics
                .as_ref()
                .map(|m| m.model.clone())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| t!("chat.role_assistant").into_owned())
        } else {
            "System".to_owned()
        };
        let copy_text = msg.content.clone();
        let is_hovered = self.hovered_msg_idx == Some(msg_idx);

        let bubble = div()
            .id(format!("chat-msg-card-{msg_idx}"))
            .on_hover(cx.listener(move |this, hovered: &bool, _window, cx| {
                if *hovered {
                    if this.hovered_msg_idx != Some(msg_idx) {
                        this.hovered_msg_idx = Some(msg_idx);
                        cx.notify();
                    }
                } else if this.hovered_msg_idx == Some(msg_idx) {
                    this.hovered_msg_idx = None;
                    cx.notify();
                }
            }))
            .flex()
            .flex_col()
            .gap(theme::s_8())
            .p(theme::s_12())
            .max_w(gpui::relative(if is_user { 0.74 } else { 0.86 }))
            .bg(if is_user {
                theme::wash_strong()
            } else {
                theme::card()
            })
            .border(theme::border_1())
            .border_color(if is_user {
                theme::signal_line()
            } else {
                theme::line()
            })
            .rounded(theme::r_12())
            .child(
                div()
                    .flex()
                    .flex_row()
                    .when(is_user, Styled::justify_end)
                    .child(
                        div()
                            .text_size(theme::fs_12())
                            .font_weight(FontWeight::BOLD)
                            .text_color(if is_user {
                                theme::signal()
                            } else {
                                theme::text_muted()
                            })
                            .child(role_label),
                    ),
            )
            .when(!msg.images.is_empty(), |this| {
                this.children(msg.images.iter().map(|img| {
                    div()
                        .text_size(theme::fs_12())
                        .text_color(theme::text_muted())
                        .child(format!("📎 {}", img.name))
                        .into_any_element()
                }))
            })
            .when(self.show_thinking && !msg.reasoning.is_empty(), |this| {
                this.child(
                    Card::new().child(
                        div()
                            .text_size(theme::fs_12())
                            .text_color(theme::text_muted())
                            .child(msg.reasoning.clone()),
                    ),
                )
            })
            .child(render_markdown_content(msg_idx, &msg.content, cx))
            .when(is_assistant, |this| {
                let metrics_text = msg.metrics.as_ref().map(|metrics| {
                    let speed_part = match metrics.prompt_tokens_per_sec {
                        Some(pp) => format!(
                            "{} {:.1} tok/s  ·  {} {:.1} tok/s",
                            t!("chat.metrics_pp"),
                            pp,
                            t!("chat.metrics_tg"),
                            metrics.tokens_per_sec
                        ),
                        None => format!(
                            "{} {:.1} tok/s",
                            t!("chat.metrics_tg"),
                            metrics.tokens_per_sec
                        ),
                    };
                    format!(
                        "{}  ·  {}  ·  {}",
                        metrics.model,
                        format_duration_ms(metrics.duration_ms),
                        speed_part
                    )
                });
                let streaming = self.is_streaming;
                let has_footer = metrics_text.is_some() || is_hovered;
                let hovered_tip =
                    self.hovered_action
                        .filter(|(idx, _)| *idx == msg_idx)
                        .map(|(_, action)| match action {
                            ReplyAction::Fork => t!("chat.fork_reply").into_owned(),
                            ReplyAction::Copy => t!("chat.copy_reply").into_owned(),
                            ReplyAction::Regen => t!("chat.regenerate_reply").into_owned(),
                        });
                this.when(has_footer, |this| {
                    this.child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(theme::s_8())
                            .min_h(theme::h_ctl_xs())
                            .pt(theme::s_4())
                            .child(
                                theme::type_caption(div())
                                    .text_color(theme::text_muted())
                                    .child(metrics_text.unwrap_or_default()),
                            )
                            .when(is_hovered, |row| {
                                row.child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(theme::s_4())
                                        .when_some(hovered_tip, |bar, tip| {
                                            bar.child(
                                                div()
                                                    .px(theme::s_6())
                                                    .py(theme::s_2())
                                                    .bg(theme::wash_strong())
                                                    .rounded(theme::r_4())
                                                    .child(
                                                        theme::type_caption(div())
                                                            .text_color(theme::text())
                                                            .child(tip),
                                                    ),
                                            )
                                        })
                                        .child(
                                            div()
                                                .id(format!("fork-reply-{msg_idx}"))
                                                .px(theme::s_6())
                                                .py(theme::s_2())
                                                .rounded(theme::r_4())
                                                .text_size(theme::fs_13())
                                                .text_color(if streaming {
                                                    theme::text_subtle()
                                                } else {
                                                    theme::text_muted()
                                                })
                                                .on_hover(cx.listener(
                                                    move |this, hovered: &bool, _w, cx| {
                                                        if *hovered {
                                                            this.hovered_action =
                                                                Some((msg_idx, ReplyAction::Fork));
                                                            cx.notify();
                                                        } else if this.hovered_action
                                                            == Some((msg_idx, ReplyAction::Fork))
                                                        {
                                                            this.hovered_action = None;
                                                            cx.notify();
                                                        }
                                                    },
                                                ))
                                                .when(!streaming, |el| {
                                                    el.cursor_pointer()
                                                        .hover(|s| {
                                                            s.bg(theme::wash_strong())
                                                                .text_color(theme::text())
                                                        })
                                                        .on_click(cx.listener(
                                                            move |this, _event, _window, cx| {
                                                                this.fork_at(msg_idx, cx);
                                                            },
                                                        ))
                                                })
                                                .child("⑂"),
                                        )
                                        .child(
                                            div()
                                                .id(format!("copy-reply-{msg_idx}"))
                                                .px(theme::s_6())
                                                .py(theme::s_2())
                                                .rounded(theme::r_4())
                                                .text_size(theme::fs_13())
                                                .text_color(theme::text_muted())
                                                .cursor_pointer()
                                                .on_hover(cx.listener(
                                                    move |this, hovered: &bool, _w, cx| {
                                                        if *hovered {
                                                            this.hovered_action =
                                                                Some((msg_idx, ReplyAction::Copy));
                                                            cx.notify();
                                                        } else if this.hovered_action
                                                            == Some((msg_idx, ReplyAction::Copy))
                                                        {
                                                            this.hovered_action = None;
                                                            cx.notify();
                                                        }
                                                    },
                                                ))
                                                .hover(|s| {
                                                    s.bg(theme::wash_strong())
                                                        .text_color(theme::text())
                                                })
                                                .on_click(cx.listener(
                                                    move |_this, _event, _window, cx| {
                                                        cx.write_to_clipboard(
                                                            gpui::ClipboardItem::new_string(
                                                                copy_text.clone(),
                                                            ),
                                                        );
                                                    },
                                                ))
                                                .child("⧉"),
                                        )
                                        .child(
                                            div()
                                                .id(format!("regen-reply-{msg_idx}"))
                                                .px(theme::s_6())
                                                .py(theme::s_2())
                                                .rounded(theme::r_4())
                                                .text_size(theme::fs_13())
                                                .text_color(if streaming {
                                                    theme::text_subtle()
                                                } else {
                                                    theme::text_muted()
                                                })
                                                .on_hover(cx.listener(
                                                    move |this, hovered: &bool, _w, cx| {
                                                        if *hovered {
                                                            this.hovered_action =
                                                                Some((msg_idx, ReplyAction::Regen));
                                                            cx.notify();
                                                        } else if this.hovered_action
                                                            == Some((msg_idx, ReplyAction::Regen))
                                                        {
                                                            this.hovered_action = None;
                                                            cx.notify();
                                                        }
                                                    },
                                                ))
                                                .when(!streaming, |el| {
                                                    el.cursor_pointer()
                                                        .hover(|s| {
                                                            s.bg(theme::wash_strong())
                                                                .text_color(theme::text())
                                                        })
                                                        .on_click(cx.listener(
                                                            move |this, _event, _window, cx| {
                                                                this.regenerate_at(msg_idx, cx);
                                                            },
                                                        ))
                                                })
                                                .child("↻"),
                                        ),
                                )
                            }),
                    )
                })
            });

        div()
            .flex()
            .flex_row()
            .w_full()
            .when(is_user, Styled::justify_end)
            .when(!is_user, Styled::justify_start)
            .child(bubble)
            .into_any_element()
    }

    /// Renders the collapsible popover above the composer when expanded.
    #[expect(
        clippy::too_many_lines,
        reason = "composed GPUI model and thinking popovers"
    )]
    fn render_composer_popover(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        match self.open_popover {
            ComposerPopover::None => None,
            ComposerPopover::Models => {
                let filtered = self.filtered_models();
                let mut panel = div()
                    .flex()
                    .flex_col()
                    .gap(theme::s_8())
                    .w_full()
                    .p(theme::s_12())
                    .bg(theme::card())
                    .border(theme::border_1())
                    .border_color(theme::line())
                    .rounded(theme::r_8())
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .w_full()
                            .min_w_0()
                            .gap(theme::s_8())
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(self.model_filter_input.clone()),
                            )
                            .child(
                                div().flex_shrink_0().child(
                                    Button::new("refresh-models", t!("chat.refresh_models"))
                                        .size(ButtonSize::Small)
                                        .on_click(cx.listener(move |this, _event, _window, cx| {
                                            this.set_endpoint(this.endpoint_base.clone(), cx);
                                        })),
                                ),
                            ),
                    );

                if filtered.is_empty() {
                    panel = panel
                        .child(theme::type_caption(div()).child(t!("chat.no_models").into_owned()));
                } else {
                    panel = panel.child(
                        div()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .gap(theme::s_6())
                            .children(filtered.iter().take(12).map(|model| {
                                let is_selected =
                                    self.selected_model.as_deref() == Some(model.id.as_str());
                                let model_id = model.id.clone();
                                div()
                                    .flex_shrink_0()
                                    .child(
                                        Button::new(format!("model-{}", model.id), &model.id)
                                            .variant(if is_selected {
                                                ButtonVariant::Primary
                                            } else {
                                                ButtonVariant::Standard
                                            })
                                            .size(ButtonSize::Small)
                                            .on_click(cx.listener(
                                                move |this, _event, _window, cx| {
                                                    this.select_model(model_id.clone(), cx);
                                                    this.open_popover = ComposerPopover::None;
                                                    cx.notify();
                                                },
                                            )),
                                    )
                                    .into_any_element()
                            })),
                    );
                }
                Some(panel.into_any_element())
            }
            ComposerPopover::Thinking => {
                let efforts = [
                    ReasoningEffort::None,
                    ReasoningEffort::Low,
                    ReasoningEffort::Medium,
                    ReasoningEffort::High,
                    ReasoningEffort::XHigh,
                    ReasoningEffort::Max,
                ];
                let panel = div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap(theme::s_8())
                    .w_full()
                    .p(theme::s_12())
                    .bg(theme::card())
                    .border(theme::border_1())
                    .border_color(theme::line())
                    .rounded(theme::r_8())
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(theme::s_8())
                            .child(
                                theme::type_caption(div())
                                    .child(t!("chat.effort_label").into_owned()),
                            )
                            .child(
                                segmented_track().children(efforts.into_iter().map(|effort| {
                                    let label = effort.label();
                                    SegmentOption::new(
                                        format!("effort-{label}"),
                                        label,
                                        effort == self.reasoning_effort,
                                    )
                                    .on_click(cx.listener(
                                        move |this, _event, _window, cx| {
                                            this.reasoning_effort = effort;
                                            this.open_popover = ComposerPopover::None;
                                            this.capture_active_settings(cx);
                                            cx.notify();
                                        },
                                    ))
                                })),
                            ),
                    )
                    .child(
                        Button::new("toggle-thinking", t!("chat.toggle_thinking"))
                            .variant(if self.show_thinking {
                                ButtonVariant::Primary
                            } else {
                                ButtonVariant::Standard
                            })
                            .size(ButtonSize::Small)
                            .on_click(cx.listener(move |this, _event, _window, cx| {
                                this.toggle_thinking(cx);
                            })),
                    );
                Some(panel.into_any_element())
            }
            ComposerPopover::Params => {
                let mut preset_row = div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(theme::s_6())
                    .w_full();
                for (idx, preset) in self.system_prompt_presets.iter().enumerate() {
                    let active = self.active_system_preset.as_deref() == Some(preset.name.as_str());
                    preset_row = preset_row.child(
                        Button::new(format!("sys-preset-{idx}"), preset.name.clone())
                            .variant(if active {
                                ButtonVariant::Primary
                            } else {
                                ButtonVariant::Standard
                            })
                            .size(ButtonSize::Small)
                            .on_click(cx.listener(move |this, _event, _window, cx| {
                                this.apply_system_preset(idx, cx);
                            })),
                    );
                }
                let has_active_preset = self.active_system_preset.is_some();
                let panel = div()
                    .flex()
                    .flex_col()
                    .gap(theme::s_8())
                    .w_full()
                    .p(theme::s_12())
                    .bg(theme::card())
                    .border(theme::border_1())
                    .border_color(theme::line())
                    .rounded(theme::r_8())
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                theme::type_caption(div())
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(t!("chat.params_title").into_owned()),
                            )
                            .child(
                                Button::new("reset-chat-params", t!("chat.params_reset"))
                                    .variant(ButtonVariant::Standard)
                                    .size(ButtonSize::Small)
                                    .on_click(cx.listener(move |this, _event, _window, cx| {
                                        this.reset_params(cx);
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap(theme::s_8())
                            .w_full()
                            .child(param_input_cell("Temperature", &self.temp_input))
                            .child(param_input_cell("Top-P", &self.top_p_input))
                            .child(param_input_cell("Max Tokens", &self.max_tokens_input)),
                    )
                    .child(param_input_cell(
                        &t!("chat.system_prompt_label"),
                        &self.system_prompt_input,
                    ))
                    .when(!self.system_prompt_presets.is_empty(), |this| {
                        this.child(preset_row)
                    })
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(theme::s_6())
                            .w_full()
                            .min_w_0()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(self.system_preset_name_input.clone()),
                            )
                            .child(
                                Button::new("save-sys-preset", t!("chat.sys_preset_save"))
                                    .variant(ButtonVariant::Standard)
                                    .size(ButtonSize::Small)
                                    .on_click(cx.listener(move |this, _event, _window, cx| {
                                        this.save_system_preset(cx);
                                    })),
                            )
                            .when(has_active_preset, |this| {
                                this.child(
                                    Button::new("del-sys-preset", t!("chat.sys_preset_delete"))
                                        .variant(ButtonVariant::Danger)
                                        .size(ButtonSize::Small)
                                        .on_click(cx.listener(move |this, _event, _window, cx| {
                                            this.delete_active_system_preset(cx);
                                        })),
                                )
                            }),
                    );
                Some(panel.into_any_element())
            }
        }
    }

    /// Renders the unified composer card: optional popover, attachment strip, prompt input, and
    /// Antigravity-style bottom bar.
    fn render_composer(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let attachments: Vec<(usize, String)> = self
            .pending_images
            .iter()
            .enumerate()
            .map(|(idx, img)| (idx, img.name.clone()))
            .collect();

        let mut container = div()
            .flex()
            .flex_col()
            .gap(theme::s_8())
            .w_full()
            .p(theme::s_12())
            .border_t(theme::border_1())
            .border_color(theme::line());

        if let Some(popover) = self.render_composer_popover(cx) {
            container = container.child(popover);
        }

        container
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(theme::s_8())
                    .w_full()
                    .bg(theme::surface())
                    .border(theme::border_1())
                    .border_color(theme::line())
                    .rounded(theme::r_12())
                    .p(theme::s_12())
                    .when(!attachments.is_empty(), |this| {
                        this.child(
                            div()
                                .flex()
                                .flex_row()
                                .flex_wrap()
                                .w_full()
                                .gap(theme::s_6())
                                .children(attachments.into_iter().map(|(idx, name)| {
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(theme::s_6())
                                        .bg(theme::wash())
                                        .border(theme::border_1())
                                        .border_color(theme::line())
                                        .rounded(theme::r_8())
                                        .px(theme::s_8())
                                        .py(theme::s_4())
                                        .child(
                                            div()
                                                .text_size(theme::fs_12())
                                                .text_color(theme::text_muted())
                                                .child(format!("🖼 {name}")),
                                        )
                                        .child(
                                            Button::new(format!("rm-img-{idx}"), "×")
                                                .variant(ButtonVariant::Standard)
                                                .size(ButtonSize::Small)
                                                .on_click(cx.listener(
                                                    move |this, _event, _window, cx| {
                                                        this.remove_image(idx, cx);
                                                    },
                                                )),
                                        )
                                        .into_any_element()
                                })),
                        )
                    })
                    .child(div().w_full().min_w_0().child(self.prompt_input.clone()))
                    .child(self.render_composer_toolbar(cx)),
            )
            .into_any_element()
    }

    /// Renders the Antigravity-style compact bottom toolbar inside the composer card:
    /// `+` attachment, collapsible model dropdown, collapsible thinking dropdown, live
    /// `tok/s · Ctx % · Cache %` telemetry, and Send button.
    #[expect(
        clippy::too_many_lines,
        reason = "composed GPUI bottom composer toolbar"
    )]
    fn render_composer_toolbar(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let model_label = self
            .selected_model
            .clone()
            .unwrap_or_else(|| t!("chat.select_model").into_owned());
        let effort_label = format!(
            "{}: {} ▾",
            t!("chat.thinking_short"),
            self.reasoning_effort.label()
        );
        let selected_ctx = self
            .selected_model
            .as_deref()
            .and_then(|id| self.models.iter().find(|m| m.id == id))
            .and_then(|m| m.context_length);

        let metrics_text = if let Some(metrics) = &self.last_metrics {
            let mut parts = Vec::new();
            if let Some(pp) = metrics.prompt_tokens_per_sec {
                parts.push(format!("● {} {pp:.1}", t!("chat.metrics_pp")));
                parts.push(format!(
                    "{} {:.1} tok/s",
                    t!("chat.metrics_tg"),
                    metrics.tokens_per_sec
                ));
            } else {
                parts.push(format!("● {:.1} tok/s", metrics.tokens_per_sec));
            }
            if let Some(ctx_pct) = metrics.context_pct(selected_ctx) {
                parts.push(format!("{} {ctx_pct:.0}%", t!("chat.metrics_ctx")));
            }
            if let Some(cache_pct) = metrics.cache_hit_pct() {
                parts.push(format!("{} {cache_pct:.1}%", t!("chat.metrics_cache")));
            }
            parts.join(" · ")
        } else {
            String::new()
        };

        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .w_full()
            .min_w_0()
            .gap(theme::s_8())
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(theme::s_6())
                    .flex_shrink_0()
                    .child(
                        Button::new("pick-images", "+")
                            .variant(ButtonVariant::Standard)
                            .size(ButtonSize::Small)
                            .on_click(cx.listener(move |this, _event, _window, cx| {
                                this.pick_images(cx);
                            })),
                    )
                    .child(
                        Button::new("toggle-model-popover", format!("{model_label} ▾"))
                            .variant(if self.open_popover == ComposerPopover::Models {
                                ButtonVariant::Primary
                            } else {
                                ButtonVariant::Standard
                            })
                            .size(ButtonSize::Small)
                            .on_click(cx.listener(move |this, _event, _window, cx| {
                                this.open_popover = if this.open_popover == ComposerPopover::Models
                                {
                                    ComposerPopover::None
                                } else {
                                    ComposerPopover::Models
                                };
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("toggle-thinking-popover", effort_label)
                            .variant(if self.open_popover == ComposerPopover::Thinking {
                                ButtonVariant::Primary
                            } else {
                                ButtonVariant::Standard
                            })
                            .size(ButtonSize::Small)
                            .on_click(cx.listener(move |this, _event, _window, cx| {
                                this.open_popover =
                                    if this.open_popover == ComposerPopover::Thinking {
                                        ComposerPopover::None
                                    } else {
                                        ComposerPopover::Thinking
                                    };
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new(
                            "toggle-params-popover",
                            format!("{} ▾", t!("chat.params_short")),
                        )
                        .variant(if self.open_popover == ComposerPopover::Params {
                            ButtonVariant::Primary
                        } else {
                            ButtonVariant::Standard
                        })
                        .size(ButtonSize::Small)
                        .on_click(cx.listener(
                            move |this, _event, _window, cx| {
                                this.open_popover = if this.open_popover == ComposerPopover::Params
                                {
                                    ComposerPopover::None
                                } else {
                                    ComposerPopover::Params
                                };
                                cx.notify();
                            },
                        )),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .flex()
                    .justify_center()
                    .child(
                        theme::type_caption(div())
                            .whitespace_nowrap()
                            .overflow_hidden()
                            .text_color(theme::text_muted())
                            .child(metrics_text),
                    ),
            )
            .child(div().flex_shrink_0().child(if self.is_streaming {
                Button::new("stop-stream", t!("chat.stop_action"))
                    .variant(ButtonVariant::Danger)
                    .size(ButtonSize::Small)
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.stop_generation(cx);
                    }))
            } else {
                Button::new("send", t!("chat.send_action"))
                    .variant(ButtonVariant::Primary)
                    .size(ButtonSize::Small)
                    .on_click(cx.listener(move |this, _event, _window, cx| {
                        this.send_message(cx);
                    }))
            }))
            .into_any_element()
    }
}

/// Renders a single labeled input cell inside the sampling parameters popover.
fn param_input_cell(label: &str, input: &Entity<TextInput>) -> Div {
    div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(theme::s_4())
        .child(theme::type_caption(div()).child(label.to_owned()))
        .child(input.clone())
}

/// Block-level Markdown element parsed from an assistant or user message.
#[derive(Clone, Debug, PartialEq, Eq)]
enum MdBlock {
    /// Regular paragraph text.
    Paragraph(String),
    /// ATX heading (`#`, `##`, `###`).
    Heading { level: u8, text: String },
    /// Blockquote (`> ...`).
    Quote(String),
    /// Fenced code block (` ```lang ... ``` `).
    Code { lang: String, code: String },
}

/// Parses Markdown text into block-level elements (fenced code, headings, quotes, paragraphs).
fn parse_markdown_blocks(input: &str) -> Vec<MdBlock> {
    let mut blocks = Vec::new();
    let mut para_lines: Vec<&str> = Vec::new();
    let mut quote_lines: Vec<&str> = Vec::new();
    let mut in_code = false;
    let mut code_lang = String::new();
    let mut code_lines: Vec<&str> = Vec::new();

    let flush_para = |lines: &mut Vec<&str>, out: &mut Vec<MdBlock>| {
        if !lines.is_empty() {
            out.push(MdBlock::Paragraph(lines.join("\n")));
            lines.clear();
        }
    };
    let flush_quote = |lines: &mut Vec<&str>, out: &mut Vec<MdBlock>| {
        if !lines.is_empty() {
            out.push(MdBlock::Quote(lines.join("\n")));
            lines.clear();
        }
    };

    for line in input.lines() {
        let trimmed = line.trim_start();
        if in_code {
            if trimmed.starts_with("```") {
                blocks.push(MdBlock::Code {
                    lang: std::mem::take(&mut code_lang),
                    code: code_lines.join("\n"),
                });
                code_lines.clear();
                in_code = false;
            } else {
                code_lines.push(line);
            }
            continue;
        }

        if let Some(rest) = trimmed.strip_prefix("```") {
            flush_para(&mut para_lines, &mut blocks);
            flush_quote(&mut quote_lines, &mut blocks);
            rest.trim().clone_into(&mut code_lang);
            in_code = true;
            continue;
        }

        if trimmed.is_empty() {
            flush_para(&mut para_lines, &mut blocks);
            flush_quote(&mut quote_lines, &mut blocks);
            continue;
        }

        if let Some(rest) = trimmed.strip_prefix("### ") {
            flush_para(&mut para_lines, &mut blocks);
            flush_quote(&mut quote_lines, &mut blocks);
            blocks.push(MdBlock::Heading {
                level: 3,
                text: rest.to_owned(),
            });
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("## ") {
            flush_para(&mut para_lines, &mut blocks);
            flush_quote(&mut quote_lines, &mut blocks);
            blocks.push(MdBlock::Heading {
                level: 2,
                text: rest.to_owned(),
            });
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("# ") {
            flush_para(&mut para_lines, &mut blocks);
            flush_quote(&mut quote_lines, &mut blocks);
            blocks.push(MdBlock::Heading {
                level: 1,
                text: rest.to_owned(),
            });
            continue;
        }

        if let Some(rest) = trimmed.strip_prefix("> ") {
            flush_para(&mut para_lines, &mut blocks);
            quote_lines.push(rest);
            continue;
        }

        flush_quote(&mut quote_lines, &mut blocks);
        para_lines.push(line);
    }

    if in_code {
        blocks.push(MdBlock::Code {
            lang: code_lang,
            code: code_lines.join("\n"),
        });
    }
    flush_para(&mut para_lines, &mut blocks);
    flush_quote(&mut quote_lines, &mut blocks);
    blocks
}

/// Renders parsed Markdown blocks with styled fenced code blocks and per-block copy buttons.
#[expect(
    clippy::too_many_lines,
    reason = "renders paragraph, heading, quote, and fenced code blocks with copy button"
)]
fn render_markdown_content(msg_idx: usize, content: &str, cx: &mut Context<ChatPane>) -> Div {
    let blocks = parse_markdown_blocks(content);
    let mut container = div().flex().flex_col().gap(theme::s_8()).w_full().min_w_0();
    for (block_idx, block) in blocks.into_iter().enumerate() {
        match block {
            MdBlock::Paragraph(text) => {
                container = container.child(
                    div()
                        .text_size(theme::fs_14())
                        .text_color(theme::text())
                        .child(text),
                );
            }
            MdBlock::Heading { level, text } => {
                let size = if level == 1 {
                    theme::fs_15()
                } else {
                    theme::fs_14()
                };
                container = container.child(
                    div()
                        .text_size(size)
                        .font_weight(FontWeight::BOLD)
                        .text_color(theme::text())
                        .child(text),
                );
            }
            MdBlock::Quote(text) => {
                container = container.child(
                    div()
                        .pl(theme::s_8())
                        .border_l(theme::border_1())
                        .border_color(theme::line())
                        .text_size(theme::fs_14())
                        .text_color(theme::text_muted())
                        .child(text),
                );
            }
            MdBlock::Code { lang, code } => {
                let header_lang = if lang.is_empty() {
                    String::from("code")
                } else {
                    lang
                };
                let code_for_copy = code.clone();
                let code_lines: Vec<String> = code.lines().map(ToOwned::to_owned).collect();
                container = container.child(
                    div()
                        .flex()
                        .flex_col()
                        .w_full()
                        .min_w_0()
                        .bg(theme::wash())
                        .border(theme::border_1())
                        .border_color(theme::line())
                        .rounded(theme::r_8())
                        .overflow_hidden()
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .px(theme::s_8())
                                .py(theme::s_4())
                                .border_b(theme::border_1())
                                .border_color(theme::line())
                                .child(
                                    theme::type_mono(div())
                                        .text_size(theme::fs_12())
                                        .text_color(theme::text_muted())
                                        .child(header_lang),
                                )
                                .child(
                                    Button::new(
                                        format!("copy-code-{msg_idx}-{block_idx}"),
                                        t!("chat.copy_code"),
                                    )
                                    .variant(ButtonVariant::Standard)
                                    .size(ButtonSize::Small)
                                    .on_click(cx.listener(
                                        move |_this, _event, _window, cx| {
                                            cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                                                code_for_copy.clone(),
                                            ));
                                        },
                                    )),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .p(theme::s_8())
                                .w_full()
                                .min_w_0()
                                .children(code_lines.into_iter().map(|line| {
                                    theme::type_mono(div())
                                        .text_size(theme::fs_12())
                                        .text_color(theme::text())
                                        .child(if line.is_empty() {
                                            String::from(" ")
                                        } else {
                                            line
                                        })
                                        .into_any_element()
                                })),
                        ),
                );
            }
        }
    }
    container
}

/// Formats elapsed milliseconds into a concise human-readable duration (`1.4s` / `2m 21s`).
fn format_duration_ms(duration_ms: u64) -> String {
    let total_secs = duration_ms / 1000;
    if total_secs >= 60 {
        let mins = total_secs / 60;
        let secs = total_secs % 60;
        format!("{mins}m {secs}s")
    } else {
        format!("{:.1}s", duration_ms as f64 / 1000.0)
    }
}

/// Loads sessions from the profile directory.
fn load_sessions() -> Option<Vec<ChatSession>> {
    let path = profile_dir().ok()?.join("chats.json");
    let content = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&content).ok()
}

/// Loads saved system prompt presets from `profile/system_prompts.json`.
fn load_system_prompt_presets() -> Vec<SystemPromptPreset> {
    let Some(dir) = profile_dir().ok() else {
        return Vec::new();
    };
    let path = dir.join("system_prompts.json");
    let Ok(content) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    serde_json::from_str(&content).unwrap_or_default()
}

/// Persists saved system prompt presets to `profile/system_prompts.json`.
fn save_system_prompt_presets(presets: &[SystemPromptPreset]) {
    if let Ok(dir) = profile_dir() {
        let path = dir.join("system_prompts.json");
        if let Ok(content) = serde_json::to_string_pretty(presets) {
            let _ = std::fs::write(path, content);
        }
    }
}

/// Saves sessions to the profile directory.
fn save_sessions(sessions: &[ChatSession]) {
    if let Ok(dir) = profile_dir() {
        let path = dir.join("chats.json");
        if let Ok(content) = serde_json::to_string_pretty(sessions) {
            let _ = std::fs::write(path, content);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{MdBlock, parse_markdown_blocks};

    #[test]
    fn parses_fenced_code_headings_quotes_and_paragraphs() {
        let input = "# Title\n\nIntro line\n\n> quoted note\n\n```rust\nfn main() {}\n```\n\nDone.";
        let blocks = parse_markdown_blocks(input);
        assert_eq!(
            blocks,
            vec![
                MdBlock::Heading {
                    level: 1,
                    text: String::from("Title"),
                },
                MdBlock::Paragraph(String::from("Intro line")),
                MdBlock::Quote(String::from("quoted note")),
                MdBlock::Code {
                    lang: String::from("rust"),
                    code: String::from("fn main() {}"),
                },
                MdBlock::Paragraph(String::from("Done.")),
            ]
        );
    }

    #[test]
    fn parses_unclosed_streaming_code_fence() {
        let blocks = parse_markdown_blocks("```python\nprint(1)");
        assert_eq!(
            blocks,
            vec![MdBlock::Code {
                lang: String::from("python"),
                code: String::from("print(1)"),
            }]
        );
    }
}
