//! Where frames go: a real screen, a window for development, or nowhere.

mod drm;
mod headless;
mod nested;

use std::{
    collections::{BTreeMap, HashMap},
    time::{Duration, Instant},
};

use anyhow::Result;
use smithay::{
    backend::{
        allocator::{Fourcc, dmabuf::Dmabuf},
        renderer::{
            Bind, ExportMem, Offscreen,
            damage::OutputDamageTracker,
            pixman::PixmanRenderer,
        },
    },
    output::{Mode, Output, PhysicalProperties, Subpixel},
    reexports::{
        calloop::{
            EventLoop,
            timer::{TimeoutAction, Timer},
        },
        pixman::Image,
        wayland_server::Display,
    },
    utils::{Buffer, Rectangle, Size, Transform},
};

use porthole_ipc::{Display as Choice, Event, Look, Monitor};

use crate::{
    Options,
    desk::Desk,
    draw::Draw,
    render::{BACK, Pictures},
    server::Server,
    state::{Porthole, Stats},
    wayland::Wayland,
};

pub trait Backend {
    /// Draws a frame. Returns whether it is on its way to the screen, in which case [`Porthole::presented`] follows.
    fn draw(&mut self, p: &mut Porthole) -> Result<bool>;

    /// Whether a buffer of an app can be shown.
    fn import(&mut self, _: &Dmabuf) -> bool {
        false
    }

    /// Uses the monitor and the mode that were chosen, or the best there is. `None` if it can't choose.
    fn show(&mut self, _: &Choice) -> Result<Option<Shown>> {
        Ok(None)
    }

    /// A picture of everything, if it takes the graphics card to make one.
    fn shot(&mut self, _: &Porthole) -> Result<Option<Vec<u8>>> {
        Ok(None)
    }

    /// Goes to another virtual terminal.
    fn switch(&mut self, _: i32) {}

    /// Whether the screen waits for the window in front, and whether that is shown without a copy.
    fn how(&self) -> (bool, bool) {
        (false, false)
    }
}

pub struct Shown {
    pub all: Vec<Monitor>,
    pub monitor: String,
    pub mode: porthole_ipc::Mode,
    /// Width in millimetres, 0 if unknown.
    pub mm: u32,
}

/// Pixels per unit that make text readable, in quarters.
fn readable(pixels: u32, mm: u32) -> f32 {
    let per_inch = pixels as f32 / (mm as f32 / 25.4);
    // Projectors and some televisions make up their size.
    if !(40.0..400.0).contains(&per_inch) {
        return 1.0;
    }
    ((per_inch / 110.0 * 4.0).round() / 4.0).clamp(1.0, 3.0)
}

/// At most so often is looked for something new to show.
const PAUSE: Duration = Duration::from_millis(1);

pub fn output(size: (u32, u32), name: &str, mm: (i32, i32), refresh: i32) -> Output {
    let o = Output::new(name.into(), PhysicalProperties { size: mm.into(), subpixel: Subpixel::Unknown, make: "Porthole".into(), model: name.into() });
    let mode = Mode { size: (size.0 as i32, size.1 as i32).into(), refresh };
    o.set_preferred(mode);
    o.change_current_state(Some(mode), Some(Transform::Normal), None, Some((0, 0).into()));
    o
}

pub fn run(o: Options) -> Result<()> {
    let mut events: EventLoop<'static, Porthole> = EventLoop::try_new()?;
    let display: Display<Porthole> = Display::new()?;
    let handle = events.handle();
    let (dh, backend, out, start): (_, Box<dyn Backend>, _, Box<dyn FnOnce(&mut Porthole) -> Result<()>>) = match o.mode {
        crate::Mode::Headless(w, h, rate) => {
            let (b, out, start) = headless::new((w, h, rate), o.gpu.as_deref())?;
            (display.handle(), Box::new(b), out, start)
        }
        crate::Mode::Nested => {
            let (b, out, start) = nested::new(&handle)?;
            (display.handle(), Box::new(b), out, start)
        }
        crate::Mode::Drm => {
            let (b, out, start) = drm::new(&handle)?;
            (display.handle(), b, out, start)
        }
    };
    let size = out.current_mode().expect("set by the backend").size;
    let server = Server::new(&handle, &o.socket, o.test)?;
    let now = Instant::now();
    let mut p = Porthole {
        wl: Wayland::new(display, &handle, out)?,
        handle,
        display: dh,
        desk: Desk::new((size.w as u32, size.h as u32), o.scale.unwrap_or(1.0)),
        server,
        surfaces: BTreeMap::new(),
        locals: BTreeMap::new(),
        next_local: 0,
        serial: 0,
        focus: None,
        launcher: false,
        // Nothing can be used before a session says so.
        stalled: false,
        frozen: Some("Starting…".into()),
        tell_frozen: false,
        at: (size.w as f64 / 2.0, size.h as f64 / 2.0),
        drag: None,
        hover: None,
        over: None,
        cursor: porthole_ipc::Cursor::Default,
        client_cursor: smithay::input::pointer::CursorImageStatus::default_named(),
        unplaced: vec![],
        decor: HashMap::new(),
        draw: Draw::new(),
        dim: Default::default(),
        clicks: (now, (0.0, 0.0), 0),
        chosen: None,
        overlay: (12.0, 12.0),
        super_alone: false,
        repeat: None,
        clipboard: None,
        shots: vec![],
        stats: Stats::default(),
        watch: None,
        dirty: true,
        busy: false,
        idle: false,
        told: None,
        stopping: false,
        backend: Some(backend),
        choice: Choice::default(),
        vrr: true,
        scale: o.scale,
        monitors: None,
        stepped: now,
        start: now,
    };
    start(&mut p)?;
    p.look();
    tracing::info!("ready at {}x{} on {}", size.w, size.h, o.socket.display());
    let mut wait = None;
    while !p.stopping {
        events.dispatch(wait, &mut p)?;
        p.drop_broken();
        p.pace();
        p.wl.popups.cleanup();
        if p.dirty && !p.busy {
            p.next_frame();
        }
        wait = p.server.flush().then_some(Duration::from_millis(4)).or(p.watch.is_some().then_some(Duration::from_millis(200)));
        p.display.flush_clients()?;
    }
    let _ = std::fs::remove_file(&o.socket);
    Ok(())
}

