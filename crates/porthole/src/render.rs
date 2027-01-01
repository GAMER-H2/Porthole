//! Turns the state into things to draw, nearest first.

use std::time::{Duration, Instant};

use porthole_ipc::{Cursor, Rect, State, Target, WinKind};
use smithay::{
    backend::renderer::{
        Color32F, ImportAll, ImportMem, Renderer,
        element::{
            Kind,
            memory::{MemoryRenderBuffer, MemoryRenderBufferRenderElement},
            render_elements,
            solid::SolidColorRenderElement,
            surface::{WaylandSurfaceRenderElement, render_elements_from_surface_tree},
            utils::{CropRenderElement, RescaleRenderElement},
        },
    },
    desktop::{PopupManager, utils::send_frames_surface_tree},
    input::pointer::{CursorIcon, CursorImageStatus, CursorImageSurfaceData},
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{IsAlive, Physical, Point, Rectangle},
    wayland::{compositor::with_states, seat::WaylandFocus},
};

use crate::{
    draw::{self, buffer},
    state::{BarKey, BodyKey, Fill, Porthole},
    surface::Surface,
};

render_elements! {
    pub Elem<R> where R: ImportAll + ImportMem;
    Memory=MemoryRenderBufferRenderElement<R>,
    Solid=SolidColorRenderElement,
    Window=CropRenderElement<RescaleRenderElement<WaylandSurfaceRenderElement<R>>>,
    Popup=RescaleRenderElement<WaylandSurfaceRenderElement<R>>,
}

pub const BACK: Color32F = Color32F::new(0.12, 0.10, 0.14, 1.0);

/// Pictures that outlive a frame.
#[derive(Default)]
pub struct Pictures {
    cursors: Vec<(Cursor, u32, MemoryRenderBuffer, (i32, i32))>,
    backdrop: Option<(u32, u32, MemoryRenderBuffer)>,
    sign: Option<(String, u32, f32, MemoryRenderBuffer)>,
}

fn physical(r: Rect) -> Rectangle<i32, Physical> {
    Rectangle::new((r.x.round() as i32, r.y.round() as i32).into(), (r.w.round().max(0.0) as i32, r.h.round().max(0.0) as i32).into())
}

fn solid<R: Renderer + ImportAll + ImportMem>(f: &Fill, r: Rect, c: [f32; 4]) -> Elem<R> {
    let c = Color32F::new(c[0] * c[3], c[1] * c[3], c[2] * c[3], c[3]);
    SolidColorRenderElement::new(f.id.clone(), physical(r), f.commit, c, Kind::Unspecified).into()
}

impl Porthole {
    /// Draws the title bars and placeholders that have changed.
    pub fn paint_decor(&mut self) {
        let k = self.desk.zoom();
        for w in self.desk.order().into_iter().cloned().collect::<Vec<_>>() {
            let f = self.frame(&w);
            let active = self.focused_window() == Some(w.id);
            let hover = self.hover.filter(|h| h.0 == w.id);
            let d = self.decor.entry(w.id).or_default();
            let has_bar = match w.kind {
                WinKind::Local(l) => self.locals.get(&l).is_none_or(|l| l.decorated),
                _ => true,
            } && w.state != State::Fullscreen;
            if has_bar {
                let key: BarKey = (w.title.clone(), f.w as i32, k.to_bits(), active, hover.and_then(|h| h.1), w.state == State::Maximized);
                if d.bar.as_ref().is_none_or(|b| b.0 != key) {
                    d.bar = self.draw.bar(&w.title, f.w / k, k, active, key.4, key.5).map(|p| (key, buffer(&p)));
                }
            } else {
                d.bar = None;
            }
            if let WinKind::Elsewhere { host, icon } = &w.kind {
                let bar = if has_bar { (draw::BAR * k).round() } else { 0.0 };
                let key: BodyKey = (w.title.clone(), host.clone(), icon.clone(), f.w as i32, (f.h - bar) as i32, k.to_bits(), hover.is_some_and(|h| h.1.is_none()));
                if d.body.as_ref().is_none_or(|b| b.0 != key) {
                    d.body = self.draw.placeholder(&w.title, host, icon.as_deref(), f.w / k, (f.h - bar) / k, k, key.6).map(|p| (key, buffer(&p)));
                }
            }
        }
    }

