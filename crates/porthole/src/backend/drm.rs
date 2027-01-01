//! A real screen. Draws with the GPU, or in software where there is none, such as in a virtual machine.

use std::{
    cell::RefCell,
    path::PathBuf,
    rc::Rc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail};
use smithay::{
    backend::{
        allocator::{
            Fourcc, Modifier,
            dmabuf::Dmabuf,
            dumb::DumbAllocator,
            gbm::{GbmAllocator, GbmBufferFlags, GbmDevice},
        },
        drm::{
            DrmDevice, DrmDeviceFd, DrmEvent, DrmNode, VrrSupport,
            compositor::{DrmCompositor, FrameFlags, PrimaryPlaneElement},
            exporter::gbm::GbmFramebufferExporter,
        },
        egl::{EGLContext, EGLDevice, EGLDisplay},
        libinput::{LibinputInputBackend, LibinputSessionInterface},
        renderer::{ImportDma, ImportMemWl, gles::GlesRenderer, pixman::PixmanRenderer},
        session::{Event as SessionEvent, Session, libseat::LibSeatSession},
        udev::{UdevBackend, UdevEvent, all_gpus, primary_gpu},
    },
    output::Output,
    reexports::{
        calloop::LoopHandle,
        drm::control::{Device as Control, Mode, ModeFlags, ModeTypeFlags, connector, crtc},
        input::Libinput,
        rustix::fs::OFlags,
    },
    utils::DeviceFd,
    wayland::dmabuf::DmabufFeedbackBuilder,
};

use porthole_ipc::{Display, Monitor};

use super::{Backend, Shown};
use crate::{
    render::{BACK, Pictures},
    state::Porthole,
};

type Gl = DrmCompositor<GbmAllocator<DrmDeviceFd>, GbmFramebufferExporter<DrmDeviceFd>, (), DrmDeviceFd>;
type Soft = DrmCompositor<DumbAllocator, DrmDeviceFd, (), DrmDeviceFd>;

/// What draws. The second part is gone while the screen changes.
enum Kind {
    Gl(Box<GlesRenderer>, Option<Box<Gl>>),
    Soft(Box<PixmanRenderer>, Option<Box<Soft>>),
}

struct Screen {
    kind: Kind,
    drm: DrmDevice,
    gbm: GbmDevice<DrmDeviceFd>,
    fd: DrmDeviceFd,
    output: Output,
    /// Which monitor is in use, and how.
    now: (connector::Handle, Mode),
    /// It was unplugged, or never drawn to.
    lost: bool,
    active: bool,
    /// The monitor can wait for a picture, if that is not too long.
    waits: bool,
    /// The last frame was a buffer of an app, and not a copy.
    direct: bool,
}

struct Drm {
    screen: Rc<RefCell<Screen>>,
    session: LibSeatSession,
    pics: Pictures,
}

type Start = Box<dyn FnOnce(&mut Porthole) -> Result<()>>;

/// Everything that is plugged in to a graphics card.
fn plugged(card: &impl Control) -> Result<Vec<connector::Info>> {
    let all = card.resource_handles()?.connectors().iter().filter_map(|c| card.get_connector(*c, true).ok()).collect::<Vec<_>>();
    Ok(all.into_iter().filter(|c| c.state() == connector::State::Connected && !c.modes().is_empty()).collect())
}

/// Opens the card that a screen is plugged in to. A PC may have a second one without any.
fn card(session: &mut LibSeatSession) -> Result<(PathBuf, DrmDeviceFd)> {
    let seat = session.seat();
    let mut all: Vec<PathBuf> = match std::env::var_os("PORTHOLE_DRM_DEVICE") {
        Some(p) => vec![p.into()],
        None => primary_gpu(&seat).ok().flatten().into_iter().chain(all_gpus(&seat).unwrap_or_default()).collect(),
    };
    let mut seen = std::collections::HashSet::new();
    all.retain(|p| seen.insert(p.clone()));
    if all.is_empty() {
        bail!("this PC has no graphics device");
    }
    for path in all {
        let fd = match session.open(&path, OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOCTTY | OFlags::NONBLOCK) {
            Ok(fd) => DrmDeviceFd::new(DeviceFd::from(fd)),
            Err(e) => {
                tracing::warn!("{}: {e}", path.display());
                continue;
            }
        };
        match plugged(&fd) {
            Ok(p) if !p.is_empty() => return Ok((path, fd)),
            Ok(_) => tracing::info!("nothing is plugged in to {}", path.display()),
            Err(e) => tracing::warn!("{}: {e:#}", path.display()),
        }
    }
    bail!("no screen is plugged in")
}

fn id(c: &connector::Info) -> String {
    format!("{}-{}", c.interface().as_str(), c.interface_id())
}

