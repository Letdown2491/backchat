//! The composer: a wrapping text input, adapted from gpui 0.2's
//! `examples/input.rs` (Apache-2.0, zed-industries). Long text wraps and the
//! field grows to [`MAX_VISIBLE_LINES`], then scrolls to follow the cursor.
//! Enter submits via the `Submit` action; newlines (pasted or typed through
//! an input method) become spaces, since mesh messages are single-line.

use gpui::{
    actions, div, fill, hsla, prelude::*, relative, px, rgb, rgba, App, AvailableSpace, Bounds,
    ClipboardItem, ContentMask, Context, CursorStyle, Element, ElementId, ElementInputHandler,
    Entity, EntityInputHandler, FocusHandle, Focusable, GlobalElementId, InspectorElementId,
    KeyBinding, LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PaintQuad,
    Pixels, point, Point, SharedString, size, Style, TextAlign, TextRun, UTF16Selection,
    UnderlineStyle, Window, WrappedLine,
};
use std::ops::Range;
use unicode_segmentation::*;

actions!(chat_input, [Submit]);

pub fn key_bindings() -> Vec<KeyBinding> {
    vec![
        KeyBinding::new("backspace", Backspace, None),
        KeyBinding::new("delete", Delete, None),
        KeyBinding::new("ctrl-backspace", DeleteWordLeft, None),
        KeyBinding::new("ctrl-delete", DeleteWordRight, None),
        KeyBinding::new("left", Left, None),
        KeyBinding::new("right", Right, None),
        KeyBinding::new("up", Up, None),
        KeyBinding::new("down", Down, None),
        KeyBinding::new("ctrl-left", WordLeft, None),
        KeyBinding::new("ctrl-right", WordRight, None),
        KeyBinding::new("shift-left", SelectLeft, None),
        KeyBinding::new("shift-right", SelectRight, None),
        KeyBinding::new("shift-up", SelectUp, None),
        KeyBinding::new("shift-down", SelectDown, None),
        KeyBinding::new("ctrl-shift-left", SelectWordLeft, None),
        KeyBinding::new("ctrl-shift-right", SelectWordRight, None),
        KeyBinding::new("ctrl-a", SelectAll, None),
        KeyBinding::new("ctrl-v", Paste, None),
        KeyBinding::new("ctrl-c", Copy, None),
        KeyBinding::new("ctrl-x", Cut, None),
        KeyBinding::new("home", Home, None),
        KeyBinding::new("end", End, None),
        KeyBinding::new("shift-home", SelectHome, None),
        KeyBinding::new("shift-end", SelectEnd, None),
        KeyBinding::new("ctrl-home", TextStart, None),
        KeyBinding::new("ctrl-end", TextEnd, None),
        KeyBinding::new("enter", Submit, None),
    ]
}

actions!(
    text_input,
    [
        Backspace, Delete, DeleteWordLeft, DeleteWordRight, Left, Right, Up, Down, WordLeft,
        WordRight, SelectLeft, SelectRight, SelectUp, SelectDown, SelectWordLeft,
        SelectWordRight, SelectAll, Home, End, SelectHome, SelectEnd, TextStart, TextEnd, Paste,
        Cut, Copy,
    ]
);

/// Hard stop on the composer's size, so a huge paste can't hang the text
/// layout. Sendable messages are shorter: the chat view enforces each
/// space's limit (and shows it), so text past that limit can still be
/// pasted and then trimmed.
const MAX_INPUT_BYTES: usize = 16 * 1024;

/// The field grows with its text up to this many lines, then scrolls.
pub const MAX_VISIBLE_LINES: usize = 6;

/// The last painted layout: the wrapped text and where each visual line
/// starts, which everything that maps between offsets and pixels needs.
struct InputLayout {
    line: WrappedLine,
    /// Byte offset each visual line starts at; `starts[0] == 0`.
    starts: Vec<usize>,
    line_height: Pixels,
    /// Where line 0 is painted (scrolling moves it above the bounds).
    origin: Point<Pixels>,
}

