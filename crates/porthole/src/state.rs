//! Everything Porthole knows, and what follows from a change to it.

use std::{
    collections::{BTreeMap, HashMap},
    time::Instant,
};

use porthole_ipc::{Cursor, Display, Event, FromSession, Info, Look, Monitor, Rect, State, Target, ToSession, ToSurface, ToTest, WinKind};
use smithay::{
    backend::renderer::element::{Id, memory::MemoryRenderBuffer},
    backend::renderer::utils::CommitCounter,
    desktop::Window,
    input::{keyboard::KeyboardHandle, pointer::CursorImageStatus},
    reexports::{
        calloop::LoopHandle,
        wayland_protocols::xdg::shell::server::xdg_toplevel,
        wayland_server::{DisplayHandle, protocol::wl_surface::WlSurface},
    },
    utils::SERIAL_COUNTER,
    wayland::{fractional_scale::with_fractional_scale, seat::WaylandFocus},
};

use crate::{
    backend::Backend,
    desk::{Desk, Edges},
    draw::{BAR, Btn, Draw},
    server::Server,
    surface::Surface,
    wayland::Wayland,
};

/// Who has the keyboard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Focus {
    Window(u64),
    Launcher,
    Recovery,
}

/// What the pressed mouse button is doing.
#[derive(Clone, Copy, Debug)]
pub enum Drag {
    Move { window: u64, from: (f32, f32), start: Rect, moved: bool },
    Resize { window: u64, from: (f32, f32), start: Rect, edges: Edges },
    Button { window: u64, btn: Btn },
    MoveHere { window: u64 },
    /// Held inside of a surface, which hears about it until the button is let go.
    Surface(u64),
    Overlay { from: (f32, f32), start: (f32, f32) },
}

/// A picture that belongs to a window, and what it was made from.
#[derive(Default)]
pub struct Decor {
    pub bar: Option<(BarKey, MemoryRenderBuffer)>,
    pub body: Option<(BodyKey, MemoryRenderBuffer)>,
    pub fill: Fill,
    pub edge: Fill,
}

pub type BarKey = (String, i32, u32, bool, Option<Btn>, bool);
pub type BodyKey = (String, String, Option<String>, i32, i32, u32, bool);

/// Identity of a plain rectangle, for damage tracking.
pub struct Fill {
    pub id: Id,
    pub commit: CommitCounter,
}

impl Default for Fill {
    fn default() -> Self {
        Self { id: Id::new(), commit: CommitCounter::default() }
    }
}

/// A Wayland window of this PC.
pub struct Local {
    pub window: Window,
    pub run: u64,
    pub title: String,
    /// It has drawn something, and the session knows of it.
    pub open: bool,
    /// We draw its title bar.
    pub decorated: bool,
    pub sent: Option<(i32, i32, State, bool)>,
    /// What it asked to be before it was on the desk, as games do.
    pub want: Option<State>,
    /// The size of the whole screen, if its last picture had that.
    pub covers: Option<(i32, i32)>,
}

#[derive(Default)]
pub struct Stats {
    pub frames: u64,
    pub input_to_frame: Vec<f32>,
    pub draw: Vec<f32>,
    /// The first input since the last frame.
    pub input: Option<Instant>,
    pub waits: Vec<f32>,
    /// When the first picture of a Wayland window came that isn't on the screen yet.
    pub came: Option<Instant>,
}

/// What [`porthole_ipc::Pace`] is made from.
#[derive(Default)]
pub struct Watch {
    pub since: Option<Instant>,
    pub shown: u32,
    pub drawn: u32,
    pub last: Option<Instant>,
    /// Milliseconds: between pictures, until they were shown, and to put them together.
    pub worst: [f32; 3],
}

