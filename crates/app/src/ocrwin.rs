//! OCR result window: shows the recognised text, copies it, and stays out of the way while the engine works.

use crate::gfx::{Context, SoftWindow};
use crate::ui::{theme, Canvas};
use pinshot_core::i18n::tr;
use pinshot_core::text::Fonts;
use pinshot_core::{Point, Rect, Rgba};
use std::ops::Range;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tiny_skia::Pixmap;
use winit::event_loop::ActiveEventLoop;
use winit::window::{Window, WindowLevel};

pub enum State {
    Working,
    Done(String),
    Failed(String),
}

pub struct OcrWin {
    pub id: u64,
    pub sw: SoftWindow,
    pub state: State,
    pub status: String,
    pub scroll: f32,
    pub hover: Option<Btn>,
    /// Last pointer position, in UI units.
    pointer: Point,
    /// The selection runs from `anchor` to `head` (byte offsets into the shown text).
    anchor: usize,
    head: usize,
    pub dragging: bool,
    /// Time, position and count of the latest clicks.
    clicks: Option<(Instant, Point, u8)>,
    sf: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Btn {
    Copy,
    Close,
}

const W: f32 = 520.0;
const H: f32 = 360.0;
const LINE_H: f32 = 20.0;
const FONT: f32 = 14.0;
const DOUBLE_CLICK: Duration = Duration::from_millis(400);

/// Visual lines of `text` as byte ranges into it, so that a selection copies the original text: a wrapped line does not
/// gain a line break.
pub fn wrap_spans(text: &str, max_w: f32, measure: impl Fn(&str) -> f32) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    for raw in text.lines() {
        // `lines` yields slices of `text`
        let base = raw.as_ptr() as usize - text.as_ptr() as usize;
        if raw.trim().is_empty() {
            out.push(base..base);
            continue;
        }
        let (mut start, mut end, mut pos) = (0, 0, 0);
        for word in raw.split(' ') {
            let word_end = pos + word.len();
            if end == start {
                (start, end) = (pos, word_end);
            } else if measure(&raw[start..word_end]) <= max_w {
                end = word_end;
            } else {
                out.push(base + start..base + end);
                (start, end) = (pos, word_end);
            }
            pos = word_end + 1;
        }
        out.push(base + start..base + end);
    }
    out
}

/// Byte offset in `line` of the character boundary nearest to `x`.
fn offset_at_x(line: &str, x: f32, advance: impl Fn(char) -> f32) -> usize {
    let mut left = 0.0;
    for (i, c) in line.char_indices() {
        let w = advance(c);
        if x < left + w / 2.0 {
            return i;
        }
        left += w;
    }
    line.len()
}

/// The word (or the run of punctuation) around byte offset `at`.
fn word_at(text: &str, at: usize) -> Range<usize> {
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    let Some(c) = text[at..]
        .chars()
        .next()
        .filter(|c| !c.is_whitespace())
        .or_else(|| text[..at].chars().next_back())
        .filter(|c| !c.is_whitespace())
    else {
        return at..at;
    };
    let word = is_word(c);
    let same = |c: char| !c.is_whitespace() && is_word(c) == word;
    let start = text[..at]
        .char_indices()
        .rev()
        .take_while(|(_, c)| same(*c))
        .last()
        .map_or(at, |(i, _)| i);
    let end = text[at..]
        .char_indices()
        .find(|(_, c)| !same(*c))
        .map_or(text.len(), |(i, _)| at + i);
    start..end
}

/// Selection movement from the keyboard.
#[derive(Clone, Copy, Debug)]
pub enum Move {
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
}

/// The visual line that holds byte offset `at`.
fn row_of(lines: &[Range<usize>], at: usize) -> usize {
    lines.iter().rposition(|l| l.start <= at).unwrap_or(0)
}

