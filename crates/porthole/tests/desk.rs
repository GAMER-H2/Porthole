//! Runs the real compositor without a screen, with this test as the session, a surface and the user.

use std::{
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use porthole_ipc::*;

#[path = "common/game.rs"]
mod game;
use game::Game;

struct Rig {
    dir: PathBuf,
    child: Child,
    apps: Vec<Child>,
    session: Conn,
    user: Conn,
}

fn until<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(t) = f() {
            return t;
        }
        assert!(start.elapsed() < Duration::from_secs(10), "waited too long for {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn next<T: serde::de::DeserializeOwned>(c: &mut Conn, what: &str) -> T {
    until(what, || c.recv().unwrap().map(|m| m.0))
}

impl Rig {
    fn new(name: &str) -> Self {
        Self::sized(name, "800x644")
    }

    fn sized(name: &str, size: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("porthole-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("p.sock");
        let child = Command::new(env!("CARGO_BIN_EXE_porthole")).args(["--headless", size, "--test", "--socket"]).arg(&sock).spawn().unwrap();
        let session = until("the socket", || Conn::connect(&sock, Role::Session).ok());
        let user = Conn::connect(&sock, Role::Test).unwrap();
        let mut r = Self { dir, child, apps: vec![], session, user };
        assert_eq!(next::<ToSession>(&mut r.session, "the size").event, Event::Screen { w: 800, h: 600 });
        r
    }

    fn sock(&self) -> PathBuf {
        self.dir.join("p.sock")
    }

    fn act(&mut self, m: FromTest) -> ToTest {
        self.user.send(&m).unwrap();
        next(&mut self.user, "an answer")
    }

    fn info(&mut self) -> Info {
        let ToTest::Info(i) = self.act(FromTest::Info) else { panic!() };
        i
    }

    fn shot(&mut self, name: &str) -> tiny_skia::Pixmap {
        let path = self.dir.join(name);
        assert_eq!(self.act(FromTest::Shot { path: path.to_str().unwrap().into() }), ToTest::Done);
        if let Some(keep) = std::env::var_os("PORTHOLE_SHOTS") {
            std::fs::copy(&path, Path::new(&keep).join(name)).unwrap();
        }
        tiny_skia::Pixmap::load_png(path).unwrap()
    }

    fn view(&mut self, windows: Vec<Win>, seen: u64) {
        self.session.send(&FromSession::View(View { space: 1, size: (800.0, 600.0), windows, seen })).unwrap();
        self.info();
    }

    /// A window of a game in the space, and what the session calls it.
    fn game(&mut self, w: i32, h: i32) -> (Game, u64) {
        self.session.send(&FromSession::Freeze(None)).unwrap();
        let sock = self.dir.join("app.sock");
        self.session.send(&FromSession::Listen { run: 42, path: sock.to_str().unwrap().into() }).unwrap();
        self.info();
        let mut g = Game::new(&sock);
        g.draw(w, h);
        let o = self.event("a window", |e| matches!(e, Event::Opened { .. }));
        let Event::Opened { local, .. } = o.event else { panic!() };
        self.view(vec![win(1, WinKind::Local(local), [100.0, 100.0, w as f32, h as f32 + 34.0])], o.serial);
        (g, local)
    }

    /// Waits for an event, and passes over others.
    fn event(&mut self, what: &str, f: impl Fn(&Event) -> bool) -> ToSession {
        until(what, || self.session.recv::<ToSession>().unwrap().map(|m| m.0).filter(|m| f(&m.event)))
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        for c in self.apps.iter_mut().chain([&mut self.child]) {
            let _ = c.kill();
            let _ = c.wait();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn win(id: u64, kind: WinKind, r: [f32; 4]) -> Win {
    Win { id, title: format!("Window {id}"), kind, rect: Rect::new(r[0], r[1], r[2], r[3]), z: id, state: State::Normal }
}

/// A surface that is one colour all over.
fn surface(rig: &Rig, target: Target, size: (f32, f32), color: [u8; 4]) -> (Conn, Shared) {
    let mut c = Conn::connect(&rig.sock(), Role::Surface { target, size }).unwrap();
    let ToSurface::Configure { w, h, scale, .. } = next(&mut c, "a size") else { panic!() };
    let (pw, ph) = ((w * scale) as u32, (h * scale) as u32);
    let (mut m, fd) = Shared::create((pw * ph * 4) as usize).unwrap();
    unsafe { m.bytes_mut().chunks_mut(4).for_each(|p| p.copy_from_slice(&color)) };
    let layer = Layer { key: 1, parent: None, order: 0, x: 0.0, y: 0.0, w, h, viewport: None, scroll_to: None, opacity: 1.0, dx: 0.0, dy: 0.0, scale: 1.0, ms: 0.0, easing: [0.0; 4] };
    let paint = Paint { key: 1, fresh: true, w: pw, h: ph, scale, top: 0, damage: [0, 0, pw, ph] };
    c.send_with(&FromSurface::Commit { serial: 1, layers: vec![layer], paints: vec![paint], removed: vec![] }, vec![fd]).unwrap();
    until("the buffer to be read", || c.recv::<ToSurface>().unwrap().filter(|m| m.0 == ToSurface::Done { serial: 1 }));
    (c, m)
}

fn at(p: &tiny_skia::Pixmap, x: u32, y: u32) -> [u8; 3] {
    let c = p.pixel(x, y).unwrap();
    [c.red(), c.green(), c.blue()]
}

const RED: [u8; 4] = [200, 30, 30, 255];
const GREEN: [u8; 4] = [30, 200, 30, 255];

#[test]
fn a_native_window_is_shown_dragged_and_frozen() {
    let mut r = Rig::new("native");
    assert!(r.info().frozen.is_some(), "nothing works before the session says so");
    r.view(vec![win(7, WinKind::Native, [100.0, 100.0, 300.0, 200.0]), win(8, WinKind::Elsewhere { host: "Laptop".into(), icon: None }, [450.0, 80.0, 300.0, 300.0])], 0);
    let (mut s, _m) = surface(&r, Target::Window(7), (0.0, 0.0), RED);
    let (_rec, _m2) = surface(&r, Target::Recovery, (300.0, 100.0), GREEN);
    let p = r.shot("starting.png");
    assert_eq!(at(&p, 300, 300), [30, 200, 30], "the recovery tools are there from the start");
    r.session.send(&FromSession::Freeze(None)).unwrap();
    let p = r.shot("native.png");
    assert_eq!(at(&p, 120, 200), [200, 30, 30]);

    // Dragged by its bar. The pixels follow without a word from the session.
    r.act(FromTest::Move { x: 200.0, y: 115.0 });
    r.act(FromTest::Button { button: Button::Left, down: true });
    r.act(FromTest::Move { x: 260.0, y: 175.0 });
    let p = r.shot("dragged.png");
    assert_eq!(at(&p, 170, 340), [200, 30, 30]);
    assert_ne!(at(&p, 110, 200), [200, 30, 30]);
    let place = r.event("the new place", |e| matches!(e, Event::Place { .. }));
    assert_eq!(place.event, Event::Place { window: 7, rect: Rect::new(160.0, 160.0, 300.0, 200.0) });
    // Late news of the old place changes nothing, newer news does.
    r.view(vec![win(7, WinKind::Native, [100.0, 100.0, 300.0, 200.0])], place.serial - 1);
    assert_eq!(r.info().windows[0].2.x, 160.0);
    r.act(FromTest::Button { button: Button::Left, down: false });
    let i = r.info();
    assert_eq!(i.windows[0].2.x, 160.0);

    // Clicks arrive in the window's own units.
    until("quiet", || s.recv::<ToSurface>().unwrap().is_none().then_some(()));
    r.act(FromTest::Move { x: 170.0, y: 204.0 });
    r.act(FromTest::Button { button: Button::Left, down: true });
    let m = until("the click", || s.recv::<ToSurface>().unwrap().map(|m| m.0).filter(|m| matches!(m, ToSurface::Pointer { what: Pointer::Down { .. }, .. })));
    assert_eq!(m, ToSurface::Pointer { x: 10.0, y: 10.0, what: Pointer::Down { button: Button::Left, clicks: 1 } });
    r.act(FromTest::Button { button: Button::Left, down: false });
    r.act(FromTest::Key { code: 30, down: true });
    let m = until("the key", || s.recv::<ToSurface>().unwrap().map(|m| m.0).filter(|m| matches!(m, ToSurface::Key { .. })));
    assert_eq!(m, ToSurface::Key { key: "a".into(), text: "a".into(), ctrl: false, shift: false, alt: false });
    r.act(FromTest::Key { code: 30, down: false });

    r.session.send(&FromSession::Freeze(Some("Server lost".into()))).unwrap();
    r.event("the frozen frame", |e| *e == Event::Frozen);
    let p = r.shot("frozen.png");
    assert_eq!(at(&p, 300, 300), [30, 200, 30]);
    assert!(at(&p, 170, 210)[0] < 100, "the desk is dimmed");
    while s.recv::<ToSurface>().unwrap().is_some() {}
    r.act(FromTest::Move { x: 170.0, y: 210.0 });
    r.act(FromTest::Button { button: Button::Left, down: true });
    r.act(FromTest::Button { button: Button::Left, down: false });
    r.act(FromTest::Key { code: 30, down: true });
    r.act(FromTest::Key { code: 30, down: false });
    assert_eq!(s.recv::<ToSurface>().unwrap().map(|m| m.0), None, "apps hear nothing while frozen");
}

#[test]
fn placeholders_ask_to_move_here() {
    let mut r = Rig::new("placeholder");
    r.view(vec![win(8, WinKind::Elsewhere { host: "Laptop".into(), icon: None }, [200.0, 80.0, 300.0, 300.0])], 0);
    r.session.send(&FromSession::Freeze(None)).unwrap();
    // Middle of the button: half of the body, and 60 below that.
    let (x, y) = (350.0, 80.0 + 34.0 + 133.0 + 60.0);
    r.act(FromTest::Move { x, y });
    r.shot("placeholder.png");
    r.act(FromTest::Button { button: Button::Left, down: true });
    r.act(FromTest::Button { button: Button::Left, down: false });
    r.event("the wish", |e| *e == Event::MoveHere { window: 8 });
}

#[test]
fn a_double_click_in_the_launcher_stays_there() {
    let mut r = Rig::new("launcher");
    r.view(vec![win(7, WinKind::Native, [0.0, 0.0, 800.0, 600.0])], 0);
    let (mut s, _m) = surface(&r, Target::Window(7), (0.0, 0.0), RED);
    let (mut l, _m2) = surface(&r, Target::Launcher, (300.0, 400.0), GREEN);
    r.session.send(&FromSession::Freeze(None)).unwrap();
    r.info();
    let click = |r: &mut Rig| [true, false].map(|down| r.act(FromTest::Button { button: Button::Left, down }));
    let down = |c: &mut Conn| std::iter::from_fn(|| c.recv::<ToSurface>().unwrap()).any(|m| matches!(m.0, ToSurface::Pointer { what: Pointer::Down { .. }, .. }));
    let _ = [true, false].map(|down| r.act(FromTest::Key { code: 125, down }));
    assert!(r.info().launcher);
    r.act(FromTest::Move { x: 100.0, y: 400.0 });
    click(&mut r);
    l.send(&FromSurface::Shell { command: "close".into(), arg: "launcher".into() }).unwrap();
    until("it to close", || (!r.info().launcher).then_some(()));
    click(&mut r);
    assert!(down(&mut l) && !down(&mut s), "the second click reached the window below");
    std::thread::sleep(Duration::from_millis(450));
    click(&mut r);
    assert!(down(&mut s), "a later click is an ordinary one");
}

#[test]
fn the_overlay_is_above_everything_and_can_be_moved() {
    let mut r = Rig::new("overlay");
    let mut w = win(7, WinKind::Native, [0.0, 0.0, 800.0, 600.0]);
    w.state = State::Fullscreen;
    r.view(vec![w], 0);
    let (_s, _m) = surface(&r, Target::Window(7), (0.0, 0.0), RED);
    let (mut o, _m2) = surface(&r, Target::Overlay, (200.0, 100.0), GREEN);
    r.session.send(&FromSession::Freeze(None)).unwrap();
    r.info();
    let p = r.shot("overlay.png");
    assert_eq!([at(&p, 20, 20), at(&p, 300, 200), at(&p, 400, 630)], [GREEN, RED, RED].map(|c| [c[0], c[1], c[2]]));
    r.act(FromTest::Move { x: 50.0, y: 50.0 });
    r.act(FromTest::Button { button: Button::Left, down: true });
    o.send(&FromSurface::Shell { command: "drag".into(), arg: "overlay".into() }).unwrap();
    until("it to follow", || {
        r.act(FromTest::Move { x: 350.0, y: 230.0 });
        (at(&r.shot("overlay.png"), 320, 200) == [30, 200, 30]).then_some(())
    });
    r.act(FromTest::Button { button: Button::Left, down: false });
    let up = |c: &mut Conn| std::iter::from_fn(|| c.recv::<ToSurface>().unwrap()).any(|m| matches!(m.0, ToSurface::Pointer { what: Pointer::Up { .. }, .. }));
    assert!(up(&mut o));
    r.act(FromTest::Move { x: 50.0, y: 50.0 });
    assert_eq!(at(&r.shot("overlay.png"), 320, 200), [30, 200, 30], "it stays there");
}

#[test]
fn a_wayland_app_runs() {
    let mut r = Rig::new("wayland");
    r.session.send(&FromSession::Freeze(None)).unwrap();
    let sock = r.dir.join("app.sock");
    r.session.send(&FromSession::Listen { run: 42, path: sock.to_str().unwrap().into() }).unwrap();
    r.info();
    let app = Command::new("foot").args(["-o", "font=monospace:size=10", "sh", "-c", "echo hello; exec cat"]).env("WAYLAND_DISPLAY", &sock).env("XDG_RUNTIME_DIR", &r.dir).stderr(Stdio::null()).spawn();
    r.apps.push(app.expect("foot is needed for this test"));
    let o = r.event("a window", |e| matches!(e, Event::Opened { .. }));
    let Event::Opened { run: 42, local, size, .. } = o.event else { panic!("{o:?}") };
    let w = |z: f32| win(1, WinKind::Local(local), [40.0, 40.0, size.0 + z, size.1 + z]);
    r.view(vec![w(0.0)], o.serial);
    r.session.send(&FromSession::Focus(1)).unwrap();
    let before = r.shot("foot.png");
    for code in [35, 23, 28] {
        r.act(FromTest::Key { code, down: true });
        r.act(FromTest::Key { code, down: false });
    }
    until("the typed text", || (r.shot("foot-typed.png").data() != before.data()).then_some(()));
    // Its corner is pulled.
    let f = r.info().windows[0].2;
    r.act(FromTest::Move { x: (f.x + f.w + 1.0) as f64, y: (f.y + f.h + 1.0) as f64 });
    r.act(FromTest::Button { button: Button::Left, down: true });
    r.act(FromTest::Move { x: (f.x + f.w - 120.0) as f64, y: (f.y + f.h - 90.0) as f64 });
    std::thread::sleep(Duration::from_millis(300));
    r.act(FromTest::Button { button: Button::Left, down: false });
    let g = r.info().windows[0].2;
    assert!(g.w < f.w - 90.0 && g.h < f.h - 60.0, "{f:?} became {g:?}");
    r.shot("foot-small.png");
    r.session.send(&FromSession::CloseLocal { local }).unwrap();
    r.event("the end", |e| *e == Event::Closed { local });
}

#[test]
fn an_app_starts_as_large_as_it_asks() {
    let mut r = Rig::new("full");
    r.session.send(&FromSession::Freeze(None)).unwrap();
    let sock = r.dir.join("app.sock");
    r.session.send(&FromSession::Listen { run: 42, path: sock.to_str().unwrap().into() }).unwrap();
    r.info();
    for (how, state, size) in [("--fullscreen", State::Fullscreen, (800.0, 644.0)), ("--maximized", State::Maximized, (800.0, 600.0))] {
        let app = Command::new("foot").args([how, "sh", "-c", "exec cat"]).env("WAYLAND_DISPLAY", &sock).env("XDG_RUNTIME_DIR", &r.dir).stderr(Stdio::null()).spawn();
        r.apps.push(app.expect("foot is needed for this test"));
        let o = r.event("a window", |e| matches!(e, Event::Opened { .. }));
        let Event::Opened { local, size: first, .. } = o.event else { panic!("{o:?}") };
        // It would have a bar if it were an ordinary window.
        let bar = if state == State::Fullscreen { 34.0 } else { 0.0 };
        assert_eq!((first.0, first.1 - bar), size, "{how} was too late for its first picture");
        r.view(vec![win(local, WinKind::Local(local), [40.0, 40.0, 300.0, 200.0])], o.serial);
        r.event("its state", |e| *e == Event::SetState { window: local, state });
        let f = r.info().windows[0].2;
        assert_eq!((f.x, f.y, f.w, f.h), (0.0, 0.0, size.0, size.1));
        r.session.send(&FromSession::CloseLocal { local }).unwrap();
        r.event("the end", |e| *e == Event::Closed { local });
    }
}

#[test]
fn a_game_that_holds_the_pointer_hears_of_no_jumps() {
    let mut r = Rig::new("pointer");
    let (mut g, _) = r.game(400, 300);
    // Its content begins below its bar.
    r.act(FromTest::Move { x: 150.0, y: 184.0 });
    assert_eq!(g.heard(), ["enter 50 50"]);
    let click = |r: &mut Rig| [true, false].map(|down| r.act(FromTest::Button { button: Button::Left, down }));
    click(&mut r);
    assert_eq!(g.heard(), ["Value(Pressed)", "Value(Released)"]);

    let l = g.lock();
    g.hint(&l, 200.0, 150.0);
    r.act(FromTest::Move { x: 700.0, y: 600.0 });
    click(&mut r);
    assert_eq!(g.heard(), ["Value(Pressed)", "Value(Released)"], "a click is no motion");
    l.destroy();
    g.sync();
    r.act(FromTest::Move { x: 301.0, y: 284.0 });
    assert_eq!(g.heard(), ["at 201 150"]);

    let c = g.confine();
    r.act(FromTest::Move { x: 790.0, y: 284.0 });
    assert_eq!(g.heard(), ["at 399 150"], "it can't leave");
    c.destroy();
    g.sync();
    r.act(FromTest::Move { x: 790.0, y: 284.0 });
    r.act(FromTest::Move { x: 300.0, y: 284.0 });
    assert_eq!(g.heard(), ["enter 200 150"]);
}

#[test]
fn a_game_as_large_as_the_screen_covers_the_bar() {
    let mut r = Rig::new("covers");
    let (_panel, _m) = surface(&r, Target::Panel, (0.0, 0.0), RED);
    let (mut g, _) = r.game(400, 300);
    let bar = |r: &mut Rig, name: &str| at(&r.shot(name), 700, 630) == [200, 30, 30];
    assert!(bar(&mut r, "small.png"));
    g.draw(800, 644);
    assert!(bar(&mut r, "decorated.png"), "a window with a bar of ours is no game in full screen");
    g.undecorate();
    g.draw(400, 300);
    g.draw(800, 644);
    r.event("full screen", |e| *e == Event::SetState { window: 1, state: State::Fullscreen });
    assert!(!bar(&mut r, "covers.png"));
    // The launcher brings the bar back, and a key leaves full screen.
    let _ = [true, false].map(|down| r.act(FromTest::Key { code: 125, down }));
    assert!(bar(&mut r, "launcher.png"));
    let _ = [true, false].map(|down| r.act(FromTest::Key { code: 125, down }));
    assert!(!bar(&mut r, "covers-again.png"));
    let _ = [(125, true), (33, true), (33, false), (125, false)].map(|(code, down)| r.act(FromTest::Key { code, down }));
    r.event("an ordinary window", |e| *e == Event::SetState { window: 1, state: State::Normal });
    assert!(bar(&mut r, "normal.png"));
    g.draw(400, 300);
    g.draw(800, 644);
    r.event("full screen", |e| *e == Event::SetState { window: 1, state: State::Fullscreen });
    g.draw(640, 480);
    r.event("a smaller window", |e| *e == Event::SetState { window: 1, state: State::Normal });
}

/// A pointer that a game hides moves all the time, which shows nothing. Its pictures must not wait because of that.
#[test]
fn pictures_of_a_slow_game_come_at_even_times() {
    let mut r = Rig::sized("pace", "800x644@100");
    let (mut g, _) = r.game(400, 300);
    r.session.send(&FromSession::Watch(true)).unwrap();
    // What moves is under the window, so nothing of it is seen.
    r.act(FromTest::Move { x: 300.0, y: 284.0 });
    g.hide();
    r.act(FromTest::ResetStats);
    for i in 0..60 {
        for x in 0..12 {
            r.act(FromTest::Move { x: 300.0 + ((i + x) % 50) as f64, y: 284.0 });
            std::thread::sleep(Duration::from_millis(2));
        }
        g.draw(400, 300);
    }
    let mut w = r.info().waits;
    w.sort_by(f32::total_cmp);
    println!("{} pictures, waited {:.1} ms median, {:.1} for nine of ten, {:.1} worst", w.len(), w[w.len() / 2], w[w.len() * 9 / 10], w[w.len() - 1]);
    assert!(w.len() > 50 && w[w.len() * 9 / 10] < 5.0);
    let p = r.event("the pace", |e| matches!(e, Event::Pace(_)));
    let Event::Pace(p) = p.event else { panic!() };
    assert!(p.rate == 100_000 && p.shown > 10.0 && p.drawn.is_some_and(|d| (10.0..50.0).contains(&d)) && p.gap > 20.0, "{p:?}");
}

#[test]
fn drawing_keeps_up_with_input() {
    let mut r = Rig::new("speed");
    r.view(vec![win(7, WinKind::Native, [100.0, 100.0, 500.0, 400.0])], 0);
    let (_s, _m) = surface(&r, Target::Window(7), (0.0, 0.0), RED);
    r.session.send(&FromSession::Freeze(None)).unwrap();
    r.act(FromTest::Move { x: 200.0, y: 115.0 });
    r.act(FromTest::Button { button: Button::Left, down: true });
    r.act(FromTest::ResetStats);
    for i in 0..400 {
        r.act(FromTest::Move { x: 200.0 + (i % 100) as f64, y: 115.0 });
        std::thread::sleep(Duration::from_millis(4));
    }
    let mut i = r.info();
    i.input_to_frame.sort_by(f32::total_cmp);
    i.draw.sort_by(f32::total_cmp);
    let (n, d) = (i.input_to_frame.len(), i.draw.len());
    println!("{n} frames, input to frame {:.1} ms median {:.1} worst, drawing {:.2} median {:.2} worst", i.input_to_frame[n / 2], i.input_to_frame[n - 1], i.draw[d / 2], i.draw[d - 1]);
    assert!(n > 60 && i.input_to_frame[n / 2] < 20.0);
}
