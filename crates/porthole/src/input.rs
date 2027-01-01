//! Pointer and keyboard. Everything here is decided on this PC, without asking the session first.

use std::time::{Duration, Instant};

use porthole_ipc::{Button, Cursor, Event, Pointer, Rect, State, Target, ToSurface, Volume, WinKind};
use smithay::{
    backend::renderer::utils::with_renderer_surface_state,
    backend::input::{
        AbsolutePositionEvent, Axis, AxisSource, ButtonState, Event as _, InputBackend, InputEvent, KeyState, KeyboardKeyEvent, PointerAxisEvent,
        PointerButtonEvent, PointerMotionEvent,
    },
    desktop::WindowSurfaceType,
    input::{
        keyboard::{FilterResult, Keysym, ModifiersState, xkb},
        pointer::{AxisFrame, ButtonEvent, MotionEvent, RelativeMotionEvent},
    },
    reexports::{
        calloop::timer::{TimeoutAction, Timer},
        wayland_server::protocol::wl_surface::WlSurface,
    },
    utils::{Logical, Point, SERIAL_COUNTER},
    wayland::pointer_constraints::{PointerConstraint, with_pointer_constraint},
};

use crate::{
    desk::{Edges, edges},
    draw::{BTNS, button, move_here},
    state::{Drag, Focus, Porthole},
};

/// What is under the pointer.
pub enum Hit {
    Nothing,
    /// A surface, and where in it.
    Surface(u64, f32, f32),
    Bar(u64, Option<crate::draw::Btn>),
    Edge(u64, Edges),
    /// The body of a placeholder.
    Placeholder { window: u64, button: bool },
    /// A Wayland surface, and where in it.
    Wayland(u64, WlSurface, Point<f64, Logical>),
    /// A Wayland window, where it has drawn nothing.
    Empty(u64),
}

/// What a key means to Porthole itself.
enum Act {
    Ignore,
    Native { key: String, text: String, ctrl: bool, shift: bool, alt: bool },
    Launcher,
    Close,
    Fullscreen,
    Next,
    Space { back: bool },
    Volume(Volume),
    /// Another virtual terminal.
    Terminal(i32),
}

impl Porthole {
    pub fn input<I: InputBackend>(&mut self, e: InputEvent<I>) {
        match e {
            InputEvent::Keyboard { event } => self.key(event.key_code().raw().saturating_sub(8), event.state() == KeyState::Pressed, event.time_msec()),
            InputEvent::PointerMotion { event } => {
                let d = event.delta();
                self.moved_to((self.at.0 + d.x, self.at.1 + d.y), Some(((d.x, d.y), (event.delta_unaccel().x, event.delta_unaccel().y), event.time())), event.time_msec());
            }
            InputEvent::PointerMotionAbsolute { event } => {
                let p = event.position_transformed((self.desk.screen.0 as i32, self.desk.screen.1 as i32).into());
                self.moved_to((p.x, p.y), None, event.time_msec());
            }
            InputEvent::PointerButton { event } => {
                let b = match event.button_code() {
                    0x110 => Button::Left,
                    0x111 => Button::Right,
                    0x112 => Button::Middle,
                    _ => return,
                };
                self.button(b, event.state() == ButtonState::Pressed, event.time_msec());
            }
            InputEvent::PointerAxis { event } => {
                let discrete = event.source() == AxisSource::Wheel;
                let get = |a| match event.amount(a) {
                    Some(v) if !discrete => v,
                    _ => event.amount_v120(a).unwrap_or(0.0) / 120.0 * 60.0,
                };
                self.wheel(get(Axis::Horizontal), get(Axis::Vertical), discrete, event.time_msec());
            }
            _ => {}
        }
    }

    fn noticed(&mut self) {
        self.stats.input.get_or_insert_with(Instant::now);
        self.dirty = true;
    }

    // ---- Pointer ------------------------------------------------------------------------------------------------------

