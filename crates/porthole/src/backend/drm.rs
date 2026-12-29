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
            DrmDevice, DrmDeviceFd, DrmEvent, DrmNode,
            compositor::{DrmCompositor, FrameFlags},
            exporter::gbm::GbmFramebufferExporter,
        },
        egl::{EGLContext, EGLDevice, EGLDisplay},
        libinput::{LibinputInputBackend, LibinputSessionInterface},
        renderer::{ImportDma, ImportMemWl, gles::GlesRenderer, pixman::PixmanRenderer},
        session::{Event as SessionEvent, Session, libseat::LibSeatSession},
        udev::{all_gpus, primary_gpu},
    },
    output::Output,
    reexports::{
        calloop::LoopHandle,
        drm::control::{Device as _, ModeTypeFlags, connector, crtc},
        input::Libinput,
        rustix::fs::OFlags,
    },
    utils::DeviceFd,
    wayland::dmabuf::DmabufFeedbackBuilder,
};

use super::Backend;
use crate::{
    render::{BACK, Pictures},
    state::Porthole,
};

type Gl = DrmCompositor<GbmAllocator<DrmDeviceFd>, GbmFramebufferExporter<DrmDeviceFd>, (), DrmDeviceFd>;
type Soft = DrmCompositor<DumbAllocator, DrmDeviceFd, (), DrmDeviceFd>;

enum Kind {
    Gl(Box<GlesRenderer>, Box<Gl>),
    Soft(Box<PixmanRenderer>, Box<Soft>),
}

struct Screen {
    kind: Kind,
    drm: DrmDevice,
    active: bool,
}

struct Drm {
    screen: Rc<RefCell<Screen>>,
    pics: Pictures,
}

type Start = Box<dyn FnOnce(&mut Porthole) -> Result<()>>;

fn device(seat: &str) -> Result<PathBuf> {
    if let Some(p) = std::env::var_os("PORTHOLE_DRM_DEVICE") {
        return Ok(p.into());
    }
    let first = primary_gpu(seat).ok().flatten();
    first.or_else(|| all_gpus(seat).ok()?.into_iter().next()).ok_or_else(|| anyhow!("this PC has no graphics device"))
}