impl InputLayout {
    fn new(line: WrappedLine, line_height: Pixels, origin: Point<Pixels>) -> Self {
        let mut starts = vec![0];
        for boundary in line.wrap_boundaries() {
            starts.push(line.runs()[boundary.run_ix].glyphs[boundary.glyph_ix].index);
        }
        Self { line, starts, line_height, origin }
    }

    fn lines(&self) -> usize {
        self.starts.len()
    }

    fn end_of(&self, line: usize) -> usize {
        self.starts.get(line + 1).copied().unwrap_or(self.line.len())
    }

    /// The visual line an offset sits on. An offset at a wrap point belongs
    /// to the line that starts there, so the cursor follows the typing.
    fn line_of(&self, offset: usize) -> usize {
        self.starts.iter().rposition(|start| *start <= offset).unwrap_or(0)
    }

    /// x of `offset` measured from the start of visual line `line`.
    fn x_in_line(&self, offset: usize, line: usize) -> Pixels {
        let unwrapped = &self.line.unwrapped_layout;
        unwrapped.x_for_index(offset) - unwrapped.x_for_index(self.starts[line])
    }

    fn position(&self, offset: usize) -> Point<Pixels> {
        let line = self.line_of(offset);
        self.origin + point(self.x_in_line(offset, line), line as f32 * self.line_height)
    }

    /// The offset closest to `x` on visual line `line`. Past the end of a
    /// wrapped line it stops before the wrap point, which would otherwise
    /// put the cursor at the start of the next line.
    fn index_at(&self, line: usize, x: Pixels) -> usize {
        let unwrapped = &self.line.unwrapped_layout;
        let start = self.starts[line];
        let end = self.end_of(line);
        let offset = unwrapped.closest_index_for_x(x + unwrapped.x_for_index(start));
        if line + 1 < self.lines() && offset >= end {
            return self.line.text[..end]
                .char_indices()
                .next_back()
                .map(|(i, _)| i.max(start))
                .unwrap_or(start);
        }
        offset.clamp(start, end)
    }

    fn index_for_point(&self, position: Point<Pixels>) -> usize {
        let local = position - self.origin;
        let line = if local.y < Pixels::ZERO {
            0
        } else {
            ((local.y / self.line_height) as usize).min(self.lines() - 1)
        };
        self.index_at(line, local.x)
    }
}

pub struct TextInput {
    focus_handle: FocusHandle,
    pub content: SharedString,
    placeholder: SharedString,
    selected_range: Range<usize>,
    selection_reversed: bool,
    marked_range: Option<Range<usize>>,
    last_layout: Option<InputLayout>,
    /// First visual line shown when the text is taller than the field.
    scroll_line: usize,
    is_selecting: bool,
    ever_focused: bool,
    /// Let Up and Down bubble to the parent instead of moving the cursor
    /// (the channel browser uses them to pick a row).
    pub pass_vertical: bool,
    /// Cursor and selection colour (the current space's hue).
    pub accent: u32,
}

impl TextInput {
    pub fn focused(
        content: impl Into<SharedString>,
        placeholder: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) -> Self {
        let content = content.into();
        Self {
            focus_handle: cx.focus_handle(),
            placeholder: placeholder.into(),
            content: content.clone(),
            selected_range: content.len()..content.len(),
            selection_reversed: false,
            marked_range: None,
            last_layout: None,
            scroll_line: 0,
            is_selecting: false,
            ever_focused: false,
            pass_vertical: false,
            accent: 0x6ea8fe,
        }
    }