    pub fn hit(&self, x: f32, y: f32) -> Hit {
        let inside = |t: Target, solid: bool| {
            let (id, s) = self.surface(t)?;
            let (r, k, visible) = self.place(id);
            let (sx, sy) = ((x - r.x) / k, (y - r.y) / k);
            (visible && r.contains(x, y) && (!solid || s.is_solid(sx, sy))).then_some(Hit::Surface(id, sx, sy))
        };
        if self.frozen.is_some() {
            return inside(Target::Recovery, false).unwrap_or(Hit::Nothing);
        }
        if let Some(h) = inside(Target::Overlay, true).or_else(|| inside(Target::Notices, true)).or_else(|| inside(Target::Launcher, false)) {
            return h;
        }
        let (order, k) = (self.desk.order(), self.desk.zoom());
        // Menus can reach out of their window.
        for w in &order {
            if let WinKind::Local(l) = w.kind
                && let Some((s, at)) = self.under(l, self.body(w), k, x, y, WindowSurfaceType::POPUP)
            {
                return Hit::Wayland(w.id, s, at);
            }
        }
        if self.has_panel()
            && let Some(h) = inside(Target::Panel, false)
        {
            return h;
        }
        for w in order {
            let f = self.frame(w);
            if w.state == State::Normal && self.has_bar(w) {
                let e = edges(f, x, y, 6.0 * self.desk.scale);
                if e.any() {
                    return Hit::Edge(w.id, e);
                }
            }
            if !f.contains(x, y) {
                continue;
            }
            let b = self.body(w);
            if y < b.y {
                let at = ((x - f.x) / k, (y - f.y) / k);
                return Hit::Bar(w.id, BTNS.into_iter().find(|n| button(*n, f.w / k).contains(at.0, at.1)));
            }
            let (bx, by) = ((x - b.x) / k, (y - b.y) / k);
            return match w.kind {
                WinKind::Native => match self.surface(Target::Window(w.id)) {
                    Some((id, _)) => Hit::Surface(id, bx, by),
                    None => Hit::Empty(w.id),
                },
                WinKind::Local(l) => match self.under(l, b, k, x, y, WindowSurfaceType::ALL) {
                    Some((s, at)) => Hit::Wayland(w.id, s, at),
                    None => Hit::Empty(w.id),
                },
                WinKind::Elsewhere { .. } => Hit::Placeholder { window: w.id, button: move_here(b.w / k, b.h / k).contains(bx, by) },
            };
        }
        Hit::Nothing
    }

    fn under(&self, local: u64, body: Rect, k: f32, x: f32, y: f32, what: WindowSurfaceType) -> Option<(WlSurface, Point<f64, Logical>)> {
        let w = &self.locals.get(&local)?.window;
        let at = Point::from((((x - body.x) / k) as f64, ((y - body.y) / k) as f64)) + w.geometry().loc.to_f64();
        let (s, o) = w.surface_under(at, what)?;
        Some((s, at - o.to_f64()))
    }

    /// The pointer moved. `rel` is the motion itself, before and after acceleration, for games.
    pub fn moved_to(&mut self, to: (f64, f64), rel: Option<((f64, f64), (f64, f64), u64)>, time: u32) {
        let pointer = self.wl.seat.get_pointer().expect("made with the seat");
        let (mut locked, mut to) = (false, self.inside(to));
        if let (Some(f), true) = (pointer.current_focus(), self.frozen.is_none()) {
            if let Some((d, raw, utime)) = rel {
                let e = RelativeMotionEvent { delta: d.into(), delta_unaccel: raw.into(), utime };
                pointer.relative_motion(self, None, &e);
            }
            with_pointer_constraint(&f, &pointer, |c| {
                locked = c.is_some_and(|c| c.is_active() && matches!(&*c, PointerConstraint::Locked(_)));
            });
            if !locked {
                to = self.confined(&f, to);
            }
        }
        if locked {
            return pointer.frame(self);
        }
        self.at = to;
        self.noticed();
        self.motion(Some(time));
    }

    /// The nearest place on the screen.
    pub fn inside(&self, to: (f64, f64)) -> (f64, f64) {
        let (w, h) = self.desk.screen;
        (to.0.clamp(0.0, w as f64 - 1.0), to.1.clamp(0.0, h as f64 - 1.0))
    }

    /// Where a Wayland surface begins on the screen, and pixels per unit of it. Only for the one under the pointer.
    pub fn origin(&self, s: &WlSurface) -> Option<((f64, f64), f64)> {
        let (told, at) = self.told.as_ref()?;
        let k = self.desk.zoom() as f64;
        (told == s).then(|| ((self.at.0 - at.x * k, self.at.1 - at.y * k), k))
    }

