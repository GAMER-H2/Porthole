//! A small Wayland app that behaves as games do: it draws whenever it likes, holds the pointer, and grows by itself.

use std::{
    os::{fd::AsFd, unix::net::UnixStream},
    path::Path,
};

use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{wl_buffer::WlBuffer, wl_compositor::WlCompositor, wl_pointer, wl_registry, wl_seat::WlSeat, wl_shm, wl_shm_pool::WlShmPool, wl_surface::WlSurface},
};
use wayland_protocols::{
    wp::pointer_constraints::zv1::client::{
        zwp_confined_pointer_v1::ZwpConfinedPointerV1, zwp_locked_pointer_v1::ZwpLockedPointerV1,
        zwp_pointer_constraints_v1::{Lifetime, ZwpPointerConstraintsV1},
    },
    xdg::decoration::zv1::client::{zxdg_decoration_manager_v1::ZxdgDecorationManagerV1, zxdg_toplevel_decoration_v1::{Mode, ZxdgToplevelDecorationV1}},
    xdg::shell::client::{xdg_surface, xdg_toplevel::XdgToplevel, xdg_wm_base},
};

#[derive(Default)]
pub struct Heard {
    ready: bool,
    enter: u32,
    /// Where the pointer went, and its buttons.
    pub log: Vec<String>,
}

pub struct Game {
    queue: EventQueue<Heard>,
    pub heard: Heard,
    surface: WlSurface,
    shm: wl_shm::WlShm,
    pointer: wl_pointer::WlPointer,
    hold: ZwpPointerConstraintsV1,
    _top: XdgToplevel,
    deco: ZxdgToplevelDecorationV1,
}

impl Game {
    pub fn new(sock: &Path) -> Self {
        let c = Connection::from_socket(UnixStream::connect(sock).unwrap()).unwrap();
        let (g, mut queue) = registry_queue_init::<Heard>(&c).unwrap();
        let q = queue.handle();
        let surface = g.bind::<WlCompositor, _, _>(&q, 4..=5, ()).unwrap().create_surface(&q, ());
        let shell: xdg_wm_base::XdgWmBase = g.bind(&q, 1..=3, ()).unwrap();
        let top = shell.get_xdg_surface(&surface, &q, ()).get_toplevel(&q, ());
        let deco = g.bind::<ZxdgDecorationManagerV1, _, _>(&q, 1..=1, ()).unwrap().get_toplevel_decoration(&top, &q, ());
        surface.commit();
        let pointer = g.bind::<WlSeat, _, _>(&q, 1..=5, ()).unwrap().get_pointer(&q, ());
        let (shm, hold) = (g.bind(&q, 1..=1, ()).unwrap(), g.bind(&q, 1..=1, ()).unwrap());
        let mut heard = Heard::default();
        while !heard.ready {
            queue.blocking_dispatch(&mut heard).unwrap();
        }
        Self { queue, heard, surface, shm, pointer, hold, _top: top, deco }
    }

    /// Everything until now has arrived, and was answered.
    pub fn sync(&mut self) {
        self.queue.roundtrip(&mut self.heard).unwrap();
    }

    pub fn draw(&mut self, w: i32, h: i32) {
        let f = rustix::fs::memfd_create("game", rustix::fs::MemfdFlags::CLOEXEC).unwrap();
        rustix::fs::ftruncate(&f, (w * h * 4) as u64).unwrap();
        let q = self.queue.handle();
        let b = self.shm.create_pool(f.as_fd(), w * h * 4, &q, ()).create_buffer(0, w, h, w * 4, wl_shm::Format::Xrgb8888, &q, ());
        self.surface.attach(Some(&b), 0, 0);
        self.surface.damage_buffer(0, 0, w, h);
        self.surface.commit();
        self.sync();
    }

    /// Without a bar, as games are.
    pub fn undecorate(&mut self) {
        self.deco.set_mode(Mode::ClientSide);
        self.sync();
    }

    pub fn hide(&mut self) {
        self.sync();
        self.pointer.set_cursor(self.heard.enter, None, 0, 0);
        self.sync();
    }

    pub fn lock(&mut self) -> ZwpLockedPointerV1 {
        let l = self.hold.lock_pointer(&self.surface, &self.pointer, None, Lifetime::Persistent, &self.queue.handle(), ());
        self.sync();
        l
    }

    pub fn confine(&mut self) -> ZwpConfinedPointerV1 {
        let c = self.hold.confine_pointer(&self.surface, &self.pointer, None, Lifetime::Persistent, &self.queue.handle(), ());
        self.sync();
        c
    }

    /// Says where the pointer will be once the game lets go of it.
    pub fn hint(&mut self, l: &ZwpLockedPointerV1, x: f64, y: f64) {
        l.set_cursor_position_hint(x, y);
        self.surface.commit();
        self.sync();
    }

    pub fn heard(&mut self) -> Vec<String> {
        self.sync();
        std::mem::take(&mut self.heard.log)
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for Heard {
    fn event(s: &mut Self, _: &wl_pointer::WlPointer, e: wl_pointer::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        use wl_pointer::Event::*;
        match e {
            Enter { serial, surface_x: x, surface_y: y, .. } => {
                s.enter = serial;
                s.log.push(format!("enter {x} {y}"));
            }
            Motion { surface_x: x, surface_y: y, .. } => s.log.push(format!("at {x} {y}")),
            Button { state, .. } => s.log.push(format!("{state:?}")),
            _ => {}
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, ()> for Heard {
    fn event(s: &mut Self, x: &xdg_surface::XdgSurface, e: xdg_surface::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let xdg_surface::Event::Configure { serial } = e {
            x.ack_configure(serial);
            s.ready = true;
        }
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for Heard {
    fn event(_: &mut Self, x: &xdg_wm_base::XdgWmBase, e: xdg_wm_base::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let xdg_wm_base::Event::Ping { serial } = e {
            x.pong(serial);
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Heard {
    fn event(_: &mut Self, _: &wl_registry::WlRegistry, _: <wl_registry::WlRegistry as Proxy>::Event, _: &GlobalListContents, _: &Connection, _: &QueueHandle<Self>) {}
}

delegate_noop!(Heard: WlCompositor);
delegate_noop!(Heard: WlShmPool);
delegate_noop!(Heard: ignore WlSurface);
delegate_noop!(Heard: ignore wl_shm::WlShm);
delegate_noop!(Heard: ignore WlBuffer);
delegate_noop!(Heard: ignore WlSeat);
delegate_noop!(Heard: ignore XdgToplevel);
delegate_noop!(Heard: ignore ZwpLockedPointerV1);
delegate_noop!(Heard: ignore ZwpConfinedPointerV1);
delegate_noop!(Heard: ZwpPointerConstraintsV1);
delegate_noop!(Heard: ZxdgDecorationManagerV1);
delegate_noop!(Heard: ignore ZxdgToplevelDecorationV1);