/// Where the moving end of the selection goes from `head`.
fn moved(
    body: &str,
    lines: &[Range<usize>],
    head: usize,
    m: Move,
    advance: impl Fn(char) -> f32 + Copy,
) -> usize {
    let row = row_of(lines, head);
    let Some(line) = lines.get(row) else {
        return head;
    };
    let before = body.get(line.start..head.min(line.end)).unwrap_or("");
    let x: f32 = before.chars().map(advance).sum();
    let on_line = |l: &Range<usize>| l.start + offset_at_x(&body[l.clone()], x, advance);
    match m {
        Move::Left => body[..head]
            .chars()
            .next_back()
            .map_or(0, |c| head - c.len_utf8()),
        Move::Right => body[head..]
            .chars()
            .next()
            .map_or(body.len(), |c| head + c.len_utf8()),
        Move::Up if row == 0 => 0,
        Move::Up => on_line(&lines[row - 1]),
        Move::Down => lines.get(row + 1).map_or(body.len(), on_line),
        Move::Home => line.start,
        Move::End => line.end,
    }
}

/// `(anchor, head)` after the `count`th click at byte offset `at`; `extend` is a Shift + click.
fn clicked(body: &str, at: usize, count: u8, anchor: usize, extend: bool) -> (usize, usize) {
    match count {
        2 => {
            let w = word_at(body, at);
            (w.start, w.end)
        }
        3 => (
            body[..at].rfind('\n').map_or(0, |i| i + 1),
            body[at..].find('\n').map_or(body.len(), |i| at + i),
        ),
        _ => (if extend { anchor } else { at }, at),
    }
}

/// The part of `line` to highlight for the selection `from..to`, and whether its line break is selected too.
fn highlight(line: &Range<usize>, from: usize, to: usize) -> Option<(Range<usize>, bool)> {
    let (a, b) = (from.max(line.start), to.min(line.end));
    let line_break = to > line.end;
    (a < b || (a == b && line_break)).then_some((a..b, line_break))
}

impl OcrWin {
    pub fn create(
        el: &ActiveEventLoop,
        ctx: &Context,
        id: u64,
        at: Point,
        sf: f32,
    ) -> Result<OcrWin, String> {
        let attrs = Window::default_attributes()
            .with_title("PinShot – OCR")
            .with_resizable(crate::gfx::DIALOG_RESIZABLE)
            .with_inner_size(crate::units::size_px(W * sf, H * sf, sf))
            .with_position(crate::units::win_pos(at.x, at.y))
            .with_window_level(WindowLevel::AlwaysOnTop);
        let window = Arc::new(el.create_window(attrs).map_err(|e| e.to_string())?);
        let sf = window.scale_factor() as f32;
        let sw = SoftWindow::new(ctx, window)?;
        let mut w = OcrWin {
            id,
            sw,
            state: State::Working,
            status: tr("Metin tanınıyor…").to_string(),
            scroll: 0.0,
            hover: None,
            pointer: Point::default(),
            anchor: 0,
            head: 0,
            dragging: false,
            clicks: None,
            sf,
        };
        w.draw();
        Ok(w)
    }

    fn rects() -> (Rect, Rect, Rect) {
        let text = Rect::new(12.0, 12.0, W - 24.0, H - 64.0);
        let copy = Rect::new(W - 12.0 - 88.0 - 8.0 - 88.0, H - 44.0, 88.0, 32.0);
        let close = Rect::new(W - 12.0 - 88.0, H - 44.0, 88.0, 32.0);
        (text, copy, close)
    }

    pub fn button_at(&self, p: Point) -> Option<Btn> {
        let (_, copy, close) = Self::rects();
        let ui = Point::new(p.x / self.sf, p.y / self.sf);
        if copy.contains(ui) && matches!(self.state, State::Done(_)) {
            Some(Btn::Copy)
        } else if close.contains(ui) {
            Some(Btn::Close)
        } else {
            None
        }
    }