    pub fn elements<R>(&self, r: &mut R, pics: &mut Pictures, now: Instant, with_cursor: bool) -> Vec<Elem<R>>
    where
        R: Renderer + ImportAll + ImportMem,
        R::TextureId: Clone + Send + 'static,
    {
        let mut out = vec![];
        if with_cursor {
            self.cursor_elements(r, pics, &mut out);
        }
        // The recovery tools say more, but this also works without them.
        let text = match &self.frozen {
            Some(t) if self.surface(Target::Recovery).is_none() => Some(t.as_str()),
            None if self.stalled => Some("The server is slow to answer"),
            _ => None,
        };
        if let Some(t) = text {
            let k = self.desk.scale;
            if pics.sign.as_ref().is_none_or(|s| (s.0.as_str(), s.1) != (t, k.to_bits())) {
                pics.sign = self.draw.sign(t, k).map(|p| (t.into(), k.to_bits(), p.width() as f32, buffer(&p)));
            }
            if let Some((_, _, w, b)) = &pics.sign {
                memory(r, b, (((self.desk.screen.0 - w) / 2.0).round(), (16.0 * k).round()), None, 1.0, Kind::Unspecified, &mut out);
            }
        }
        if self.frozen.is_some() {
            self.shell_elements(Target::Recovery, r, now, &mut out);
            let all = Rect::new(0.0, 0.0, self.desk.screen.0, self.desk.screen.1);
            out.push(solid(&self.dim, all, [0.03, 0.02, 0.04, 0.62]));
        }
        self.shell_elements(Target::Overlay, r, now, &mut out);
        self.shell_elements(Target::Notices, r, now, &mut out);
        self.shell_elements(Target::Launcher, r, now, &mut out);
        let order = self.desk.order();
        let mut panel = self.has_panel();
        if panel {
            self.shell_elements(Target::Panel, r, now, &mut out);
        }
        for w in order {
            if !panel && w.state != State::Fullscreen {
                panel = true;
                self.shell_elements(Target::Panel, r, now, &mut out);
            }
            self.window(w, r, now, &mut out);
        }
        let (w, h) = (self.desk.screen.0 as u32, self.desk.screen.1 as u32);
        if pics.backdrop.as_ref().is_none_or(|b| (b.0, b.1) != (w, h)) {
            pics.backdrop = draw::backdrop(w, h).map(|p| (w, h, buffer(&p)));
        }
        if let Some((.., b)) = &pics.backdrop {
            memory(r, b, (0.0, 0.0), None, 1.0, Kind::Unspecified, &mut out);
        }
        out
    }

    fn shell_elements<R>(&self, t: Target, r: &mut R, now: Instant, out: &mut Vec<Elem<R>>)
    where
        R: Renderer + ImportAll + ImportMem,
        R::TextureId: Clone + Send + 'static,
    {
        if let Some((id, s)) = self.surface(t) {
            let (at, k, visible) = self.place(id);
            if visible {
                native(s, at, k, r, now, out);
            }
        }
    }