    /// Keeps the pointer where an app wants it to stay, such as in the window of a game.
    fn confined(&self, s: &WlSurface, to: (f64, f64)) -> (f64, f64) {
        let Some((o, k)) = self.origin(s) else { return to };
        let pointer = self.wl.seat.get_pointer().expect("made with the seat");
        let region = with_pointer_constraint(s, &pointer, |c| match c.as_deref() {
            Some(PointerConstraint::Confined(r)) if c.as_ref().is_some_and(|c| c.is_active()) => Some(r.region().cloned()),
            _ => None,
        });
        let Some(region) = region else { return to };
        let Some(size) = with_renderer_surface_state(s, |s| s.surface_size()).flatten() else { return to };
        // Its last pixel is still inside.
        let fit = |v: f64, o: f64, size: i32| v.clamp(o, (o + size as f64 * k - 1.0).max(o));
        let all = (fit(to.0, o.0, size.w), fit(to.1, o.1, size.h));
        let ok = |p: (f64, f64)| region.as_ref().is_none_or(|r| r.contains((((p.0 - o.0) / k).floor() as i32, ((p.1 - o.1) / k).floor() as i32)));
        // Along the edge of a region with another shape, as far as it goes.
        [all, (all.0, self.at.1), (self.at.0, all.1)].into_iter().find(|p| ok(*p)).unwrap_or(self.at)
    }

    /// Works out what the pointer is on, after it or something below it has moved.
    pub fn motion(&mut self, time: Option<u32>) {
        let time = time.unwrap_or_else(|| self.start.elapsed().as_millis() as u32);
        let (x, y) = (self.at.0 as f32, self.at.1 as f32);
        match self.drag {
            Some(Drag::Move { window, from, start, moved }) => {
                let k = self.desk.zoom();
                let (dx, dy) = ((x - from.0) / k, (y - from.1) / k);
                if !moved && dx.abs().max(dy.abs()) < 4.0 {
                    return;
                }
                let mut start = start;
                if !moved {
                    if self.desk.get(window).is_some_and(|w| w.state != State::Normal) {
                        // Pulled out of its maximised state, with the bar still under the pointer.
                        let at = self.desk.to_space(from.0, from.1);
                        start = Rect { x: at.0 - start.w * (at.0 / self.desk.view.size.0), y: at.1 - 16.0, ..start };
                        self.set_state(window, State::Normal);
                    }
                    self.drag = Some(Drag::Move { window, from, start, moved: true });
                }
                self.put(window, self.desk.moved(start, dx, dy));
                self.cursor = Cursor::Default;
            }
            Some(Drag::Resize { window, from, start, edges }) => {
                let k = self.desk.zoom();
                self.put(window, self.desk.resized(start, edges, (x - from.0) / k, (y - from.1) / k));
                self.arrange();
            }
            Some(Drag::Overlay { from, start }) => {
                let k = self.desk.scale;
                self.overlay = (start.0 + (x - from.0) / k, start.1 + (y - from.1) / k);
                self.dirty = true;
            }
            Some(Drag::Surface(id)) if self.surfaces.contains_key(&id) => {
                let (r, k, _) = self.place(id);
                self.server.to_surface(id, &ToSurface::Pointer { x: (x - r.x) / k, y: (y - r.y) / k, what: Pointer::Move });
            }
            _ => {
                let hit = self.hit(x, y);
                self.hovering(&hit);
                self.wayland_motion(&hit, time);
            }
        }
    }

    /// Moves a window now, and tells the session with the next frame.
    fn put(&mut self, window: u64, rect: Rect) {
        let next = self.serial + 1;
        self.desk.change(window, next, |w| w.rect = rect);
        if !self.unplaced.contains(&window) {
            self.unplaced.push(window);
        }
    }

    fn hovering(&mut self, hit: &Hit) {
        let (over, hover, cursor) = match hit {
            Hit::Surface(id, ..) => (Some(*id), None, self.surfaces[id].cursor),
            Hit::Bar(w, b) => (None, Some((*w, *b)), Cursor::Default),
            Hit::Placeholder { window, button } => (None, button.then_some((*window, None)), if *button { Cursor::Pointer } else { Cursor::Default }),
            Hit::Edge(_, e) => (None, None, resize_cursor(*e)),
            _ => (None, None, Cursor::Default),
        };
        if self.over != over
            && let Some(old) = self.over
        {
            self.server.to_surface(old, &ToSurface::Pointer { x: 0.0, y: 0.0, what: Pointer::Leave });
        }
        (self.over, self.hover, self.cursor) = (over, hover, cursor);
        if let Hit::Surface(id, x, y) = hit {
            self.server.to_surface(*id, &ToSurface::Pointer { x: *x, y: *y, what: Pointer::Move });
        }
    }