    pub fn text(&self) -> Option<&str> {
        match &self.state {
            State::Done(t) => Some(t),
            _ => None,
        }
    }

    fn body(&self) -> &str {
        match &self.state {
            State::Done(t) | State::Failed(t) => t,
            State::Working => "",
        }
    }

    fn lines(&self) -> Vec<Range<usize>> {
        let (text, _, _) = Self::rects();
        let fonts = Fonts::embedded();
        wrap_spans(self.body(), text.w - 20.0, |s| {
            fonts.line_width(s, FONT, false)
        })
    }

    fn max_scroll(&self) -> f32 {
        let (text, _, _) = Self::rects();
        (self.lines().len() as f32 * LINE_H - (text.h - 16.0)).max(0.0)
    }

    pub fn scroll_by(&mut self, delta: f32) {
        self.scroll = (self.scroll - delta).clamp(0.0, self.max_scroll());
    }

    /// Remember where the pointer is (`p` in window pixels).
    pub fn set_pointer(&mut self, p: Point) {
        self.pointer = Point::new(p.x / self.sf, p.y / self.sf);
    }

    /// Whether the pointer is over a text field that has text.
    pub fn over_text(&self) -> bool {
        Self::rects().0.contains(self.pointer) && !self.body().is_empty()
    }

    fn offset_at(&self, p: Point) -> usize {
        let (text, _, _) = Self::rects();
        let row = ((p.y - text.y - 8.0 + self.scroll) / LINE_H).floor();
        if row < 0.0 {
            return 0;
        }
        let body = self.body();
        let Some(line) = self.lines().get(row as usize).cloned() else {
            return body.len();
        };
        let fonts = Fonts::embedded();
        line.start
            + offset_at_x(&body[line], p.x - text.x - 10.0, |c| {
                fonts.advance(c, FONT, false)
            })
    }

    /// Left button down on the text: places the selection, a double click takes a word and a triple click a line.
    pub fn press(&mut self, extend: bool) {
        let now = Instant::now();
        let p = self.pointer;
        let count = match self.clicks {
            Some((t, at, n))
                if now - t < DOUBLE_CLICK
                    && (at.x - p.x).abs() < 4.0
                    && (at.y - p.y).abs() < 4.0 =>
            {
                n % 3 + 1
            }
            _ => 1,
        };
        self.clicks = Some((now, p, count));
        let at = self.offset_at(p);
        (self.anchor, self.head) = clicked(self.body(), at, count, self.anchor, extend);
        self.dragging = count == 1;
    }

    /// Pointer moved with the button held; scrolls when it is above or below the field.
    pub fn drag(&mut self) {
        let (text, _, _) = Self::rects();
        if self.pointer.y < text.y {
            self.scroll_by(LINE_H);
        } else if self.pointer.y > text.bottom() {
            self.scroll_by(-LINE_H);
        }
        self.head = self.offset_at(self.pointer);
    }

    pub fn select_all(&mut self) {
        (self.anchor, self.head) = (0, self.body().len());
    }

    /// Extend the selection with the keyboard.
    pub fn extend(&mut self, m: Move) {
        let lines = self.lines();
        let fonts = Fonts::embedded();
        self.head = moved(self.body(), &lines, self.head, m, |c| {
            fonts.advance(c, FONT, false)
        });
        // keep the moving end in view
        let (text, _, _) = Self::rects();
        let top = row_of(&lines, self.head) as f32 * LINE_H;
        let scroll = self.scroll.min(top).max(top + LINE_H - (text.h - 16.0));
        self.scroll = scroll.clamp(0.0, self.max_scroll());
    }

    pub fn selected(&self) -> Option<&str> {
        let (a, b) = (self.anchor.min(self.head), self.anchor.max(self.head));
        self.body().get(a..b).filter(|s| !s.is_empty())
    }

