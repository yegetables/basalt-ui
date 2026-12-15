//! Reusable editable text input GPUI entity with clipboard text/image paste support.

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    Bounds, ClipboardEntry, ClipboardItem, Context, ElementId, ElementInputHandler,
    EntityInputHandler, FocusHandle, Focusable, ImageFormat, InteractiveElement, IntoElement,
    KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement, Pixels,
    Point, Render, ShapedLine, SharedString, Styled, TextAlign, TextRun, UTF16Selection, Window,
    WrappedLine, canvas, div, fill, point, size,
};
use parking_lot::Mutex;

use crate::theme;

/// Image extensions accepted when a file path is pasted into a [`TextInput`].
const PASTED_IMAGE_EXTENSIONS: [&str; 4] = ["png", "jpg", "jpeg", "webp"];

/// Caret blink interval in milliseconds.
const CARET_BLINK_MS: u64 = 530;

/// An image captured from the system clipboard by a [`TextInput`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PastedImage {
    /// Raw encoded image bytes exactly as provided by the clipboard.
    pub bytes: Vec<u8>,
    /// MIME type matching [`PastedImage::bytes`], e.g. `"image/png"`.
    pub mime: &'static str,
    /// Suggested file name for the pasted image, e.g. `"clipboard.png"`.
    pub name: String,
}

/// Returns the largest UTF-8 char boundary strictly less than `idx`, clamped to `0`.
///
/// If `idx` already lands on a char boundary it is returned unchanged.
#[must_use]
pub fn prev_char_boundary(s: &str, idx: usize) -> usize {
    let idx = idx.min(s.len());
    if idx == 0 {
        return 0;
    }
    let mut prev = idx - 1;
    while prev > 0 && !s.is_char_boundary(prev) {
        prev -= 1;
    }
    if s.is_char_boundary(prev) { prev } else { 0 }
}

/// Returns the smallest UTF-8 char boundary strictly greater than `idx`, clamped to `s.len()`.
///
/// If `idx` already lands on a char boundary it is returned unchanged.
#[must_use]
pub fn next_char_boundary(s: &str, idx: usize) -> usize {
    let idx = idx.min(s.len());
    if idx >= s.len() {
        return s.len();
    }
    let mut next = idx + 1;
    while next < s.len() && !s.is_char_boundary(next) {
        next += 1;
    }
    next.min(s.len())
}

/// Clamps `idx` to the nearest valid UTF-8 char boundary inside `s`.
#[must_use]
pub fn clamp_char_boundary(s: &str, idx: usize) -> usize {
    let idx = idx.min(s.len());
    if s.is_char_boundary(idx) {
        return idx;
    }
    let mut clamped = idx;
    while clamped > 0 && !s.is_char_boundary(clamped) {
        clamped -= 1;
    }
    clamped
}

/// Converts a UTF-8 byte offset into a UTF-16 code-unit offset (used by OS IME APIs).
#[must_use]
pub fn utf8_to_utf16_offset(s: &str, byte_offset: usize) -> usize {
    let clamped = clamp_char_boundary(s, byte_offset);
    s[..clamped].encode_utf16().count()
}

/// Converts a UTF-16 code-unit offset (from OS IME APIs) into a UTF-8 byte offset.
#[must_use]
pub fn utf16_to_utf8_offset(s: &str, utf16_offset: usize) -> usize {
    let mut utf16_seen = 0usize;
    for (byte_idx, ch) in s.char_indices() {
        if utf16_seen >= utf16_offset {
            return byte_idx;
        }
        utf16_seen += ch.len_utf16();
    }
    s.len()
}

/// Returns the byte range of the word/token enclosing `idx` for double-click selection.
#[must_use]
pub fn word_range_at(s: &str, idx: usize) -> Range<usize> {
    if s.is_empty() {
        return 0..0;
    }
    let idx = clamp_char_boundary(s, idx);
    let is_word = |c: char| c.is_alphanumeric() || c == '_' || c == '-';
    let probe = if idx < s.len() {
        idx
    } else {
        prev_char_boundary(s, idx)
    };
    let Some(ch) = s[probe..].chars().next() else {
        return idx..idx;
    };
    let target_word = is_word(ch);

    let mut start = probe;
    while start > 0 {
        let prev = prev_char_boundary(s, start);
        let Some(prev_ch) = s[prev..start].chars().next() else {
            break;
        };
        if is_word(prev_ch) == target_word {
            start = prev;
        } else {
            break;
        }
    }

    let mut end = next_char_boundary(s, probe);
    while end < s.len() {
        let next = next_char_boundary(s, end);
        let Some(next_ch) = s[end..next].chars().next() else {
            break;
        };
        if is_word(next_ch) == target_word {
            end = next;
        } else {
            break;
        }
    }

    start..end
}

/// Strips surrounding whitespace and one optional matching pair of quotes from a pasted string.
fn normalize_pasted_path(raw: &str) -> &str {
    let trimmed = raw.trim();
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2 {
        let first = bytes[0];
        let last = bytes[bytes.len() - 1];
        if (first == b'"' && last == b'"') || (first == b'\'' && last == b'\'') {
            return trimmed[1..trimmed.len() - 1].trim();
        }
    }
    trimmed
}

/// Returns `true` when `path` exists as a file with a supported image extension.
fn is_pasted_image_path(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    let Some(ext) = path.extension().and_then(std::ffi::OsStr::to_str) else {
        return false;
    };
    PASTED_IMAGE_EXTENSIONS
        .iter()
        .any(|candidate| ext.eq_ignore_ascii_case(candidate))
}