    fn wayland_motion(&mut self, hit: &Hit, time: u32) {
        let pointer = self.wl.seat.get_pointer().expect("made with the seat");
        let k = self.desk.zoom() as f64;
        let location = Point::from((self.at.0 / k, self.at.1 / k));
        let focus = match hit {
            Hit::Wayland(_, s, at) => Some((s.clone(), location - *at)),
            _ => None,
        };
        let surface = focus.as_ref().map(|f| f.0.clone());
        let told = focus.as_ref().map(|(s, o)| (s.clone(), location - *o));
        if let Some(s) = &surface {
            let here = pointer.current_focus().as_ref() == Some(s);
            let held = here
                && with_pointer_constraint(s, &pointer, |c| c.is_some_and(|c| c.is_active() && matches!(&*c, PointerConstraint::Locked(_))));
            // Nothing has moved for a game that holds the pointer, and it would take this for a jump.
            if held || here && self.told == told {
                return;
            }
        }
        self.told = told;
        pointer.motion(self, focus, &MotionEvent { location, serial: SERIAL_COUNTER.next_serial(), time });
        pointer.frame(self);
        if let Some(s) = surface {
            with_pointer_constraint(&s, &pointer, |c| {
                if let Some(c) = c.filter(|c| !c.is_active()) {
                    c.activate();
                }
            });
        }
    }

    /// Takes the pointer and the keyboard away from every app.
    pub fn leave(&mut self) {
        if let Some(old) = self.over.take() {
            self.server.to_surface(old, &ToSurface::Pointer { x: 0.0, y: 0.0, what: Pointer::Leave });
        }
        let pointer = self.wl.seat.get_pointer().expect("made with the seat");
        let time = self.start.elapsed().as_millis() as u32;
        pointer.unset_grab(self, SERIAL_COUNTER.next_serial(), time);
        self.wayland_motion(&Hit::Nothing, time);
    }

    pub fn button(&mut self, b: Button, down: bool, time: u32) {
        self.noticed();
        self.super_alone = false;
        let (x, y) = (self.at.0 as f32, self.at.1 as f32);
        if !down {
            return self.release(b, x, y, time);
        }
        let now = Instant::now();
        let (last, at, n) = self.clicks;
        let again = now - last < Duration::from_millis(400) && (at.0 - self.at.0).abs().max((at.1 - self.at.1).abs()) < 5.0;
        let clicks = if again { n.saturating_add(1) } else { 1 };
        self.clicks = (now, self.at, clicks);
        let hit = self.hit(x, y);
        let launcher = match hit {
            Hit::Surface(id, ..) if self.surfaces[&id].target == Target::Launcher => Some(id),
            _ => None,
        };
        // Someone who double-clicks in the launcher doesn't mean the window that is under it once it has closed.
        if let (true, Some(id), None) = (again, self.chosen, launcher) {
            self.drag = Some(Drag::Surface(id));
            return;
        }
        self.chosen = launcher;
        let menu = matches!(&hit, Hit::Wayland(_, s, _) if self.wl.popups.find_popup(s).is_some());
        if !menu {
            self.close_menus();
        }
        if self.launcher && !matches!(hit, Hit::Surface(id, ..) if matches!(self.surfaces[&id].target, Target::Launcher | Target::Panel)) {
            self.set_launcher(false);
        }
        match hit {
            Hit::Surface(id, sx, sy) => {
                if let Target::Window(w) = self.surfaces[&id].target {
                    self.raise(w);
                }
                self.drag = Some(Drag::Surface(id));
                self.server.to_surface(id, &ToSurface::Pointer { x: sx, y: sy, what: Pointer::Down { button: b, clicks } });
            }
            Hit::Bar(w, btn) => {
                self.raise(w);
                if b != Button::Left {
                    return;
                }
                match btn {
                    Some(btn) => self.drag = Some(Drag::Button { window: w, btn }),
                    None if clicks == 2 => self.toggle_maximized(w),
                    None => {
                        if let Some(start) = self.desk.get(w).map(|w| w.rect) {
                            self.drag = Some(Drag::Move { window: w, from: (x, y), start, moved: false });
                        }
                    }
                }
            }
            Hit::Edge(w, edges) => {
                self.raise(w);
                self.start_resize(w, edges);
            }
            Hit::Placeholder { window, button } => {
                self.raise(window);
                if button && b == Button::Left {
                    self.drag = Some(Drag::MoveHere { window });
                }
            }
            Hit::Wayland(w, ..) | Hit::Empty(w) => {
                if !menu {
                    self.raise(w);
                }
                self.wayland_button(b, true, time);
            }
            Hit::Nothing => {}
        }
    }