    fn left(&mut self, _: &Left, _: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.move_to(self.previous_boundary(self.cursor_offset()), cx);
        } else {
            self.move_to(self.selected_range.start, cx)
        }
    }

    fn right(&mut self, _: &Right, _: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.move_to(self.next_boundary(self.selected_range.end), cx);
        } else {
            self.move_to(self.selected_range.end, cx)
        }
    }

    fn select_left(&mut self, _: &SelectLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.previous_boundary(self.cursor_offset()), cx);
    }

    fn select_right(&mut self, _: &SelectRight, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.next_boundary(self.cursor_offset()), cx);
    }

    fn up(&mut self, _: &Up, _: &mut Window, cx: &mut Context<Self>) {
        if self.pass_vertical {
            cx.propagate();
            return;
        }
        let from = if self.selected_range.is_empty() { self.cursor_offset() } else { self.selected_range.start };
        self.move_to(self.vertical(from, -1), cx);
    }

    fn down(&mut self, _: &Down, _: &mut Window, cx: &mut Context<Self>) {
        if self.pass_vertical {
            cx.propagate();
            return;
        }
        let from = if self.selected_range.is_empty() { self.cursor_offset() } else { self.selected_range.end };
        self.move_to(self.vertical(from, 1), cx);
    }

    fn select_up(&mut self, _: &SelectUp, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.vertical(self.cursor_offset(), -1), cx);
    }

    fn select_down(&mut self, _: &SelectDown, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.vertical(self.cursor_offset(), 1), cx);
    }

    fn word_left(&mut self, _: &WordLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.previous_word_start(self.cursor_offset()), cx);
    }

    fn word_right(&mut self, _: &WordRight, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.next_word_end(self.cursor_offset()), cx);
    }

    fn select_word_left(&mut self, _: &SelectWordLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.previous_word_start(self.cursor_offset()), cx);
    }

    fn select_word_right(&mut self, _: &SelectWordRight, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.next_word_end(self.cursor_offset()), cx);
    }

    fn select_all(&mut self, _: &SelectAll, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, cx);
        self.select_to(self.content.len(), cx)
    }

    fn home(&mut self, _: &Home, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.line_start(self.cursor_offset()), cx);
    }

    fn end(&mut self, _: &End, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.line_end(self.cursor_offset()), cx);
    }

    fn select_home(&mut self, _: &SelectHome, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.line_start(self.cursor_offset()), cx);
    }

    fn select_end(&mut self, _: &SelectEnd, _: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.line_end(self.cursor_offset()), cx);
    }

    fn text_start(&mut self, _: &TextStart, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, cx);
    }

    fn text_end(&mut self, _: &TextEnd, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.content.len(), cx);
    }

    fn delete_word_left(&mut self, _: &DeleteWordLeft, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.select_to(self.previous_word_start(self.cursor_offset()), cx)
        }
        self.replace_text_in_range(None, "", window, cx)
    }

    fn delete_word_right(&mut self, _: &DeleteWordRight, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.select_to(self.next_word_end(self.cursor_offset()), cx)
        }
        self.replace_text_in_range(None, "", window, cx)
    }

    /// The layout of the current text, if the last paint shaped it (an
    /// edit since then makes it stale until the next frame).
    fn layout(&self) -> Option<&InputLayout> {
        self.last_layout
            .as_ref()
            .filter(|layout| !self.content.is_empty() && layout.line.text == self.content)
    }

    /// The offset one visual line up (`-1`) or down (`1`) from `from`, at
    /// the same x; past the first or last line, the start or end of text.
    fn vertical(&self, from: usize, direction: isize) -> usize {
        let to_edge = if direction < 0 { 0 } else { self.content.len() };
        let Some(layout) = self.layout() else { return to_edge };
        let line = layout.line_of(from);
        let target = line as isize + direction;
        if target < 0 || target as usize >= layout.lines() {
            return to_edge;
        }
        layout.index_at(target as usize, layout.x_in_line(from, line))
    }

    fn line_start(&self, offset: usize) -> usize {
        self.layout().map_or(0, |layout| layout.starts[layout.line_of(offset)])
    }

    fn line_end(&self, offset: usize) -> usize {
        self.layout().map_or(self.content.len(), |layout| {
            layout.index_at(layout.line_of(offset), Pixels::MAX)
        })
    }

    fn previous_word_start(&self, offset: usize) -> usize {
        self.content[..offset]
            .split_word_bound_indices()
            .rev()
            .find(|(_, word)| !word.trim().is_empty())
            .map_or(0, |(i, _)| i)
    }

    fn next_word_end(&self, offset: usize) -> usize {
        self.content[offset..]
            .split_word_bound_indices()
            .find(|(_, word)| !word.trim().is_empty())
            .map_or(self.content.len(), |(i, word)| offset + i + word.len())
    }

    fn backspace(&mut self, _: &Backspace, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.select_to(self.previous_boundary(self.cursor_offset()), cx)
        }
        self.replace_text_in_range(None, "", window, cx)
    }

    fn delete(&mut self, _: &Delete, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.select_to(self.next_boundary(self.selected_range.end), cx)
        }
        self.replace_text_in_range(None, "", window, cx)
    }

    fn on_mouse_down(&mut self, event: &MouseDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        self.is_selecting = true;
        if event.modifiers.shift {
            self.select_to(self.index_for_mouse_position(event.position), cx);
        } else {
            self.move_to(self.index_for_mouse_position(event.position), cx)
        }
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _window: &mut Window, _: &mut Context<Self>) {
        self.is_selecting = false;
    }

    fn on_mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.is_selecting {
            self.select_to(self.index_for_mouse_position(event.position), cx);
        }
    }

    fn paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            self.replace_text_in_range(None, &text.replace('\n', " "), window, cx);
        }
    }

    fn copy(&mut self, _: &Copy, _window: &mut Window, cx: &mut Context<Self>) {
        if !self.selected_range.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(
                self.content[self.selected_range.clone()].to_string(),
            ));
        }
    }

    fn cut(&mut self, _: &Cut, window: &mut Window, cx: &mut Context<Self>) {
        if !self.selected_range.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(
                self.content[self.selected_range.clone()].to_string(),
            ));
            self.replace_text_in_range(None, "", window, cx)
        }
    }

    fn move_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        self.selected_range = offset..offset;
        cx.notify()
    }

    fn cursor_offset(&self) -> usize {
        if self.selection_reversed {
            self.selected_range.start
        } else {
            self.selected_range.end
        }
    }

    fn index_for_mouse_position(&self, position: Point<Pixels>) -> usize {
        match self.layout() {
            Some(layout) => layout.index_for_point(position),
            None => 0,
        }
    }

    fn select_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        if self.selection_reversed {
            self.selected_range.start = offset
        } else {
            self.selected_range.end = offset
        };
        if self.selected_range.end < self.selected_range.start {
            self.selection_reversed = !self.selection_reversed;
            self.selected_range = self.selected_range.end..self.selected_range.start;
        }
        cx.notify()
    }

    fn offset_from_utf16(&self, offset: usize) -> usize {
        let mut utf8_offset = 0;
        let mut utf16_count = 0;
        for ch in self.content.chars() {
            if utf16_count >= offset {
                break;
            }
            utf16_count += ch.len_utf16();
            utf8_offset += ch.len_utf8();
        }
        utf8_offset
    }

    fn offset_to_utf16(&self, offset: usize) -> usize {
        let mut utf16_offset = 0;
        let mut utf8_count = 0;
        for ch in self.content.chars() {
            if utf8_count >= offset {
                break;
            }
            utf8_count += ch.len_utf8();
            utf16_offset += ch.len_utf16();
        }
        utf16_offset
    }

    fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_to_utf16(range.start)..self.offset_to_utf16(range.end)
    }

    fn range_from_utf16(&self, range_utf16: &Range<usize>) -> Range<usize> {
        self.offset_from_utf16(range_utf16.start)..self.offset_from_utf16(range_utf16.end)
    }

    fn previous_boundary(&self, offset: usize) -> usize {
        self.content
            .grapheme_indices(true)
            .rev()
            .find_map(|(idx, _)| (idx < offset).then_some(idx))
            .unwrap_or(0)
    }

    fn next_boundary(&self, offset: usize) -> usize {
        self.content
            .grapheme_indices(true)
            .find_map(|(idx, _)| (idx > offset).then_some(idx))
            .unwrap_or(self.content.len())
    }

    /// Swap the hint shown when the field is empty (no-op when unchanged,
    /// so calling it every render is free).
    pub fn set_placeholder(&mut self, placeholder: impl Into<SharedString>) {
        let placeholder = placeholder.into();
        if self.placeholder != placeholder {
            self.placeholder = placeholder;
        }
    }

    /// Replace the field's content (cursor to end). Used by suggestions.
    pub fn set_text(&mut self, text: &str) {
        self.content = text.to_string().into();
        self.selected_range = self.content.len()..self.content.len();
        self.marked_range = None;
    }

    pub fn reset(&mut self) {
        self.content = "".into();
        self.selected_range = 0..0;
        self.selection_reversed = false;
        self.marked_range = None;
        self.last_layout = None;
        self.scroll_line = 0;
        self.is_selecting = false;
    }
}