/// Cached layout information used for hit-testing and IME bounds queries.
enum LayoutCacheEntry {
    /// Single-line layout with horizontal scroll.
    Single {
        bounds: Bounds<Pixels>,
        line: Box<ShapedLine>,
        scroll_x: Pixels,
    },
    /// Soft-wrapped multi-line layout with vertical scroll.
    Multi {
        bounds: Bounds<Pixels>,
        lines: Vec<WrappedLine>,
        line_starts: Vec<usize>,
        line_tops: Vec<Pixels>,
        line_height: Pixels,
        scroll_y: Pixels,
    },
}

type LayoutCache = Arc<Mutex<Option<LayoutCacheEntry>>>;

/// Normalizes text inserted into the input (newlines are allowed only in multi-line mode).
fn normalize_inserted_text(text: &str, multiline: bool) -> String {
    if multiline {
        text.replace("\r\n", "\n").replace('\r', "\n")
    } else {
        text.replace(['\r', '\n'], " ")
    }
}

/// Maps a byte index inside a multi-line layout to a point relative to the text origin.
fn multi_index_position(
    lines: &[WrappedLine],
    line_starts: &[usize],
    line_tops: &[Pixels],
    line_height: Pixels,
    index: usize,
) -> Point<Pixels> {
    let mut line_idx = lines.len().saturating_sub(1);
    for (i, start) in line_starts.iter().enumerate() {
        if index >= *start {
            line_idx = i;
        } else {
            break;
        }
    }
    let Some(line) = lines.get(line_idx) else {
        return point(Pixels::ZERO, Pixels::ZERO);
    };
    let line_start = line_starts.get(line_idx).copied().unwrap_or(0);
    let local = index.saturating_sub(line_start).min(line.len());
    let local = clamp_char_boundary(line.text.as_ref(), local);
    let pos = line
        .position_for_index(local, line_height)
        .unwrap_or(point(Pixels::ZERO, Pixels::ZERO));
    let top = line_tops.get(line_idx).copied().unwrap_or(Pixels::ZERO);
    point(pos.x, top + pos.y)
}

/// Editable monospace text input supporting keyboard typing, cursor navigation,
/// backspace/delete, Ctrl+V paste (text or image), Ctrl+C copy, Ctrl+A/Ctrl+U clear, and
/// Enter submit. In multi-line mode (see TextInput::with_multiline) Enter inserts a newline
/// and Ctrl+Enter submits.
///
/// The caret is tracked as a real UTF-8 byte offset (TextInput::cursor), blinks every
/// CARET_BLINK_MS milliseconds while focused, follows scrolling, and can be repositioned
/// with a mouse click.
///
/// When image paste is enabled via TextInput::with_image_paste, Ctrl+V first looks for an
/// image on the clipboard, then for a pasted file path pointing at an image file, and finally
/// falls back to plain text pasting.
#[expect(
    clippy::struct_excessive_bools,
    reason = "tracks independent UI input state flags (blink, focus, paste mode, borderless, submit)"
)]
pub struct TextInput {
    id: ElementId,
    value: String,
    cursor: usize,
    selection_anchor: Option<usize>,
    marked_range: Option<Range<usize>>,
    dragging: bool,
    cursor_visible: bool,
    was_focused: bool,
    last_edit_epoch: u64,
    placeholder: SharedString,
    focus_handle: FocusHandle,
    allow_image_paste: bool,
    pasted_images: Vec<PastedImage>,
    pasted_image_paths: Vec<PathBuf>,
    submitted: bool,
    borderless: bool,
    multiline: bool,
    multiline_height: Option<Pixels>,
    layout_cache: LayoutCache,
}

