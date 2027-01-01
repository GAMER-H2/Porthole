//! The ordinary Wayland side, for apps that know nothing of Hotdesk.

use std::{collections::HashMap, io::Write, os::fd::OwnedFd, sync::Arc};

use porthole_ipc::{Event, State, ToSurface, WinKind};
use smithay::{
    backend::renderer::utils::{on_commit_buffer_handler, with_renderer_surface_state},
    backend::drm::DrmDeviceFd,
    delegate_compositor, delegate_cursor_shape, delegate_data_device, delegate_dmabuf, delegate_drm_syncobj, delegate_fractional_scale, delegate_output,
    delegate_pointer_constraints, delegate_primary_selection, delegate_relative_pointer, delegate_seat, delegate_shm,
    delegate_single_pixel_buffer, delegate_viewporter, delegate_xdg_decoration, delegate_xdg_shell,
    desktop::{PopupKind, PopupManager, Window, find_popup_root_surface, get_popup_toplevel_coords},
    input::{
        Seat, SeatHandler, SeatState,
        pointer::{CursorImageStatus, PointerHandle},
    },
    output::Output,
    reexports::{
        calloop::{Interest, LoopHandle, Mode, PostAction, RegistrationToken, generic::Generic},
        wayland_protocols::xdg::{
            decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode as Deco,
            shell::server::xdg_toplevel::{ResizeEdge, State as Xdg},
        },
        wayland_server::{
            Client, Display, DisplayHandle, Resource,
            backend::{ClientData, ClientId, DisconnectReason},
            protocol::{wl_buffer::WlBuffer, wl_output::WlOutput, wl_seat::WlSeat, wl_surface::WlSurface},
        },
    },
    utils::{Logical, Point, Rectangle, Serial},
    wayland::{
        buffer::BufferHandler,
        compositor::{
            BufferAssignment, CompositorClientState, CompositorHandler, CompositorState, SurfaceAttributes, add_blocker, add_pre_commit_hook, get_parent,
            is_sync_subsurface, with_states,
        },
        cursor_shape::CursorShapeManagerState,
        dmabuf::{DmabufGlobal, DmabufHandler, DmabufState, ImportNotifier, get_dmabuf},
        drm_syncobj::{DrmSyncobjCachedState, DrmSyncobjHandler, DrmSyncobjState, supports_syncobj_eventfd},
        fractional_scale::{FractionalScaleHandler, FractionalScaleManagerState},
        output::{OutputHandler, OutputManagerState},
        pointer_constraints::{PointerConstraintsHandler, PointerConstraintsState, with_pointer_constraint},
        relative_pointer::RelativePointerManagerState,
        seat::WaylandFocus,
        selection::{
            SelectionHandler, SelectionSource, SelectionTarget,
            data_device::{
                ClientDndGrabHandler, DataDeviceHandler, DataDeviceState, ServerDndGrabHandler, request_data_device_client_selection, set_data_device_focus,
                set_data_device_selection,
            },
            primary_selection::{PrimarySelectionHandler, PrimarySelectionState, set_primary_focus},
        },
        shell::xdg::{
            PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState, XdgToplevelSurfaceData,
            decoration::{XdgDecorationHandler, XdgDecorationState},
        },
        shm::{ShmHandler, ShmState},
        single_pixel_buffer::SinglePixelBufferState,
        viewporter::ViewporterState,
    },
};

use crate::{
    draw::BAR,
    state::{Focus, Local, Porthole, size},
};

const MIMES: [&str; 4] = ["text/plain;charset=utf-8", "text/plain", "UTF8_STRING", "STRING"];

pub struct Wayland {
    pub compositor: CompositorState,
    pub xdg: XdgShellState,
    pub shm: ShmState,
    pub seats: SeatState<Porthole>,
    pub data: DataDeviceState,
    pub primary: PrimarySelectionState,
    pub dmabuf: DmabufState,
    syncobj: Option<DrmSyncobjState>,
    pub popups: PopupManager,
    pub seat: Seat<Porthole>,
    pub output: Output,
    /// Menus that a click elsewhere closes.
    pub menus: Vec<PopupSurface>,
    sockets: HashMap<u64, (RegistrationToken, String)>,
}