pub struct Porthole {
    pub handle: LoopHandle<'static, Porthole>,
    pub display: DisplayHandle,
    pub wl: Wayland,
    pub desk: Desk,
    pub server: Server,
    pub surfaces: BTreeMap<u64, Surface>,
    pub locals: BTreeMap<u64, Local>,
    pub next_local: u64,
    pub serial: u64,
    pub focus: Option<Focus>,
    pub launcher: bool,
    pub frozen: Option<String>,
    /// The server takes long to answer.
    pub stalled: bool,
    /// Tell the session once a frozen frame is on the screen.
    pub tell_frozen: bool,
    pub at: (f64, f64),
    pub drag: Option<Drag>,
    pub hover: Option<(u64, Option<Btn>)>,
    /// Surface under the pointer.
    pub over: Option<u64>,
    pub cursor: Cursor,
    pub client_cursor: CursorImageStatus,
    /// Windows whose new place the session doesn't know yet.
    pub unplaced: Vec<u64>,
    pub decor: HashMap<u64, Decor>,
    pub draw: Draw,
    pub dim: Fill,
    pub clicks: (Instant, (f64, f64), u8),
    /// The launcher, if the last click was in it.
    pub chosen: Option<u64>,
    pub super_alone: bool,
    pub repeat: Option<smithay::reexports::calloop::RegistrationToken>,
    pub clipboard: Option<String>,
    pub shots: Vec<(u64, String)>,
    pub stats: Stats,
    /// Someone wants to know how fast everything is.
    pub watch: Option<Watch>,
    /// Something changed that the screen doesn't show yet.
    pub dirty: bool,
    /// A frame is on its way to the screen.
    pub busy: bool,
    /// Nothing went to the screen, but whoever waits for a frame will still get one soon.
    pub idle: bool,
    /// Where in which Wayland surface the pointer was last said to be.
    pub told: Option<(WlSurface, smithay::utils::Point<f64, smithay::utils::Logical>)>,
    pub stopping: bool,
    pub backend: Option<Box<dyn Backend>>,
    /// How the session wants the monitors to be used.
    pub choice: Display,
    /// Whether the screen may wait for a window that is alone on it. Some monitors get brighter and darker with that.
    pub vrr: bool,
    /// From the command line, unless the session says otherwise.
    pub scale: Option<f32>,
    /// `None` where there is nothing to choose.
    pub monitors: Option<(Vec<Monitor>, Look)>,
    pub stepped: Instant,
    pub start: Instant,
    /// Where the overlay is, in units of the screen.
    pub overlay: (f32, f32),
}

impl Porthole {
    pub fn tell(&mut self, event: Event) -> u64 {
        self.serial += 1;
        let m = ToSession { serial: self.serial, event };
        self.server.to_session(&m);
        self.serial
    }

    pub fn keyboard(&self) -> KeyboardHandle<Self> {
        self.wl.seat.get_keyboard().expect("made with the seat")
    }

    pub fn surface(&self, t: Target) -> Option<(u64, &Surface)> {
        self.surfaces.iter().find(|s| s.1.target == t).map(|s| (*s.0, s.1))
    }

    // ---- The session --------------------------------------------------------------------------------------------------

    pub fn session(&mut self, m: FromSession) {
        match m {
            FromSession::View(v) => {
                let switched = v.space != self.desk.view.space;
                self.desk.apply(v);
                if switched {
                    self.drag = None;
                }
                self.arrange();
                for w in self.desk.view.windows.clone() {
                    if let WinKind::Local(l) = w.kind
                        && let Some(state) = self.locals.get_mut(&l).and_then(|l| l.want.take())
                    {
                        self.set_state(w.id, state);
                    }
                }
            }
            FromSession::Focus(id) => self.set_focus(Some(Focus::Window(id))),
            FromSession::Freeze(why) => self.freeze(why),
            FromSession::Listen { run, path } => self.listen(run, &path),
            FromSession::Unlisten { run } => self.unlisten(run),
            FromSession::Stalled(on) => self.stalled = on,
            FromSession::Display(d) => {
                self.choice = d;
                self.look();
            }
            FromSession::Vrr(on) => self.vrr = on,
            FromSession::Watch(on) => {
                if self.watch.is_some() != on {
                    self.watch = on.then(Watch::default);
                }
            }
            FromSession::CloseLocal { local } => {
                if let Some(t) = self.locals.get(&local).and_then(|l| l.window.toplevel()) {
                    t.send_close();
                }
            }
        }
        self.dirty = true;
    }