impl TextInput {
    /// Creates a new editable text input with initial text and placeholder.
    pub fn new(
        id: impl Into<ElementId>,
        initial: impl Into<String>,
        placeholder: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) -> Self {
        let value = initial.into();
        let cursor = value.len();
        let this = Self {
            id: id.into(),
            value,
            cursor,
            selection_anchor: None,
            marked_range: None,
            dragging: false,
            cursor_visible: true,
            was_focused: false,
            last_edit_epoch: 0,
            placeholder: placeholder.into(),
            focus_handle: cx.focus_handle(),
            allow_image_paste: false,
            pasted_images: Vec::new(),
            pasted_image_paths: Vec::new(),
            submitted: false,
            borderless: false,
            multiline: false,
            multiline_height: None,
            layout_cache: Arc::new(Mutex::new(None)),
        };

        cx.spawn(async move |this, cx| {
            let mut seen_epoch = 0u64;
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(CARET_BLINK_MS))
                    .await;
                let ok = this
                    .update(cx, |this, cx| {
                        if !this.was_focused {
                            return;
                        }
                        if this.last_edit_epoch != seen_epoch {
                            seen_epoch = this.last_edit_epoch;
                            return;
                        }
                        this.cursor_visible = !this.cursor_visible;
                        cx.notify();
                    })
                    .is_ok();
                if !ok {
                    break;
                }
            }
        })
        .detach();

        this
    }

    /// Returns the current text value.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.value
    }

    /// Returns the current caret position as a UTF-8 byte offset into [`TextInput::text`].
    #[must_use]
    pub fn cursor(&self) -> usize {
        self.cursor
    }

    /// Replaces the current text value and moves the caret to the end of the new text.
    pub fn set_text(&mut self, value: impl Into<String>, cx: &mut Context<Self>) {
        self.value = value.into();
        self.cursor = self.value.len();
        self.selection_anchor = None;
        self.dragging = false;
        self.cursor_visible = true;
        self.last_edit_epoch = self.last_edit_epoch.wrapping_add(1);
        cx.notify();
    }

    /// Enables or disables clipboard image and image-path pasting.
    ///
    /// When enabled, `Ctrl+V` captures clipboard images and pasted image file paths instead of
    /// inserting them as text. Disabled by default.
    #[must_use]
    pub fn with_image_paste(mut self, enabled: bool) -> Self {
        self.allow_image_paste = enabled;
        self
    }

    /// Renders the input without its own background, border, or rounding.
    ///
    /// Use this to embed the input cleanly inside a unified composer card that already draws the
    /// surrounding chrome.
    #[must_use]
    pub fn with_borderless(mut self, borderless: bool) -> Self {
        self.borderless = borderless;
        self
    }

    /// Enables multi-line editing: Enter inserts a newline and Ctrl+Enter submits.
    #[must_use]
    pub fn with_multiline(mut self, multiline: bool) -> Self {
        self.multiline = multiline;
        self
    }

    /// Overrides the fixed height of a multi-line input (defaults to three text rows).
    #[must_use]
    pub fn with_multiline_height(mut self, height: Pixels) -> Self {
        self.multiline_height = Some(height);
        self
    }

    /// Drains and returns every image captured from the clipboard since the last call.
    pub fn take_pasted_images(&mut self) -> Vec<PastedImage> {
        std::mem::take(&mut self.pasted_images)
    }

    /// Drains and returns every pasted image file path captured since the last call.
    pub fn take_pasted_image_paths(&mut self) -> Vec<PathBuf> {
        std::mem::take(&mut self.pasted_image_paths)
    }

    /// Returns whether `Enter` was pressed since the last call and clears the flag.
    pub fn take_submitted(&mut self) -> bool {
        std::mem::take(&mut self.submitted)
    }

    /// Marks the caret as freshly edited so the blink timer restarts from a visible state.
    fn touch_caret(&mut self) {
        self.cursor_visible = true;
        self.last_edit_epoch = self.last_edit_epoch.wrapping_add(1);
    }

    /// Clamps the caret and selection anchor to valid UTF-8 boundaries inside the current value.
    fn clamp_cursor(&mut self) {
        self.cursor = clamp_char_boundary(&self.value, self.cursor);
        if let Some(anchor) = self.selection_anchor {
            let clamped = clamp_char_boundary(&self.value, anchor);
            self.selection_anchor = (clamped != self.cursor).then_some(clamped);
        }
    }

    /// Returns the ordered byte range of the active text selection, if non-empty.
    #[must_use]
    pub fn selected_range(&self) -> Option<Range<usize>> {
        let anchor = clamp_char_boundary(&self.value, self.selection_anchor?);
        let cursor = clamp_char_boundary(&self.value, self.cursor);
        match anchor.cmp(&cursor) {
            std::cmp::Ordering::Equal => None,
            std::cmp::Ordering::Less => Some(anchor..cursor),
            std::cmp::Ordering::Greater => Some(cursor..anchor),
        }
    }

    /// Deletes the active selection if present and places the caret at its start.
    fn delete_selection(&mut self) -> bool {
        let Some(range) = self.selected_range() else {
            return false;
        };
        self.value.drain(range.clone());
        self.cursor = range.start;
        self.selection_anchor = None;
        true
    }

    /// Moves the caret to `target`, preserving or clearing the selection according to `extend`.
    fn move_cursor_to(&mut self, target: usize, extend: bool) {
        let target = clamp_char_boundary(&self.value, target);
        if extend {
            if self.selection_anchor.is_none() {
                self.selection_anchor = Some(self.cursor);
            }
            self.cursor = target;
            if self.selection_anchor == Some(self.cursor) {
                self.selection_anchor = None;
            }
        } else {
            self.cursor = target;
            self.selection_anchor = None;
        }
    }

    /// Maps a window position to the closest UTF-8 byte index in self.value.
    #[expect(
        clippy::significant_drop_tightening,
        reason = "layout cache guard is held only for the lookup; early returns are the common path"
    )]
    fn index_for_mouse_position(&self, mouse_x: Pixels, mouse_y: Pixels) -> usize {
        let guard = self.layout_cache.lock();
        let Some(entry) = guard.as_ref() else {
            return self.value.len();
        };
        if self.value.is_empty() {
            return 0;
        }
        match entry {
            LayoutCacheEntry::Single {
                bounds,
                line,
                scroll_x,
            } => {
                let local_x = mouse_x - bounds.left() + *scroll_x;
                clamp_char_boundary(&self.value, line.closest_index_for_x(local_x))
            }
            LayoutCacheEntry::Multi {
                bounds,
                lines,
                line_starts,
                line_tops,
                line_height,
                scroll_y,
            } => {
                let local_x = mouse_x - bounds.left();
                let local_y = mouse_y - bounds.top() + *scroll_y;
                let mut line_idx = 0usize;
                for (i, top) in line_tops.iter().enumerate() {
                    if local_y >= *top {
                        line_idx = i;
                    } else {
                        break;
                    }
                }
                let Some(line) = lines.get(line_idx) else {
                    return self.value.len();
                };
                let y_in_line = (local_y - line_tops[line_idx]).max(Pixels::ZERO);
                let local_idx = line
                    .closest_index_for_position(point(local_x, y_in_line), *line_height)
                    .unwrap_or_else(|idx| idx);
                let line_start = line_starts.get(line_idx).copied().unwrap_or(0);
                let clamped = local_idx.min(line.len());
                clamp_char_boundary(&self.value, line_start + clamped)
            }
        }
    }

    /// Inserts `text` at the caret (replacing any active selection) and advances the caret.
    fn insert_at_cursor(&mut self, text: &str) {
        self.delete_selection();
        self.clamp_cursor();
        self.value.insert_str(self.cursor, text);
        self.cursor += text.len();
    }

    fn paste_clipboard(&mut self, item: &ClipboardItem, cx: &mut Context<Self>) {
        if self.allow_image_paste {
            if let Some(image) = item.entries().iter().find_map(|entry| match entry {
                ClipboardEntry::Image(img) => Some(img.clone()),
                _ => None,
            }) {
                let (mime, name) = match image.format() {
                    ImageFormat::Jpeg => ("image/jpeg", "clipboard.jpg"),
                    ImageFormat::Webp => ("image/webp", "clipboard.webp"),
                    _ => ("image/png", "clipboard.png"),
                };
                self.pasted_images.push(PastedImage {
                    bytes: image.bytes().to_vec(),
                    mime,
                    name: name.to_owned(),
                });
                self.touch_caret();
                cx.notify();
                return;
            }

            if let Some(text) = item.text() {
                let candidate = normalize_pasted_path(&text);
                if !candidate.is_empty() && is_pasted_image_path(Path::new(candidate)) {
                    self.pasted_image_paths.push(PathBuf::from(candidate));
                    self.touch_caret();
                    cx.notify();
                    return;
                }
            }
        }

        if let Some(text) = item.text() {
            let inserted = normalize_inserted_text(&text, self.multiline);
            self.insert_at_cursor(&inserted);
            self.touch_caret();
            cx.notify();
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "handles clipboard shortcuts, selection navigation, deletion, and character input"
    )]
    fn on_key_down(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        let ctrl = event.keystroke.modifiers.control || event.keystroke.modifiers.platform;
        let shift = event.keystroke.modifiers.shift;
        let alt = event.keystroke.modifiers.alt;

        self.touch_caret();

        if ctrl {
            match key {
                "v" | "V" => {
                    if let Some(item) = cx.read_from_clipboard() {
                        self.paste_clipboard(&item, cx);
                    }
                    return;
                }
                "c" | "C" => {
                    let copied = self
                        .selected_range()
                        .map_or_else(|| self.value.clone(), |range| self.value[range].to_owned());
                    cx.write_to_clipboard(ClipboardItem::new_string(copied));
                    return;
                }
                "x" | "X" => {
                    if let Some(range) = self.selected_range() {
                        let cut = self.value[range].to_owned();
                        cx.write_to_clipboard(ClipboardItem::new_string(cut));
                        self.delete_selection();
                    } else if !self.value.is_empty() {
                        cx.write_to_clipboard(ClipboardItem::new_string(self.value.clone()));
                        self.value.clear();
                        self.cursor = 0;
                        self.selection_anchor = None;
                    }
                    cx.notify();
                    return;
                }
                "a" | "A" => {
                    if !self.value.is_empty() {
                        self.selection_anchor = Some(0);
                        self.cursor = self.value.len();
                        cx.notify();
                    }
                    return;
                }
                "u" | "U" => {
                    self.value.clear();
                    self.cursor = 0;
                    self.selection_anchor = None;
                    cx.notify();
                    return;
                }
                _ => {}
            }
        }

        match key {
            "enter" => {
                if self.multiline {
                    if ctrl {
                        self.submitted = true;
                        cx.notify();
                    } else if !alt {
                        self.delete_selection();
                        self.clamp_cursor();
                        self.value.insert(self.cursor, '\n');
                        self.cursor += 1;
                        self.selection_anchor = None;
                        cx.notify();
                    }
                } else if !ctrl && !shift && !alt {
                    self.submitted = true;
                    cx.notify();
                }
            }
            "left" => {
                if !ctrl && !alt {
                    if !shift && let Some(range) = self.selected_range() {
                        self.move_cursor_to(range.start, false);
                    } else {
                        let prev = prev_char_boundary(&self.value, self.cursor);
                        self.move_cursor_to(prev, shift);
                    }
                    cx.notify();
                }
            }
            "right" => {
                if !ctrl && !alt {
                    if !shift && let Some(range) = self.selected_range() {
                        self.move_cursor_to(range.end, false);
                    } else {
                        let next = next_char_boundary(&self.value, self.cursor);
                        self.move_cursor_to(next, shift);
                    }
                    cx.notify();
                }
            }
            "home" => {
                if !ctrl && !alt {
                    self.move_cursor_to(0, shift);
                    cx.notify();
                }
            }
            "end" => {
                if !ctrl && !alt {
                    let end = self.value.len();
                    self.move_cursor_to(end, shift);
                    cx.notify();
                }
            }
            "backspace" => {
                if self.delete_selection() {
                    cx.notify();
                } else if self.cursor > 0 {
                    let prev = prev_char_boundary(&self.value, self.cursor);
                    self.value.drain(prev..self.cursor);
                    self.cursor = prev;
                    cx.notify();
                }
            }
            "delete" => {
                if self.delete_selection() {
                    cx.notify();
                } else if self.cursor < self.value.len() {
                    let next = next_char_boundary(&self.value, self.cursor);
                    self.value.drain(self.cursor..next);
                    cx.notify();
                }
            }
            "escape" if self.selection_anchor.is_some() => {
                self.selection_anchor = None;
                cx.notify();
            }
            _ => {
                // Printable text (both ASCII and CJK/IME compositions) is handled by
                // `EntityInputHandler::replace_text_in_range` via `window.handle_input`.
            }
        }
    }

    /// Resolves an optional UTF-16 replacement range into a valid UTF-8 byte range.
    fn resolve_ime_utf8_range(&self, range_utf16: Option<Range<usize>>) -> Range<usize> {
        if let Some(r) = range_utf16 {
            let start = utf16_to_utf8_offset(&self.value, r.start);
            let end = utf16_to_utf8_offset(&self.value, r.end);
            start.min(end)..start.max(end)
        } else if let Some(marked) = &self.marked_range {
            let start = clamp_char_boundary(&self.value, marked.start);
            let end = clamp_char_boundary(&self.value, marked.end);
            start.min(end)..start.max(end)
        } else if let Some(sel) = self.selected_range() {
            sel
        } else {
            let c = clamp_char_boundary(&self.value, self.cursor);
            c..c
        }
    }
}

