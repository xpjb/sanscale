//! Headless text editing, selection handles, pointer/touch gestures, IME
//! synchronization, and a `TextService`-backed `Field` built on [`crate::Layout`].
//!
//! Owns no GPU passes, no themes, no windowing, no focus routing, and no
//! document storage (`TextStore` wraps `String`, `ropey::Rope`, or CRDT docs).

use crate::{
    Align, Caret, FontChainHandle, Layout, Motion, Rect, ShapedHandle, Style, TextService, Vec2,
    WordBoundaries,
};
use std::borrow::Cow;
use std::ops::Range;
use unicode_segmentation::UnicodeSegmentation;

// ---------------------------------------------------------------------------
// TextStore & WordBoundaries
// ---------------------------------------------------------------------------

/// UTF-8 document storage seam.
///
/// Only three methods are required (`len_bytes`, `slice`, `splice`). Stores
/// with O(log n) line or UTF-16 indexing (such as `ropey::Rope`) can override
/// `surrounding_range`, `utf16_to_byte`, and `byte_to_utf16`.
pub trait TextStore {
    fn len_bytes(&self) -> usize;
    fn slice(&self, range: Range<usize>) -> Cow<'_, str>;
    fn splice(&mut self, range: Range<usize>, insert: &str);

    fn is_empty(&self) -> bool {
        self.len_bytes() == 0
    }

    fn surrounding_range(&self, _byte: usize) -> Range<usize> {
        0..self.len_bytes()
    }

    fn undo(&mut self) -> Option<(usize, Option<usize>)> {
        None
    }

    fn redo(&mut self) -> Option<(usize, Option<usize>)> {
        None
    }

    fn utf16_len(&self) -> usize {
        self.byte_to_utf16(self.len_bytes())
    }

    fn utf16_to_byte(&self, u16_idx: usize) -> usize {
        let text = self.slice(0..self.len_bytes());
        let mut units = 0;
        for (byte, ch) in text.char_indices() {
            if units >= u16_idx {
                return byte;
            }
            units += ch.len_utf16();
            if units > u16_idx {
                return byte + ch.len_utf8();
            }
        }
        text.len()
    }

    fn byte_to_utf16(&self, byte: usize) -> usize {
        let clamped = byte.min(self.len_bytes());
        self.slice(0..clamped).chars().map(char::len_utf16).sum()
    }
}

pub fn floor_char_boundary(s: &str, byte: usize) -> usize {
    let mut b = byte.min(s.len());
    while b > 0 && !s.is_char_boundary(b) {
        b -= 1;
    }
    b
}

impl TextStore for String {
    fn len_bytes(&self) -> usize {
        self.len()
    }

    fn slice(&self, range: Range<usize>) -> Cow<'_, str> {
        let start = floor_char_boundary(self, range.start);
        let end = floor_char_boundary(self, range.end).max(start);
        Cow::Borrowed(&self[start..end])
    }

    fn splice(&mut self, range: Range<usize>, insert: &str) {
        let start = floor_char_boundary(self, range.start);
        let end = floor_char_boundary(self, range.end).max(start);
        self.replace_range(start..end, insert);
    }
}

/// [`WordBoundaries`] adapter for any [`TextStore`], using Unicode grapheme
/// segmentation over the store's [`TextStore::surrounding_range`].
pub struct StoreWords<'a, S: TextStore + ?Sized>(pub &'a S);

fn word_kind(grapheme: &str) -> u8 {
    if grapheme.chars().all(char::is_whitespace) {
        0
    } else if grapheme.chars().any(|c| c.is_alphanumeric() || c == '_') {
        1
    } else {
        2
    }
}

impl<S: TextStore + ?Sized> WordBoundaries for StoreWords<'_, S> {
    fn prev_word(&self, byte: usize) -> Option<usize> {
        let byte = byte.min(self.0.len_bytes());
        let start = self.0.surrounding_range(byte).start.min(byte);
        let text = self.0.slice(start..byte);
        let (mut result, mut kind) = (byte, 0);
        for (at, grapheme) in text.grapheme_indices(true).rev() {
            let next = word_kind(grapheme);
            if kind != 0 && next != kind {
                break;
            }
            result = start + at;
            kind = next;
        }
        Some(result)
    }

    fn next_word(&self, byte: usize) -> Option<usize> {
        let len = self.0.len_bytes();
        let byte = byte.min(len);
        let end = self.0.surrounding_range(byte).end.clamp(byte, len);
        let text = self.0.slice(byte..end);
        let (mut result, mut kind) = (byte, 0);
        for (at, grapheme) in text.grapheme_indices(true) {
            let next = word_kind(grapheme);
            if kind != 0 && next != kind {
                break;
            }
            result = byte + at + grapheme.len();
            kind = next;
        }
        Some(result)
    }
}

/// Word or URL byte range around `byte` for double-click and touch long-press selection.
///
/// Keeps URLs (including `=`, `-`, `/`, `#`, `?`, `&`) and email addresses intact as a
/// single selection unit; falls back to Unicode UAX #29 word boundaries for regular text.
pub fn select_word_range(text: &str, byte: usize) -> Range<usize> {
    if text.is_empty() {
        return 0..0;
    }
    let byte = floor_char_boundary(text, byte.min(text.len()));
    let probe = if byte < text.len() {
        byte
    } else {
        text.grapheme_indices(true)
            .next_back()
            .map_or(0, |(at, _)| at)
    };
    if text[probe..].chars().next().is_some_and(|c| !c.is_whitespace()) {
        let mut start = text[..probe]
            .char_indices()
            .rev()
            .find(|(_, c)| c.is_whitespace())
            .map_or(0, |(at, c)| at + c.len_utf8());
        let mut end = text[probe..]
            .char_indices()
            .find(|(_, c)| c.is_whitespace())
            .map_or(text.len(), |(at, _)| probe + at);
        while start < end {
            let Some(ch) = text[start..end].chars().next() else {
                break;
            };
            if matches!(ch, '(' | '<' | '[' | '{' | '"' | '\'') {
                start += ch.len_utf8();
            } else {
                break;
            }
        }
        while end > start {
            let Some(ch) = text[start..end].chars().next_back() else {
                break;
            };
            let strip = match ch {
                '.' | ',' | ';' | ':' | '!' | '?' | '"' | '\'' | '>' | '}' => true,
                ')' => {
                    let s = &text[start..end];
                    s.bytes().filter(|&b| b == b')').count()
                        > s.bytes().filter(|&b| b == b'(').count()
                }
                ']' => {
                    let s = &text[start..end];
                    s.bytes().filter(|&b| b == b']').count()
                        > s.bytes().filter(|&b| b == b'[').count()
                }
                _ => false,
            };
            if strip {
                end -= ch.len_utf8();
            } else {
                break;
            }
        }
        let span = &text[start..end];
        let in_span = start < end && start <= probe && probe < end;
        let is_url = span.find("://").is_some_and(|sep| {
            let scheme = &span[..sep];
            let rest = &span[sep + 3..];
            !rest.is_empty()
                && scheme.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
                && scheme
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
        }) || (span.len() > 5
            && span[..4].eq_ignore_ascii_case("www.")
            && span[4..].contains('.'));
        let is_email = !is_url
            && span.find('@').is_some_and(|at| {
                let local = &span[..at];
                let host = &span[at + 1..];
                !local.is_empty()
                    && !host.is_empty()
                    && !host.contains(['@', '/'])
                    && host.find('.').is_some_and(|d| d > 0 && d + 1 < host.len())
            });
        if in_span && (is_url || is_email) {
            return start..end;
        }
    }
    text.split_word_bound_indices()
        .find(|(at, word)| *at <= byte && byte < at + word.len())
        .or_else(|| text.split_word_bound_indices().next_back())
        .map_or(byte..byte, |(at, word)| at..at + word.len())
}

/// Minimal byte range diff `(old_range, new_range)` between two UTF-8 strings.
pub fn minimal_diff(old: &str, new: &str) -> (Range<usize>, Range<usize>) {
    let mut prefix = 0;
    for (a, b) in old.chars().zip(new.chars()) {
        if a != b {
            break;
        }
        prefix += a.len_utf8();
    }
    let (mut old_end, mut new_end) = (old.len(), new.len());
    while old_end > prefix && new_end > prefix {
        let Some(a) = old[..old_end].chars().next_back() else {
            break;
        };
        let Some(b) = new[..new_end].chars().next_back() else {
            break;
        };
        if a != b {
            break;
        }
        old_end -= a.len_utf8();
        new_end -= b.len_utf8();
    }
    (prefix..old_end, prefix..new_end)
}

// ---------------------------------------------------------------------------
// Selection Handles (pure geometry)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Handle {
    Start,
    End,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HandleVisual {
    pub handle: Handle,
    pub stem: Rect,
    pub knob: Rect,
    pub center: Vec2,
    pub radius: f32,
}

pub fn handles(
    start_caret_px: Rect,
    end_caret_px: Rect,
    clip: Rect,
    radius: f32,
    stem_width: f32,
) -> [Option<HandleVisual>; 2] {
    let build = |handle: Handle, caret: Rect| -> Option<HandleVisual> {
        let (clip_right, clip_bottom) = (clip.x + clip.width, clip.y + clip.height);
        let caret_bottom = caret.y + caret.height;
        if caret.x < clip.x - stem_width
            || caret.x > clip_right + stem_width
            || caret_bottom <= clip.y
            || caret.y >= clip_bottom
        {
            return None;
        }
        let stem_top = caret.y.max(clip.y);
        let stem_bottom = caret_bottom.min(clip_bottom);
        let stem = Rect::new(
            caret.x - stem_width * 0.5,
            stem_top,
            stem_width,
            (stem_bottom - stem_top).max(1.0),
        );
        let cx = match handle {
            Handle::Start => caret.x - radius * 0.45,
            Handle::End => caret.x + radius * 0.45,
        };
        let cy = stem_bottom + radius * 0.9;
        let knob = Rect::new(cx - radius, cy - radius, radius * 2.0, radius * 2.0);
        Some(HandleVisual {
            handle,
            stem,
            knob,
            center: Vec2::new(cx, cy),
            radius,
        })
    };
    [
        build(Handle::Start, start_caret_px),
        build(Handle::End, end_caret_px),
    ]
}

