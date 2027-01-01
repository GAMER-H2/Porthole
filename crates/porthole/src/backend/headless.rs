//! Draws into memory, as often as a real screen would, for tests. With a graphics card, apps can use that as on a real screen.

use std::{fs::File, path::Path, time::Instant};

use anyhow::{Context, Result};
use smithay::{
    backend::{
        allocator::{Fourcc, dmabuf::Dmabuf, gbm::GbmDevice},
        drm::{DrmDeviceFd, DrmNode},
        egl::{EGLContext, EGLDisplay},
        renderer::{
            Bind, ExportMem, ImportDma, Offscreen,
            damage::OutputDamageTracker,
            gles::{GlesRenderer, GlesTexture},
            pixman::PixmanRenderer,
        },
    },
    output::Output,
    reexports::pixman::Image,
    utils::{Buffer, DeviceFd, Rectangle, Size, Transform},
    wayland::dmabuf::DmabufFeedbackBuilder,
};

use porthole_ipc::{Display, Mode, Monitor};

use super::{Backend, Shown};
use crate::{
    render::{BACK, Pictures},
    state::Porthole,
};

enum Kind {
    Soft(PixmanRenderer, Image<'static, 'static>),
    Gl(Box<GlesRenderer>, GlesTexture),
}

pub struct Headless {
    kind: Kind,
    damage: OutputDamageTracker,
    pics: Pictures,
    last: Instant,
    output: Output,
    modes: Vec<Mode>,
}

pub type Start = Box<dyn FnOnce(&mut Porthole) -> Result<()>>;

/// `gpu` is a render node, such as `/dev/dri/renderD128`.
pub fn new((w, h, rate): (u32, u32, u32), gpu: Option<&Path>) -> Result<(Headless, Output, Start)> {
    let output = super::output((w, h), "headless", (0, 0), rate as i32);
    let size = Size::<i32, Buffer>::from((w as i32, h as i32));
    let mut start: Start = Box::new(|_| Ok(()));
    let kind = match gpu {
        None => {
            let mut r = PixmanRenderer::new()?;
            let image = r.create_buffer(Fourcc::Xrgb8888, size)?;
            Kind::Soft(r, image)
        }
        Some(at) => {
            let file = File::options().read(true).write(true).open(at).with_context(|| format!("opening {}", at.display()))?;
            let node = DrmNode::from_file(&file)?;
            let fd = DrmDeviceFd::new(DeviceFd::from(std::os::fd::OwnedFd::from(file.try_clone()?)));
            let mut r = unsafe { GlesRenderer::new(EGLContext::new(&EGLDisplay::new(GbmDevice::new(file)?)?)?)? };
            let image = r.create_buffer(Fourcc::Abgr8888, size)?;
            let feedback = DmabufFeedbackBuilder::new(node.dev_id(), r.dmabuf_formats()).build()?;
            start = Box::new(move |p| {
                p.wl.dmabuf.create_global_with_default_feedback::<Porthole>(&p.display, &feedback);
                p.wl.syncs(&p.display, fd);
                Ok(())
            });
            Kind::Gl(Box::new(r), image)
        }
    };
    // Something to choose from, for tests.
    let modes = vec![Mode { w, h, rate }, Mode { w: 1024, h: 640, rate: 75_000 }];
    Ok((Headless { kind, damage: OutputDamageTracker::from_output(&output), pics: Pictures::default(), last: Instant::now(), output: output.clone(), modes }, output, start))
}

impl Backend for Headless {
    fn draw(&mut self, p: &mut Porthole) -> Result<bool> {
        let now = Instant::now();
        macro_rules! draw {
            ($r:expr, $image:expr) => {{
                let e = p.elements($r, &mut self.pics, now, true);
                let mut fb = $r.bind($image)?;
                self.damage.render_output($r, &mut fb, 1, &e, BACK)?.damage.is_some()
            }};
        }
        let drawn = match &mut self.kind {
            Kind::Soft(r, image) => draw!(r, image),
            Kind::Gl(r, image) => draw!(r.as_mut(), image),
        };
        if !drawn {
            return Ok(false);
        }
        // The next turn of an imaginary screen.
        let next = p.period().saturating_sub(now - self.last);
        self.last = now + next;
        p.later(next);
        Ok(true)
    }

    fn import(&mut self, b: &Dmabuf) -> bool {
        match &mut self.kind {
            Kind::Soft(..) => false,
            Kind::Gl(r, _) => r.import_dmabuf(b, None).is_ok(),
        }
    }

    fn shot(&mut self, p: &Porthole) -> Result<Option<Vec<u8>>> {
        let Kind::Gl(r, _) = &mut self.kind else { return Ok(None) };
        let size = (p.desk.screen.0 as i32, p.desk.screen.1 as i32);
        let mut image: GlesTexture = r.create_buffer(Fourcc::Abgr8888, size.into())?;
        let e = p.elements(r.as_mut(), &mut Pictures::default(), Instant::now(), true);
        let mut fb = r.bind(&mut image)?;
        OutputDamageTracker::new(size, 1.0, Transform::Normal).render_output(r.as_mut(), &mut fb, 0, &e, BACK)?;
        let map = r.copy_framebuffer(&fb, Rectangle::from_size(size.into()), Fourcc::Abgr8888)?;
        Ok(Some(r.map_texture(&map)?.to_vec()))
    }

    fn show(&mut self, want: &Display) -> Result<Option<Shown>> {
        let mode = want.mode.filter(|m| self.modes.contains(m)).unwrap_or(self.modes[0]);
        let size = (mode.w as i32, mode.h as i32);
        if self.output.current_mode().is_none_or(|m| m.size != size.into()) {
            match &mut self.kind {
                Kind::Soft(r, image) => *image = r.create_buffer(Fourcc::Xrgb8888, size.into())?,
                Kind::Gl(r, image) => *image = r.create_buffer(Fourcc::Abgr8888, size.into())?,
            }
            self.output.change_current_state(Some(smithay::output::Mode { size: size.into(), refresh: mode.rate as i32 }), None, None, None);
            self.damage = OutputDamageTracker::from_output(&self.output);
        }
        let monitor = Monitor { id: "TEST-1".into(), name: "Headless".into(), modes: self.modes.clone() };
        Ok(Some(Shown { all: vec![monitor], monitor: "TEST-1".into(), mode, mm: 0 }))
    }
}