impl EntityInputHandler for TextInput {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        adjusted_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let start = utf16_to_utf8_offset(&self.value, range_utf16.start);
        let end = utf16_to_utf8_offset(&self.value, range_utf16.end);
        let lo = start.min(end);
        let hi = start.max(end);
        adjusted_range
            .replace(utf8_to_utf16_offset(&self.value, lo)..utf8_to_utf16_offset(&self.value, hi));
        Some(self.value[lo..hi].to_owned())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let (range, reversed) = if let Some(anchor) = self.selection_anchor {
            let a = clamp_char_boundary(&self.value, anchor);
            let c = clamp_char_boundary(&self.value, self.cursor);
            (a.min(c)..a.max(c), c < a)
        } else {
            let c = clamp_char_boundary(&self.value, self.cursor);
            (c..c, false)
        };
        Some(UTF16Selection {
            range: utf8_to_utf16_offset(&self.value, range.start)
                ..utf8_to_utf16_offset(&self.value, range.end),
            reversed,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.marked_range.as_ref().map(|r| {
            utf8_to_utf16_offset(&self.value, r.start)..utf8_to_utf16_offset(&self.value, r.end)
        })
    }

    fn unmark_text(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.marked_range.take().is_some() {
            cx.notify();
        }
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let clean = normalize_inserted_text(new_text, self.multiline);
        let replace = self.resolve_ime_utf8_range(range_utf16);
        self.value.replace_range(replace.clone(), &clean);
        self.cursor = replace.start + clean.len();
        self.selection_anchor = None;
        self.marked_range = None;
        self.touch_caret();
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let clean = normalize_inserted_text(new_text, self.multiline);
        let replace = self.resolve_ime_utf8_range(range_utf16);
        self.value.replace_range(replace.clone(), &clean);
        let start = replace.start;
        if clean.is_empty() {
            self.marked_range = None;
            self.cursor = start;
        } else {
            self.marked_range = Some(start..start + clean.len());
            if let Some(sel_rel) = new_selected_range_utf16 {
                let rel_end = utf16_to_utf8_offset(&clean, sel_rel.end);
                self.cursor = start + rel_end;
            } else {
                self.cursor = start + clean.len();
            }
        }
        self.selection_anchor = None;
        self.touch_caret();
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let start_byte = utf16_to_utf8_offset(&self.value, range_utf16.start);
        let end_byte = utf16_to_utf8_offset(&self.value, range_utf16.end);
        let guard = self.layout_cache.lock();
        match guard.as_ref() {
            Some(LayoutCacheEntry::Single {
                bounds,
                line,
                scroll_x,
            }) => {
                let start_x = bounds.left() - *scroll_x + line.x_for_index(start_byte);
                let end_x = bounds.left() - *scroll_x + line.x_for_index(end_byte);
                let w = (end_x - start_x).max(theme::s_2());
                Some(Bounds::new(
                    point(start_x, bounds.top()),
                    size(w, bounds.size.height),
                ))
            }
            Some(LayoutCacheEntry::Multi {
                bounds,
                lines,
                line_starts,
                line_tops,
                line_height,
                scroll_y,
            }) => {
                let p1 =
                    multi_index_position(lines, line_starts, line_tops, *line_height, start_byte);
                let p2 =
                    multi_index_position(lines, line_starts, line_tops, *line_height, end_byte);
                let start = point(bounds.left() + p1.x, bounds.top() - *scroll_y + p1.y);
                let end_x = bounds.left() + p2.x;
                let w = (end_x - start.x).max(theme::s_2());
                Some(Bounds::new(start, size(w, *line_height)))
            }
            None => Some(Bounds::new(
                element_bounds.origin,
                size(theme::s_2(), element_bounds.size.height),
            )),
        }
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        let byte_idx = self.index_for_mouse_position(point.x, point.y);
        Some(utf8_to_utf16_offset(&self.value, byte_idx))
    }

    fn text_length_utf16(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        Some(self.value.encode_utf16().count())
    }
}

impl Focusable for TextInput {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for TextInput {
    #[expect(
        clippy::too_many_lines,
        reason = "shapes line, handles horizontal caret scroll, and paints caret quad"
    )]
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let focused = self.focus_handle.is_focused(window);
        self.was_focused = focused;