    fn window<R>(&self, w: &porthole_ipc::Win, r: &mut R, now: Instant, out: &mut Vec<Elem<R>>)
    where
        R: Renderer + ImportAll + ImportMem,
        R::TextureId: Clone + Send + 'static,
    {
        let (f, b, k) = (self.frame(w), self.body(w), self.desk.zoom());
        let Some(d) = self.decor.get(&w.id) else { return };
        if let Some((_, bar)) = &d.bar {
            memory(r, bar, (f.x, f.y), None, 1.0, Kind::Unspecified, out);
        }
        match &w.kind {
            WinKind::Native => {
                if let Some((_, s)) = self.surface(Target::Window(w.id)) {
                    native(s, b, k, r, now, out);
                }
            }
            WinKind::Local(l) => {
                if let Some(l) = self.locals.get(l)
                    && let Some(s) = l.window.wl_surface()
                {
                    let g = l.window.geometry().loc;
                    let at = Point::<i32, Physical>::from((b.x as i32, b.y as i32));
                    let scale = k as f64;
                    let menus = PopupManager::popups_for_surface(&s).flat_map(|(p, o)| {
                        let o = (o - p.geometry().loc).to_f64().to_physical(1.0).to_i32_round::<i32>();
                        let v: Vec<WaylandSurfaceRenderElement<R>> = render_elements_from_surface_tree(r, p.wl_surface(), at + o, 1.0, 1.0, Kind::Unspecified);
                        v
                    });
                    out.extend(menus.map(|e| RescaleRenderElement::from_element(e, at, scale).into()).collect::<Vec<_>>());
                    let from = at - g.to_physical(1);
                    let v: Vec<WaylandSurfaceRenderElement<R>> = render_elements_from_surface_tree(r, &s, from, 1.0, 1.0, Kind::Unspecified);
                    out.extend(v.into_iter().filter_map(|e| CropRenderElement::from_element(RescaleRenderElement::from_element(e, at, scale), 1.0, physical(b))).map(Elem::from));
                }
            }
            WinKind::Elsewhere { .. } => {
                if let Some((_, p)) = &d.body {
                    memory(r, p, (b.x, b.y), None, 1.0, Kind::Unspecified, out);
                }
            }
        }
        if w.state == State::Fullscreen {
            out.push(solid(&d.fill, b, [0.0, 0.0, 0.0, 1.0]));
        } else {
            out.push(solid(&d.fill, b, [0.114, 0.106, 0.125, 1.0]));
        }
        if w.state == State::Normal {
            out.push(solid(&d.edge, Rect::new(b.x - 1.0, b.y, b.w + 2.0, b.h + 1.0), [0.0, 0.0, 0.0, 0.55]));
        }
    }

    fn cursor_elements<R>(&self, r: &mut R, pics: &mut Pictures, out: &mut Vec<Elem<R>>)
    where
        R: Renderer + ImportAll + ImportMem,
        R::TextureId: Clone + Send + 'static,
    {
        let at = (self.at.0 as f32, self.at.1 as f32);
        let k = self.desk.scale;
        let over_client = self.drag.is_none() && self.wl.seat.get_pointer().is_some_and(|p| p.current_focus().is_some());
        let c = match &self.client_cursor {
            _ if !over_client => match self.over.and_then(|o| self.surfaces.get(&o)) {
                Some(s) => s.cursor,
                None => self.cursor,
            },
            CursorImageStatus::Hidden => return,
            CursorImageStatus::Surface(s) if s.alive() => {
                let hot = with_states(s, |s| s.data_map.get::<CursorImageSurfaceData>().map(|d| d.lock().unwrap().hotspot)).unwrap_or_default();
                let p = Point::<i32, Physical>::from((at.0 as i32, at.1 as i32));
                let v: Vec<WaylandSurfaceRenderElement<R>> = render_elements_from_surface_tree(r, s, p - hot.to_physical(1), 1.0, 1.0, Kind::Cursor);
                out.extend(v.into_iter().map(|e| Elem::from(RescaleRenderElement::from_element(e, p, k as f64))));
                return;
            }
            CursorImageStatus::Named(n) => named(*n),
            _ => Cursor::Default,
        };
        let key = (c, k.to_bits());
        if !pics.cursors.iter().any(|x| (x.0, x.1) == key)
            && let Some((p, hot)) = draw::cursor(c, k)
        {
            pics.cursors.push((c, key.1, buffer(&p), hot));
        }
        if let Some((.., b, hot)) = pics.cursors.iter().find(|x| (x.0, x.1) == key) {
            memory(r, b, (at.0.floor() - hot.0 as f32, at.1.floor() - hot.1 as f32), None, 1.0, Kind::Cursor, out);
        }
    }

