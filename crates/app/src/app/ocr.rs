//! Text recognition windows.

use super::*;
use crate::ocrwin::Move;

impl App {
    // ------------------------------------------------------------------ OCR
    pub(super) fn overlay_ocr(&mut self, el: &ActiveEventLoop) {
        let Some(ov) = self.overlay.as_mut() else {
            return;
        };
        ov.session.editor.commit_text(Fonts::embedded());
        let Some((pm, _)) = ov.session.render_selection() else {
            return;
        };
        let at = ov
            .session
            .editor
            .sel
            .map(|s| s.top_left())
            .unwrap_or_default();
        self.close_overlay();
        self.ocr_start(el, pm, at);
    }

    pub(super) fn ocr_start(&mut self, el: &ActiveEventLoop, img: tiny_skia::Pixmap, at: Point) {
        let Some(ctx) = self.ctx.as_ref() else { return };
        let id = self.next_pin;
        self.next_pin += 1;
        let (sf, bounds) = self.monitor_info(el, at);
        let at = Point::new(
            at.x.min(bounds.right() - 540.0 * sf).max(bounds.x),
            at.y.min(bounds.bottom() - 400.0 * sf).max(bounds.y),
        );
        match OcrWin::create(el, ctx, id, at, sf) {
            Ok(w) => {
                w.sw.window.focus_window();
                self.owners.insert(w.sw.window.id(), Owner::Ocr(id));
                self.ocr_wins.push(w);
            }
            Err(e) => return log::error!("ocr window: {e}"),
        }
        let engine = self.ocr_engine.clone();
        let proxy = self.proxy.clone();
        // normal priority on purpose: macOS throttles background threads so hard that OCR can take minutes
        std::thread::spawn(move || {
            let result = (|| {
                let mut guard = engine
                    .lock()
                    .map_err(|_| "engine lock poisoned".to_string())?;
                if guard.is_none() {
                    *guard = Some(pinshot_ocr::Engine::new()?);
                }
                guard.as_mut().expect("engine").recognize(&img)
            })();
            // free the picture before the main thread is told, so its memory sweep can return it
            drop(img);
            let _ = proxy.send_event(UserEvent::OcrDone(id, result));
        });
    }

    pub(super) fn ocr_done(&mut self, id: u64, result: Result<String, String>) {
        self.ocr_last_use = Some(Instant::now());
        crate::mem::release_unused(); // the recognition buffers are gone by now
        let Some(i) = self.ocr_wins.iter().position(|w| w.id == id) else {
            return;
        };
        if let Ok(t) = &result {
            if !t.trim().is_empty() {
                let _ = self.clip.set_text(t);
            }
        }
        self.ocr_wins[i].finish(result);
    }

    fn ocr_menu(&mut self, el: &ActiveEventLoop, i: usize) {
        let w = &self.ocr_wins[i];
        if !w.over_text() {
            return;
        }
        let id = w.id;
        let mut copy = MenuItem::action("copy", tr("Kopyala")).with_hint("Ctrl+C");
        copy.enabled = w.selected().is_some();
        let items = vec![
            copy,
            MenuItem::action("selectall", tr("Tümünü seç")).with_hint("Ctrl+A"),
        ];
        let Some(at) = screens::cursor_pos() else {
            return;
        };
        self.close_popup();
        let (sf, bounds) = self.monitor_info(el, at);
        let Some(ctx) = self.ctx.as_ref() else { return };
        if let Some(pop) = Popup::open(el, ctx, items, at, sf, bounds, id) {
            for w in &pop.stack {
                self.owners.insert(w.sw.window.id(), Owner::Menu);
            }
            self.popup = Some(pop);
        }
    }

    /// Runs a context menu entry; `false` when `id` is not an OCR window.
    pub(super) fn ocr_action(&mut self, id: u64, action: &str) -> bool {
        let Some(i) = self.ocr_wins.iter().position(|w| w.id == id) else {
            return false;
        };
        match action {
            "copy" => self.ocr_copy(i),
            "selectall" => self.ocr_wins[i].select_all(),
            _ => {}
        }
        let window = &self.ocr_wins[i].sw.window;
        window.focus_window();
        window.request_redraw();
        true
    }

    pub(super) fn close_ocr(&mut self, id: u64) {
        if self.popup.as_ref().is_some_and(|p| p.owner == id) {
            self.close_popup();
        }
        if let Some(i) = self.ocr_wins.iter().position(|w| w.id == id) {
            let w = self.ocr_wins.remove(i);
            self.owners.remove(&w.sw.window.id());
            drop(w);
            crate::mem::release_unused();
        }
    }