        let (bg, border) = if focused {
            (theme::surface(), theme::signal_line())
        } else {
            (theme::wash(), theme::line())
        };

        let is_placeholder = self.value.is_empty();
        let display_text: SharedString = if is_placeholder {
            self.placeholder.clone()
        } else {
            self.value.clone().into()
        };
        let cursor = self.cursor;
        let selection = if is_placeholder {
            None
        } else {
            self.selected_range()
        };
        let show_caret = focused && self.cursor_visible && selection.is_none();
        let layout_cache = Arc::clone(&self.layout_cache);
        let focus_handle_for_ime = self.focus_handle.clone();
        let entity_for_ime = cx.entity();

        let multiline = self.multiline;
        let input_height = if multiline {
            self.multiline_height.unwrap_or_else(|| theme::s_20() * 3.0)
        } else {
            theme::s_20()
        };
        let text_element = canvas(
            move |_bounds: Bounds<Pixels>, _window: &mut Window, _cx: &mut gpui::App| {},
            move |bounds: Bounds<Pixels>, (), window: &mut Window, cx: &mut gpui::App| {
                window.handle_input(
                    &focus_handle_for_ime,
                    ElementInputHandler::new(bounds, entity_for_ime.clone()),
                    cx,
                );
                let style = window.text_style();
                let font_size = style.font_size.to_pixels(window.rem_size());
                let line_height = window.line_height();
                let text_color = if is_placeholder {
                    theme::text_muted()
                } else {
                    theme::text()
                };

                let run = TextRun {
                    len: display_text.len(),
                    font: style.font(),
                    color: text_color,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };

                if multiline {
                    let wrap_width =
                        (bounds.size.width > theme::s_8()).then_some(bounds.size.width);
                    let lines: Vec<WrappedLine> = window
                        .text_system()
                        .shape_text(display_text.clone(), font_size, &[run], wrap_width, None)
                        .map_or_else(|_| Vec::new(), |lines| lines.into_iter().collect());
                    let mut line_starts = Vec::with_capacity(lines.len());
                    let mut line_tops = Vec::with_capacity(lines.len());
                    let mut offset = 0usize;
                    let mut top = Pixels::ZERO;
                    for line in &lines {
                        line_starts.push(offset);
                        line_tops.push(top);
                        offset += line.len() + 1;
                        top += line.size(line_height).height;
                    }
                    let total_height = top;

                    if is_placeholder {
                        *layout_cache.lock() = None;
                        let mut y = bounds.top();
                        for line in &lines {
                            let _ = line.paint(
                                point(bounds.left(), y),
                                line_height,
                                TextAlign::Left,
                                None,
                                window,
                                cx,
                            );
                            y += line.size(line_height).height;
                        }
                        return;
                    }

                    let caret =
                        multi_index_position(&lines, &line_starts, &line_tops, line_height, cursor);
                    let prev_scroll =
                        layout_cache
                            .lock()
                            .as_ref()
                            .map_or(Pixels::ZERO, |entry| match entry {
                                LayoutCacheEntry::Multi { scroll_y, .. } => *scroll_y,
                                LayoutCacheEntry::Single { .. } => Pixels::ZERO,
                            });
                    let max_scroll = (total_height - bounds.size.height).max(Pixels::ZERO);
                    let margin = theme::s_4();
                    let scroll_y = if caret.y < prev_scroll {
                        caret.y
                    } else if caret.y + line_height > prev_scroll + bounds.size.height {
                        caret.y + line_height - bounds.size.height + margin
                    } else {
                        prev_scroll
                    }
                    .max(Pixels::ZERO)
                    .min(max_scroll);

                    if let Some(sel_range) = selection.clone() {
                        for (idx, line) in lines.iter().enumerate() {
                            let line_start = line_starts[idx];
                            let line_end = line_start + line.len();
                            let start = sel_range.start.max(line_start);
                            let end = sel_range.end.min(line_end);
                            if start >= end {
                                continue;
                            }
                            let p1 = multi_index_position(
                                &lines,
                                &line_starts,
                                &line_tops,
                                line_height,
                                start,
                            );
                            let p2 = multi_index_position(
                                &lines,
                                &line_starts,
                                &line_tops,
                                line_height,
                                end,
                            );
                            let row1 = (p1.y / line_height) as usize;
                            let row2 = (p2.y / line_height) as usize;
                            for row in row1..=row2 {
                                let x_start = if row == row1 { p1.x } else { Pixels::ZERO };
                                let x_end = if row == row2 { p2.x } else { bounds.size.width };
                                let width = (x_end - x_start).max(Pixels::ZERO);
                                if width > Pixels::ZERO {
                                    let y = bounds.top() - scroll_y
                                        + line_tops[idx]
                                        + line_height * row;
                                    window.paint_quad(fill(
                                        Bounds::new(
                                            point(bounds.left() + x_start, y),
                                            size(width, line_height),
                                        ),
                                        theme::selection(),
                                    ));
                                }
                            }
                        }
                    }

                    for (idx, line) in lines.iter().enumerate() {
                        let _ = line.paint(
                            point(bounds.left(), bounds.top() - scroll_y + line_tops[idx]),
                            line_height,
                            TextAlign::Left,
                            None,
                            window,
                            cx,
                        );
                    }

                    if show_caret {
                        window.paint_quad(fill(
                            Bounds::new(
                                point(bounds.left() + caret.x, bounds.top() - scroll_y + caret.y),
                                size(theme::s_2(), line_height),
                            ),
                            theme::signal(),
                        ));
                    }

                    *layout_cache.lock() = Some(LayoutCacheEntry::Multi {
                        bounds,
                        lines,
                        line_starts,
                        line_tops,
                        line_height,
                        scroll_y,
                    });
                    return;
                }

                let line = window
                    .text_system()
                    .shape_line(display_text, font_size, &[run], None);

                let caret_x = if is_placeholder {
                    Pixels::ZERO
                } else {
                    line.x_for_index(cursor)
                };

                let prev_scroll =
                    layout_cache
                        .lock()
                        .as_ref()
                        .map_or(Pixels::ZERO, |entry| match entry {
                            LayoutCacheEntry::Single { scroll_x, .. } => *scroll_x,
                            LayoutCacheEntry::Multi { .. } => Pixels::ZERO,
                        });

                let scroll_x = if is_placeholder
                    || bounds.size.width <= theme::s_8()
                    || line.width() <= bounds.size.width
                {
                    Pixels::ZERO
                } else {
                    let max_scroll =
                        (line.width() - bounds.size.width + theme::s_4()).max(Pixels::ZERO);
                    let margin = theme::s_4();
                    let next = if caret_x < prev_scroll {
                        caret_x
                    } else if caret_x > prev_scroll + bounds.size.width - margin {
                        caret_x - bounds.size.width + margin
                    } else {
                        prev_scroll
                    };
                    next.max(Pixels::ZERO).min(max_scroll)
                };

                if is_placeholder {
                    *layout_cache.lock() = None;
                } else {
                    *layout_cache.lock() = Some(LayoutCacheEntry::Single {
                        bounds,
                        line: Box::new(line.clone()),
                        scroll_x,
                    });
                }

                let text_y =
                    bounds.top() + ((bounds.size.height - line_height) * 0.5).max(Pixels::ZERO);

                if let Some(sel_range) = selection.clone() {
                    let start_x = line.x_for_index(sel_range.start);
                    let end_x = line.x_for_index(sel_range.end);
                    let sel_w = (end_x - start_x).max(Pixels::ZERO);
                    if sel_w > Pixels::ZERO {
                        window.paint_quad(fill(
                            Bounds::new(
                                point(bounds.left() - scroll_x + start_x, text_y),
                                size(sel_w, line_height),
                            ),
                            theme::selection(),
                        ));
                    }
                }

                let _ = line.paint(
                    point(bounds.left() - scroll_x, text_y),
                    line_height,
                    TextAlign::Left,
                    None,
                    window,
                    cx,
                );

                if show_caret {
                    window.paint_quad(fill(
                        Bounds::new(
                            point(bounds.left() - scroll_x + caret_x, text_y),
                            size(theme::s_2(), line_height),
                        ),
                        theme::signal(),
                    ));
                }
            },
        )
        .w_full()
        .h(input_height);