#[derive(Default)]
struct ClientState {
    compositor: CompositorClientState,
    run: u64,
}

impl ClientData for ClientState {
    fn initialized(&self, _: ClientId) {}
    fn disconnected(&self, _: ClientId, _: DisconnectReason) {}
}

impl Wayland {
    pub fn new(display: Display<Porthole>, handle: &LoopHandle<'static, Porthole>, output: Output) -> anyhow::Result<Self> {
        let dh = display.handle();
        let mut seats = SeatState::new();
        let mut seat = seats.new_wl_seat(&dh, "seat0");
        // The layout comes from `XKB_DEFAULT_LAYOUT` and its like. A bad one is no reason to have no keyboard.
        if let Err(e) = seat.add_keyboard(Default::default(), 400, 30) {
            tracing::warn!("this keyboard layout can't be used: {e}");
            seat.add_keyboard(smithay::input::keyboard::XkbConfig { layout: "us", ..Default::default() }, 400, 30)?;
        }
        seat.add_pointer();
        output.create_global::<Porthole>(&dh);
        // These live as long as the display.
        OutputManagerState::new_with_xdg_output::<Porthole>(&dh);
        ViewporterState::new::<Porthole>(&dh);
        FractionalScaleManagerState::new::<Porthole>(&dh);
        XdgDecorationState::new::<Porthole>(&dh);
        CursorShapeManagerState::new::<Porthole>(&dh);
        SinglePixelBufferState::new::<Porthole>(&dh);
        RelativePointerManagerState::new::<Porthole>(&dh);
        PointerConstraintsState::new::<Porthole>(&dh);
        let primary = PrimarySelectionState::new::<Porthole>(&dh);
        let s = Self {
            compositor: CompositorState::new::<Porthole>(&dh),
            xdg: XdgShellState::new::<Porthole>(&dh),
            shm: ShmState::new::<Porthole>(&dh, vec![]),
            data: DataDeviceState::new::<Porthole>(&dh),
            primary,
            dmabuf: DmabufState::new(),
            syncobj: None,
            popups: PopupManager::default(),
            seats,
            seat,
            output,
            menus: vec![],
            sockets: HashMap::new(),
        };
        handle
            .insert_source(Generic::new(display, Interest::READ, Mode::Level), |_, display, p| {
                // The display is never dropped while the loop runs.
                unsafe { display.get_mut().dispatch_clients(p)? };
                Ok(PostAction::Continue)
            })
            .map_err(|e| e.error)?;
        Ok(s)
    }
}

impl Wayland {
    /// Lets apps say when a picture is finished, instead of leaving that to the driver.
    pub fn syncs(&mut self, display: &DisplayHandle, gpu: DrmDeviceFd) {
        if supports_syncobj_eventfd(&gpu) {
            self.syncobj = Some(DrmSyncobjState::new::<Porthole>(display, gpu));
        } else {
            tracing::info!("no explicit sync on this PC");
        }
    }
}

impl Porthole {
    /// Every run of an app gets its own socket, so its windows can't be mistaken for another's.
    pub fn listen(&mut self, run: u64, path: &str) {
        let _ = std::fs::remove_file(path);
        let l = std::os::unix::net::UnixListener::bind(path).and_then(|l| l.set_nonblocking(true).map(|_| l));
        let l = match l {
            Ok(l) => l,
            Err(e) => return tracing::error!("can't listen on {path}: {e}"),
        };
        let source = Generic::new(l, Interest::READ, Mode::Level);
        let token = self.handle.insert_source(source, move |_, l, p| {
            while let Ok((c, _)) = l.accept() {
                if let Err(e) = p.display.insert_client(c, Arc::new(ClientState { run, ..Default::default() })) {
                    tracing::warn!("a Wayland client couldn't connect: {e}");
                }
            }
            Ok(PostAction::Continue)
        });
        if let Ok(token) = token
            && let Some((old, _)) = self.wl.sockets.insert(run, (token, path.into()))
        {
            self.handle.remove(old);
        }
    }