pub fn grab_handle(
    point: Vec2,
    visuals: &[Option<HandleVisual>; 2],
    hit_radius: f32,
) -> Option<(Handle, Vec2)> {
    let mut best: Option<(f32, Handle, Vec2)> = None;
    let max_d2 = hit_radius * hit_radius;
    for visual in visuals.iter().flatten() {
        let (dx, dy) = (point.x - visual.center.x, point.y - visual.center.y);
        let d2 = dx * dx + dy * dy;
        let on_stem = point.x >= visual.stem.x - hit_radius * 0.5
            && point.x <= visual.stem.x + visual.stem.width + hit_radius * 0.5
            && point.y >= visual.stem.y
            && point.y <= visual.stem.y + visual.stem.height;
        if d2 <= max_d2 || on_stem {
            let score = if d2 <= max_d2 { d2 } else { max_d2 * 0.9 };
            if best.is_none_or(|(b, _, _)| score < b) {
                let anchor_x = visual.stem.x + visual.stem.width * 0.5;
                let anchor_y = visual.stem.y + visual.stem.height * 0.5;
                best = Some((
                    score,
                    visual.handle,
                    Vec2::new(point.x - anchor_x, point.y - anchor_y),
                ));
            }
        }
    }
    best.map(|(_, h, offset)| (h, offset))
}

// ---------------------------------------------------------------------------
// TextGesture (pure now_ms state machine)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GestureConfig {
    pub hold_ms: u64,
    pub double_tap_ms: u64,
    pub touch_slop: f32,
    pub multi_tap_dist: f32,
}