    fn release(&mut self, b: Button, x: f32, y: f32, time: u32) {
        // It still has to hear that the button went up.
        if let (Some(Drag::Overlay { .. }), Some((id, _))) = (self.drag, self.surface(Target::Overlay)) {
            self.drag = Some(Drag::Surface(id));
        }
        match self.drag.take() {
            Some(Drag::Surface(id)) if self.surfaces.contains_key(&id) => {
                let (r, k, _) = self.place(id);
                self.server.to_surface(id, &ToSurface::Pointer { x: (x - r.x) / k, y: (y - r.y) / k, what: Pointer::Up { button: b } });
            }
            Some(Drag::Button { window, btn }) => {
                if matches!(self.hit(x, y), Hit::Bar(w, Some(b)) if (w, b) == (window, btn)) {
                    self.press(window, btn);
                }
            }
            Some(Drag::MoveHere { window }) => {
                if matches!(self.hit(x, y), Hit::Placeholder { window: w, button: true } if w == window) {
                    self.tell(Event::MoveHere { window });
                }
            }
            Some(Drag::Move { window, moved: true, .. }) => {
                let (sx, sy) = self.desk.to_space(x, y);
                match self.desk.snap(sx, sy) {
                    Some(Err(state)) => self.set_state(window, state),
                    Some(Ok(rect)) => {
                        self.put(window, rect);
                        self.arrange();
                    }
                    None => {}
                }
            }
            Some(Drag::Resize { window, start, edges, .. }) => {
                // A Wayland window may have settled for another size. Its opposite corner stays where it is.
                if let Some(w) = self.desk.get(window) {
                    let (f, k) = (self.frame(w), self.desk.zoom());
                    let (fw, fh, mut r) = (f.w / k, f.h / k, w.rect);
                    if edges.left {
                        r.x = start.x + start.w - fw;
                    }
                    if edges.top {
                        r.y = start.y + start.h - fh;
                    }
                    (r.w, r.h) = (fw, fh);
                    self.put(window, r);
                }
            }
            _ => self.wayland_button(b, false, time),
        }
        self.motion(Some(time));
    }

    fn wayland_button(&mut self, b: Button, down: bool, time: u32) {
        let pointer = self.wl.seat.get_pointer().expect("made with the seat");
        let button = match b {
            Button::Left => 0x110,
            Button::Right => 0x111,
            Button::Middle => 0x112,
        };
        let state = if down { ButtonState::Pressed } else { ButtonState::Released };
        pointer.button(self, &ButtonEvent { button, state, serial: SERIAL_COUNTER.next_serial(), time });
        pointer.frame(self);
    }

    fn close_menus(&mut self) {
        for p in std::mem::take(&mut self.wl.menus).into_iter().rev().filter(|p| p.alive()) {
            p.send_popup_done();
        }
    }

    pub fn toggle_maximized(&mut self, w: u64) {
        if let Some(s) = self.desk.get(w).map(|w| w.state) {
            self.set_state(w, if s == State::Maximized { State::Normal } else { State::Maximized });
        }
    }

    fn press(&mut self, w: u64, b: crate::draw::Btn) {
        use crate::draw::Btn::*;
        match b {
            Close => drop(self.tell(Event::Close { window: w })),
            Maximize => self.toggle_maximized(w),
            Minimize => self.set_state(w, State::Minimized),
        }
    }

    fn start_resize(&mut self, window: u64, edges: Edges) {
        if let Some(w) = self.desk.get(window).filter(|w| w.state == State::Normal) {
            let (f, k) = (self.frame(w), self.desk.zoom());
            let start = Rect { w: f.w / k, h: f.h / k, ..w.rect };
            self.drag = Some(Drag::Resize { window, from: (self.at.0 as f32, self.at.1 as f32), start, edges });
            self.cursor = resize_cursor(edges);
        }
    }