    pub fn unlisten(&mut self, run: u64) {
        if let Some((token, path)) = self.wl.sockets.remove(&run) {
            self.handle.remove(token);
            let _ = std::fs::remove_file(path);
        }
    }

    fn local_of(&self, s: &WlSurface) -> Option<u64> {
        self.locals.iter().find(|l| l.1.window.wl_surface().is_some_and(|w| *w == *s)).map(|l| *l.0)
    }

    /// The desk's window that shows a Wayland window.
    pub fn window_of(&self, s: &WlSurface) -> Option<u64> {
        let local = self.local_of(s)?;
        self.desk.view.windows.iter().find(|w| w.kind == WinKind::Local(local)).map(|w| w.id)
    }

    /// Puts text on the clipboard of this PC.
    pub fn copy(&mut self, text: String) {
        self.clipboard = Some(text);
        let mimes = MIMES.iter().map(|m| m.to_string()).collect();
        set_data_device_selection(&self.display, &self.wl.seat.clone(), mimes, ());
    }

    /// Hands the clipboard to a surface, which may have to come from a Wayland app first.
    pub fn paste(&mut self, to: u64) {
        if let Some(t) = &self.clipboard {
            let m = ToSurface::Paste(t.clone());
            return self.server.to_surface(to, &m);
        }
        let Ok((r, w)) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC | rustix::pipe::PipeFlags::NONBLOCK) else { return };
        let asked = MIMES.iter().any(|m| {
            let Ok(w) = w.try_clone() else { return false };
            request_data_device_client_selection(&self.wl.seat, m.to_string(), w).is_ok()
        });
        drop(w);
        if !asked {
            return;
        }
        let mut got = vec![];
        let source = Generic::new(r, Interest::READ, Mode::Level);
        let _ = self.handle.insert_source(source, move |_, r, p| {
            let mut buf = [0; 4096];
            loop {
                match rustix::io::read(&**r, &mut buf) {
                    Ok(0) => {
                        let text = String::from_utf8_lossy(&got).into_owned();
                        p.server.to_surface(to, &ToSurface::Paste(text));
                        return Ok(PostAction::Remove);
                    }
                    Ok(n) if got.len() + n <= porthole_ipc::MAX / 2 => got.extend_from_slice(&buf[..n]),
                    Ok(_) => {
                        tracing::warn!("the clipboard is too large to paste here");
                        return Ok(PostAction::Remove);
                    }
                    Err(rustix::io::Errno::AGAIN) => return Ok(PostAction::Continue),
                    Err(_) => return Ok(PostAction::Remove),
                }
            }
        });
    }

    /// Follows a Wayland window through its first steps: a size, then a picture, then a place on the desk.
    fn toplevel_commit(&mut self, id: u64, surface: &WlSurface) {
        let l = self.locals.get_mut(&id).expect("looked up by the caller");
        let Some(t) = l.window.toplevel().cloned() else { return };
        if !t.is_initial_configure_sent() {
            t.with_pending_state(|s| {
                s.states.set(Xdg::Activated);
                s.bounds = Some(((self.desk.view.size.0 * 0.9) as i32, (self.desk.view.size.1 * 0.85) as i32).into());
            });
            t.send_configure();
            return;
        }
        let drawn = with_renderer_surface_state(surface, |s| s.buffer().is_some()).unwrap_or(false);
        let (g, whole) = (l.window.geometry().size, self.desk.whole());
        let covers = (drawn && !l.decorated && g.w >= whole.0 && g.h >= whole.1).then_some(whole);
        let before = std::mem::replace(&mut l.covers, covers);
        if l.open && covers != before {
            // Many games only make their window as large as the screen, and mean full screen by it.
            let state = self.window_of(surface).and_then(|id| Some((id, self.desk.get(id)?.state)));
            match state {
                Some((id, State::Normal | State::Maximized)) if covers.is_some() => self.set_state(id, State::Fullscreen),
                // It became smaller by itself. If the screen changed instead, its next picture will fit again.
                Some((id, State::Fullscreen)) if before == Some(whole) => self.set_state(id, State::Normal),
                _ => {}
            }
            return;
        }
        if drawn && !l.open {
            l.open = true;
            if covers.is_some() {
                l.want.get_or_insert(State::Fullscreen);
            }
            let (run, title, size) = (l.run, l.title.clone(), size(&l.window, l.decorated));
            self.wl.output.enter(surface);
            self.tell(Event::Opened { run, local: id, title, size });
        }
    }

    /// A Wayland window has a new picture.
    fn came(&mut self, local: u64) {
        let now = std::time::Instant::now();
        if self.desk.order().iter().any(|w| w.kind == WinKind::Local(local)) {
            self.stats.came.get_or_insert(now);
        }
        if let Some(w) = &mut self.watch
            && self.desk.order().first().is_some_and(|w| w.kind == WinKind::Local(local))
        {
            w.drawn += 1;
            if let Some(l) = w.last.replace(now) {
                w.worst[0] = w.worst[0].max((now - l).as_secs_f32() * 1000.0);
            }
        }
    }

    fn unconstrain(&self, popup: &PopupSurface) {
        let Ok(root) = find_popup_root_surface(&PopupKind::Xdg(popup.clone())) else { return };
        let Some(w) = self.window_of(&root).and_then(|id| self.desk.get(id)) else { return };
        let (b, k, (sw, sh)) = (self.body(w), self.desk.zoom(), self.desk.screen);
        let mut room: Rectangle<i32, Logical> =
            Rectangle::new(((-b.x / k) as i32, (-b.y / k) as i32).into(), ((sw / k) as i32, (sh / k) as i32).into());
        room.loc -= get_popup_toplevel_coords(&PopupKind::Xdg(popup.clone()));
        popup.with_pending_state(|s| s.geometry = s.positioner.get_unconstrained_geometry(room));
    }

    fn want_state(&mut self, t: &ToplevelSurface, state: State) {
        if self.frozen.is_none()
            && let Some(id) = self.window_of(t.wl_surface())
        {
            self.set_state(id, state);
        } else if let Some(l) = self.local_of(t.wl_surface()).and_then(|id| self.locals.get_mut(&id)) {
            // It isn't on the desk yet, but its first picture can already have the right size.
            l.want = Some(state).filter(|s| matches!(s, State::Maximized | State::Fullscreen));
            let bar = if l.decorated { BAR } else { 0.0 };
            let (room, whole) = (self.desk.view.size, self.desk.whole());
            t.with_pending_state(|s| {
                s.size = match state {
                    State::Fullscreen => Some(whole.into()),
                    State::Maximized => Some((room.0.round() as i32, (room.1 - bar).round() as i32).into()),
                    _ => None,
                };
                for (on, x) in [(state == State::Fullscreen, Xdg::Fullscreen), (state == State::Maximized, Xdg::Maximized)] {
                    if on { s.states.set(x) } else { s.states.unset(x) };
                }
            });
        }
        // Its first size waits until it has said all that it wants.
        if t.is_initial_configure_sent() {
            t.send_configure();
        }
    }
}