impl Default for GestureConfig {
    fn default() -> Self {
        Self {
            hold_ms: 450,
            double_tap_ms: 380,
            touch_slop: 8.0,
            multi_tap_dist: 24.0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum GestureEvent {
    None,
    Tap { pos: Vec2, clicks: u8 },
    DragTo(Vec2),
    LongPress(Vec2),
    HandleDrag { handle: Handle, pos: Vec2 },
    Scroll(Vec2),
    Release { was_scroll: bool, show_menu: bool },
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum GestureMode {
    Idle,
    MouseSelect,
    TouchPending { start: Vec2, last: Vec2, started_ms: u64 },
    TouchScroll { last: Vec2 },
    TouchSelect { offset: Vec2 },
    HandleDrag { handle: Handle, offset: Vec2 },
}

#[derive(Clone, Debug)]
pub struct TextGesture {
    pub config: GestureConfig,
    mode: GestureMode,
    last_tap_pos: Option<Vec2>,
    last_tap_ms: u64,
    tap_count: u8,
}

impl Default for TextGesture {
    fn default() -> Self {
        Self::new(GestureConfig::default())
    }
}

impl TextGesture {
    pub fn new(config: GestureConfig) -> Self {
        Self {
            config,
            mode: GestureMode::Idle,
            last_tap_pos: None,
            last_tap_ms: 0,
            tap_count: 0,
        }
    }

    pub fn is_active(&self) -> bool {
        self.mode != GestureMode::Idle
    }

    pub fn is_scrolling(&self) -> bool {
        matches!(self.mode, GestureMode::TouchScroll { .. })
    }

    pub fn is_selecting(&self) -> bool {
        matches!(
            self.mode,
            GestureMode::MouseSelect
                | GestureMode::TouchSelect { .. }
                | GestureMode::HandleDrag { .. }
        )
    }

    pub fn dragging_handle(&self) -> Option<Handle> {
        match self.mode {
            GestureMode::HandleDrag { handle, .. } => Some(handle),
            _ => None,
        }
    }

    pub fn next_deadline_ms(&self) -> Option<u64> {
        match self.mode {
            GestureMode::TouchPending { started_ms, .. } => {
                Some(started_ms.saturating_add(self.config.hold_ms))
            }
            _ => None,
        }
    }

    pub fn set_drag_offset(&mut self, offset: Vec2) {
        if let GestureMode::TouchSelect { offset: current } = &mut self.mode {
            *current = offset;
        }
    }

    pub fn update_handle(&mut self, next: Handle) {
        if let GestureMode::HandleDrag { handle, .. } = &mut self.mode {
            *handle = next;
        }
    }

    pub fn cancel(&mut self) {
        self.mode = GestureMode::Idle;
    }

    fn record_tap(&mut self, pos: Vec2, now_ms: u64, scale: f32) -> u8 {
        let max_dist = self.config.multi_tap_dist * scale.max(0.5);
        let chained = self.last_tap_pos.is_some_and(|prev| {
            let (dx, dy) = (pos.x - prev.x, pos.y - prev.y);
            now_ms.saturating_sub(self.last_tap_ms) <= self.config.double_tap_ms
                && dx * dx + dy * dy <= max_dist * max_dist
        });
        self.tap_count = if chained {
            if self.tap_count >= 3 { 1 } else { self.tap_count + 1 }
        } else {
            1
        };
        self.last_tap_pos = Some(pos);
        self.last_tap_ms = now_ms;
        self.tap_count
    }

    pub fn down(
        &mut self,
        pos: Vec2,
        now_ms: u64,
        scale: f32,
        is_touch: bool,
        grabbed_handle: Option<(Handle, Vec2)>,
    ) -> GestureEvent {
        if let Some((handle, offset)) = grabbed_handle {
            self.mode = GestureMode::HandleDrag { handle, offset };
            self.last_tap_pos = None;
            self.tap_count = 0;
            return GestureEvent::None;
        }
        if !is_touch {
            let clicks = self.record_tap(pos, now_ms, scale);
            self.mode = GestureMode::MouseSelect;
            return GestureEvent::Tap { pos, clicks };
        }
        self.mode = GestureMode::TouchPending {
            start: pos,
            last: pos,
            started_ms: now_ms,
        };
        GestureEvent::None
    }

    pub fn move_to(&mut self, pos: Vec2, now_ms: u64, scale: f32) -> GestureEvent {
        match self.mode {
            GestureMode::Idle => GestureEvent::None,
            GestureMode::HandleDrag { handle, offset } => GestureEvent::HandleDrag {
                handle,
                pos: Vec2::new(pos.x - offset.x, pos.y - offset.y),
            },
            GestureMode::MouseSelect => GestureEvent::DragTo(pos),
            GestureMode::TouchPending { start, last, started_ms } => {
                let slop = self.config.touch_slop * scale.max(0.5);
                let (dx, dy) = (pos.x - start.x, pos.y - start.y);
                if dx * dx + dy * dy >= slop * slop {
                    self.mode = GestureMode::TouchScroll { last: pos };
                    GestureEvent::Scroll(Vec2::new(last.x - pos.x, last.y - pos.y))
                } else if now_ms.saturating_sub(started_ms) >= self.config.hold_ms {
                    self.mode = GestureMode::TouchSelect { offset: Vec2::new(0.0, 0.0) };
                    GestureEvent::LongPress(pos)
                } else {
                    self.mode = GestureMode::TouchPending { start, last: pos, started_ms };
                    GestureEvent::None
                }
            }
            GestureMode::TouchScroll { last } => {
                self.mode = GestureMode::TouchScroll { last: pos };
                let delta = Vec2::new(last.x - pos.x, last.y - pos.y);
                if delta.x == 0.0 && delta.y == 0.0 {
                    GestureEvent::None
                } else {
                    GestureEvent::Scroll(delta)
                }
            }
            GestureMode::TouchSelect { offset } => {
                GestureEvent::DragTo(Vec2::new(pos.x - offset.x, pos.y - offset.y))
            }
        }
    }

    pub fn tick(&mut self, now_ms: u64) -> GestureEvent {
        if let GestureMode::TouchPending { start, started_ms, .. } = self.mode
            && now_ms.saturating_sub(started_ms) >= self.config.hold_ms
        {
            self.mode = GestureMode::TouchSelect { offset: Vec2::new(0.0, 0.0) };
            return GestureEvent::LongPress(start);
        }
        GestureEvent::None
    }

    pub fn up(&mut self, pos: Vec2, now_ms: u64, scale: f32) -> GestureEvent {
        let prev = std::mem::replace(&mut self.mode, GestureMode::Idle);
        match prev {
            GestureMode::Idle => GestureEvent::None,
            GestureMode::TouchPending { .. } => GestureEvent::Tap {
                pos,
                clicks: self.record_tap(pos, now_ms, scale),
            },
            GestureMode::TouchScroll { .. } => GestureEvent::Release {
                was_scroll: true,
                show_menu: false,
            },
            GestureMode::MouseSelect => GestureEvent::Release {
                was_scroll: false,
                show_menu: false,
            },
            GestureMode::TouchSelect { .. } | GestureMode::HandleDrag { .. } => {
                GestureEvent::Release {
                    was_scroll: false,
                    show_menu: true,
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// EditState (caret, selection, IME, scroll helpers)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Utf16State {
    pub len: usize,
    pub anchor: usize,
    pub focus: usize,
    pub composing_start: Option<usize>,
    pub composing_end: Option<usize>,
}

#[derive(Clone, Debug)]
pub struct EditState {
    pub caret: Caret,
    pub anchor: Option<usize>,
    pub goal: Option<f32>,
    pub composing: Option<Range<usize>>,
    ime_rev: u64,
}

impl Default for EditState {
    fn default() -> Self {
        Self::new()
    }
}

impl EditState {
    pub fn new() -> Self {
        Self {
            caret: Caret { byte_index: 0, line_index: 0 },
            anchor: None,
            goal: None,
            composing: None,
            ime_rev: 0,
        }
    }

    pub fn ime_rev(&self) -> u64 {
        self.ime_rev
    }

    pub fn bump_ime_rev(&mut self) {
        self.ime_rev = self.ime_rev.wrapping_add(1);
    }

    pub fn selection(&self) -> Option<Range<usize>> {
        let anchor = self.anchor?;
        let (start, end) = (
            anchor.min(self.caret.byte_index),
            anchor.max(self.caret.byte_index),
        );
        (start != end).then_some(start..end)
    }

    pub fn edit_range(&self) -> Range<usize> {
        self.composing
            .clone()
            .or_else(|| self.selection())
            .unwrap_or(self.caret.byte_index..self.caret.byte_index)
    }

    pub fn clamp(&mut self, layout: &Layout) {
        let len = layout.len_bytes();
        self.caret = layout.clamp_caret(self.caret);
        if let Some(anchor) = self.anchor {
            let clamped = anchor.min(len);
            self.anchor = (clamped != self.caret.byte_index).then_some(clamped);
        }
        if let Some(comp) = self.composing.clone() {
            let start = comp.start.min(len);
            let end = comp.end.clamp(start, len);
            self.composing = (start < end).then_some(start..end);
        }
    }

    pub fn place(&mut self, caret: Caret, select: bool) {
        if select {
            if self.anchor.is_none() {
                self.anchor = Some(self.caret.byte_index);
            }
        } else {
            self.anchor = None;
        }
        if self.anchor == Some(caret.byte_index) {
            self.anchor = None;
        }
        self.caret = caret;
        self.goal = None;
        self.composing = None;
        self.bump_ime_rev();
    }

    pub fn move_caret<S: TextStore + ?Sized>(
        &mut self,
        store: &S,
        layout: &Layout,
        motion: Motion,
        select: bool,
    ) {
        self.composing = None;
        if let Some(sel) = self.selection().filter(|_| {
            !select
                && matches!(
                    motion,
                    Motion::Left | Motion::Right | Motion::WordLeft | Motion::WordRight
                )
        }) {
            let byte = if matches!(motion, Motion::Left | Motion::WordLeft) {
                sel.start
            } else {
                sel.end
            };
            self.caret = layout.caret_at(byte);
            self.anchor = None;
            self.goal = None;
            self.bump_ime_rev();
            return;
        }
        let next = layout.caret_move(self.caret, motion, &mut self.goal, &StoreWords(store));
        if select {
            if self.anchor.is_none() {
                self.anchor = Some(self.caret.byte_index);
            }
            if self.anchor == Some(next.byte_index) {
                self.anchor = None;
            }
        } else {
            self.anchor = None;
        }
        self.caret = next;
        self.bump_ime_rev();
    }

    pub fn select_word<S: TextStore + ?Sized>(&mut self, store: &S, layout: &Layout, byte: usize) {
        let range = layout.select_word_at(byte, &StoreWords(store));
        self.anchor = (range.start != range.end).then_some(range.start);
        self.caret = layout.caret_at(range.end);
        self.goal = None;
        self.composing = None;
        self.bump_ime_rev();
    }

    pub fn select_paragraph(&mut self, layout: &Layout, byte: usize) {
        let range = layout.select_paragraph_at(byte);
        self.anchor = (range.start != range.end).then_some(range.start);
        self.caret = layout.caret_at(range.end);
        self.goal = None;
        self.composing = None;
        self.bump_ime_rev();
    }

    pub fn select_all<S: TextStore + ?Sized>(&mut self, store: &S, layout: Option<&Layout>) {
        let len = store.len_bytes();
        self.anchor = (len > 0).then_some(0);
        self.caret = match layout {
            Some(l) => l.caret_at(len),
            None => Caret { byte_index: len, line_index: 0 },
        };
        self.goal = None;
        self.composing = None;
        self.bump_ime_rev();
    }

    pub fn apply_handle_drag(&mut self, layout: &Layout, handle: Handle, at_em: Vec2) -> Handle {
        let Some(target) = layout.hit_test(at_em) else {
            return handle;
        };
        let (start, end) = match self.selection() {
            Some(r) => (r.start, r.end),
            None => (self.caret.byte_index, self.caret.byte_index),
        };
        let (anchor, focus, next_handle) = match handle {
            Handle::Start => {
                if target.byte_index <= end {
                    (end, target, Handle::Start)
                } else {
                    (end, target, Handle::End)
                }
            }
            Handle::End => {
                if target.byte_index >= start {
                    (start, target, Handle::End)
                } else {
                    (start, target, Handle::Start)
                }
            }
        };
        self.anchor = (anchor != focus.byte_index).then_some(anchor);
        self.caret = focus;
        self.goal = None;
        self.composing = None;
        self.bump_ime_rev();
        next_handle
    }

    pub fn handles_in_view(
        &self,
        layout: &Layout,
        font_px: f32,
        origin: Vec2,
        clip: Rect,
        radius: f32,
        stem_width: f32,
    ) -> [Option<HandleVisual>; 2] {
        let Some(range) = self.selection() else {
            return [None, None];
        };
        let caret_px = |byte: usize| {
            let c = layout.caret_rect(layout.caret_at(byte));
            Rect::new(
                origin.x + c.x_em * font_px,
                origin.y + c.y_em * font_px,
                stem_width,
                c.height_em.max(1.0) * font_px,
            )
        };
        handles(caret_px(range.start), caret_px(range.end), clip, radius, stem_width)
    }

    pub fn scroll_caret_into_view(
        &self,
        layout: &Layout,
        font_px: f32,
        scroll_y: &mut f32,
        view_height: f32,
        margin: f32,
    ) {
        let caret = layout.clamp_caret(self.caret);
        let rect = layout.caret_rect(caret);
        let top = rect.y_em * font_px - *scroll_y;
        let height = rect.height_em.max(1.0) * font_px;
        if top < margin {
            *scroll_y = (*scroll_y - (margin - top)).max(0.0);
        } else if top + height > view_height - margin {
            *scroll_y += top + height - (view_height - margin);
        }
        let max_scroll = (layout.height_em() * font_px - view_height).max(0.0);
        *scroll_y = scroll_y.clamp(0.0, max_scroll);
    }

    pub fn auto_scroll_delta(y: f32, view_y: f32, view_height: f32) -> f32 {
        let dist = if y < view_y {
            y - view_y
        } else if y > view_y + view_height {
            y - view_y - view_height
        } else {
            0.0
        };
        (dist * 0.3).clamp(-80.0, 80.0)
    }

    pub fn replace_range<S: TextStore + ?Sized>(
        &mut self,
        store: &mut S,
        range: Range<usize>,
        insert: &str,
    ) -> Range<usize> {
        let len = store.len_bytes();
        let start = range.start.min(len);
        let end = range.end.clamp(start, len);
        store.splice(start..end, insert);
        let new_end = start + insert.len();
        self.caret.byte_index = new_end;
        self.anchor = None;
        self.goal = None;
        self.composing = None;
        self.bump_ime_rev();
        start..new_end
    }

    pub fn insert<S: TextStore + ?Sized>(&mut self, store: &mut S, text: &str) -> Range<usize> {
        let range = self.edit_range();
        self.replace_range(store, range, text)
    }

    pub fn backspace<S: TextStore + ?Sized>(
        &mut self,
        store: &mut S,
        layout: Option<&Layout>,
        by_word: bool,
    ) -> bool {
        let range = if let Some(sel) = self.selection() {
            sel
        } else {
            let pos = self.caret.byte_index.min(store.len_bytes());
            if pos == 0 {
                return false;
            }
            let start = if by_word {
                StoreWords(store).prev_word(pos).unwrap_or(0)
            } else if let Some(l) = layout {
                l.prev_caret_stop(pos).unwrap_or(0)
            } else {
                prev_grapheme(store, pos)
            };
            start..pos
        };
        self.replace_range(store, range, "");
        true
    }

    pub fn delete<S: TextStore + ?Sized>(
        &mut self,
        store: &mut S,
        layout: Option<&Layout>,
        by_word: bool,
    ) -> bool {
        let len = store.len_bytes();
        let range = if let Some(sel) = self.selection() {
            sel
        } else {
            let pos = self.caret.byte_index.min(len);
            if pos >= len {
                return false;
            }
            let end = if by_word {
                StoreWords(store).next_word(pos).unwrap_or(len)
            } else if let Some(l) = layout {
                l.next_caret_stop(pos).unwrap_or(len)
            } else {
                next_grapheme(store, pos)
            };
            pos..end
        };
        self.replace_range(store, range, "");
        true
    }

    pub fn on_external_splice(&mut self, range: Range<usize>, new_len: usize) {
        let rebase = |pos: usize| -> usize {
            if pos <= range.start {
                pos
            } else if pos >= range.end {
                pos - (range.end - range.start) + new_len
            } else {
                range.start + new_len
            }
        };
        self.caret.byte_index = rebase(self.caret.byte_index);
        self.anchor = self
            .anchor
            .map(rebase)
            .filter(|&a| a != self.caret.byte_index);
        self.composing = self.composing.clone().and_then(|c| {
            let (s, e) = (rebase(c.start), rebase(c.end));
            (s < e).then_some(s..e)
        });
        self.goal = None;
        self.bump_ime_rev();
    }

    /// Reconciles `store` against a remote/external full string, splicing only
    /// the minimal diff and rebasing caret/anchor/composition.
    pub fn reconcile_str<S: TextStore + ?Sized>(&mut self, store: &mut S, next: &str) -> bool {
        let diff = {
            let current = store.slice(0..store.len_bytes());
            if current.as_ref() == next {
                None
            } else {
                Some(minimal_diff(current.as_ref(), next))
            }
        };
        let Some((old_range, new_range)) = diff else {
            return false;
        };
        let inserted = &next[new_range];
        self.on_external_splice(old_range.clone(), inserted.len());
        store.splice(old_range, inserted);
        true
    }

    // --- IME bridge ---

    pub fn finish_composition(&mut self) {
        self.composing = None;
    }

    pub fn cancel_composition<S: TextStore + ?Sized>(&mut self, store: &mut S) {
        if let Some(comp) = self.composing.take() {
            self.replace_range(store, comp, "");
        }
    }

    pub fn set_preedit<S: TextStore + ?Sized>(
        &mut self,
        store: &mut S,
        text: &str,
        cursor: Option<(usize, usize)>,
    ) {
        let range = self.edit_range();
        let len = store.len_bytes();
        let start = range.start.min(len);
        let end = range.end.clamp(start, len);
        store.splice(start..end, text);
        if text.is_empty() {
            self.composing = None;
            self.caret.byte_index = start;
            self.anchor = None;
        } else {
            self.composing = Some(start..start + text.len());
            match cursor {
                Some((a, b)) => {
                    let (ca, cb) = (start + a.min(text.len()), start + b.min(text.len()));
                    self.anchor = (ca != cb).then_some(ca);
                    self.caret.byte_index = cb;
                }
                None => {
                    self.anchor = None;
                    self.caret.byte_index = start + text.len();
                }
            }
        }
        self.goal = None;
    }

    pub fn commit_ime<S: TextStore + ?Sized>(&mut self, store: &mut S, text: &str) {
        let range = self.edit_range();
        let len = store.len_bytes();
        let start = range.start.min(len);
        let end = range.end.clamp(start, len);
        store.splice(start..end, text);
        self.caret.byte_index = start + text.len();
        self.anchor = None;
        self.composing = None;
        self.goal = None;
    }

    pub fn read_utf16_state<S: TextStore + ?Sized>(&self, store: &S) -> Utf16State {
        let focus = store.byte_to_utf16(self.caret.byte_index);
        let anchor = self.anchor.map(|a| store.byte_to_utf16(a)).unwrap_or(focus);
        let (composing_start, composing_end) = match &self.composing {
            Some(r) => (
                Some(store.byte_to_utf16(r.start)),
                Some(store.byte_to_utf16(r.end)),
            ),
            None => (None, None),
        };
        Utf16State {
            len: store.utf16_len(),
            anchor,
            focus,
            composing_start,
            composing_end,
        }
    }

    pub fn read_utf16<S: TextStore + ?Sized>(
        &self,
        store: &S,
        range_u16: Range<usize>,
    ) -> (Range<usize>, String) {
        let len_u16 = store.utf16_len();
        let req_start = range_u16.start.min(len_u16);
        let req_end = range_u16.end.clamp(req_start, len_u16);
        let mut start_byte = store.utf16_to_byte(req_start);
        if store.byte_to_utf16(start_byte) > req_start && start_byte > 0 {
            start_byte = prev_grapheme(store, start_byte);
        }
        let end_byte = store.utf16_to_byte(req_end).max(start_byte);
        let actual_start = store.byte_to_utf16(start_byte);
        let actual_end = store.byte_to_utf16(end_byte);
        (
            actual_start..actual_end,
            store.slice(start_byte..end_byte).into_owned(),
        )
    }

    pub fn apply_utf16_edit<S: TextStore + ?Sized>(
        &mut self,
        store: &mut S,
        replace: Option<(Range<usize>, &str)>,
        composing_u16: Option<Range<usize>>,
        sel_u16: Option<(usize, usize)>,
    ) -> bool {
        let mut changed = false;
        let mut inserted_end = None;
        if let Some((range_u16, text)) = replace {
            let start = store.utf16_to_byte(range_u16.start);
            let end = store.utf16_to_byte(range_u16.end).max(start);
            if (!text.is_empty() || start != end) && store.slice(start..end).as_ref() != text {
                store.splice(start..end, text);
                changed = true;
            }
            inserted_end = Some(start + text.len());
        }
        self.composing = composing_u16.and_then(|r| {
            let s = store.utf16_to_byte(r.start);
            let e = store.utf16_to_byte(r.end).max(s);
            (s < e).then_some(s..e)
        });
        match sel_u16 {
            Some((a_u16, b_u16)) => {
                let (a, b) = (store.utf16_to_byte(a_u16), store.utf16_to_byte(b_u16));
                self.anchor = (a != b).then_some(a);
                self.caret.byte_index = b;
            }
            None => {
                if let Some(end) = inserted_end {
                    self.anchor = None;
                    self.caret.byte_index = end;
                }
            }
        }
        self.goal = None;
        changed
    }

    pub fn sync_web_mirror<S: TextStore + ?Sized>(
        &mut self,
        store: &mut S,
        value: &str,
        sel_start_u16: usize,
        sel_end_u16: usize,
        composing_u16: Option<Range<usize>>,
    ) -> bool {
        let changed = {
            let current = store.slice(0..store.len_bytes());
            if current.as_ref() == value {
                None
            } else {
                Some(minimal_diff(current.as_ref(), value))
            }
        };
        let mut mutated = false;
        if let Some((old_range, new_range)) = changed {
            store.splice(old_range, &value[new_range]);
            mutated = true;
        }
        let (a, b) = (
            store.utf16_to_byte(sel_start_u16),
            store.utf16_to_byte(sel_end_u16),
        );
        self.anchor = (a != b).then_some(a);
        self.caret.byte_index = b;
        self.composing = composing_u16.and_then(|r| {
            let s = store.utf16_to_byte(r.start);
            let e = store.utf16_to_byte(r.end).max(s);
            (s < e).then_some(s..e)
        });
        self.goal = None;
        mutated
    }
}

fn prev_grapheme<S: TextStore + ?Sized>(store: &S, byte: usize) -> usize {
    let start = store.surrounding_range(byte).start.min(byte);
    store
        .slice(start..byte)
        .grapheme_indices(true)
        .next_back()
        .map(|(i, _)| start + i)
        .unwrap_or(start)
}

fn next_grapheme<S: TextStore + ?Sized>(store: &S, byte: usize) -> usize {
    let len = store.len_bytes();
    let end = store.surrounding_range(byte).end.clamp(byte, len);
    store
        .slice(byte..end)
        .grapheme_indices(true)
        .next()
        .map(|(_, g)| byte + g.len())
        .unwrap_or(end)
}

// ---------------------------------------------------------------------------
// UndoStack (coalesced delta history)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct UndoEntry {
    start: usize,
    removed: String,
    inserted: String,
    before_caret: usize,
    before_anchor: Option<usize>,
    after_caret: usize,
    after_anchor: Option<usize>,
}

#[derive(Clone, Debug)]
pub struct UndoStack {
    undo: Vec<UndoEntry>,
    redo: Vec<UndoEntry>,
    limit: usize,
}

impl Default for UndoStack {
    fn default() -> Self {
        Self::new(128)
    }
}

impl UndoStack {
    pub fn new(limit: usize) -> Self {
        Self {
            undo: Vec::new(),
            redo: Vec::new(),
            limit: limit.max(1),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.undo.is_empty()
    }

    pub fn len(&self) -> usize {
        self.undo.len()
    }

    pub fn clear(&mut self) {
        self.undo.clear();
        self.redo.clear();
    }

    /// Preview the next undo/redo splice without applying it (useful for CRDTs
    /// that must mirror the edit into Automerge before mutating local state).
    pub fn peek_edit(&self, redo: bool) -> Option<(Range<usize>, String)> {
        let entry = if redo {
            self.redo.last()?
        } else {
            self.undo.last()?
        };
        if redo {
            Some((
                entry.start..entry.start + entry.removed.len(),
                entry.inserted.clone(),
            ))
        } else {
            Some((
                entry.start..entry.start + entry.inserted.len(),
                entry.removed.clone(),
            ))
        }
    }

    pub fn push_raw(
        &mut self,
        start: usize,
        removed: String,
        inserted: String,
        before_caret: usize,
        before_anchor: Option<usize>,
        after_caret: usize,
        after_anchor: Option<usize>,
    ) {
        self.redo.clear();
        self.undo.push(UndoEntry {
            start,
            removed,
            inserted,
            before_caret,
            before_anchor,
            after_caret,
            after_anchor,
        });
        if self.undo.len() > self.limit {
            self.undo.remove(0);
        }
    }

    pub fn record_replace<S: TextStore + ?Sized>(
        &mut self,
        store: &mut S,
        state: &mut EditState,
        range: Range<usize>,
        insert: &str,
    ) -> Range<usize> {
        let len = store.len_bytes();
        let start = range.start.min(len);
        let end = range.end.clamp(start, len);
        let removed = store.slice(start..end).into_owned();
        if removed == insert {
            return start..end;
        }
        let (before_caret, before_anchor) = (state.caret.byte_index, state.anchor);
        let out = state.replace_range(store, start..end, insert);
        self.redo.clear();

        let can_coalesce_insert = removed.is_empty()
            && !insert.is_empty()
            && insert.graphemes(true).count() == 1
            && !insert.chars().all(char::is_whitespace);
        if can_coalesce_insert
            && let Some(last) = self.undo.last_mut()
            && last.removed.is_empty()
            && last.start + last.inserted.len() == start
            && !last.inserted.is_empty()
            && !last.inserted.ends_with(char::is_whitespace)
        {
            last.inserted.push_str(insert);
            last.after_caret = state.caret.byte_index;
            last.after_anchor = state.anchor;
            return out;
        }

        self.push_raw(
            start,
            removed,
            insert.to_string(),
            before_caret,
            before_anchor,
            state.caret.byte_index,
            state.anchor,
        );
        out
    }

    pub fn undo<S: TextStore + ?Sized>(&mut self, store: &mut S, state: &mut EditState) -> bool {
        let Some(entry) = self.undo.pop() else {
            return false;
        };
        let end = (entry.start + entry.inserted.len()).min(store.len_bytes());
        store.splice(entry.start..end, &entry.removed);
        state.caret.byte_index = entry.before_caret.min(store.len_bytes());
        state.anchor = entry
            .before_anchor
            .map(|a| a.min(store.len_bytes()))
            .filter(|&a| a != state.caret.byte_index);
        state.goal = None;
        state.composing = None;
        state.bump_ime_rev();
        self.redo.push(entry);
        true
    }

    pub fn redo<S: TextStore + ?Sized>(&mut self, store: &mut S, state: &mut EditState) -> bool {
        let Some(entry) = self.redo.pop() else {
            return false;
        };
        let end = (entry.start + entry.removed.len()).min(store.len_bytes());
        store.splice(entry.start..end, &entry.inserted);
        state.caret.byte_index = entry.after_caret.min(store.len_bytes());
        state.anchor = entry
            .after_anchor
            .map(|a| a.min(store.len_bytes()))
            .filter(|&a| a != state.caret.byte_index);
        state.goal = None;
        state.composing = None;
        state.bump_ime_rev();
        self.undo.push(entry);
        true
    }
}

// ---------------------------------------------------------------------------
// Field (complete TextService-backed headless text box, no focus/rendering)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FieldView {
    pub rect: Rect,
    pub size: f32,
    pub secret: bool,
}

impl FieldView {
    pub fn inner(self) -> Rect {
        let horizontal = self.size * 0.75;
        let vertical = horizontal.min(((self.rect.height - 2.0 * self.size) / 2.0).max(0.0));
        Rect::new(
            self.rect.x + horizontal,
            self.rect.y + vertical,
            (self.rect.width - horizontal * 2.0).max(1.0),
            (self.rect.height - vertical * 2.0).max(1.0),
        )
    }
}

#[derive(Clone, Debug)]
struct Preedit {
    text: String,
    cursor: Option<Range<usize>>,
    replace: Range<usize>,
}

#[derive(Clone, Copy, Debug)]
enum SelectionUnit {
    Word,
    Paragraph,
}

struct SelectedWord(Range<usize>);

impl WordBoundaries for SelectedWord {
    fn prev_word(&self, _: usize) -> Option<usize> {
        Some(self.0.start)
    }
    fn next_word(&self, _: usize) -> Option<usize> {
        Some(self.0.end)
    }
}

struct FieldWords<'a> {
    text: &'a String,
    secret_len: Option<usize>,
}

impl WordBoundaries for FieldWords<'_> {
    fn prev_word(&self, byte: usize) -> Option<usize> {
        if self.secret_len.is_some() {
            return Some(0);
        }
        StoreWords(self.text).prev_word(byte)
    }
    fn next_word(&self, byte: usize) -> Option<usize> {
        if let Some(len) = self.secret_len {
            return Some(len);
        }
        StoreWords(self.text).next_word(byte)
    }
}

#[derive(Clone, Copy, Debug)]
struct CachedLayout {
    style: Style,
    secret: bool,
    block: ShapedHandle,
}

#[derive(Clone, Debug)]
pub struct Field {
    pub text: String,
    pub state: EditState,
    pub undo: UndoStack,
    pub scroll: Vec2,
    pub single_line: bool,
    pub center_one_line: bool,
    pub max_bytes: usize,
    pub follow_caret: bool,
    pub view: Option<FieldView>,
    layout: Option<CachedLayout>,
    preedit: Option<Preedit>,
    mouse_selection: Option<(Range<usize>, SelectionUnit)>,
    after_edit: bool,
}

impl Field {
    pub fn multi(value: impl Into<String>) -> Self {
        let text = normalize_text(&value.into(), false);
        let len = text.len();
        let mut state = EditState::new();
        state.caret.byte_index = len;
        Self {
            text,
            state,
            undo: UndoStack::new(64),
            scroll: Vec2::default(),
            single_line: false,
            center_one_line: false,
            max_bytes: 256 * 1024,
            follow_caret: true,
            view: None,
            layout: None,
            preedit: None,
            mouse_selection: None,
            after_edit: true,
        }
    }

    pub fn single(value: impl Into<String>) -> Self {
        let raw = value.into();
        Self {
            single_line: true,
            ..Self::multi(normalize_text(&raw, true))
        }
    }

    pub fn composer(value: impl Into<String>) -> Self {
        Self {
            center_one_line: true,
            ..Self::multi(value)
        }
    }

    pub fn at_top(mut self) -> Self {
        self.state.caret = Caret { byte_index: 0, line_index: 0 };
        self.state.anchor = None;
        self.after_edit = false;
        self.follow_caret = false;
        self
    }

    pub fn clear(&mut self) {
        self.set_text("");
    }

    pub fn set_text(&mut self, value: impl Into<String>) {
        self.text = normalize_text(&value.into(), self.single_line);
        let end = self.text.len();
        self.state.caret = Caret { byte_index: end, line_index: 0 };
        self.state.anchor = None;
        self.state.goal = None;
        self.state.composing = None;
        self.state.bump_ime_rev();
        self.preedit = None;
        self.mouse_selection = None;
        self.undo.clear();
        self.layout = None;
        self.scroll = Vec2::default();
        self.after_edit = true;
        self.follow_caret = true;
    }

    pub fn range(&self) -> Range<usize> {
        self.state
            .selection()
            .unwrap_or(self.state.caret.byte_index..self.state.caret.byte_index)
    }

    pub fn selected_text(&self) -> &str {
        let r = self.range();
        let s = floor_char_boundary(&self.text, r.start);
        let e = floor_char_boundary(&self.text, r.end).max(s);
        &self.text[s..e]
    }

    pub fn caret_byte(&self) -> usize {
        self.state.caret.byte_index
    }

    pub fn anchor_byte(&self) -> usize {
        self.state.anchor.unwrap_or(self.state.caret.byte_index)
    }

    pub fn composing(&self) -> bool {
        self.preedit.is_some() || self.state.composing.is_some()
    }

    pub fn has_preedit(&self) -> bool {
        self.preedit.is_some()
    }

    pub fn preedit_hides_caret(&self) -> bool {
        self.preedit.as_ref().is_some_and(|p| p.cursor.is_none())
    }

    pub fn set_view(&mut self, view: FieldView) {
        if self.view.is_none_or(|old| {
            old.rect.width != view.rect.width
                || old.rect.height != view.rect.height
                || old.size != view.size
                || old.secret != view.secret
        }) {
            self.follow_caret = true;
        }
        self.view = Some(view);
    }

    pub fn select_all(&mut self) {
        self.mouse_selection = None;
        self.state.select_all(&self.text, None);
        self.after_edit = true;
        self.follow_caret = true;
    }

    pub fn select_word_at_caret(&mut self) {
        let byte = self.state.caret.byte_index;
        let range = select_word_range(&self.text, byte);
        self.mouse_selection = None;
        self.state.composing = None;
        self.state.anchor = (range.start != range.end).then_some(range.start);
        self.state.caret.byte_index = range.end;
        self.state.goal = None;
        self.state.bump_ime_rev();
        self.after_edit = true;
        self.follow_caret = true;
    }

    pub fn preedit(&mut self, text: String, cursor: Option<(usize, usize)>) {
        self.mouse_selection = None;
        self.state.composing = None;
        self.state.bump_ime_rev();
        if text.is_empty() {
            self.preedit = None;
        } else {
            let replace = self
                .preedit
                .as_ref()
                .map_or_else(|| self.range(), |c| c.replace.clone());
            let cursor = cursor.map(|(a, b)| {
                let map = |at| {
                    normalize_text(&text[..floor_char_boundary(&text, at)], self.single_line).len()
                };
                map(a)..map(b)
            });
            self.preedit = Some(Preedit {
                text: normalize_text(&text, self.single_line),
                cursor,
                replace,
            });
        }
        self.layout = None;
        self.state.goal = None;
        self.follow_caret = true;
    }

    pub fn replace(&mut self, value: &str) -> bool {
        let range = self
            .preedit
            .as_ref()
            .map_or_else(|| self.range(), |c| c.replace.clone());
        self.replace_range(range, value)
    }

    pub fn replace_range(&mut self, range: Range<usize>, value: &str) -> bool {
        self.mouse_selection = None;
        let value = normalize_text(value, self.single_line);
        if self.text.len().saturating_sub(range.len()) + value.len() > self.max_bytes {
            return false;
        }
        let changed = self.text[range.clone()] != value;
        if changed {
            self.undo
                .record_replace(&mut self.text, &mut self.state, range.clone(), &value);
        } else {
            self.state.caret.byte_index = range.start + value.len();
            self.state.anchor = None;
            self.state.composing = None;
            self.state.goal = None;
            self.state.bump_ime_rev();
        }
        let inserted_end = self.state.caret.byte_index;
        self.state.caret.byte_index = self
            .text
            .grapheme_indices(true)
            .map(|(at, _)| at)
            .find(|&at| at >= inserted_end)
            .unwrap_or(self.text.len());
        self.preedit = None;
        self.layout = None;
        self.after_edit = true;
        self.follow_caret = true;
        changed
    }

    pub fn insert(&mut self, value: &str) {
        let _ = self.replace(value);
    }

    pub fn cut(&mut self) -> Option<String> {
        let range = self.state.selection()?;
        let copied = self.text[range.clone()].to_owned();
        self.replace_range(range, "");
        Some(copied)
    }

    pub fn undo(&mut self) -> bool {
        if !self.undo.undo(&mut self.text, &mut self.state) {
            return false;
        }
        self.preedit = None;
        self.layout = None;
        self.after_edit = false;
        self.follow_caret = true;
        true
    }

    pub fn redo(&mut self) -> bool {
        if !self.undo.redo(&mut self.text, &mut self.state) {
            return false;
        }
        self.preedit = None;
        self.layout = None;
        self.after_edit = false;
        self.follow_caret = true;
        true
    }

    pub fn display(&self) -> (Cow<'_, str>, usize) {
        match &self.preedit {
            Some(c) => (
                Cow::Owned(format!(
                    "{}{}{}",
                    &self.text[..c.replace.start],
                    c.text,
                    &self.text[c.replace.end..]
                )),
                c.replace.start + c.cursor.as_ref().map_or(c.text.len(), |r| r.end),
            ),
            None => (Cow::Borrowed(&self.text), self.state.caret.byte_index),
        }
    }

    pub fn display_byte(&self, byte: usize, secret: bool) -> usize {
        if secret {
            self.text[..floor_char_boundary(&self.text, byte)]
                .graphemes(true)
                .count()
                * "•".len()
        } else {
            byte
        }
    }

    pub fn source_byte(&self, byte: usize, secret: bool) -> usize {
        if secret {
            self.text
                .grapheme_indices(true)
                .nth(byte / "•".len())
                .map_or(self.text.len(), |(at, _)| at)
        } else {
            floor_char_boundary(&self.text, byte)
        }
    }

    pub fn placed(&self, layout: &Layout, secret: bool) -> Caret {
        if self.preedit.is_some() {
            let (display, byte) = self.display();
            let byte = if secret {
                display[..byte].graphemes(true).count() * "•".len()
            } else {
                byte
            };
            layout.caret_after_edit(byte)
        } else {
            let caret = Caret {
                byte_index: self.display_byte(self.state.caret.byte_index, secret),
                ..self.state.caret
            };
            if self.after_edit {
                layout.caret_after_edit(caret.byte_index)
            } else {
                layout.clamp_caret(caret)
            }
        }
    }

    pub fn block(
        &mut self,
        text: &mut TextService,
        chain: FontChainHandle,
        width: f32,
        size: f32,
        secret: bool,
    ) -> Option<ShapedHandle> {
        let style = Style {
            chain,
            wrap_em: (!self.single_line).then_some((width / size).max(1.0)),
            align: Align::Left,
            line_spacing: 1.2,
        };
        if let Some(cached) = &self.layout
            && cached.style == style
            && cached.secret == secret
            && text.measure(cached.block).line_count() > 0
        {
            return Some(cached.block);
        }
        let (display, _) = self.display();
        let display = if secret {
            Cow::Owned("•".repeat(display.graphemes(true).count()))
        } else {
            display
        };
        let block = text.shape_transient(&display, &style)?;
        drop(display);
        self.layout = Some(CachedLayout { style, secret, block });
        if self.preedit.is_none() {
            self.state.caret.line_index = self.placed(text.measure(block), secret).line_index;
            self.after_edit = false;
        }
        self.follow_caret = true;
        Some(block)
    }

    pub fn cached_block(&self) -> Option<ShapedHandle> {
        self.layout.map(|c| c.block)
    }

    pub fn prepare_view(
        &mut self,
        text: &mut TextService,
        chain: FontChainHandle,
        follow: bool,
    ) -> Option<ShapedHandle> {
        let view = self.view?;
        let block = self.block(text, chain, view.inner().width, view.size, view.secret)?;
        let layout = text.measure(block);
        self.clamp_scroll(layout, view);
        if follow && self.follow_caret {
            let caret = layout.caret_rect(self.placed(layout, view.secret));
            self.scroll.x = reveal(
                self.scroll.x,
                caret.x_em,
                1.5 / view.size,
                view.inner().width / view.size,
            );
            self.scroll.y = reveal(
                self.scroll.y,
                caret.y_em,
                caret.height_em,
                view.inner().height / view.size,
            );
            self.clamp_scroll(layout, view);
            self.follow_caret = false;
        }
        Some(block)
    }

    pub fn scroll_extent(layout: &Layout, view: FieldView) -> Vec2 {
        Vec2::new(
            (layout.width_em() + 1.5 / view.size - view.inner().width / view.size).max(0.0)
                * view.size,
            (layout.height_em() - view.inner().height / view.size).max(0.0) * view.size,
        )
    }

    fn clamp_scroll(&mut self, layout: &Layout, view: FieldView) {
        self.scroll.x = self.scroll.x.clamp(
            0.0,
            (layout.width_em() + 1.5 / view.size - view.inner().width / view.size).max(0.0),
        );
        self.scroll.y = self
            .scroll
            .y
            .clamp(0.0, (layout.height_em() - view.inner().height / view.size).max(0.0));
    }

    pub fn origin(&self, layout: &Layout, view: FieldView) -> Vec2 {
        let inner = view.inner();
        let center = if self.single_line || (self.center_one_line && layout.line_count() == 1) {
            ((inner.height - layout.height_em() * view.size) * 0.5).max(0.0)
        } else {
            0.0
        };
        Vec2::new(
            inner.x - self.scroll.x * view.size,
            inner.y + center - self.scroll.y * view.size,
        )
    }

    pub fn selection_display_range(&self, secret: bool) -> Range<usize> {
        let sel = match &self.preedit {
            Some(c) => c.replace.start..c.replace.start,
            None => self.range(),
        };
        self.display_byte(sel.start, secret)..self.display_byte(sel.end, secret)
    }

    pub fn composition_display_range(&self, secret: bool) -> Option<Range<usize>> {
        if let Some(c) = &self.preedit {
            let (display, _) = self.display();
            let map = |b: usize| {
                if secret {
                    display[..b].graphemes(true).count() * "•".len()
                } else {
                    b
                }
            };
            Some(map(c.replace.start)..map(c.replace.start + c.text.len()))
        } else {
            self.state
                .composing
                .as_ref()
                .map(|r| self.display_byte(r.start, secret)..self.display_byte(r.end, secret))
        }
    }

    fn place_display(&mut self, caret: Caret, secret: bool, extend: bool) {
        let caret = Caret {
            byte_index: self.source_byte(caret.byte_index, secret),
            ..caret
        };
        self.state.place(caret, extend);
        self.after_edit = false;
        self.follow_caret = true;
    }

    pub fn key(
        &mut self,
        text: &mut TextService,
        chain: FontChainHandle,
        key: &str,
        ctrl: bool,
        shift: bool,
    ) -> bool {
        if self.composing() {
            return false;
        }
        self.mouse_selection = None;
        self.state.composing = None;
        match key {
            "a" | "A" if ctrl => {
                self.select_all();
                return false;
            }
            "z" | "Z" if ctrl => return if shift { self.redo() } else { self.undo() },
            "y" | "Y" if ctrl => return self.redo(),
            "Space" if !ctrl => return self.replace(" "),
            "Enter" => return self.replace("\n"),
            "Tab" => return self.replace("    "),
            _ => {}
        }

        let selection = self.range();
        let deleting = matches!(key, "Backspace" | "Delete");
        if deleting && !selection.is_empty() {
            return self.replace("");
        }
        if deleting && !ctrl {
            let byte = self.state.caret.byte_index;
            let range = if key == "Backspace" {
                self.text[..byte]
                    .grapheme_indices(true)
                    .next_back()
                    .map_or(byte, |(at, _)| at)..byte
            } else {
                byte..self.text[byte..]
                    .graphemes(true)
                    .next()
                    .map_or(byte, |g| byte + g.len())
            };
            return self.replace_range(range, "");
        }

        let Some(view) = self.view else {
            return self.key_without_view(key, ctrl, shift);
        };
        let Some(block) = self.prepare_view(text, chain, false) else {
            return self.key_without_view(key, ctrl, shift);
        };
        let layout = text.measure(block);
        let caret = self.placed(layout, view.secret);
        let page = (view.inner().height / view.size / layout.caret_rect(caret).height_em.max(0.01))
            .floor()
            .max(1.0) as usize;
        let motion = match key {
            "ArrowLeft" | "Backspace" => {
                if ctrl { Motion::WordLeft } else { Motion::Left }
            }
            "ArrowRight" | "Delete" => {
                if ctrl { Motion::WordRight } else { Motion::Right }
            }
            "ArrowUp" => Motion::Up,
            "ArrowDown" => Motion::Down,
            "Home" => if ctrl { Motion::DocStart } else { Motion::Home },
            "End" => if ctrl { Motion::DocEnd } else { Motion::End },
            "PageUp" => Motion::PageUp(page),
            "PageDown" => Motion::PageDown(page),
            _ => return false,
        };

        if !deleting && !shift && !selection.is_empty() && matches!(key, "ArrowLeft" | "ArrowRight")
        {
            let byte = if key == "ArrowLeft" { selection.start } else { selection.end };
            let c = layout.caret_at(self.display_byte(byte, view.secret));
            self.state.goal = None;
            self.place_display(c, view.secret, false);
            return false;
        }

        let words = FieldWords {
            text: &self.text,
            secret_len: view.secret.then_some(layout.len_bytes()),
        };
        let next = layout.caret_move(caret, motion, &mut self.state.goal, &words);
        if deleting {
            let byte = self.source_byte(next.byte_index, view.secret);
            self.replace_range(
                byte.min(self.state.caret.byte_index)..byte.max(self.state.caret.byte_index),
                "",
            )
        } else {
            let goal = self.state.goal;
            self.place_display(next, view.secret, shift);
            self.state.goal = goal;
            false
        }
    }

    fn key_without_view(&mut self, key: &str, ctrl: bool, shift: bool) -> bool {
        let byte = self.state.caret.byte_index;
        let words = StoreWords(&self.text);
        let target = match key {
            "ArrowLeft" | "Backspace" => {
                if ctrl {
                    words.prev_word(byte).unwrap_or(0)
                } else {
                    prev_grapheme(&self.text, byte)
                }
            }
            "ArrowRight" | "Delete" => {
                if ctrl {
                    words.next_word(byte).unwrap_or(self.text.len())
                } else {
                    next_grapheme(&self.text, byte)
                }
            }
            "Home" => 0,
            "End" => self.text.len(),
            _ => return false,
        };
        if matches!(key, "Backspace" | "Delete") {
            self.replace_range(target.min(byte)..target.max(byte), "")
        } else {
            self.state.place(Caret { byte_index: target, line_index: 0 }, shift);
            self.after_edit = true;
            self.follow_caret = true;
            false
        }
    }

    pub fn hit(&mut self, text: &mut TextService, chain: FontChainHandle, point: Vec2, extend: bool) {
        self.mouse_selection = None;
        self.state.composing = None;
        if self.preedit.is_some() {
            self.preedit(String::new(), None);
        }
        let Some(view) = self.view else {
            return;
        };
        let Some(block) = self.prepare_view(text, chain, false) else {
            return;
        };
        let layout = text.measure(block);
        let origin = self.origin(layout, view);
        if let Some(caret) = layout.hit_test(Vec2::new(
            (point.x - origin.x) / view.size,
            (point.y - origin.y) / view.size,
        )) {
            self.place_display(caret, view.secret, extend);
        }
    }

    fn unit_range(&self, layout: &Layout, secret: bool, unit: SelectionUnit) -> Range<usize> {
        let byte = self.display_byte(self.state.caret.byte_index, secret);
        let range = match unit {
            SelectionUnit::Paragraph => layout.select_paragraph_at(byte),
            SelectionUnit::Word => {
                let word = if secret {
                    0..layout.len_bytes()
                } else {
                    select_word_range(&self.text, byte)
                };
                layout.select_word_at(byte, &SelectedWord(word))
            }
        };
        self.source_byte(range.start, secret)..self.source_byte(range.end, secret)
    }

    pub fn mouse_down(
        &mut self,
        text: &mut TextService,
        chain: FontChainHandle,
        point: Vec2,
        clicks: u8,
        shift: bool,
    ) {
        self.hit(text, chain, point, shift);
        let unit = match clicks {
            2 => SelectionUnit::Word,
            3.. => SelectionUnit::Paragraph,
            _ => return,
        };
        let Some(view) = self.view else {
            return;
        };
        let Some(cached) = &self.layout else {
            return;
        };
        let layout = text.measure(cached.block);
        let range = self.unit_range(layout, view.secret, unit);
        self.state.anchor = (range.start != range.end).then_some(range.start);
        self.place_display(
            layout.caret_at(self.display_byte(range.end, view.secret)),
            view.secret,
            true,
        );
        self.mouse_selection = Some((range, unit));
    }

    pub fn mouse_drag(&mut self, text: &mut TextService, chain: FontChainHandle, point: Vec2) {
        let selection = self.mouse_selection.clone();
        self.hit(text, chain, point, true);
        let Some((origin, unit)) = selection else {
            return;
        };
        let Some(view) = self.view else {
            return;
        };
        let Some(cached) = &self.layout else {
            return;
        };
        let layout = text.measure(cached.block);
        let range = self.unit_range(layout, view.secret, unit);
        let end = if range.start < origin.start {
            self.state.anchor = Some(origin.end);
            range.start
        } else {
            self.state.anchor = Some(origin.start);
            range.end.max(origin.end)
        };
        self.place_display(
            layout.caret_at(self.display_byte(end, view.secret)),
            view.secret,
            true,
        );
        self.mouse_selection = Some((origin, unit));
    }

    pub fn wheel(
        &mut self,
        text: &mut TextService,
        chain: FontChainHandle,
        amount: f32,
        horizontal: bool,
    ) -> bool {
        let Some(view) = self.view else {
            return false;
        };
        let Some(block) = self.prepare_view(text, chain, false) else {
            return false;
        };
        let before = self.scroll;
        if horizontal || self.single_line {
            self.scroll.x += amount / view.size;
        } else {
            self.scroll.y += amount / view.size;
        }
        self.clamp_scroll(text.measure(block), view);
        self.follow_caret = false;
        self.scroll != before
    }

    pub fn ime_rect(&self, text: &TextService) -> Option<Rect> {
        let view = self.view?;
        let layout = text.measure(self.layout.as_ref()?.block);
        let caret = layout.caret_rect(self.placed(layout, view.secret));
        let origin = self.origin(layout, view);
        let inner = view.inner();
        Some(Rect::new(
            (origin.x + caret.x_em * view.size).clamp(inner.x, inner.x + inner.width),
            (origin.y + caret.y_em * view.size).clamp(inner.y, inner.y + inner.height),
            1.5,
            (caret.height_em * view.size).min(inner.height),
        ))
    }

    pub fn selection_handles(&self, text: &TextService) -> [Option<HandleVisual>; 2] {
        let Some(range) = self.state.selection() else {
            return [None, None];
        };
        if self.composing() {
            return [None, None];
        }
        let Some(view) = self.view else {
            return [None, None];
        };
        let Some(cached) = &self.layout else {
            return [None, None];
        };
        let layout = text.measure(cached.block);
        let origin = self.origin(layout, view);
        let caret_px = |byte: usize| {
            let c = layout.caret_rect(layout.caret_after_edit(self.display_byte(byte, view.secret)));
            Rect::new(
                origin.x + c.x_em * view.size,
                origin.y + c.y_em * view.size,
                1.5,
                c.height_em * view.size,
            )
        };
        let radius = (view.size * 0.45).clamp(6.0, 11.0);
        handles(
            caret_px(range.start),
            caret_px(range.end),
            view.inner(),
            radius,
            1.5,
        )
    }

    pub fn grab_selection_handle(&mut self, text: &TextService, point: Vec2) -> Option<Vec2> {
        let range = self.state.selection()?;
        let view = self.view?;
        let vis = self.selection_handles(text);
        let (handle, offset) = grab_handle(point, &vis, view.size * 2.0)?;
        self.mouse_selection = None;
        self.state.composing = None;
        self.state.anchor = Some(if handle == Handle::Start { range.end } else { range.start });
        self.state.caret.byte_index = if handle == Handle::Start { range.start } else { range.end };
        self.state.goal = None;
        self.state.bump_ime_rev();
        self.after_edit = true;
        self.follow_caret = false;
        Some(offset)
    }

    pub fn utf16_state(&self) -> Utf16State {
        self.state.read_utf16_state(&self.text)
    }

    pub fn read_utf16(&self, range: Range<usize>) -> Option<(Range<usize>, String)> {
        if range.start > range.end || range.end > self.text.utf16_len() {
            return None;
        }
        Some(self.state.read_utf16(&self.text, range))
    }

    /// Strict Android `InputConnection` UTF-16 edit: rejects mid-surrogate
    /// offsets (`None`), normalizes line endings, and records undo on changes.
    pub fn apply_utf16_strict(
        &mut self,
        replace: Option<(Range<usize>, &str)>,
        selection: (usize, usize),
        composition: Option<Range<usize>>,
    ) -> Option<bool> {
        let strict = |s: &String, idx: usize| -> Option<usize> {
            if idx > s.utf16_len() {
                return None;
            }
            let b = s.utf16_to_byte(idx);
            (s.byte_to_utf16(b) == idx).then_some(b)
        };
        let mut candidate = self.text.clone();
        if let Some((r, text)) = replace {
            if r.start > r.end {
                return None;
            }
            let start = strict(&candidate, r.start)?;
            let end = strict(&candidate, r.end)?;
            candidate.replace_range(start..end, text);
        }
        if candidate.len() > self.max_bytes {
            return None;
        }
        let anchor_raw = strict(&candidate, selection.0)?;
        let focus_raw = strict(&candidate, selection.1)?;
        let comp_raw = match composition {
            Some(r) => {
                if r.start > r.end {
                    return None;
                }
                Some(strict(&candidate, r.start)?..strict(&candidate, r.end)?)
            }
            None => None,
        };
        let map = |offset| normalize_text(&candidate[..offset], self.single_line).len();
        let anchor = map(anchor_raw);
        let focus = map(focus_raw);
        let comp = comp_raw.and_then(|r| {
            let (s, e) = (map(r.start), map(r.end));
            (s < e).then_some(s..e)
        });
        let value = normalize_text(&candidate, self.single_line);
        let changed = self.text != value;
        if !changed
            && self.anchor_byte() == anchor
            && self.caret_byte() == focus
            && self.state.composing == comp
        {
            return Some(false);
        }
        if changed {
            let (old_r, new_r) = minimal_diff(&self.text, &value);
            let removed = self.text[old_r.clone()].to_owned();
            let inserted = value[new_r].to_owned();
            let (bc, ba) = (self.state.caret.byte_index, self.state.anchor);
            self.text = value;
            self.undo.push_raw(
                old_r.start,
                removed,
                inserted,
                bc,
                ba,
                focus,
                (anchor != focus).then_some(anchor),
            );
            self.layout = None;
        }
        self.state.caret = Caret { byte_index: focus, line_index: 0 };
        self.state.anchor = (anchor != focus).then_some(anchor);
        self.state.composing = comp;
        self.state.goal = None;
        self.preedit = None;
        self.mouse_selection = None;
        self.after_edit = true;
        self.follow_caret = true;
        Some(changed)
    }

    pub fn sync_web_mirror(
        &mut self,
        text: &str,
        anchor_u16: usize,
        focus_u16: usize,
        comp: Option<Range<usize>>,
    ) -> bool {
        let clean = normalize_text(text, self.single_line);
        if clean.len() > self.max_bytes {
            return false;
        }
        let (bc, ba) = (self.state.caret.byte_index, self.state.anchor);
        let before = self.text.clone();
        let changed = self.state.sync_web_mirror(
            &mut self.text,
            &clean,
            anchor_u16,
            focus_u16,
            comp.clone(),
        );
        if changed && comp.is_none() {
            let (old_r, new_r) = minimal_diff(&before, &self.text);
            self.undo.push_raw(
                old_r.start,
                before[old_r].to_owned(),
                self.text[new_r].to_owned(),
                bc,
                ba,
                self.state.caret.byte_index,
                self.state.anchor,
            );
        }
        self.preedit = None;
        self.mouse_selection = None;
        self.layout = None;
        self.after_edit = true;
        self.follow_caret = true;
        changed
    }
}

pub fn normalize_text(value: &str, single_line: bool) -> String {
    let cleaned = if single_line {
        value.replace(['\r', '\n'], "")
    } else {
        value.replace("\r\n", "\n").replace('\r', "\n")
    };
    cleaned
        .chars()
        .filter(|c| !c.is_control() || (!single_line && *c == '\n') || *c == '\t')
        .collect()
}

fn reveal(offset: f32, at: f32, extent: f32, visible: f32) -> f32 {
    if at < offset || extent >= visible {
        at
    } else if at + extent > offset + visible {
        at + extent - visible
    } else {
        offset
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CaretStop, LayoutLineSpec, LineMetrics};

    fn fake_layout(lines: &[&str]) -> Layout {
        let mut specs = Vec::new();
        let mut byte = 0;
        for (i, line) in lines.iter().enumerate() {
            let start = byte;
            let mut carets = Vec::new();
            let mut x = 0.0;
            for (rel, _) in line.grapheme_indices(true) {
                carets.push(CaretStop { byte_index: start + rel, x_em: x });
                x += 1.0;
            }
            let end = start + line.len();
            carets.push(CaretStop { byte_index: end, x_em: x });
            specs.push(LayoutLineSpec {
                byte_range: start..end,
                metrics: LineMetrics {
                    top_em: i as f32 * 1.2,
                    baseline_em: i as f32 * 1.2 + 0.9,
                    height_em: 1.2,
                    width_em: x,
                },
                carets,
            });
            byte = end + 1;
        }
        Layout::from_lines(specs)
    }

    #[test]
    fn utf16_surrogate_roundtrip() {
        let s = String::from("a😀b");
        assert_eq!(s.utf16_len(), 4);
        assert_eq!(s.byte_to_utf16(1), 1);
        assert_eq!(s.byte_to_utf16(5), 3);
        assert_eq!(s.utf16_to_byte(1), 1);
        assert_eq!(s.utf16_to_byte(2), 5);
        assert_eq!(s.utf16_to_byte(3), 5);
        assert_eq!(s.utf16_to_byte(4), 6);
    }

    #[test]
    fn word_boundaries_and_selection() {
        let text = String::from("hello world");
        let layout = fake_layout(&["hello world"]);
        let mut state = EditState::new();
        state.select_word(&text, &layout, 2);
        assert_eq!(state.selection(), Some(0..5));
        state.move_caret(&text, &layout, Motion::WordRight, false);
        assert_eq!(state.selection(), None);
        assert_eq!(state.caret.byte_index, 5);
        state.move_caret(&text, &layout, Motion::WordRight, true);
        assert_eq!(state.selection(), Some(5..11));
    }

    #[test]
    fn ime_utf16_reconcile_and_web_mirror() {
        let mut text = String::from("hi ");
        let mut state = EditState::new();
        state.caret.byte_index = 3;
        let rev0 = state.ime_rev();

        assert!(state.apply_utf16_edit(&mut text, Some((3..3, "😀")), Some(3..5), Some((5, 5))));
        assert_eq!(text, "hi 😀");
        assert_eq!(state.composing, Some(3..7));
        assert_eq!(state.ime_rev(), rev0);
        assert_eq!(state.read_utf16(&text, 3..4), (3..5, "😀".to_string()));

        assert!(state.sync_web_mirror(&mut text, "hi 😀!", 6, 6, None));
        assert_eq!(text, "hi 😀!");
        assert_eq!(state.ime_rev(), rev0);
        assert!(!state.sync_web_mirror(&mut text, "hi 😀!", 6, 6, None));

        assert!(state.reconcile_str(&mut text, "hello 😀!"));
        assert_eq!(text, "hello 😀!");
        assert_eq!(state.caret.byte_index, text.len());
        assert_ne!(state.ime_rev(), rev0);
    }

    #[test]
    fn handle_drag_swaps_endpoints_cleanly() {
        let layout = fake_layout(&["abcdef"]);
        let mut state = EditState::new();
        state.anchor = Some(1);
        state.caret = layout.caret_at(4);

        let next = state.apply_handle_drag(&layout, Handle::Start, Vec2::new(5.6, 0.5));
        assert_eq!(next, Handle::End);
        assert_eq!(state.selection(), Some(4..6));

        let next = state.apply_handle_drag(&layout, next, Vec2::new(2.0, 0.5));
        assert_eq!(next, Handle::Start);
        assert_eq!(state.selection(), Some(2..4));
    }

    #[test]
    fn gesture_distinguishes_tap_double_triple_hold_scroll_and_handle() {
        let mut g = TextGesture::default();
        assert_eq!(g.down(Vec2::new(10.0, 10.0), 100, 1.0, true, None), GestureEvent::None);
        assert_eq!(
            g.up(Vec2::new(10.0, 10.0), 140, 1.0),
            GestureEvent::Tap { pos: Vec2::new(10.0, 10.0), clicks: 1 }
        );
        g.down(Vec2::new(12.0, 11.0), 250, 1.0, true, None);
        assert_eq!(
            g.up(Vec2::new(12.0, 11.0), 280, 1.0),
            GestureEvent::Tap { pos: Vec2::new(12.0, 11.0), clicks: 2 }
        );
        g.down(Vec2::new(12.0, 11.0), 400, 1.0, true, None);
        assert_eq!(
            g.up(Vec2::new(12.0, 11.0), 430, 1.0),
            GestureEvent::Tap { pos: Vec2::new(12.0, 11.0), clicks: 3 }
        );

        g.down(Vec2::new(20.0, 20.0), 1000, 1.0, true, None);
        assert_eq!(g.next_deadline_ms(), Some(1450));
        assert_eq!(g.tick(1449), GestureEvent::None);
        assert_eq!(g.tick(1450), GestureEvent::LongPress(Vec2::new(20.0, 20.0)));
        assert_eq!(
            g.up(Vec2::new(20.0, 20.0), 1500, 1.0),
            GestureEvent::Release { was_scroll: false, show_menu: true }
        );

        g.down(Vec2::new(20.0, 20.0), 2000, 1.0, true, None);
        assert_eq!(
            g.move_to(Vec2::new(20.0, 40.0), 2020, 1.0),
            GestureEvent::Scroll(Vec2::new(0.0, -20.0))
        );
        assert_eq!(
            g.up(Vec2::new(20.0, 40.0), 2050, 1.0),
            GestureEvent::Release { was_scroll: true, show_menu: false }
        );

        let vis = handles(
            Rect::new(10.0, 10.0, 2.0, 20.0),
            Rect::new(60.0, 10.0, 2.0, 20.0),
            Rect::new(0.0, 0.0, 200.0, 200.0),
            8.0,
            2.0,
        );
        let end_center = vis[1].unwrap().center;
        let grabbed = grab_handle(end_center, &vis, 18.0).expect("hit end handle");
        assert_eq!(grabbed.0, Handle::End);
        assert_eq!(g.down(end_center, 3000, 1.0, true, Some(grabbed)), GestureEvent::None);
        match g.move_to(Vec2::new(end_center.x + 10.0, end_center.y), 3010, 1.0) {
            GestureEvent::HandleDrag { handle, pos } => {
                assert_eq!(handle, Handle::End);
                assert!((pos.x - 70.0).abs() < 1.0);
            }
            other => panic!("expected HandleDrag, got {other:?}"),
        }
        assert_eq!(
            g.up(Vec2::new(end_center.x + 10.0, end_center.y), 3020, 1.0),
            GestureEvent::Release { was_scroll: false, show_menu: true }
        );
        assert_eq!(
            g.down(Vec2::new(5.0, 5.0), 4000, 1.0, false, None),
            GestureEvent::Tap { pos: Vec2::new(5.0, 5.0), clicks: 1 }
        );
        assert_eq!(
            g.up(Vec2::new(15.0, 5.0), 4050, 1.0),
            GestureEvent::Release { was_scroll: false, show_menu: false }
        );
    }

    #[test]
    fn field_undo_coalesces_word_typing_and_strict_utf16_rejects_half_surrogate() {
        let mut f = Field::single("");
        f.insert("h");
        f.insert("i");
        f.insert(" ");
        f.insert("y");
        f.insert("o");
        assert_eq!(f.text, "hi yo");

        assert!(f.undo());
        assert_eq!(f.text, "hi ");
        assert!(f.undo());
        assert_eq!(f.text, "hi");
        assert!(f.undo());
        assert_eq!(f.text, "");
        assert!(f.redo());
        assert_eq!(f.text, "hi");

        let mut emoji = Field::single("😀");
        assert_eq!(emoji.apply_utf16_strict(Some((1..2, "x")), (1, 1), None), None);
    }

    #[test]
    fn hit_test_strict_rejects_gutter() {
        let layout = fake_layout(&["hello"]);
        assert!(layout.hit_test_strict(Vec2::new(2.0, 0.5), 0.5, 0.25).is_some());
        assert!(layout.hit_test_strict(Vec2::new(12.0, 0.5), 0.5, 0.25).is_none());
        assert!(layout.hit_test_strict(Vec2::new(2.0, 5.0), 0.5, 0.25).is_none());
    }

    #[test]
    fn select_word_range_keeps_urls_intact_across_punctuation() {
        let s = "see (https://pburke.dev/vibecord/#invite=abc-def_123?a=1&b=2).";
        let eq = s.find('=').unwrap();
        let dash = s.find('-').unwrap();
        let expected = "https://pburke.dev/vibecord/#invite=abc-def_123?a=1&b=2";
        assert_eq!(&s[select_word_range(s, eq)], expected);
        assert_eq!(&s[select_word_range(s, dash)], expected);

        let wiki = "link https://en.wikipedia.org/wiki/Rust_(lang), ok";
        let mid = wiki.find("Rust").unwrap();
        assert_eq!(
            &wiki[select_word_range(wiki, mid)],
            "https://en.wikipedia.org/wiki/Rust_(lang)"
        );

        let prose = "hello world";
        assert_eq!(&prose[select_word_range(prose, 1)], "hello");
    }
}