fn mode(m: &Mode) -> porthole_ipc::Mode {
    let o = smithay::output::Mode::from(*m);
    porthole_ipc::Mode { w: o.size.w as u32, h: o.size.h as u32, rate: o.refresh as u32 }
}

fn monitor(card: &impl Control, c: &connector::Info) -> Monitor {
    let mut modes: Vec<_> = c.modes().iter().filter(|m| !m.flags().contains(ModeFlags::INTERLACE)).map(mode).collect();
    modes.sort_by_key(|m| std::cmp::Reverse((m.w * m.h, m.w, m.rate)));
    modes.dedup();
    let name = edid(card, c).as_deref().and_then(model).unwrap_or_else(|| id(c));
    Monitor { id: id(c), name, modes }
}

/// What a monitor says about itself.
fn edid(card: &impl Control, c: &connector::Info) -> Option<Vec<u8>> {
    let all = card.get_properties(c.handle()).ok()?;
    let (keys, values) = all.as_props_and_values();
    let i = keys.iter().position(|k| card.get_property(*k).is_ok_and(|p| p.name().to_bytes() == b"EDID"))?;
    card.get_property_blob(values[i]).ok()
}

/// The name in it, if it has one.
fn model(edid: &[u8]) -> Option<String> {
    let d = edid.get(54..126)?.chunks_exact(18).find(|d| d[..5] == [0, 0, 0, 0xfc, 0])?;
    let name = String::from_utf8_lossy(&d[5..]).lines().next()?.trim().to_string();
    (!name.is_empty()).then_some(name)
}

/// The mode that was chosen, or the one the monitor likes best.
fn pick(c: &connector::Info, want: &Display) -> Mode {
    let chosen = want.mode.and_then(|w| c.modes().iter().find(|m| mode(m) == w));
    *chosen.or_else(|| c.modes().iter().find(|m| m.mode_type().contains(ModeTypeFlags::PREFERRED))).unwrap_or(&c.modes()[0])
}

