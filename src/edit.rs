//! Headless text editing, selection handles, pointer/touch gestures, and IME
//! synchronization built directly on [`crate::Layout`].
//!
//! This module owns no GPU state, no windowing, no focus routing, and no
//! document storage: applications keep their own paint-walk, focus enum, and
//! backing store (`String`, `ropey::Rope`, or CRDT document).

use crate::{Caret, Layout, Motion, Rect, Vec2, WordBoundaries};
use std::borrow::Cow;
use std::ops::Range;
use unicode_segmentation::UnicodeSegmentation;

// ---------------------------------------------------------------------------
// TextStore & WordBoundaries
// ---------------------------------------------------------------------------

/// UTF-8 document storage seam.
///
/// Only three methods are required (`len_bytes`, `slice`, `replace`). Stores
/// with O(log n) line or UTF-16 indexing (such as `ropey::Rope`) can override
/// `surrounding_range`, `utf16_to_byte`, and `byte_to_utf16`.
pub trait TextStore {
    fn len_bytes(&self) -> usize;
    fn slice(&self, range: Range<usize>) -> Cow<'_, str>;
    fn replace(&mut self, range: Range<usize>, insert: &str);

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

fn floor_char_boundary(s: &str, byte: usize) -> usize {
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

    fn replace(&mut self, range: Range<usize>, insert: &str) {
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
    } else if grapheme
        .chars()
        .any(|c| c.is_alphanumeric() || c == '_')
    {
        1
    } else {
        2
    }
}

impl<S: TextStore + ?Sized> WordBoundaries for StoreWords<'_, S> {
    fn prev_word(&self, byte: usize) -> Option<usize> {
        let byte = byte.min(self.0.len_bytes());
        let window = self.0.surrounding_range(byte);
        let start = window.start.min(byte);
        let text = self.0.slice(start..byte);
        let mut result = byte;
        let mut kind = 0;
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
        let window = self.0.surrounding_range(byte);
        let end = window.end.clamp(byte, len);
        let text = self.0.slice(byte..end);
        let mut result = byte;
        let mut kind = 0;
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

/// Computes visual geometry for start and end selection teardrops in pixel
/// space from the two caret rectangles. Handles whose carets fall outside
/// `clip` are omitted (`None`).
pub fn handles(
    start_caret_px: Rect,
    end_caret_px: Rect,
    clip: Rect,
    radius: f32,
    stem_width: f32,
) -> [Option<HandleVisual>; 2] {
    let build = |handle: Handle, caret: Rect| -> Option<HandleVisual> {
        let clip_right = clip.x + clip.width;
        let clip_bottom = clip.y + clip.height;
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

/// Hit-tests `point` against the selection handles returned by [`handles`].
/// Returns the hit [`Handle`] and the finger-to-caret-center offset so
/// dragging does not jump when grabbed below the baseline.
pub fn grab_handle(
    point: Vec2,
    visuals: &[Option<HandleVisual>; 2],
    hit_radius: f32,
) -> Option<(Handle, Vec2)> {
    let mut best: Option<(f32, Handle, Vec2)> = None;
    let max_d2 = hit_radius * hit_radius;
    for visual in visuals.iter().flatten() {
        let dx = point.x - visual.center.x;
        let dy = point.y - visual.center.y;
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
    Release { was_scroll: bool },
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum GestureMode {
    Idle,
    MouseSelect,
    TouchPending {
        start: Vec2,
        last: Vec2,
        started_ms: u64,
    },
    TouchScroll {
        last: Vec2,
    },
    TouchSelect {
        offset: Vec2,
    },
    HandleDrag {
        handle: Handle,
        offset: Vec2,
    },
}

/// Window-level pointer and touch gesture disambiguator.
///
/// Uses caller-supplied `now_ms: u64` instead of `std::time::Instant` so it
/// runs identically on desktop, Android, wasm32, and deterministic unit tests.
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
            GestureMode::MouseSelect | GestureMode::TouchSelect { .. } | GestureMode::HandleDrag { .. }
        )
    }

    pub fn dragging_handle(&self) -> Option<Handle> {
        match self.mode {
            GestureMode::HandleDrag { handle, .. } => Some(handle),
            _ => None,
        }
    }

    /// Next timestamp (in `now_ms` units) when [`Self::tick`] can transition
    /// a held touch into [`GestureEvent::LongPress`].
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
            let dx = pos.x - prev.x;
            let dy = pos.y - prev.y;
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
            GestureMode::TouchPending {
                start,
                last,
                started_ms,
            } => {
                let slop = self.config.touch_slop * scale.max(0.5);
                let dx = pos.x - start.x;
                let dy = pos.y - start.y;
                if dx * dx + dy * dy >= slop * slop {
                    self.mode = GestureMode::TouchScroll { last: pos };
                    GestureEvent::Scroll(Vec2::new(last.x - pos.x, last.y - pos.y))
                } else if now_ms.saturating_sub(started_ms) >= self.config.hold_ms {
                    self.mode = GestureMode::TouchSelect {
                        offset: Vec2::new(0.0, 0.0),
                    };
                    GestureEvent::LongPress(pos)
                } else {
                    self.mode = GestureMode::TouchPending {
                        start,
                        last: pos,
                        started_ms,
                    };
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
        if let GestureMode::TouchPending {
            start, started_ms, ..
        } = self.mode
            && now_ms.saturating_sub(started_ms) >= self.config.hold_ms
        {
            self.mode = GestureMode::TouchSelect {
                offset: Vec2::new(0.0, 0.0),
            };
            return GestureEvent::LongPress(start);
        }
        GestureEvent::None
    }

    pub fn up(&mut self, pos: Vec2, now_ms: u64, scale: f32) -> GestureEvent {
        let prev = std::mem::replace(&mut self.mode, GestureMode::Idle);
        match prev {
            GestureMode::Idle => GestureEvent::None,
            GestureMode::TouchPending { .. } => {
                let clicks = self.record_tap(pos, now_ms, scale);
                GestureEvent::Tap { pos, clicks }
            }
            GestureMode::TouchScroll { .. } => GestureEvent::Release { was_scroll: true },
            GestureMode::MouseSelect
            | GestureMode::TouchSelect { .. }
            | GestureMode::HandleDrag { .. } => GestureEvent::Release { was_scroll: false },
        }
    }
}

// ---------------------------------------------------------------------------
// EditState (caret, selection, IME)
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
            caret: Caret {
                byte_index: 0,
                line_index: 0,
            },
            anchor: None,
            goal: None,
            composing: None,
            ime_rev: 0,
        }
    }

    /// Monotonic counter incremented only on programmatic / non-IME changes.
    /// Platform IME bridges push state to Android `InputConnection` or Web
    /// `<textarea>` / `EditContext` only when this revision changes.
    pub fn ime_rev(&self) -> u64 {
        self.ime_rev
    }

    pub fn bump_ime_rev(&mut self) {
        self.ime_rev = self.ime_rev.wrapping_add(1);
    }

    pub fn selection(&self) -> Option<Range<usize>> {
        let anchor = self.anchor?;
        let start = anchor.min(self.caret.byte_index);
        let end = anchor.max(self.caret.byte_index);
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

    pub fn select_word<S: TextStore + ?Sized>(
        &mut self,
        store: &S,
        layout: &Layout,
        byte: usize,
    ) {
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
            None => Caret {
                byte_index: len,
                line_index: 0,
            },
        };
        self.goal = None;
        self.composing = None;
        self.bump_ime_rev();
    }

    /// Applies a selection handle drag and returns the (possibly swapped) active
    /// handle so the caller can update [`TextGesture::update_handle`].
    pub fn apply_handle_drag(
        &mut self,
        layout: &Layout,
        handle: Handle,
        at_em: Vec2,
    ) -> Handle {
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

    pub fn replace_range<S: TextStore + ?Sized>(
        &mut self,
        store: &mut S,
        range: Range<usize>,
        insert: &str,
    ) -> Range<usize> {
        let len = store.len_bytes();
        let start = range.start.min(len);
        let end = range.end.clamp(start, len);
        store.replace(start..end, insert);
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

    /// Rebases caret, anchor, and composing range after a remote/CRDT edit.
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
            let s = rebase(c.start);
            let e = rebase(c.end);
            (s < e).then_some(s..e)
        });
        self.goal = None;
        self.bump_ime_rev();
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
        store.replace(start..end, text);
        if text.is_empty() {
            self.composing = None;
            self.caret.byte_index = start;
            self.anchor = None;
        } else {
            self.composing = Some(start..start + text.len());
            match cursor {
                Some((a, b)) => {
                    let ca = start + a.min(text.len());
                    let cb = start + b.min(text.len());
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
        store.replace(start..end, text);
        self.caret.byte_index = start + text.len();
        self.anchor = None;
        self.composing = None;
        self.goal = None;
    }

    pub fn read_utf16_state<S: TextStore + ?Sized>(&self, store: &S) -> Utf16State {
        let focus = store.byte_to_utf16(self.caret.byte_index);
        let anchor = self
            .anchor
            .map(|a| store.byte_to_utf16(a))
            .unwrap_or(focus);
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

    /// Applies a range edit expressed in UTF-16 code units (Android
    /// `InputConnection` and Chromium `EditContext`). Does not bump `ime_rev`.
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
            if !text.is_empty() || start != end {
                if store.slice(start..end).as_ref() != text {
                    store.replace(start..end, text);
                    changed = true;
                }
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
                let a = store.utf16_to_byte(a_u16);
                let b = store.utf16_to_byte(b_u16);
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

    /// Idempotently synchronizes a Web `<textarea>` mirror into `store` by
    /// splicing only the minimal changed prefix/suffix slice. Does not bump
    /// `ime_rev`.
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
                let (old_range, new_range) = minimal_diff(current.as_ref(), value);
                Some((old_range, new_range))
            }
        };
        let mut mutated = false;
        if let Some((old_range, new_range)) = changed {
            store.replace(old_range, &value[new_range]);
            mutated = true;
        }
        let a = store.utf16_to_byte(sel_start_u16);
        let b = store.utf16_to_byte(sel_end_u16);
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

fn minimal_diff(old: &str, new: &str) -> (Range<usize>, Range<usize>) {
    let mut prefix = 0;
    for (a, b) in old.chars().zip(new.chars()) {
        if a != b {
            break;
        }
        prefix += a.len_utf8();
    }
    let mut old_end = old.len();
    let mut new_end = new.len();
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

fn prev_grapheme<S: TextStore + ?Sized>(store: &S, byte: usize) -> usize {
    let window = store.surrounding_range(byte);
    let start = window.start.min(byte);
    let text = store.slice(start..byte);
    text.grapheme_indices(true)
        .next_back()
        .map(|(i, _)| start + i)
        .unwrap_or(start)
}

fn next_grapheme<S: TextStore + ?Sized>(store: &S, byte: usize) -> usize {
    let len = store.len_bytes();
    let window = store.surrounding_range(byte);
    let end = window.end.clamp(byte, len);
    let text = store.slice(byte..end);
    text.grapheme_indices(true)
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

    pub fn clear(&mut self) {
        self.undo.clear();
        self.redo.clear();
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
        let before_caret = state.caret.byte_index;
        let before_anchor = state.anchor;
        let out = state.replace_range(store, start..end, insert);
        self.redo.clear();

        // Coalesce contiguous single-grapheme non-whitespace typing into one word step.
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

        self.undo.push(UndoEntry {
            start,
            removed,
            inserted: insert.to_string(),
            before_caret,
            before_anchor,
            after_caret: state.caret.byte_index,
            after_anchor: state.anchor,
        });
        if self.undo.len() > self.limit {
            self.undo.remove(0);
        }
        out
    }

    pub fn undo<S: TextStore + ?Sized>(&mut self, store: &mut S, state: &mut EditState) -> bool {
        let Some(entry) = self.undo.pop() else {
            return false;
        };
        let end = (entry.start + entry.inserted.len()).min(store.len_bytes());
        store.replace(entry.start..end, &entry.removed);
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
        store.replace(entry.start..end, &entry.inserted);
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
// Field (concrete String input box, no focus or gesture ownership)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct Field {
    pub text: String,
    pub state: EditState,
    pub undo: UndoStack,
    pub scroll: Vec2,
    pub multiline: bool,
}

impl Field {
    pub fn single(value: impl Into<String>) -> Self {
        let mut text = value.into();
        text.retain(|c| c != '\n' && c != '\r');
        let len = text.len();
        let mut state = EditState::new();
        state.caret.byte_index = len;
        Self {
            text,
            state,
            undo: UndoStack::default(),
            scroll: Vec2::default(),
            multiline: false,
        }
    }

    pub fn multi(value: impl Into<String>) -> Self {
        let text = value.into();
        let len = text.len();
        let mut state = EditState::new();
        state.caret.byte_index = len;
        Self {
            text,
            state,
            undo: UndoStack::default(),
            scroll: Vec2::default(),
            multiline: true,
        }
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.state.caret = Caret {
            byte_index: 0,
            line_index: 0,
        };
        self.state.anchor = None;
        self.state.goal = None;
        self.state.composing = None;
        self.state.bump_ime_rev();
        self.undo.clear();
        self.scroll = Vec2::default();
    }

    pub fn set_text(&mut self, value: impl Into<String>) {
        let mut text = value.into();
        if !self.multiline {
            text.retain(|c| c != '\n' && c != '\r');
        }
        let len = text.len();
        self.text = text;
        self.state.caret = Caret {
            byte_index: len,
            line_index: 0,
        };
        self.state.anchor = None;
        self.state.goal = None;
        self.state.composing = None;
        self.state.bump_ime_rev();
        self.undo.clear();
        self.scroll = Vec2::default();
    }

    pub fn selected_text(&self) -> &str {
        match self.state.selection() {
            Some(r) => {
                let s = floor_char_boundary(&self.text, r.start);
                let e = floor_char_boundary(&self.text, r.end).max(s);
                &self.text[s..e]
            }
            None => "",
        }
    }

    pub fn insert(&mut self, value: &str) {
        let clean: Cow<'_, str> = if self.multiline {
            Cow::Borrowed(value)
        } else {
            Cow::Owned(value.replace(['\r', '\n'], " "))
        };
        let range = self.state.edit_range();
        self.undo
            .record_replace(&mut self.text, &mut self.state, range, &clean);
    }

    pub fn backspace(&mut self, layout: Option<&Layout>, by_word: bool) -> bool {
        let range = if let Some(sel) = self.state.selection() {
            sel
        } else {
            let pos = self.state.caret.byte_index.min(self.text.len());
            if pos == 0 {
                return false;
            }
            let start = if by_word {
                StoreWords(&self.text).prev_word(pos).unwrap_or(0)
            } else if let Some(l) = layout {
                l.prev_caret_stop(pos).unwrap_or(0)
            } else {
                prev_grapheme(&self.text, pos)
            };
            start..pos
        };
        self.undo
            .record_replace(&mut self.text, &mut self.state, range, "");
        true
    }

    pub fn delete(&mut self, layout: Option<&Layout>, by_word: bool) -> bool {
        let len = self.text.len();
        let range = if let Some(sel) = self.state.selection() {
            sel
        } else {
            let pos = self.state.caret.byte_index.min(len);
            if pos >= len {
                return false;
            }
            let end = if by_word {
                StoreWords(&self.text).next_word(pos).unwrap_or(len)
            } else if let Some(l) = layout {
                l.next_caret_stop(pos).unwrap_or(len)
            } else {
                next_grapheme(&self.text, pos)
            };
            pos..end
        };
        self.undo
            .record_replace(&mut self.text, &mut self.state, range, "");
        true
    }

    pub fn cut(&mut self) -> Option<String> {
        let range = self.state.selection()?;
        let out = self.text.slice(range.clone()).into_owned();
        self.undo
            .record_replace(&mut self.text, &mut self.state, range, "");
        Some(out)
    }

    pub fn undo(&mut self) -> bool {
        self.undo.undo(&mut self.text, &mut self.state)
    }

    pub fn redo(&mut self) -> bool {
        self.undo.redo(&mut self.text, &mut self.state)
    }

    pub fn scroll_caret_into_view(&mut self, layout: &Layout, font_px: f32, viewport: Vec2) {
        let caret = layout.clamp_caret(self.state.caret);
        let rect = layout.caret_rect(caret);
        let cx = rect.x_em * font_px;
        let cy = rect.y_em * font_px;
        let ch = rect.height_em * font_px;

        if self.multiline {
            let max_y = (layout.height_em() * font_px - viewport.y).max(0.0);
            if cy < self.scroll.y {
                self.scroll.y = cy;
            } else if cy + ch > self.scroll.y + viewport.y {
                self.scroll.y = cy + ch - viewport.y;
            }
            self.scroll.y = self.scroll.y.clamp(0.0, max_y);
            self.scroll.x = 0.0;
        } else {
            let max_x = (layout.width_em() * font_px - viewport.x + 8.0).max(0.0);
            if cx < self.scroll.x {
                self.scroll.x = (cx - 12.0).max(0.0);
            } else if cx > self.scroll.x + viewport.x - 4.0 {
                self.scroll.x = cx - viewport.x + 12.0;
            }
            self.scroll.x = self.scroll.x.clamp(0.0, max_x);
            self.scroll.y = 0.0;
        }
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
            for (rel, g) in line.grapheme_indices(true) {
                carets.push(CaretStop {
                    byte_index: start + rel,
                    x_em: x,
                });
                x += 1.0;
                let _ = g;
            }
            let end = start + line.len();
            carets.push(CaretStop {
                byte_index: end,
                x_em: x,
            });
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
        // Middle of surrogate pair snaps safely to next UTF-8 char boundary.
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
    fn ime_utf16_and_web_mirror_do_not_bump_rev() {
        let mut text = String::from("hi ");
        let mut state = EditState::new();
        state.caret.byte_index = 3;
        let rev0 = state.ime_rev();

        assert!(state.apply_utf16_edit(&mut text, Some((3..3, "😀")), Some(3..5), Some((5, 5))));
        assert_eq!(text, "hi 😀");
        assert_eq!(state.composing, Some(3..7));
        assert_eq!(state.ime_rev(), rev0);
        assert_eq!(state.read_utf16(&text, 3..4), (3..5, "😀".to_string()));

        // Web mirror idempotent sync splices minimal diff and preserves ime_rev.
        assert!(state.sync_web_mirror(&mut text, "hi 😀!", 6, 6, None));
        assert_eq!(text, "hi 😀!");
        assert_eq!(state.ime_rev(), rev0);
        assert!(!state.sync_web_mirror(&mut text, "hi 😀!", 6, 6, None));

        // External CRDT splice rebases caret and bumps ime_rev.
        state.on_external_splice(0..2, 5);
        assert_eq!(state.caret.byte_index, 11);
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
        // Single, double, triple tap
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

        // Long press via tick deadline
        g.down(Vec2::new(20.0, 20.0), 1000, 1.0, true, None);
        assert_eq!(g.next_deadline_ms(), Some(1450));
        assert_eq!(g.tick(1449), GestureEvent::None);
        assert_eq!(g.tick(1450), GestureEvent::LongPress(Vec2::new(20.0, 20.0)));
        assert_eq!(g.up(Vec2::new(20.0, 20.0), 1500, 1.0), GestureEvent::Release { was_scroll: false });

        // Scroll past slop
        g.down(Vec2::new(20.0, 20.0), 2000, 1.0, true, None);
        assert_eq!(
            g.move_to(Vec2::new(20.0, 40.0), 2020, 1.0),
            GestureEvent::Scroll(Vec2::new(0.0, -20.0))
        );
        assert_eq!(g.up(Vec2::new(20.0, 40.0), 2050, 1.0), GestureEvent::Release { was_scroll: true });

        // Handle grab claims drag immediately with finger offset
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
    }

    #[test]
    fn field_undo_coalesces_word_typing() {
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
    }

    #[test]
    fn hit_test_strict_rejects_gutter() {
        let layout = fake_layout(&["hello"]);
        assert!(layout.hit_test_strict(Vec2::new(2.0, 0.5), 0.5, 0.25).is_some());
        assert!(layout.hit_test_strict(Vec2::new(12.0, 0.5), 0.5, 0.25).is_none());
        assert!(layout.hit_test_strict(Vec2::new(2.0, 5.0), 0.5, 0.25).is_none());
    }
}