impl EntityInputHandler for TextInput {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let range = self.range_from_utf16(&range_utf16);
        actual_range.replace(self.range_to_utf16(&range));
        Some(self.content[range].to_string())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.range_to_utf16(&self.selected_range),
            reversed: self.selection_reversed,
        })
    }

    fn marked_text_range(&self, _window: &mut Window, _cx: &mut Context<Self>) -> Option<Range<usize>> {
        self.marked_range.as_ref().map(|range| self.range_to_utf16(range))
    }

    fn unmark_text(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {
        self.marked_range = None;
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range_utf16
            .as_ref()
            .map(|range_utf16| self.range_from_utf16(range_utf16))
            .or(self.marked_range.clone())
            .unwrap_or(self.selected_range.clone());

        // Bound the composer: pasting megabytes would hang the text
        // layout and then silently fail the wire's 128 KiB payload
        // ceiling anyway. Edits past the cap are ignored.
        let new_text = &new_text.replace(['\r', '\n'], " ");
        let resulting = self.content.len() - (range.end - range.start) + new_text.len();
        if resulting > MAX_INPUT_BYTES {
            cx.notify();
            return;
        }

        self.content =
            (self.content[0..range.start].to_owned() + new_text + &self.content[range.end..]).into();
        self.selected_range = range.start + new_text.len()..range.start + new_text.len();
        self.marked_range.take();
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
        let range = range_utf16
            .as_ref()
            .map(|range_utf16| self.range_from_utf16(range_utf16))
            .or(self.marked_range.clone())
            .unwrap_or(self.selected_range.clone());

        self.content =
            (self.content[0..range.start].to_owned() + new_text + &self.content[range.end..]).into();
        if !new_text.is_empty() {
            self.marked_range = Some(range.start..range.start + new_text.len());
        } else {
            self.marked_range = None;
        }
        self.selected_range = new_selected_range_utf16
            .as_ref()
            .map(|range_utf16| self.range_from_utf16(range_utf16))
            .map(|new_range| new_range.start + range.start..new_range.end + range.end)
            .unwrap_or_else(|| range.start + new_text.len()..range.start + new_text.len());

        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        _bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let range = self.range_from_utf16(&range_utf16);
        let layout = self.last_layout.as_ref()?;
        let start = layout.position(range.start);
        let end = layout.position(range.end);
        Some(Bounds::from_corners(start, point(end.x.max(start.x), end.y + layout.line_height)))
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        let index = self.last_layout.as_ref()?.index_for_point(point);
        Some(self.offset_to_utf16(index))
    }
}