impl CompositorHandler for Porthole {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.wl.compositor
    }

    fn client_compositor_state<'a>(&self, c: &'a Client) -> &'a CompositorClientState {
        &c.get_data::<ClientState>().expect("set when it connected").compositor
    }

    /// A frame counts once the GPU has finished it. Until then the last one stays, so a game that is hard on the GPU
    /// doesn't hold up everything else.
    fn new_surface(&mut self, surface: &WlSurface) {
        add_pre_commit_hook::<Self, _>(surface, |p, _, surface| {
            let (frame, sync) = with_states(surface, |s| {
                let frame = match &s.cached_state.get::<SurfaceAttributes>().pending().buffer {
                    Some(BufferAssignment::NewBuffer(b)) => get_dmabuf(b).cloned().ok(),
                    _ => None,
                };
                (frame, s.cached_state.get::<DrmSyncobjCachedState>().pending().acquire_point.clone())
            });
            let (Some(client), Some(frame)) = (surface.client(), frame) else { return };
            let cleared = move |p: &mut Self| {
                let dh = p.display.clone();
                p.client_compositor_state(&client).blocker_cleared(p, &dh);
                Ok(())
            };
            // What the app says counts. If it says nothing, the driver knows, and has nothing to wait for if it is
            // finished already.
            if let Some(Ok((blocker, source))) = sync.map(|s| s.generate_blocker()) {
                if p.handle.insert_source(source, move |_, _, p| cleared(p)).is_ok() {
                    add_blocker(surface, blocker);
                }
            } else if let Ok((blocker, source)) = frame.generate_blocker(Interest::READ)
                && p.handle.insert_source(source, move |_, _, p| cleared(p)).is_ok()
            {
                add_blocker(surface, blocker);
            }
        });
    }

    fn commit(&mut self, surface: &WlSurface) {
        on_commit_buffer_handler::<Self>(surface);
        self.dirty = true;
        if !is_sync_subsurface(surface) {
            let mut root = surface.clone();
            while let Some(p) = get_parent(&root) {
                root = p;
            }
            if let Some(id) = self.local_of(&root) {
                self.locals[&id].window.on_commit();
                if root == *surface {
                    self.toplevel_commit(id, surface);
                }
                self.came(id);
            }
        }
        self.wl.popups.commit(surface);
        if let Some(PopupKind::Xdg(p)) = self.wl.popups.find_popup(surface)
            && !p.is_initial_configure_sent()
        {
            let _ = p.send_configure();
        }
    }
}