    pub fn session_joined(&mut self) {
        let (w, h) = self.desk.room();
        self.tell(Event::Screen { w, h });
        self.tell_monitors();
        for (local, l) in self.locals.iter().filter(|l| l.1.open).map(|(k, l)| (*k, (l.run, l.title.clone(), size(&l.window, l.decorated)))).collect::<Vec<_>>() {
            self.tell(Event::Opened { run: l.0, local, title: l.1, size: l.2 });
        }
    }

    pub fn freeze(&mut self, why: Option<String>) {
        if self.frozen.is_some() == why.is_some() {
            self.frozen = why;
            return;
        }
        tracing::info!("{}", if why.is_some() { "frozen" } else { "thawed" });
        self.tell_frozen = why.is_some();
        self.frozen = why;
        self.dirty = true;
        self.drag = None;
        self.leave();
        self.stop_repeat();
        if self.frozen.is_some() {
            self.launcher = false;
            self.set_focus(Some(Focus::Recovery));
        } else {
            self.focus = None;
        }
        self.arrange();
        self.motion(None);
    }

    // ---- Consequences -------------------------------------------------------------------------------------------------

    /// Sends everyone their size and state, after anything that may have changed them.
    pub fn arrange(&mut self) {
        self.dirty = true;
        let gone = |s: &Self| match s.focus {
            Some(Focus::Window(id)) => s.desk.get(id).is_none_or(|w| w.state == State::Minimized),
            Some(Focus::Launcher) => !s.launcher,
            Some(Focus::Recovery) => s.frozen.is_none(),
            None => true,
        };
        if gone(self) {
            let next = if self.frozen.is_some() { Some(Focus::Recovery) } else { self.desk.order().first().map(|w| Focus::Window(w.id)) };
            if next != self.focus {
                self.set_focus(next);
            }
        }
        let ids: Vec<u64> = self.surfaces.keys().copied().collect();
        for id in ids {
            let (r, k, visible) = self.place(id);
            let s = self.surfaces.get_mut(&id).unwrap();
            let conf = (r.w / k, r.h / k, k, visible);
            if s.sent != Some(conf) {
                s.sent = Some(conf);
                self.server.to_surface(id, &ToSurface::Configure { w: conf.0, h: conf.1, scale: k, visible });
            }
            let s = self.surfaces.get_mut(&id).unwrap();
            let active = visible && match (self.focus, s.target) {
                (Some(Focus::Window(a)), Target::Window(b)) => a == b,
                (Some(Focus::Launcher), Target::Launcher) | (Some(Focus::Recovery), Target::Recovery) => true,
                _ => false,
            };
            if s.active != active {
                s.active = active;
                self.server.to_surface(id, &ToSurface::Active(active));
            }
        }
        let k = self.desk.zoom();
        for w in self.desk.view.windows.clone() {
            let WinKind::Local(id) = w.kind else { continue };
            let f = self.desk.frame(&w);
            let active = self.focus == Some(Focus::Window(w.id));
            let Some(l) = self.locals.get_mut(&id) else { continue };
            let bar = if l.decorated && w.state != State::Fullscreen { BAR } else { 0.0 };
            let conf = (f.w.round() as i32, (f.h - bar).round().max(1.0) as i32, w.state, active);
            if l.sent == Some(conf) || w.state == State::Minimized {
                continue;
            }
            // Its own first size stands until the user changes it.
            let first = l.sent.is_none() && w.state == State::Normal;
            l.sent = Some(conf);
            let Some(t) = l.window.toplevel() else { continue };
            t.with_pending_state(|s| {
                use xdg_toplevel::State as X;
                s.size = if first { s.size } else { Some((conf.0, conf.1).into()) };
                for (on, x) in [(active, X::Activated), (w.state == State::Maximized, X::Maximized), (w.state == State::Fullscreen, X::Fullscreen)] {
                    if on { s.states.set(x) } else { s.states.unset(x) };
                }
            });
            // Below one, some programs make up for it with a larger window. Shrinking their picture is up to us.
            smithay::wayland::compositor::with_states(t.wl_surface(), |s| with_fractional_scale(s, |f| f.set_preferred_scale(k.max(1.0) as f64)));
            if t.is_initial_configure_sent() {
                t.send_pending_configure();
            }
        }
        let desk = &self.desk;
        self.decor.retain(|id, _| desk.get(*id).is_some());
    }