struct TextElement {
    input: Entity<TextInput>,
}

struct PrepaintState {
    layout: Option<InputLayout>,
    cursor: Option<PaintQuad>,
    selection: Vec<PaintQuad>,
    scroll_line: usize,
}

impl IntoElement for TextElement {
    type Element = Self;

    fn into_element(self) -> Self {
        self
    }
}

impl TextInput {
    /// The text to shape (the placeholder when empty) and its style runs.
    fn display_runs(&self, window: &Window) -> (SharedString, Vec<TextRun>, Pixels) {
        let style = window.text_style();
        let (display_text, text_color) = if self.content.is_empty() {
            (self.placeholder.clone(), hsla(0., 0., 1., 0.3))
        } else {
            (self.content.clone(), style.color)
        };
        let run = TextRun {
            len: display_text.len(),
            font: style.font(),
            color: text_color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let runs = if let Some(marked_range) = self.marked_range.as_ref() {
            vec![
                TextRun { len: marked_range.start, ..run.clone() },
                TextRun {
                    len: marked_range.end - marked_range.start,
                    underline: Some(UnderlineStyle {
                        color: Some(run.color),
                        thickness: px(1.0),
                        wavy: false,
                    }),
                    ..run.clone()
                },
                TextRun { len: display_text.len() - marked_range.end, ..run },
            ]
            .into_iter()
            .filter(|run| run.len > 0)
            .collect()
        } else {
            vec![run]
        };
        let font_size = style.font_size.to_pixels(window.rem_size());
        (display_text, runs, font_size)
    }
}

fn shape(
    window: &Window,
    text: SharedString,
    font_size: Pixels,
    runs: &[TextRun],
    width: Option<Pixels>,
) -> WrappedLine {
    window
        .text_system()
        .shape_text(text, font_size, runs, width, None)
        .ok()
        .and_then(|lines| lines.into_iter().next())
        .unwrap_or_default()
}

impl Element for TextElement {
    type RequestLayoutState = ();
    type PrepaintState = PrepaintState;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let (text, runs, font_size) = self.input.read(cx).display_runs(window);
        let line_height = window.line_height();
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        // Height follows the wrapped line count, which depends on the width
        // the parent gives us: measure at layout time.
        let layout_id = window.request_measured_layout(style, move |known, available, window, _cx| {
            let width = known.width.or(match available.width {
                AvailableSpace::Definite(width) => Some(width),
                _ => None,
            });
            let lines = shape(window, text.clone(), font_size, &runs, width)
                .wrap_boundaries()
                .len()
                + 1;
            size(
                width.unwrap_or(Pixels::ZERO),
                lines.min(MAX_VISIBLE_LINES) as f32 * line_height,
            )
        });
        (layout_id, ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let input = self.input.read(cx);
        let selected_range = input.selected_range.clone();
        let cursor = input.cursor_offset();
        let accent = input.accent;
        let (text, runs, font_size) = input.display_runs(window);
        let line_height = window.line_height();
        let line = shape(window, text, font_size, &runs, Some(bounds.size.width));

        // Keep the cursor's line in view once the text outgrows the field.
        let mut layout = InputLayout::new(line, line_height, bounds.origin);
        let visible = layout.lines().min(MAX_VISIBLE_LINES);
        let cursor_line = layout.line_of(cursor);
        let mut scroll_line = input.scroll_line.min(layout.lines() - visible);
        if cursor_line < scroll_line {
            scroll_line = cursor_line;
        } else if cursor_line >= scroll_line + visible {
            scroll_line = cursor_line + 1 - visible;
        }
        layout.origin = bounds.origin - point(Pixels::ZERO, scroll_line as f32 * line_height);

        let (selection, cursor) = if selected_range.is_empty() {
            // A slim bar just left of the offset, so it never covers the
            // first letter (or the placeholder's).
            let at = layout.position(cursor) - point(px(1.5), Pixels::ZERO);
            (Vec::new(), Some(fill(Bounds::new(at, size(px(1.5), line_height)), rgb(accent))))
        } else {
            let first = layout.line_of(selected_range.start);
            let last = layout.line_of(selected_range.end);
            let quads = (first..=last)
                .filter_map(|line| {
                    let start = selected_range.start.max(layout.starts[line]);
                    let end = selected_range.end.min(layout.end_of(line));
                    (start < end).then(|| {
                        let top = layout.origin.y + line as f32 * line_height;
                        fill(
                            Bounds::from_corners(
                                point(layout.origin.x + layout.x_in_line(start, line), top),
                                point(layout.origin.x + layout.x_in_line(end, line), top + line_height),
                            ),
                            rgba((accent << 8) | 0x48),
                        )
                    })
                })
                .collect();
            (quads, None)
        };
        PrepaintState { layout: Some(layout), cursor, selection, scroll_line }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus_handle = self.input.read(cx).focus_handle.clone();
        window.handle_input(
            &focus_handle,
            ElementInputHandler::new(bounds, self.input.clone()),
            cx,
        );
        let layout = prepaint.layout.take().expect("prepaint runs before paint");
        let focused = focus_handle.is_focused(window);
        // The mask reaches 2px left of the text so the cursor at offset 0
        // (drawn just left of it) is not clipped.
        let mask = Bounds::new(
            bounds.origin - point(px(2.), Pixels::ZERO),
            size(bounds.size.width + px(2.), bounds.size.height),
        );
        window.with_content_mask(Some(ContentMask { bounds: mask }), |window| {
            for selection in prepaint.selection.drain(..) {
                window.paint_quad(selection);
            }
            let _ = layout.line.paint(
                layout.origin,
                layout.line_height,
                TextAlign::Left,
                None,
                window,
                cx,
            );
            if focused && let Some(cursor) = prepaint.cursor.take() {
                window.paint_quad(cursor);
            }
        });

        let scroll_line = prepaint.scroll_line;
        self.input.update(cx, |input, _cx| {
            input.last_layout = Some(layout);
            input.scroll_line = scroll_line;
        });
    }
}

impl Render for TextInput {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Claim focus on first paint so typing works without a click.
        if !self.ever_focused {
            self.ever_focused = true;
            window.focus(&self.focus_handle);
        }
        div()
            .flex()
            .flex_1()
            .key_context("TextInput")
            .track_focus(&self.focus_handle(cx))
            .cursor(CursorStyle::IBeam)
            .on_action(cx.listener(Self::backspace))
            .on_action(cx.listener(Self::delete))
            .on_action(cx.listener(Self::delete_word_left))
            .on_action(cx.listener(Self::delete_word_right))
            .on_action(cx.listener(Self::left))
            .on_action(cx.listener(Self::right))
            .on_action(cx.listener(Self::up))
            .on_action(cx.listener(Self::down))
            .on_action(cx.listener(Self::word_left))
            .on_action(cx.listener(Self::word_right))
            .on_action(cx.listener(Self::select_left))
            .on_action(cx.listener(Self::select_right))
            .on_action(cx.listener(Self::select_up))
            .on_action(cx.listener(Self::select_down))
            .on_action(cx.listener(Self::select_word_left))
            .on_action(cx.listener(Self::select_word_right))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::home))
            .on_action(cx.listener(Self::end))
            .on_action(cx.listener(Self::select_home))
            .on_action(cx.listener(Self::select_end))
            .on_action(cx.listener(Self::text_start))
            .on_action(cx.listener(Self::text_end))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::cut))
            .on_action(cx.listener(Self::copy))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            // One line keeps the old 28 px field; wrapped lines sit closer.
            .py(px(3.))
            .line_height(px(22.))
            .text_size(px(15.))
            .child(TextElement { input: cx.entity() })
    }
}

impl Focusable for TextInput {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}