impl BufferHandler for Porthole {
    fn buffer_destroyed(&mut self, _: &WlBuffer) {}
}

impl ShmHandler for Porthole {
    fn shm_state(&self) -> &ShmState {
        &self.wl.shm
    }
}

impl DmabufHandler for Porthole {
    fn dmabuf_state(&mut self) -> &mut DmabufState {
        &mut self.wl.dmabuf
    }

    fn dmabuf_imported(&mut self, _: &DmabufGlobal, dmabuf: smithay::backend::allocator::dmabuf::Dmabuf, n: ImportNotifier) {
        if self.backend.as_mut().is_some_and(|b| b.import(&dmabuf)) {
            let _ = n.successful::<Self>();
        } else {
            n.failed();
        }
    }
}

impl DrmSyncobjHandler for Porthole {
    fn drm_syncobj_state(&mut self) -> Option<&mut DrmSyncobjState> {
        self.wl.syncobj.as_mut()
    }
}

impl SeatHandler for Porthole {
    type KeyboardFocus = WlSurface;
    type PointerFocus = WlSurface;
    type TouchFocus = WlSurface;

    fn seat_state(&mut self) -> &mut SeatState<Self> {
        &mut self.wl.seats
    }

    fn cursor_image(&mut self, _: &Seat<Self>, image: CursorImageStatus) {
        self.client_cursor = image;
        self.dirty = true;
    }

    fn focus_changed(&mut self, seat: &Seat<Self>, to: Option<&WlSurface>) {
        let client = to.and_then(|s| self.display.get_client(s.id()).ok());
        set_data_device_focus(&self.display, seat, client.clone());
        set_primary_focus(&self.display, seat, client);
    }
}

impl SelectionHandler for Porthole {
    type SelectionUserData = ();