impl Screen {
    /// Starts to draw on this monitor, in this mode.
    fn attach(&mut self, c: &connector::Info, m: Mode) -> Result<()> {
        // The old one has to let go of the hardware first.
        match &mut self.kind {
            Kind::Gl(_, x) => drop(x.take()),
            Kind::Soft(_, x) => drop(x.take()),
        }
        (self.lost, self.waits, self.direct) = (true, false, false);
        self.output.change_current_state(Some(m.into()), None, None, None);
        let all = self.drm.resource_handles()?;
        let mut crtcs = c.encoders().iter().filter_map(|e| self.drm.get_encoder(*e).ok()).flat_map(|e| all.filter_crtcs(e.possible_crtcs())).collect::<Vec<crtc::Handle>>();
        crtcs.dedup();
        let mut last = anyhow!("nothing can drive {}", id(c));
        for crtc in crtcs {
            match self.attach_to(crtc, c, m) {
                Ok(()) => {
                    (self.now, self.lost) = ((c.handle(), m), false);
                    self.waits = match &self.kind {
                        Kind::Gl(_, Some(x)) => matches!(x.vrr_supported(c.handle()), Ok(VrrSupport::Supported)) && std::env::var("PORTHOLE_VRR").as_deref() != Ok("0"),
                        _ => false,
                    };
                    tracing::info!("{} {} variable refresh rate", id(c), if self.waits { "has a" } else { "has no" });
                    return Ok(());
                }
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    fn attach_to(&mut self, crtc: crtc::Handle, c: &connector::Info, m: Mode) -> Result<()> {
        let surface = self.drm.create_surface(crtc, m, &[c.handle()])?;
        let cursor = self.drm.cursor_size();
        let formats = [Fourcc::Xrgb8888, Fourcc::Argb8888];
        let (gbm, fd) = (self.gbm.clone(), self.fd.clone());
        match &mut self.kind {
            Kind::Gl(r, x) => {
                let alloc = GbmAllocator::new(gbm.clone(), GbmBufferFlags::RENDERING | GbmBufferFlags::SCANOUT);
                let export = GbmFramebufferExporter::new(gbm.clone(), DrmNode::from_file(&fd).ok());
                let have = r.egl_context().dmabuf_render_formats().clone();
                *x = Some(Box::new(DrmCompositor::new(&self.output, surface, None, alloc, export, formats, have, cursor, Some(gbm))?));
            }
            Kind::Soft(_, x) => {
                let have = formats.map(|code| smithay::backend::allocator::Format { code, modifier: Modifier::Linear });
                *x = Some(Box::new(DrmCompositor::new(&self.output, surface, None, DumbAllocator::new(fd.clone()), fd, formats, have, cursor, Some(gbm))?));
            }
        }
        Ok(())
    }
}

fn gl(gbm: &GbmDevice<DrmDeviceFd>) -> Result<GlesRenderer> {
    let display = unsafe { EGLDisplay::new(gbm.clone())? };
    if EGLDevice::device_for_display(&display).is_ok_and(|d| d.is_software()) {
        bail!("the driver draws in software");
    }
    Ok(unsafe { GlesRenderer::new(EGLContext::new(&display)?)? })
}

pub fn new(handle: &LoopHandle<'static, Porthole>) -> Result<(Box<dyn Backend>, Output, Start)> {
    let (mut session, notifier) = LibSeatSession::new().context("no seat, is seatd or logind running?")?;
    let seat = session.seat();
    let (path, fd) = card(&mut session)?;
    let (drm, vblanks) = DrmDevice::new(fd.clone(), true)?;
    let gbm = GbmDevice::new(fd.clone()).context("no GBM")?;
    let first = plugged(&drm)?.into_iter().next().context("no screen is plugged in")?;
    let m = pick(&first, &Display::default());
    let at = mode(&m);
    let mm = first.size().unwrap_or((0, 0));
    let output = super::output((at.w, at.h), &id(&first), (mm.0 as i32, mm.1 as i32), at.rate as i32);
    let kind = match gl(&gbm) {
        Ok(r) => Kind::Gl(Box::new(r), None),
        Err(e) => {
            tracing::info!("drawing without a GPU: {e:#}");
            Kind::Soft(Box::new(PixmanRenderer::new()?), None)
        }
    };
    let mut s = Screen { kind, drm, gbm, fd: fd.clone(), output: output.clone(), now: (first.handle(), m), lost: true, active: true, waits: false, direct: false };
    s.attach(&first, m)?;
    tracing::info!("{} at {}x{}, {:.2} Hz, on {}", id(&first), at.w, at.h, at.rate as f32 / 1000.0, path.display());
    let screen = Rc::new(RefCell::new(s));

    let s = screen.clone();
    let mut last = Instant::now();
    handle
        .insert_source(vblanks, move |e, _, p| match e {
            DrmEvent::VBlank(_) => {
                let mut s = s.borrow_mut();
                let frame = Duration::from_secs_f64(1000.0 / mode(&s.now.1).rate.max(1000) as f64);
                let r = match &mut s.kind {
                    Kind::Gl(_, Some(c)) => c.frame_submitted().map(drop).map_err(|e| e.to_string()),
                    Kind::Soft(_, Some(c)) => c.frame_submitted().map(drop).map_err(|e| e.to_string()),
                    _ => return,
                };
                drop(s);
                if let Err(e) = r {
                    tracing::warn!("a frame was lost: {e}");
                }
                // Virtual screens answer at once instead of waiting for their next refresh.
                let early = frame.mul_f32(0.8).saturating_sub(last.elapsed());
                if early.is_zero() {
                    last = Instant::now();
                    p.presented();
                } else {
                    last = Instant::now() + early;
                    p.later(early);
                }
            }
            DrmEvent::Error(e) => tracing::error!("graphics device: {e}"),
        })
        .map_err(|e| e.error)?;

    let mut input = Libinput::new_with_udev::<LibinputSessionInterface<LibSeatSession>>(session.clone().into());
    input.udev_assign_seat(&seat).map_err(|_| anyhow!("can't read input devices"))?;
    handle.insert_source(LibinputInputBackend::new(input.clone()), |e, _, p| p.input(e)).map_err(|e| e.error)?;

    let s = screen.clone();
    handle
        .insert_source(notifier, move |e, _, p| {
            let mut s = s.borrow_mut();
            match e {
                SessionEvent::PauseSession => {
                    input.suspend();
                    s.drm.pause();
                    s.active = false;
                }
                SessionEvent::ActivateSession => {
                    if input.resume().is_err() {
                        tracing::error!("input devices didn't come back");
                    }
                    if let Err(e) = s.drm.activate(false) {
                        tracing::error!("the screen didn't come back: {e}");
                    }
                    let r = match &mut s.kind {
                        Kind::Gl(_, Some(c)) => c.reset_state(),
                        Kind::Soft(_, Some(c)) => c.reset_state(),
                        _ => Ok(()),
                    };
                    if let Err(e) = r {
                        tracing::warn!("{e}");
                    }
                    s.active = true;
                    p.dirty = true;
                    p.busy = false;
                    drop(s);
                    // Something may have been plugged in meanwhile.
                    p.look();
                }
            }
        })
        .map_err(|e| e.error)?;

    let watch = UdevBackend::new(&seat).context("no udev")?;
    handle
        .insert_source(watch, |e, _, p| {
            if let UdevEvent::Changed { .. } = e {
                p.look();
            }
        })
        .map_err(|e| e.error)?;

    let s = screen.clone();
    let start: Start = Box::new(move |p| {
        if let Kind::Gl(r, _) = &s.borrow().kind {
            p.wl.shm.update_formats(r.shm_formats());
            let node = DrmNode::from_file(&fd)?;
            let feedback = DmabufFeedbackBuilder::new(node.dev_id(), r.dmabuf_formats()).build()?;
            p.wl.dmabuf.create_global_with_default_feedback::<Porthole>(&p.display, &feedback);
            p.wl.syncs(&p.display, fd.clone());
        }
        Ok(())
    });
    Ok((Box::new(Drm { screen: screen.clone(), session, pics: Pictures::default() }), output, start))
}

impl Backend for Drm {
    fn draw(&mut self, p: &mut Porthole) -> Result<bool> {
        let mut s = self.screen.borrow_mut();
        if !s.active {
            return Ok(false);
        }
        let now = Instant::now();
        let s = &mut *s;
        // Only for a game on its own. Elsewhere the screen would slow down whenever little happens.
        let vrr = s.waits && p.vrr && p.alone();
        if let Kind::Gl(_, Some(c)) = &mut s.kind
            && c.vrr_enabled() != vrr
            && let Err(e) = c.use_vrr(vrr)
        {
            tracing::warn!("no variable refresh rate: {e}");
            s.waits = false;
        }
        // No other planes: when an app leaves one, what is below shows for a moment, and that is an older picture.
        let mut flags = FrameFlags::ALLOW_PRIMARY_PLANE_SCANOUT | FrameFlags::ALLOW_CURSOR_PLANE_SCANOUT;
        flags.set(FrameFlags::SKIP_CURSOR_ONLY_UPDATES, vrr && s.waits);
        let direct;
        // Copies the picture's error text out, because the two renderers have different ones.
        macro_rules! draw {
            ($r:expr, $c:expr) => {{
                let e = p.elements($r.as_mut(), &mut self.pics, now, true);
                let f = $c.render_frame($r.as_mut(), &e, BACK, flags).map_err(|e| anyhow!("{e}"))?;
                if f.is_empty {
                    return Ok(false);
                }
                direct = match &f.primary_element {
                    PrimaryPlaneElement::Swapchain(s) => {
                        let _ = s.sync.wait();
                        false
                    }
                    PrimaryPlaneElement::Element(_) => true,
                };
                drop(f);
                $c.queue_frame(()).map_err(|e| anyhow!("{e}"))?;
            }};
        }
        match &mut s.kind {
            Kind::Gl(r, Some(c)) => draw!(r, c),
            Kind::Soft(r, Some(c)) => draw!(r, c),
            _ => return Ok(false),
        }
        s.direct = direct;
        Ok(true)
    }

    fn how(&self) -> (bool, bool) {
        let s = self.screen.borrow();
        (matches!(&s.kind, Kind::Gl(_, Some(c)) if c.vrr_enabled()), s.direct)
    }

    fn show(&mut self, want: &Display) -> Result<Option<Shown>> {
        let mut s = self.screen.borrow_mut();
        if !s.active {
            return Ok(None);
        }
        let all = plugged(&s.drm)?;
        let current = all.iter().find(|c| c.handle() == s.now.0);
        if current.is_none() {
            s.lost = true;
        }
        let Some(c) = all.iter().find(|c| want.monitor == Some(id(c))).or(current).or(all.first()) else {
            tracing::info!("every screen was unplugged");
            return Ok(None);
        };
        let m = pick(c, want);
        if s.lost || s.now != (c.handle(), m) {
            let before = s.now;
            if let Err(e) = s.attach(c, m) {
                // Better the old picture than none.
                if let Some(old) = all.iter().find(|c| c.handle() == before.0) {
                    s.attach(old, before.1).context("the mode before doesn't work any more either")?;
                }
                return Err(e);
            }
        }
        let monitors = all.iter().map(|c| monitor(&s.drm, c)).collect();
        Ok(Some(Shown { all: monitors, monitor: id(c), mode: mode(&m), mm: c.size().map_or(0, |s| s.0) }))
    }

    fn switch(&mut self, vt: i32) {
        if let Err(e) = self.session.change_vt(vt) {
            tracing::warn!("no terminal {vt}: {e}");
        }
    }

    fn import(&mut self, b: &Dmabuf) -> bool {
        match &mut self.screen.borrow_mut().kind {
            Kind::Gl(r, _) => r.import_dmabuf(b, None).is_ok(),
            Kind::Soft(..) => false,
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn names_of_monitors() {
        let mut e = vec![0; 128];
        assert_eq!(super::model(&e), None);
        e[72..90].copy_from_slice(b"\0\0\0\xfc\0DELL U2720Q\n ");
        assert_eq!(super::model(&e).as_deref(), Some("DELL U2720Q"));
        assert_eq!(super::model(&e[..100]), None);
    }
}