impl Porthole {
    /// Makes the screen what was chosen, as far as what is plugged in allows it.
    pub fn look(&mut self) {
        let Some(mut b) = self.backend.take() else { return };
        let r = b.show(&self.choice);
        self.backend = Some(b);
        // A frame that was on its way to the old mode never arrives.
        (self.busy, self.dirty) = (false, true);
        let s = match r {
            Ok(Some(s)) => s,
            Ok(None) => return,
            Err(e) => return tracing::error!("the screen stays as it is: {e:#}"),
        };
        let scale = self.choice.scale.or(self.scale).unwrap_or_else(|| readable(s.mode.w, s.mm)).clamp(0.5, 4.0);
        let size = (s.mode.w as f32, s.mode.h as f32);
        if (self.desk.screen, self.desk.scale) != (size, scale) {
            tracing::info!("{} at {}x{}, {:.2} Hz, {scale} pixels per unit", s.monitor, s.mode.w, s.mode.h, s.mode.rate as f32 / 1000.0);
            self.desk.scale = scale;
            (self.at.0, self.at.1) = (self.at.0.min(size.0 as f64 - 1.0), self.at.1.min(size.1 as f64 - 1.0));
            self.drag = None;
            self.resized(s.mode.w, s.mode.h);
        }
        let now = Some((s.all, Look { monitor: s.monitor, mode: s.mode, scale }));
        if self.monitors != now {
            self.monitors = now;
            self.tell_monitors();
        }
    }

    pub fn tell_monitors(&mut self) {
        if let Some((all, look)) = self.monitors.clone() {
            self.tell(Event::Monitors { all, look });
        }
    }

    fn next_frame(&mut self) {
        let now = Instant::now();
        let dt = (now - self.stepped).as_secs_f32().min(0.05);
        self.stepped = now;
        self.dirty = false;
        self.send_places();
        let mut more = false;
        let ids: Vec<u64> = self.surfaces.keys().copied().collect();
        for id in ids {
            let (scrolled, m) = self.surfaces.get_mut(&id).unwrap().step(now, dt);
            more |= m;
            for (key, to) in scrolled {
                self.server.to_surface(id, &porthole_ipc::ToSurface::Scrolled { key, to });
            }
        }
        self.paint_decor();
        let mut b = self.backend.take().expect("put back after every frame");
        let drawn = b.draw(self);
        self.backend = Some(b);
        self.busy = true;
        match drawn {
            Ok(true) => {
                self.dirty |= more;
                self.stats.frames += 1;
                let ms = |t: Instant| t.elapsed().as_secs_f32() * 1000.0;
                self.stats.draw.push(ms(now));
                let wait = self.stats.came.take().map(ms);
                self.stats.waits.extend(wait);
                if let Some(w) = &mut self.watch {
                    w.shown += 1;
                    w.worst[1] = w.worst[1].max(wait.unwrap_or(0.0));
                    w.worst[2] = w.worst[2].max(ms(now));
                }
                if let Some(i) = self.stats.input.take() {
                    self.stats.input_to_frame.push(i.elapsed().as_secs_f32() * 1000.0);
                }
            }
            Ok(false) => {
                // What changed can't be seen, such as a hidden pointer. A picture that comes right after it must not
                // wait for anything, or games would be shown at uneven times.
                self.stats.came = None;
                self.after(PAUSE, |p| p.busy = false);
                if !std::mem::replace(&mut self.idle, true) {
                    self.after(self.period(), |p| {
                        p.idle = false;
                        p.shown();
                    });
                }
                if more {
                    self.after(self.period(), |p| p.dirty = true);
                }
            }
            Err(e) => {
                tracing::warn!("no frame: {e:#}");
                self.dirty = true;
                self.later(Duration::from_millis(200));
            }
        }
        if !self.shots.is_empty() {
            for (id, path) in std::mem::take(&mut self.shots) {
                let m = match self.shot(&path) {
                    Ok(()) => porthole_ipc::ToTest::Done,
                    Err(e) => porthole_ipc::ToTest::Error(format!("{e:#}")),
                };
                self.server.to_test(id, &m);
            }
        }
    }