    pub fn draw(&mut self) {
        self.sw.ensure_ui_size(W, H, self.sf);
        self.sw.sync_size();
        let (pw, ph) = self.sw.size();
        let mut pm = Pixmap::new(pw, ph).expect("size");
        pm.fill(tiny_skia::Color::from_rgba8(0x2b, 0x2b, 0x2f, 255));
        let (text, copy, close) = Self::rects();
        {
            let mut cv = Canvas::new(&mut pm, self.sf);
            cv.fill_rrect(text, 6.0, theme::FIELD_BG);
            let lines = self.lines();
            let body = self.body();
            let fonts = Fonts::embedded();
            let (from, to) = (self.anchor.min(self.head), self.anchor.max(self.head));
            if matches!(self.state, State::Working) {
                cv.text_centered(text, tr("Metin tanınıyor…"), 14.0, theme::TEXT_DIM, false);
            }
            // clip by only drawing visible lines
            for (i, l) in lines.iter().enumerate() {
                let y = text.y + 8.0 + i as f32 * LINE_H - self.scroll;
                if y + LINE_H < text.y || y > text.bottom() - 4.0 {
                    continue;
                }
                let ink = if matches!(self.state, State::Failed(_)) {
                    theme::DANGER
                } else {
                    Rgba::WHITE
                };
                let (top, bottom) = (y.max(text.y), (y + LINE_H).min(text.bottom()));
                let marked = highlight(l, from, to).filter(|_| from < to && bottom > top);
                if let Some((part, line_break)) = marked {
                    let x = fonts.line_width(&body[l.start..part.start], FONT, false);
                    let mut w = fonts.line_width(&body[part], FONT, false);
                    if line_break {
                        w += 4.0; // shows that the line break is selected too
                    }
                    cv.fill_rrect(
                        Rect::new(text.x + 10.0 + x, top, w, bottom - top),
                        0.0,
                        theme::ACCENT,
                    );
                }
                cv.text(text.x + 10.0, y, &body[l.clone()], FONT, ink, false);
            }
            cv.text(12.0, H - 36.0, &self.status, 12.0, theme::TEXT, false);
            for (b, r, label, accent) in [
                (Btn::Copy, copy, tr("Kopyala"), true),
                (Btn::Close, close, tr("Kapat"), false),
            ] {
                if b == Btn::Copy && !matches!(self.state, State::Done(_)) {
                    cv.fill_rrect(r, 6.0, Rgba::new(255, 255, 255, 20));
                    cv.text_centered(r, label, 13.0, theme::TEXT_DIM, false);
                    continue;
                }
                let bg = if self.hover == Some(b) {
                    theme::BTN_HOVER
                } else {
                    Rgba::rgb(0x3a, 0x3a, 0x40)
                };
                cv.fill_rrect(
                    r,
                    6.0,
                    if accent && self.hover != Some(b) {
                        theme::ACCENT
                    } else {
                        bg
                    },
                );
                cv.text_centered(r, label, 13.0, Rgba::WHITE, false);
            }
        }
        if let Err(e) = self.sw.present(&pm, (0, 0)) {
            log::warn!("ocr window: {e}");
        }
    }