    fn new_selection(&mut self, ty: SelectionTarget, source: Option<SelectionSource>, _: Seat<Self>) {
        // An app of this PC has the clipboard now.
        if ty == SelectionTarget::Clipboard && source.is_some() {
            self.clipboard = None;
        }
    }

    fn send_selection(&mut self, _: SelectionTarget, _: String, fd: OwnedFd, _: Seat<Self>, _: &()) {
        let text = self.clipboard.clone().unwrap_or_default();
        // The reader decides how fast this goes.
        std::thread::spawn(move || {
            let _ = rustix::io::ioctl_fionbio(&fd, false);
            let _ = std::fs::File::from(fd).write_all(text.as_bytes());
        });
    }
}

impl DataDeviceHandler for Porthole {
    fn data_device_state(&self) -> &DataDeviceState {
        &self.wl.data
    }
}

impl PrimarySelectionHandler for Porthole {
    fn primary_selection_state(&self) -> &PrimarySelectionState {
        &self.wl.primary
    }
}

impl ClientDndGrabHandler for Porthole {}
impl ServerDndGrabHandler for Porthole {}
impl OutputHandler for Porthole {}
impl FractionalScaleHandler for Porthole {}
impl smithay::wayland::tablet_manager::TabletSeatHandler for Porthole {}

impl PointerConstraintsHandler for Porthole {
    fn new_constraint(&mut self, surface: &WlSurface, pointer: &PointerHandle<Self>) {
        if pointer.current_focus().is_some_and(|f| f == *surface) {
            with_pointer_constraint(surface, pointer, |c| {
                if let Some(c) = c {
                    c.activate();
                }
            });
        }
    }

    /// A game that holds the pointer says where it will be afterwards.
    fn cursor_position_hint(&mut self, s: &WlSurface, pointer: &PointerHandle<Self>, hint: Point<f64, Logical>) {
        let active = with_pointer_constraint(s, pointer, |c| c.is_some_and(|c| c.is_active()));
        if active && let Some((o, k)) = self.origin(s) {
            self.at = self.inside((o.0 + hint.x * k, o.1 + hint.y * k));
            pointer.set_location((self.at.0 / k, self.at.1 / k).into());
            self.told = Some((s.clone(), hint));
        }
    }
}

