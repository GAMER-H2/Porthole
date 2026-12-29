//! A window on another desktop, for development.

use anyhow::{Result, anyhow};
use smithay::{
    backend::{
        renderer::{damage::OutputDamageTracker, gles::GlesRenderer},
        winit::{self, WinitEvent, WinitGraphicsBackend},
    },
    output::{Mode, Output},
    reexports::calloop::LoopHandle,
    utils::{Rectangle, Transform},
};

use super::Backend;
use crate::{
    render::{BACK, Pictures},
    state::Porthole,
};

pub struct Nested {
    backend: WinitGraphicsBackend<GlesRenderer>,
    output: Output,
    damage: OutputDamageTracker,
    pics: Pictures,
}

type Start = Box<dyn FnOnce(&mut Porthole) -> Result<()>>;

pub fn new(handle: &LoopHandle<'static, Porthole>) -> Result<(Nested, Output, Start)> {
    let (backend, events) = winit::init::<GlesRenderer>().map_err(|e| anyhow!("no window: {e}"))?;
    let size = backend.window_size();
    let output = super::output((size.w as u32, size.h as u32), "nested", (0, 0), 60_000);
    let o = output.clone();
    handle
        .insert_source(events, move |e, _, p| match e {
            WinitEvent::Resized { size, .. } => {
                o.change_current_state(Some(Mode { size, refresh: 60_000 }), None, None, None);
                p.resized(size.w as u32, size.h as u32);
            }
            WinitEvent::Input(e) => p.input(e),
            WinitEvent::Redraw => p.dirty = true,
            WinitEvent::CloseRequested => p.stopping = true,
            WinitEvent::Focus(_) => {}
        })
        .map_err(|e| e.error)?;
    // The other desktop's picture is upside down compared to ours.
    let damage = OutputDamageTracker::new(size, 1.0, Transform::Flipped180);
    let start: Start = Box::new(|p| {
        p.wl.shm.update_formats([]);
        Ok(())
    });
    Ok((Nested { backend, output: output.clone(), damage, pics: Pictures::default() }, output, start))
}

impl Backend for Nested {
    fn draw(&mut self, p: &mut Porthole) -> Result<bool> {
        let size = self.output.current_mode().expect("set above").size;
        if !matches!(self.damage.mode(), smithay::output::OutputModeSource::Static { size: s, .. } if *s == size) {
            self.damage = OutputDamageTracker::new(size, 1.0, Transform::Flipped180);
        }
        let age = self.backend.buffer_age().unwrap_or(0);
        let damage = {
            let (r, mut fb) = self.backend.bind()?;
            let e = p.elements(r, &mut self.pics, std::time::Instant::now(), true);
            self.damage.render_output(r, &mut fb, age, &e, BACK)?.damage.cloned()
        };
        let Some(d) = damage else { return Ok(false) };
        self.backend.window().set_cursor_visible(false);
        self.backend.submit(Some(&if d.is_empty() { vec![Rectangle::from_size(size)] } else { d }))?;
        p.later(super::FRAME);
        Ok(true)
    }
}