/// The first screen that is plugged in, and something to drive it with.
fn screen(drm: &DrmDevice) -> Result<(connector::Info, crtc::Handle)> {
    let all = drm.resource_handles()?;
    for c in all.connectors() {
        let c = drm.get_connector(*c, true)?;
        if c.state() != connector::State::Connected || c.modes().is_empty() {
            continue;
        }
        for e in c.encoders() {
            let Ok(e) = drm.get_encoder(*e) else { continue };
            if let Some(crtc) = all.filter_crtcs(e.possible_crtcs()).first() {
                return Ok((c, *crtc));
            }
        }
    }
    bail!("no screen is plugged in")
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
    let path = device(&seat)?;
    let fd = session.open(&path, OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOCTTY | OFlags::NONBLOCK)?;
    let fd = DrmDeviceFd::new(DeviceFd::from(fd));
    let (mut drm, vblanks) = DrmDevice::new(fd.clone(), true)?;
    let gbm = GbmDevice::new(fd.clone()).context("no GBM")?;
    let (connector, crtc) = screen(&drm)?;
    let mode = connector.modes().iter().find(|m| m.mode_type().contains(ModeTypeFlags::PREFERRED)).unwrap_or(&connector.modes()[0]);
    let refresh = (mode.vrefresh().max(1) * 1000) as i32;
    let frame = Duration::from_secs_f64(1000.0 / refresh as f64);
    let (w, h) = mode.size();
    let mm = connector.size().unwrap_or((0, 0));
    let name = format!("{}-{}", connector.interface().as_str(), connector.interface_id());
    let output = super::output((w as u32, h as u32), &name, (mm.0 as i32, mm.1 as i32), refresh);
    let surface = drm.create_surface(crtc, *mode, &[connector.handle()])?;
    let cursor = drm.cursor_size();
    let formats = [Fourcc::Xrgb8888, Fourcc::Argb8888];
    let kind = match gl(&gbm) {
        Ok(r) => {
            let alloc = GbmAllocator::new(gbm.clone(), GbmBufferFlags::RENDERING | GbmBufferFlags::SCANOUT);
            let node = DrmNode::from_file(&fd).ok();
            let export = GbmFramebufferExporter::new(gbm.clone(), node.into());
            let have = r.egl_context().dmabuf_render_formats().clone();
            let c = DrmCompositor::new(&output, surface, None, alloc, export, formats, have, cursor, Some(gbm))?;
            Kind::Gl(Box::new(r), Box::new(c))
        }
        Err(e) => {
            tracing::info!("drawing without a GPU: {e:#}");
            let have = formats.map(|code| smithay::backend::allocator::Format { code, modifier: Modifier::Linear });
            let c = DrmCompositor::new(&output, surface, None, DumbAllocator::new(fd.clone()), fd.clone(), formats, have, cursor, Some(gbm))?;
            Kind::Soft(Box::new(PixmanRenderer::new()?), Box::new(c))
        }
    };
    tracing::info!("{name} at {w}x{h}, {} Hz, on {}", refresh / 1000, path.display());
    let screen = Rc::new(RefCell::new(Screen { kind, drm, active: true }));

    let s = screen.clone();
    let mut last = Instant::now();
    handle
        .insert_source(vblanks, move |e, _, p| match e {
            DrmEvent::VBlank(_) => {
                let r = match &mut s.borrow_mut().kind {
                    Kind::Gl(_, c) => c.frame_submitted().map(drop).map_err(|e| e.to_string()),
                    Kind::Soft(_, c) => c.frame_submitted().map(drop).map_err(|e| e.to_string()),
                };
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
                        Kind::Gl(_, c) => c.reset_state(),
                        Kind::Soft(_, c) => c.reset_state(),
                    };
                    if let Err(e) = r {
                        tracing::warn!("{e}");
                    }
                    s.active = true;
                    p.dirty = true;
                    p.busy = false;
                }
            }
        })
        .map_err(|e| e.error)?;

    let s = screen.clone();
    let start: Start = Box::new(move |p| {
        // Held as long as the devices are.
        let _ = &session;
        if let Kind::Gl(r, _) = &s.borrow().kind {
            p.wl.shm.update_formats(r.shm_formats());
            let node = DrmNode::from_file(&fd)?;
            let feedback = DmabufFeedbackBuilder::new(node.dev_id(), r.dmabuf_formats()).build()?;
            p.wl.dmabuf.create_global_with_default_feedback::<Porthole>(&p.display, &feedback);
        }
        Box::leak(Box::new(session));
        Ok(())
    });
    Ok((Box::new(Drm { screen, pics: Pictures::default() }), output, start))
}

impl Backend for Drm {
    fn draw(&mut self, p: &mut Porthole) -> Result<bool> {
        let mut s = self.screen.borrow_mut();
        if !s.active {
            return Ok(false);
        }
        let now = Instant::now();
        // Copies the picture's error text out, because the two renderers have different ones.
        macro_rules! draw {
            ($r:expr, $c:expr) => {{
                let e = p.elements($r.as_mut(), &mut self.pics, now, true);
                let f = $c.render_frame($r.as_mut(), &e, BACK, FrameFlags::DEFAULT).map_err(|e| anyhow!("{e}"))?;
                if f.is_empty {
                    return Ok(false);
                }
                if let smithay::backend::drm::compositor::PrimaryPlaneElement::Swapchain(s) = &f.primary_element {
                    let _ = s.sync.wait();
                }
                drop(f);
                $c.queue_frame(()).map_err(|e| anyhow!("{e}"))?;
            }};
        }
        match &mut s.kind {
            Kind::Gl(r, c) => draw!(r, c),
            Kind::Soft(r, c) => draw!(r, c),
        }
        Ok(true)
    }

    fn import(&mut self, b: &Dmabuf) -> bool {
        match &mut self.screen.borrow_mut().kind {
            Kind::Gl(r, _) => r.import_dmabuf(b, None).is_ok(),
            Kind::Soft(..) => false,
        }
    }
}