        let mut element = div()
            .id(self.id.clone())
            .track_focus(&self.focus_handle)
            .flex()
            .items_center()
            .w_full()
            .min_w_0()
            .overflow_hidden()
            .min_h(theme::h_ctl())
            .px(theme::s_12())
            .py(theme::s_4())
            .cursor_text()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    this.focus_handle.focus(window, cx);
                    this.touch_caret();
                    if event.click_count >= 3 {
                        this.dragging = false;
                        if !this.value.is_empty() {
                            this.selection_anchor = Some(0);
                            this.cursor = this.value.len();
                        }
                    } else if event.click_count == 2 {
                        this.dragging = false;
                        let idx = this.index_for_mouse_position(event.position.x, event.position.y);
                        let word = word_range_at(&this.value, idx);
                        this.selection_anchor = (word.start != word.end).then_some(word.start);
                        this.cursor = word.end;
                    } else {
                        let idx = this.index_for_mouse_position(event.position.x, event.position.y);
                        if event.modifiers.shift {
                            this.move_cursor_to(idx, true);
                        } else {
                            this.cursor = idx;
                            this.selection_anchor = Some(idx);
                        }
                        this.dragging = true;
                    }
                    cx.notify();
                }),
            )
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _window, cx| {
                if !this.dragging {
                    return;
                }
                if event.pressed_button != Some(MouseButton::Left) {
                    this.dragging = false;
                    if this.selection_anchor == Some(this.cursor) {
                        this.selection_anchor = None;
                    }
                    return;
                }
                let idx = this.index_for_mouse_position(event.position.x, event.position.y);
                if idx != this.cursor {
                    this.cursor = idx;
                    this.touch_caret();
                    cx.notify();
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _event: &MouseUpEvent, _window, cx| {
                    if this.dragging {
                        this.dragging = false;
                        if this.selection_anchor == Some(this.cursor) {
                            this.selection_anchor = None;
                        }
                        cx.notify();
                    }
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _event: &MouseUpEvent, _window, cx| {
                    if this.dragging {
                        this.dragging = false;
                        if this.selection_anchor == Some(this.cursor) {
                            this.selection_anchor = None;
                        }
                        cx.notify();
                    }
                }),
            )
            .on_key_down(cx.listener(Self::on_key_down))
            .child(if is_placeholder {
                theme::type_caption(div())
                    .flex_1()
                    .w_full()
                    .min_w_0()
                    .overflow_hidden()
                    .child(text_element)
            } else {
                theme::type_mono(div())
                    .flex_1()
                    .w_full()
                    .min_w_0()
                    .overflow_hidden()
                    .child(text_element)
            });

        if !self.borderless {
            element = element
                .bg(bg)
                .border(theme::border_1())
                .border_color(border)
                .rounded(theme::r_8());
        }

        element
    }
}