    fn after(&self, d: Duration, mut f: impl FnMut(&mut Self) + 'static) {
        let _ = self.handle.insert_source(Timer::from_duration(d), move |_, _, p| {
            f(p);
            TimeoutAction::Drop
        });
    }

    /// Time between two frames of the screen.
    pub fn period(&self) -> Duration {
        Duration::from_secs_f64(1000.0 / self.rate() as f64)
    }

    fn rate(&self) -> u32 {
        self.wl.output.current_mode().map_or(60_000, |m| m.refresh.max(1000) as u32)
    }

    /// The frame will be on the screen after this time.
    pub fn later(&mut self, d: Duration) {
        self.after(d, |p| p.presented());
    }

    /// The last frame is on the screen, and there is room for another.
    pub fn presented(&mut self) {
        self.busy = false;
        self.shown();
    }

    /// Says how fast everything is, if it is time and someone wants to know.
    fn pace(&mut self) {
        let Some(w) = &mut self.watch else { return };
        let Some(t) = w.since.map(|s| s.elapsed().as_secs_f32()) else { return w.since = Some(Instant::now()) };
        if t < 1.0 {
            return;
        }
        // A window that has stopped has no later picture to measure from.
        let still = w.last.map_or(0.0, |l| l.elapsed().as_secs_f32() * 1000.0);
        let w = std::mem::replace(w, crate::state::Watch { since: Some(Instant::now()), last: w.last, ..Default::default() });
        let local = self.desk.order().first().is_some_and(|w| matches!(w.kind, porthole_ipc::WinKind::Local(_)));
        let (vrr, direct) = self.backend.as_ref().map_or((false, false), |b| b.how());
        let pace = porthole_ipc::Pace {
            shown: w.shown as f32 / t,
            drawn: local.then_some(w.drawn as f32 / t),
            gap: if local { w.worst[0].max(still.min(t * 1000.0)) } else { 0.0 },
            wait: w.worst[1],
            draw: w.worst[2],
            rate: self.rate(),
            vrr,
            direct,
        };
        self.tell(Event::Pace(pace));
    }

    fn shown(&mut self) {
        self.send_frames();
        self.tell_frozen_shown();
    }

    /// Draws everything once more, into a file.
    fn shot(&mut self, path: &str) -> Result<()> {
        let mut b = self.backend.take().expect("put back after every use");
        let data = b.shot(self);
        self.backend = Some(b);
        let mut data = match data? {
            Some(d) => d,
            None => self.drawn()?,
        };
        data.iter_mut().skip(3).step_by(4).for_each(|a| *a = 255);
        let Some(size) = tiny_skia::IntSize::from_wh(self.desk.screen.0 as u32, self.desk.screen.1 as u32) else { anyhow::bail!("no size") };
        tiny_skia::Pixmap::from_vec(data, size).ok_or_else(|| anyhow::anyhow!("a picture of another size"))?.save_png(path)?;
        Ok(())
    }

    fn drawn(&self) -> Result<Vec<u8>> {
        let mut r = PixmanRenderer::new()?;
        let (w, h) = (self.desk.screen.0 as i32, self.desk.screen.1 as i32);
        let mut image: Image<'static, 'static> = r.create_buffer(Fourcc::Abgr8888, Size::<i32, Buffer>::from((w, h)))?;
        let e = self.elements(&mut r, &mut Pictures::default(), Instant::now(), true);
        let mut fb = r.bind(&mut image)?;
        OutputDamageTracker::new((w, h), 1.0, Transform::Normal).render_output(&mut r, &mut fb, 0, &e, BACK)?;
        let map = r.copy_framebuffer(&fb, Rectangle::from_size((w, h).into()), Fourcc::Abgr8888)?;
        Ok(r.map_texture(&map)?.to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::readable;

    #[test]
    fn text_is_readable() {
        // A 24 inch and a 27 inch office screen, a 4K one, a small laptop, a television and a liar.
        for (w, mm, k) in [(1920, 531, 1.0), (2560, 597, 1.0), (3840, 597, 1.5), (2560, 286, 2.0), (3840, 1210, 1.0), (1920, 16, 1.0), (1280, 0, 1.0)] {
            assert_eq!(readable(w, mm), k, "{w} pixels on {mm} mm");
        }
    }
}