    pub fn finish(&mut self, result: Result<String, String>) {
        match result {
            Ok(t) if !t.trim().is_empty() => {
                self.status = format!(
                    "{} {}",
                    t.chars().count(),
                    tr("karakter – panoya kopyalandı")
                );
                self.state = State::Done(t);
            }
            Ok(_) => {
                self.status = tr("Metin bulunamadı.").to_string();
                self.state = State::Done(String::new());
            }
            Err(e) => {
                self.status = tr("OCR başarısız").to_string();
                self.state = State::Failed(e);
            }
        }
        self.scroll = 0.0;
        (self.anchor, self.head) = (0, 0);
        self.dragging = false;
        self.draw();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wrapped(text: &str, max_w: f32) -> Vec<&str> {
        let m = |s: &str| s.chars().count() as f32 * 10.0;
        wrap_spans(text, max_w, m)
            .into_iter()
            .map(|r| &text[r])
            .collect()
    }

    #[test]
    fn wraps_long_lines_and_keeps_blank_lines() {
        assert_eq!(
            wrapped("aaa bbb ccc\n\nddd", 70.0),
            ["aaa bbb", "ccc", "", "ddd"]
        );
        assert!(wrapped("", 70.0).is_empty());
        assert_eq!(wrapped("waytoolongword", 50.0), ["waytoolongword"]);
        // offsets stay right with Windows line ends and multi-byte letters
        assert_eq!(wrapped("şğ\r\nİç", 70.0), ["şğ", "İç"]);
    }

    #[test]
    fn finds_the_nearest_character_boundary() {
        assert_eq!(offset_at_x("şab", -5.0, |_| 10.0), 0);
        assert_eq!(offset_at_x("şab", 6.0, |_| 10.0), 2);
        assert_eq!(offset_at_x("şab", 99.0, |_| 10.0), 4);
    }

    #[test]
    fn double_click_takes_a_word() {
        let t = "bir şey.tar\nson";
        assert_eq!(&t[word_at(t, 6)], "şey");
        assert_eq!(&t[word_at(t, 8)], ".");
        assert_eq!(&t[word_at(t, 9)], "tar");
        assert_eq!(&t[word_at(t, t.len())], "son");
        assert_eq!(word_at("", 0), 0..0);
    }

    #[test]
    fn clicks_place_and_extend_the_selection() {
        let t = "ab cd\nef gh";
        assert_eq!(clicked(t, 4, 1, 1, false), (4, 4));
        assert_eq!(clicked(t, 4, 1, 1, true), (1, 4));
        assert_eq!(clicked(t, 4, 2, 0, false), (3, 5));
        assert_eq!(clicked(t, 7, 3, 0, false), (6, 11));
        assert_eq!(clicked(t, 2, 3, 0, false), (0, 5));
    }

    #[test]
    fn keyboard_moves_stay_on_character_boundaries() {
        let t = "şab\nc\n\ndef";
        let lines = wrap_spans(t, 1000.0, |_| 0.0);
        let go = |head, m| moved(t, &lines, head, m, |_| 10.0);
        assert_eq!(go(0, Move::Left), 0);
        assert_eq!(go(0, Move::Right), 2);
        assert_eq!(go(2, Move::Left), 0);
        assert_eq!(go(t.len(), Move::Right), t.len());
        assert_eq!(go(2, Move::Home), 0);
        assert_eq!(go(2, Move::End), 4);
        assert_eq!(go(3, Move::Up), 0);
        // a shorter line takes its end, a blank one its start
        assert_eq!(go(4, Move::Down), 6);
        assert_eq!(go(6, Move::Down), 7);
        assert_eq!(go(7, Move::Up), 5);
        assert_eq!(go(9, Move::Down), t.len());
        assert_eq!(moved("", &[], 0, Move::Down, |_| 10.0), 0);
    }

    #[test]
    fn highlights_only_what_is_selected() {
        assert_eq!(highlight(&(4..7), 0, 5), Some((4..5, false)));
        assert_eq!(highlight(&(4..7), 5, 20), Some((5..7, true)));
        assert_eq!(highlight(&(4..7), 7, 9), Some((7..7, true)));
        assert_eq!(highlight(&(4..7), 0, 4), None);
        assert_eq!(highlight(&(4..7), 8, 9), None);
        assert_eq!(highlight(&(4..4), 0, 9), Some((4..4, true)));
    }

    #[test]
    fn a_selection_over_a_wrapped_line_has_no_added_break() {
        let t = "aaa bbb ccc";
        let lines = wrap_spans(t, 70.0, |s| s.len() as f32 * 10.0);
        assert_eq!(lines, [0..7, 8..11]);
        assert_eq!(&t[lines[0].start..lines[1].end], t);
    }
}