#[cfg(test)]
mod tests {
    use super::{
        clamp_char_boundary, is_pasted_image_path, next_char_boundary, normalize_pasted_path,
        prev_char_boundary, word_range_at,
    };
    use tempfile::TempDir;

    #[test]
    fn word_range_at_selects_enclosing_token() {
        let s = "--config D:\\path\\file.json";
        assert_eq!(&s[word_range_at(s, 3)], "--config");
        assert_eq!(&s[word_range_at(s, 0)], "--config");
        assert_eq!(&s[word_range_at(s, 8)], " ");
        assert_eq!(&s[word_range_at(s, 13)], "path");
    }

    #[test]
    fn normalizes_whitespace_and_surrounding_quotes() {
        assert_eq!(normalize_pasted_path("  /tmp/a.png  "), "/tmp/a.png");
        assert_eq!(normalize_pasted_path("\"/tmp/a.png\""), "/tmp/a.png");
        assert_eq!(normalize_pasted_path("'/tmp/a.png'"), "/tmp/a.png");
        assert_eq!(normalize_pasted_path("   "), "");
    }

    #[test]
    fn accepts_only_existing_image_files() {
        let dir = TempDir::new().expect("tempdir");

        let png = dir.path().join("shot.PNG");
        std::fs::write(&png, b"stub").expect("write png");
        assert!(is_pasted_image_path(&png));

        let txt = dir.path().join("notes.txt");
        std::fs::write(&txt, b"stub").expect("write txt");
        assert!(!is_pasted_image_path(&txt));

        assert!(!is_pasted_image_path(&dir.path().join("missing.png")));
        assert!(!is_pasted_image_path(dir.path()));
    }