    /// A Wayland window with its own title bar asks to be moved or resized.
    pub fn client_drag(&mut self, window: u64, e: Option<Edges>) {
        let pointer = self.wl.seat.get_pointer().expect("made with the seat");
        if self.frozen.is_some() || !pointer.is_grabbed() || self.focus != Some(Focus::Window(window)) {
            return;
        }
        let time = self.start.elapsed().as_millis() as u32;
        self.wayland_button(Button::Left, false, time);
        self.leave();
        match e {
            Some(e) => self.start_resize(window, e),
            None => {
                if let Some(start) = self.desk.get(window).map(|w| w.rect) {
                    self.drag = Some(Drag::Move { window, from: (self.at.0 as f32, self.at.1 as f32), start, moved: false });
                }
            }
        }
    }

    pub fn wheel(&mut self, dx: f64, dy: f64, discrete: bool, time: u32) {
        self.noticed();
        if let Some(id) = self.over {
            let (r, k, _) = self.place(id);
            let at = ((self.at.0 as f32 - r.x) / k, (self.at.1 as f32 - r.y) / k);
            if let Some(s) = self.surfaces.get_mut(&id)
                && let Some((key, to)) = s.wheel(at.0, at.1, dy as f32, discrete)
            {
                self.server.to_surface(id, &ToSurface::Scrolled { key, to });
            }
            return;
        }
        if self.frozen.is_some() {
            return;
        }
        let mut f = AxisFrame::new(time).source(if discrete { AxisSource::Wheel } else { AxisSource::Finger });
        for (a, v) in [(Axis::Horizontal, dx), (Axis::Vertical, dy)] {
            if v != 0.0 {
                f = f.value(a, v / 4.0);
                if discrete {
                    f = f.v120(a, (v * 2.0) as i32);
                }
            } else if !discrete {
                f = f.stop(a);
            }
        }
        let pointer = self.wl.seat.get_pointer().expect("made with the seat");
        pointer.axis(self, f);
        pointer.frame(self);
    }

    // ---- Keyboard -----------------------------------------------------------------------------------------------------

    /// `code` is an evdev code.
    pub fn key(&mut self, code: u32, down: bool, time: u32) {
        self.noticed();
        self.stop_repeat();
        let state = if down { KeyState::Pressed } else { KeyState::Released };
        let k = self.keyboard();
        let act = k.input(self, (code + 8).into(), state, SERIAL_COUNTER.next_serial(), time, |p, m, h| {
            let sym = h.modified_sym();
            let raw = h.raw_latin_sym_or_raw_current_sym().unwrap_or(sym);
            let is_super = matches!(raw, Keysym::Super_L | Keysym::Super_R);
            let alone = std::mem::replace(&mut p.super_alone, is_super && down);
            // Always works, because it is the way out when nothing else does.
            if down && (Keysym::XF86_Switch_VT_1.raw()..=Keysym::XF86_Switch_VT_12.raw()).contains(&sym.raw()) {
                return FilterResult::Intercept(Act::Terminal((sym.raw() - Keysym::XF86_Switch_VT_1.raw()) as i32 + 1));
            }
            if p.frozen.is_none() {
                match raw {
                    _ if is_super && !down && alone => return FilterResult::Intercept(Act::Launcher),
                    _ if !down => {}
                    Keysym::Left if m.logo => return FilterResult::Intercept(Act::Space { back: true }),
                    Keysym::Right if m.logo => return FilterResult::Intercept(Act::Space { back: false }),
                    Keysym::XF86_AudioRaiseVolume => return FilterResult::Intercept(Act::Volume(Volume::Up)),
                    Keysym::XF86_AudioLowerVolume => return FilterResult::Intercept(Act::Volume(Volume::Down)),
                    Keysym::XF86_AudioMute => return FilterResult::Intercept(Act::Volume(Volume::Mute)),
                    Keysym::f if m.logo => return FilterResult::Intercept(Act::Fullscreen),
                    Keysym::F4 if m.alt => return FilterResult::Intercept(Act::Close),
                    Keysym::Tab if m.alt => return FilterResult::Intercept(Act::Next),
                    _ => {}
                }
            }
            let native = match p.focus {
                Some(Focus::Window(id)) => p.desk.get(id).is_some_and(|w| w.kind == WinKind::Native),
                Some(_) => true,
                None => false,
            };
            if !native {
                return FilterResult::Forward;
            }
            // Modifiers have to reach the keyboard's own state, which happens either way.
            if !down { FilterResult::Forward } else { FilterResult::Intercept(native_key(sym, raw, m)) }
        });
        match act {
            Some(Act::Native { key, text, ctrl, shift, alt }) => {
                let target = match self.focus {
                    Some(Focus::Window(id)) => Target::Window(id),
                    Some(Focus::Launcher) => Target::Launcher,
                    _ => Target::Recovery,
                };
                let Some((id, _)) = self.surface(target) else { return };
                if ctrl && !alt && key == "v" {
                    return self.paste(id);
                }
                let m = ToSurface::Key { key, text, ctrl, shift, alt };
                self.server.to_surface(id, &m);
                let timer = Timer::from_duration(Duration::from_millis(400));
                self.repeat = self
                    .handle
                    .insert_source(timer, move |_, _, p| {
                        p.server.to_surface(id, &m);
                        TimeoutAction::ToDuration(Duration::from_millis(33))
                    })
                    .ok();
            }
            Some(Act::Launcher) => self.set_launcher(!self.launcher),
            Some(Act::Close) => {
                if let Some(window) = self.focused_window() {
                    self.tell(Event::Close { window });
                }
            }
            Some(Act::Fullscreen) => {
                if let Some(w) = self.focused_window().and_then(|id| self.desk.get(id)) {
                    let (id, full) = (w.id, w.state == State::Fullscreen);
                    self.set_state(id, if full { State::Normal } else { State::Fullscreen });
                }
            }
            Some(Act::Next) => {
                // The one furthest back comes to the front, so repeating it reaches every window.
                if let Some(id) = self.desk.order().last().map(|w| w.id) {
                    self.raise(id);
                }
            }
            Some(Act::Space { back }) => drop(self.tell(Event::NextSpace { back })),
            Some(Act::Volume(v)) => {
                self.tell(Event::Volume(v));
            }
            Some(Act::Terminal(n)) => {
                if let Some(b) = &mut self.backend {
                    b.switch(n);
                }
            }
            Some(Act::Ignore) | None => {}
        }
    }