    /// Tells visible Wayland windows that they can draw their next frame.
    pub fn send_frames(&mut self) {
        let (t, o) = (self.start.elapsed(), self.wl.output.clone());
        let send = |s: &WlSurface| send_frames_surface_tree(s, &o, t, Some(Duration::ZERO), |_, _| Some(o.clone()));
        for w in self.desk.order() {
            if let Some(s) = self.wayland_of(w) {
                send(&s);
                PopupManager::popups_for_surface(&s).for_each(|(p, _)| send(p.wl_surface()));
            }
        }
        // Those that aren't on the desk yet wait for a place, and may need a frame to get there.
        for l in self.locals.values().filter(|l| l.sent.is_none()) {
            if let Some(s) = l.window.wl_surface() {
                send(&s);
            }
        }
        if let CursorImageStatus::Surface(s) = &self.client_cursor {
            send(s);
        }
    }
}

fn memory<R>(r: &mut R, b: &MemoryRenderBuffer, at: (f32, f32), part: Option<(Rect, (i32, i32))>, alpha: f32, kind: Kind, out: &mut Vec<Elem<R>>)
where
    R: Renderer + ImportAll + ImportMem,
    R::TextureId: Clone + Send + 'static,
{
    let src = part.map(|(s, _)| Rectangle::new((s.x as f64, s.y as f64).into(), (s.w as f64, s.h as f64).into()));
    let size = part.map(|(_, s)| s.into());
    match MemoryRenderBufferRenderElement::from_buffer(r, (at.0 as f64, at.1 as f64), b, Some(alpha), src, size, kind) {
        Ok(e) => out.push(e.into()),
        Err(e) => tracing::warn!("can't draw a picture: {e}"),
    }
}

fn native<R>(s: &Surface, at: Rect, k: f32, r: &mut R, now: Instant, out: &mut Vec<Elem<R>>)
where
    R: Renderer + ImportAll + ImportMem,
    R::TextureId: Clone + Send + 'static,
{
    let bars = s.bars(now);
    let on_screen = |p: Rect| {
        let (x, y) = ((at.x + p.x * k).round(), (at.y + p.y * k).round());
        Rect::new(x, y, (at.x + (p.x + p.w) * k).round() - x, (at.y + (p.y + p.h) * k).round() - y)
    };
    let window = Rect::new(at.x, at.y, at.w, at.h);
    for (i, b) in bars.into_iter().enumerate() {
        out.push(solid(&s.marks[i.min(s.marks.len() - 1)], on_screen(b), [0.75, 0.72, 0.8, 0.35]));
    }
    for p in s.pieces(now) {
        let whole = on_screen(p.at);
        let seen = crate::surface::meet(on_screen(p.clip), window);
        if seen.w < 1.0 || seen.h < 1.0 || whole.w < 1.0 || whole.h < 1.0 {
            continue;
        }
        let (kx, ky) = (p.buf.w as f32 / whole.w, p.buf.h as f32 / whole.h);
        let src = Rect::new((seen.x - whole.x) * kx, (seen.y - whole.y) * ky, seen.w * kx, seen.h * ky);
        memory(r, &p.buf.mem, (seen.x, seen.y), Some((src, (seen.w as i32, seen.h as i32))), p.opacity, Kind::Unspecified, out);
    }
}

fn named(c: CursorIcon) -> Cursor {
    use CursorIcon::*;
    match c {
        Pointer => Cursor::Pointer,
        Text | VerticalText => Cursor::Text,
        Grab | Grabbing | Move | AllScroll => Cursor::Grab,
        EwResize | EResize | WResize | ColResize => Cursor::ResizeH,
        NsResize | NResize | SResize | RowResize => Cursor::ResizeV,
        NwseResize | NwResize | SeResize => Cursor::ResizeNwse,
        NeswResize | NeResize | SwResize => Cursor::ResizeNesw,
        Wait | Progress => Cursor::Wait,
        _ => Cursor::Default,
    }
}