    pub(super) fn ocr_event(&mut self, el: &ActiveEventLoop, id: u64, event: WindowEvent) {
        let Some(i) = self.ocr_wins.iter().position(|w| w.id == id) else {
            return;
        };
        let ctrl = if cfg!(target_os = "macos") {
            self.mods.super_key()
        } else {
            self.mods.control_key()
        };
        match event {
            WindowEvent::RedrawRequested => self.ocr_wins[i].draw(),
            WindowEvent::Resized(_) => self.ocr_wins[i].sw.window.request_redraw(),
            WindowEvent::ModifiersChanged(m) => self.mods = m.state(),
            WindowEvent::CloseRequested => self.close_ocr(id),
            WindowEvent::CursorMoved { position, .. } => {
                let p = Point::new(position.x as f32, position.y as f32);
                let w = &mut self.ocr_wins[i];
                w.set_pointer(p);
                let b = w.button_at(p);
                if w.dragging {
                    w.drag();
                    w.sw.window.request_redraw();
                }
                if w.hover != b {
                    w.hover = b;
                    w.sw.window.request_redraw();
                }
                w.sw.window.set_cursor(if w.dragging || w.over_text() {
                    CursorIcon::Text
                } else {
                    CursorIcon::Default
                });
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let d = match delta {
                    winit::event::MouseScrollDelta::LineDelta(_, y) => y * 40.0,
                    winit::event::MouseScrollDelta::PixelDelta(p) => p.y as f32,
                };
                self.ocr_wins[i].scroll_by(d);
                self.ocr_wins[i].sw.window.request_redraw();
            }
            WindowEvent::MouseInput { state, button, .. } => {
                // macOS: Control + click is a right click
                let menu = button == MouseButton::Right
                    || (cfg!(target_os = "macos")
                        && button == MouseButton::Left
                        && self.mods.control_key());
                if menu {
                    // on release: a button still held outside a menu moved away from the screen edge would close it
                    if state == ElementState::Released {
                        self.ocr_menu(el, i);
                    }
                } else if button == MouseButton::Left {
                    let shift = self.mods.shift_key();
                    let w = &mut self.ocr_wins[i];
                    if state == ElementState::Released {
                        w.dragging = false;
                        return;
                    }
                    match w.hover {
                        Some(Btn::Close) => self.close_ocr(id),
                        Some(Btn::Copy) => self.ocr_copy(i),
                        None if w.over_text() => {
                            w.press(shift);
                            w.sw.window.request_redraw();
                        }
                        None => {}
                    }
                }
            }
            WindowEvent::Focused(false) => self.ocr_wins[i].dragging = false,
            WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Pressed => {
                let shift = self.mods.shift_key();
                let w = &mut self.ocr_wins[i];
                let m = match &event.logical_key {
                    WKey::Named(NamedKey::Escape) => return self.close_ocr(id),
                    WKey::Character(c) if ctrl && c.eq_ignore_ascii_case("c") => {
                        return self.ocr_copy(i)
                    }
                    WKey::Named(NamedKey::Insert) if ctrl => return self.ocr_copy(i),
                    WKey::Character(c) if ctrl && c.eq_ignore_ascii_case("a") => {
                        w.select_all();
                        return w.sw.window.request_redraw();
                    }
                    WKey::Named(NamedKey::ArrowLeft) => Move::Left,
                    WKey::Named(NamedKey::ArrowRight) => Move::Right,
                    WKey::Named(NamedKey::ArrowUp) => Move::Up,
                    WKey::Named(NamedKey::ArrowDown) => Move::Down,
                    WKey::Named(NamedKey::Home) => Move::Home,
                    WKey::Named(NamedKey::End) => Move::End,
                    _ => return,
                };
                if shift {
                    w.extend(m);
                    w.sw.window.request_redraw();
                }
            }
            _ => {}
        }
    }

    /// Copies the selection, or everything when nothing is selected.
    pub(super) fn ocr_copy(&mut self, i: usize) {
        let w = &self.ocr_wins[i];
        if let Some(t) = w.selected().or_else(|| w.text()).map(str::to_string) {
            let _ = self.clip.set_text(&t);
            self.ocr_wins[i].status = format!(
                "{} {}",
                t.chars().count(),
                tr("karakter – panoya kopyalandı")
            );
            self.ocr_wins[i].sw.window.request_redraw();
        }
    }
}