    pub fn stop_repeat(&mut self) {
        if let Some(t) = self.repeat.take() {
            self.handle.remove(t);
        }
    }
}

fn resize_cursor(e: Edges) -> Cursor {
    match (e.left, e.right, e.top, e.bottom) {
        (true, _, true, _) | (_, true, _, true) => Cursor::ResizeNwse,
        (true, _, _, true) | (_, true, true, _) => Cursor::ResizeNesw,
        (true, ..) | (_, true, ..) => Cursor::ResizeH,
        _ => Cursor::ResizeV,
    }
}

/// Names keys as browsers do, which is what DMFL apps expect.
fn native_key(sym: Keysym, raw: Keysym, m: &ModifiersState) -> Act {
    let name = match sym {
        Keysym::Return | Keysym::KP_Enter => "Enter",
        Keysym::BackSpace => "Backspace",
        Keysym::Tab | Keysym::ISO_Left_Tab => "Tab",
        Keysym::Escape => "Escape",
        Keysym::Delete | Keysym::KP_Delete => "Delete",
        Keysym::Insert | Keysym::KP_Insert => "Insert",
        Keysym::Left | Keysym::KP_Left => "ArrowLeft",
        Keysym::Right | Keysym::KP_Right => "ArrowRight",
        Keysym::Up | Keysym::KP_Up => "ArrowUp",
        Keysym::Down | Keysym::KP_Down => "ArrowDown",
        Keysym::Home | Keysym::KP_Home => "Home",
        Keysym::End | Keysym::KP_End => "End",
        Keysym::Prior | Keysym::KP_Prior => "PageUp",
        Keysym::Next | Keysym::KP_Next => "PageDown",
        _ => "",
    };
    let text = sym.key_char().filter(|c| !c.is_control()).map(String::from).unwrap_or_default();
    let key = if !name.is_empty() {
        name.to_string()
    } else if (Keysym::F1.raw()..=Keysym::F12.raw()).contains(&sym.raw()) {
        xkb::keysym_get_name(sym)
    } else if let Some(c) = raw.key_char().filter(|_| m.ctrl || m.alt) {
        c.to_string()
    } else if !text.is_empty() {
        text.clone()
    } else {
        return Act::Ignore;
    };
    let text = if m.ctrl || m.alt || m.logo || !name.is_empty() { String::new() } else { text };
    Act::Native { key, text, ctrl: m.ctrl, shift: m.shift, alt: m.alt }
}