    /// Where a surface is on the screen, in pixels, the size of its unit, and whether it can be seen.
    pub fn place(&self, id: u64) -> (Rect, f32, bool) {
        let Some(s) = self.surfaces.get(&id) else { return (Rect::default(), 1.0, false) };
        let (k, (sw, sh)) = (self.desk.scale, self.desk.screen);
        let panel = self.desk.panel();
        let (w, h) = ((s.want.0 * k).min(sw).round(), (s.want.1 * k).min(sh).round());
        match s.target {
            Target::Window(id) => match self.desk.get(id) {
                Some(w) => (self.body(w), self.desk.zoom(), w.state != State::Minimized),
                None => (s.sent.map_or(Rect::default(), |c| Rect::new(0.0, 0.0, c.0 * c.2, c.1 * c.2)), s.sent.map_or(k, |c| c.2), false),
            },
            Target::Panel => (panel, k, self.has_panel()),
            Target::Launcher => (Rect::new((8.0 * k).round(), (panel.y - h - 8.0 * k).max(0.0).round(), w, h.min(panel.y)), k, self.launcher),
            Target::Notices => (Rect::new(sw - w, 0.0, w, h.min(panel.y)), k, true),
            // Its height is room it may not use, so only a part of that has to stay on the screen.
            Target::Overlay => {
                let (x, y) = (self.overlay.0 * k, self.overlay.1 * k);
                (Rect::new(x.min(sw - w).max(0.0).round(), y.min(sh - 60.0 * k).max(0.0).round(), w, h), k, self.frozen.is_none())
            }
            Target::Recovery => (Rect::new(((sw - w) / 2.0).round(), ((sh - h) / 2.0).round(), w, h), k, self.frozen.is_some()),
        }
    }

    /// Whether the bar at the bottom can be seen. The launcher brings it along, as it is the way out of a game.
    pub fn has_panel(&self) -> bool {
        self.launcher || self.desk.order().first().is_none_or(|w| w.state != State::Fullscreen)
    }

    /// The window of this PC that has the whole screen to itself, such as a game.
    pub fn alone(&self) -> bool {
        !self.has_panel() && self.frozen.is_none() && self.desk.order().first().is_some_and(|w| matches!(w.kind, WinKind::Local(_)))
    }

    /// Whether a window has a title bar of ours.
    pub fn has_bar(&self, w: &porthole_ipc::Win) -> bool {
        w.state != State::Fullscreen
            && match w.kind {
                WinKind::Local(l) => self.locals.get(&l).is_none_or(|l| l.decorated),
                _ => true,
            }
    }

    /// A whole window on the screen. A Wayland window has the size it chose.
    pub fn frame(&self, w: &porthole_ipc::Win) -> Rect {
        if w.state == State::Fullscreen {
            // Exactly, or it would need another copy to be shown.
            return Rect::new(0.0, 0.0, self.desk.screen.0, self.desk.screen.1);
        }
        let mut f = self.desk.frame(w);
        let resizing = matches!(self.drag, Some(Drag::Resize { window, .. }) if window == w.id);
        if let WinKind::Local(l) = w.kind
            && w.state == State::Normal
            && !resizing
            && let Some(l) = self.locals.get(&l)
        {
            (f.w, f.h) = size(&l.window, l.decorated);
        }
        self.desk.to_screen(f)
    }

    /// A window without its bar, on the screen.
    pub fn body(&self, w: &porthole_ipc::Win) -> Rect {
        let f = self.frame(w);
        let bar = if self.has_bar(w) { (BAR * self.desk.zoom()).round() } else { 0.0 };
        Rect::new(f.x, f.y + bar, f.w, (f.h - bar).max(1.0))
    }