impl XdgShellHandler for Porthole {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.wl.xdg
    }

    fn new_toplevel(&mut self, t: ToplevelSurface) {
        let run = self.display.get_client(t.wl_surface().id()).ok().and_then(|c| c.get_data::<ClientState>().map(|d| d.run)).unwrap_or(0);
        self.next_local += 1;
        let l = Local { window: Window::new_wayland_window(t), run, title: String::new(), open: false, decorated: false, sent: None, want: None, covers: None };
        self.locals.insert(self.next_local, l);
    }

    fn toplevel_destroyed(&mut self, t: ToplevelSurface) {
        if let Some(id) = self.local_of(t.wl_surface()) {
            self.locals.remove(&id);
            self.tell(Event::Closed { local: id });
            self.dirty = true;
        }
    }

    fn title_changed(&mut self, t: ToplevelSurface) {
        let title = with_states(t.wl_surface(), |s| s.data_map.get::<XdgToplevelSurfaceData>().and_then(|d| d.lock().unwrap().title.clone()));
        let (Some(id), Some(mut title)) = (self.local_of(t.wl_surface()), title) else { return };
        if title.len() > 200 {
            title = title.chars().take(200).collect();
        }
        let l = self.locals.get_mut(&id).unwrap();
        if l.title != title {
            l.title = title.clone();
            if l.open {
                self.tell(Event::Retitled { local: id, title });
            }
        }
    }

    fn new_popup(&mut self, p: PopupSurface, _: PositionerState) {
        self.unconstrain(&p);
        let _ = self.wl.popups.track_popup(PopupKind::Xdg(p));
    }

    fn reposition_request(&mut self, p: PopupSurface, positioner: PositionerState, token: u32) {
        p.with_pending_state(|s| {
            s.geometry = positioner.get_geometry();
            s.positioner = positioner;
        });
        self.unconstrain(&p);
        p.send_repositioned(token);
    }

    fn move_request(&mut self, t: ToplevelSurface, _: WlSeat, _: Serial) {
        if let Some(id) = self.window_of(t.wl_surface()) {
            self.client_drag(id, None);
        }
    }

    fn resize_request(&mut self, t: ToplevelSurface, _: WlSeat, _: Serial, e: ResizeEdge) {
        use ResizeEdge::*;
        let edges = crate::desk::Edges {
            left: matches!(e, Left | TopLeft | BottomLeft),
            right: matches!(e, Right | TopRight | BottomRight),
            top: matches!(e, Top | TopLeft | TopRight),
            bottom: matches!(e, Bottom | BottomLeft | BottomRight),
        };
        if let Some(id) = self.window_of(t.wl_surface()) {
            self.client_drag(id, Some(edges));
        }
    }

    fn maximize_request(&mut self, t: ToplevelSurface) {
        self.want_state(&t, State::Maximized);
    }

    fn unmaximize_request(&mut self, t: ToplevelSurface) {
        self.want_state(&t, State::Normal);
    }

    fn fullscreen_request(&mut self, t: ToplevelSurface, _: Option<WlOutput>) {
        self.want_state(&t, State::Fullscreen);
    }

    fn unfullscreen_request(&mut self, t: ToplevelSurface) {
        self.want_state(&t, State::Normal);
    }

    fn minimize_request(&mut self, t: ToplevelSurface) {
        self.want_state(&t, State::Minimized);
    }

    /// Menus. A click elsewhere closes them, see `button`.
    fn grab(&mut self, p: PopupSurface, _: WlSeat, serial: Serial) {
        self.wl.menus.retain(|m| m.alive());
        self.wl.menus.push(p.clone());
        if self.frozen.is_none() {
            self.keyboard().set_focus(self, Some(p.wl_surface().clone()), serial);
        }
    }

    fn popup_destroyed(&mut self, _: PopupSurface) {
        // The next frame takes away its picture, and the window it came from gets the keyboard back.
        self.wl.menus.retain(|m| m.alive());
        self.handle.insert_idle(|p| p.set_focus(p.focus));
    }
}

impl XdgDecorationHandler for Porthole {
    fn new_decoration(&mut self, t: ToplevelSurface) {
        self.decorate(t, true);
    }

    fn request_mode(&mut self, t: ToplevelSurface, m: Deco) {
        self.decorate(t, m == Deco::ServerSide);
    }

    fn unset_mode(&mut self, t: ToplevelSurface) {
        self.decorate(t, true);
    }
}

impl Porthole {
    fn decorate(&mut self, t: ToplevelSurface, ours: bool) {
        if let Some(l) = self.local_of(t.wl_surface()).and_then(|id| self.locals.get_mut(&id)) {
            l.decorated = ours;
        }
        t.with_pending_state(|s| s.decoration_mode = Some(if ours { Deco::ServerSide } else { Deco::ClientSide }));
        if t.is_initial_configure_sent() {
            t.send_pending_configure();
        }
        self.arrange();
    }

    pub fn focused_window(&self) -> Option<u64> {
        if let Some(Focus::Window(id)) = self.focus { Some(id) } else { None }
    }
}

delegate_compositor!(Porthole);
delegate_shm!(Porthole);
delegate_dmabuf!(Porthole);
delegate_drm_syncobj!(Porthole);
delegate_seat!(Porthole);
delegate_data_device!(Porthole);
delegate_primary_selection!(Porthole);
delegate_output!(Porthole);
delegate_viewporter!(Porthole);
delegate_fractional_scale!(Porthole);
delegate_cursor_shape!(Porthole);
delegate_single_pixel_buffer!(Porthole);
delegate_relative_pointer!(Porthole);
delegate_pointer_constraints!(Porthole);
delegate_xdg_shell!(Porthole);
delegate_xdg_decoration!(Porthole);