    #[test]
    fn prev_char_boundary_walks_back_to_valid_boundaries() {
        let ascii = "hello";
        assert_eq!(prev_char_boundary(ascii, 0), 0);
        assert_eq!(prev_char_boundary(ascii, 5), 4);
        assert_eq!(prev_char_boundary(ascii, 3), 2);
        assert_eq!(prev_char_boundary(ascii, 100), 4);

        let mixed = "a你b";
        assert_eq!(prev_char_boundary(mixed, 0), 0);
        assert_eq!(prev_char_boundary(mixed, 1), 0);
        assert_eq!(prev_char_boundary(mixed, 4), 1);
        assert_eq!(prev_char_boundary(mixed, 5), 4);

        let emoji = "🦀x";
        assert_eq!(prev_char_boundary(emoji, 4), 0);
        assert_eq!(prev_char_boundary(emoji, 5), 4);
    }

    #[test]
    fn next_char_boundary_walks_forward_to_valid_boundaries() {
        let ascii = "hello";
        assert_eq!(next_char_boundary(ascii, 0), 1);
        assert_eq!(next_char_boundary(ascii, 2), 3);
        assert_eq!(next_char_boundary(ascii, 5), 5);
        assert_eq!(next_char_boundary(ascii, 100), 5);

        let mixed = "a你b";
        assert_eq!(next_char_boundary(mixed, 0), 1);
        assert_eq!(next_char_boundary(mixed, 1), 4);
        assert_eq!(next_char_boundary(mixed, 4), 5);
        assert_eq!(next_char_boundary(mixed, 5), 5);

        let emoji = "🦀x";
        assert_eq!(next_char_boundary(emoji, 0), 4);
        assert_eq!(next_char_boundary(emoji, 4), 5);
        assert_eq!(next_char_boundary(emoji, 5), 5);
    }

    #[test]
    fn clamp_char_boundary_snaps_to_nearest_valid_boundary() {
        let ascii = "hello";
        assert_eq!(clamp_char_boundary(ascii, 0), 0);
        assert_eq!(clamp_char_boundary(ascii, 3), 3);
        assert_eq!(clamp_char_boundary(ascii, 99), 5);

        let mixed = "a你b";
        assert_eq!(clamp_char_boundary(mixed, 0), 0);
        assert_eq!(clamp_char_boundary(mixed, 1), 1);
        assert_eq!(clamp_char_boundary(mixed, 2), 1);
        assert_eq!(clamp_char_boundary(mixed, 3), 1);
        assert_eq!(clamp_char_boundary(mixed, 4), 4);
        assert_eq!(clamp_char_boundary(mixed, 99), 5);

        let chinese = "中文字符";
        assert_eq!(clamp_char_boundary(chinese, 0), 0);
        assert_eq!(clamp_char_boundary(chinese, 3), 3);
        assert_eq!(clamp_char_boundary(chinese, 4), 3);
        assert_eq!(clamp_char_boundary(chinese, 6), 6);
        assert_eq!(clamp_char_boundary(chinese, 7), 6);
        assert_eq!(clamp_char_boundary(chinese, 100), 12);

        assert_eq!(clamp_char_boundary("", 0), 0);
        assert_eq!(clamp_char_boundary("", 10), 0);
    }
}