    pub fn set_focus(&mut self, to: Option<Focus>) {
        let to = if self.frozen.is_some() { Some(Focus::Recovery) } else { to };
        self.dirty = true;
        self.stop_repeat();
        self.focus = to;
        let target = match to {
            Some(Focus::Window(id)) => self.desk.get(id).and_then(|w| self.wayland_of(w)),
            _ => None,
        };
        let k = self.keyboard();
        if k.current_focus() != target {
            k.set_focus(self, target, SERIAL_COUNTER.next_serial());
        }
        self.arrange();
    }

    pub fn wayland_of(&self, w: &porthole_ipc::Win) -> Option<WlSurface> {
        let WinKind::Local(l) = w.kind else { return None };
        Some(self.locals.get(&l)?.window.wl_surface()?.into_owned())
    }

    /// Brings a window to the front and gives it the keyboard.
    pub fn raise(&mut self, id: u64) {
        let top = self.desk.top();
        if self.focus != Some(Focus::Window(id)) || self.desk.get(id).is_some_and(|w| w.z < top || w.state == State::Minimized) {
            let serial = self.tell(Event::Raise { window: id });
            self.desk.change(id, serial, |w| {
                w.z = top + 1;
                if w.state == State::Minimized {
                    w.state = State::Normal;
                }
            });
        }
        self.set_focus(Some(Focus::Window(id)));
    }

    pub fn set_state(&mut self, id: u64, state: State) {
        let serial = self.tell(Event::SetState { window: id, state });
        self.desk.change(id, serial, |w| w.state = state);
        self.arrange();
    }

    pub fn set_launcher(&mut self, open: bool) {
        if self.launcher == open || self.frozen.is_some() {
            return;
        }
        self.launcher = open;
        self.set_focus(open.then_some(Focus::Launcher));
    }

    pub fn shell(&mut self, command: &str, arg: &str) {
        match (command, arg) {
            ("toggle", "launcher") => self.set_launcher(!self.launcher),
            ("close", "launcher") => self.set_launcher(false),
            ("drag", "overlay") => {
                // Only while the button that started this is still down on it.
                if let Some((id, r)) = self.surface(Target::Overlay).map(|(id, _)| (id, self.place(id).0))
                    && matches!(self.drag, Some(Drag::Surface(s)) if s == id)
                {
                    let k = self.desk.scale;
                    self.drag = Some(Drag::Overlay { from: (self.at.0 as f32, self.at.1 as f32), start: (r.x / k, r.y / k) });
                }
            }
            _ => tracing::warn!("no shell command {command} {arg}"),
        }
    }

    /// Tells the session where windows went, once per frame rather than once per motion.
    pub fn send_places(&mut self) {
        for id in std::mem::take(&mut self.unplaced) {
            if let Some(rect) = self.desk.get(id).map(|w| w.rect) {
                let serial = self.tell(Event::Place { window: id, rect });
                self.desk.change(id, serial, |_| {});
            }
        }
    }

    pub fn resized(&mut self, w: u32, h: u32) {
        self.desk.screen = (w as f32, h as f32);
        let (w, h) = self.desk.room();
        self.tell(Event::Screen { w, h });
        self.arrange();
    }

    pub fn info(&self) -> ToTest {
        ToTest::Info(Info {
            screen: (self.desk.screen.0 as u32, self.desk.screen.1 as u32),
            frozen: self.frozen.clone(),
            space: self.desk.view.space,
            windows: self.desk.order().iter().map(|w| (w.id, w.title.clone(), self.frame(w))).collect(),
            surfaces: self.surfaces.values().filter(|s| s.is_drawn()).count(),
            frames: self.stats.frames,
            input_to_frame: last(&self.stats.input_to_frame),
            draw: last(&self.stats.draw),
            launcher: self.launcher,
            waits: last(&self.stats.waits),
        })
    }
}

/// As many as fit in one message.
fn last(v: &[f32]) -> Vec<f32> {
    v[v.len().saturating_sub(10_000)..].to_vec()
}

/// Size of a Wayland window with its bar.
pub fn size(w: &Window, decorated: bool) -> (f32, f32) {
    let g = w.geometry().size;
    (g.w.max(1) as f32, g.h.max(1) as f32 + if decorated { BAR } else { 0.0 })
}
