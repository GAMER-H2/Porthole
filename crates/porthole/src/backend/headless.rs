//! Draws into memory, sixty times a second at most, for tests.

use std::time::Instant;

use anyhow::Result;
use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{Bind, Offscreen, damage::OutputDamageTracker, pixman::PixmanRenderer},
    },
    output::Output,
    reexports::pixman::Image,
};

use porthole_ipc::{Display, Mode, Monitor};

use super::{Backend, FRAME, Shown};
use crate::{
    render::{BACK, Pictures},
    state::Porthole,
};

pub struct Headless {
    renderer: PixmanRenderer,
    image: Image<'static, 'static>,
    damage: OutputDamageTracker,
    pics: Pictures,
    last: Instant,
    output: Output,
    modes: Vec<Mode>,
}

pub fn new(w: u32, h: u32) -> Result<(Headless, Output)> {
    let output = super::output((w, h), "headless", (0, 0), 60_000);
    let mut renderer = PixmanRenderer::new()?;
    let image = renderer.create_buffer(Fourcc::Xrgb8888, (w as i32, h as i32).into())?;
    // Something to choose from, for tests.
    let modes = vec![Mode { w, h, rate: 60_000 }, Mode { w: 1024, h: 640, rate: 75_000 }];
    Ok((Headless { renderer, image, damage: OutputDamageTracker::from_output(&output), pics: Pictures::default(), last: Instant::now(), output: output.clone(), modes }, output))
}

impl Backend for Headless {
    fn draw(&mut self, p: &mut Porthole) -> Result<bool> {
        let now = Instant::now();
        let e = p.elements(&mut self.renderer, &mut self.pics, now, true);
        let mut fb = self.renderer.bind(&mut self.image)?;
        let r = self.damage.render_output(&mut self.renderer, &mut fb, 1, &e, BACK)?;
        if r.damage.is_none() {
            return Ok(false);
        }
        // The next turn of an imaginary screen.
        let next = FRAME.saturating_sub(now - self.last);
        self.last = now + next;
        p.later(next);
        Ok(true)
    }

    fn show(&mut self, want: &Display) -> Result<Option<Shown>> {
        let mode = want.mode.filter(|m| self.modes.contains(m)).unwrap_or(self.modes[0]);
        let size = (mode.w as i32, mode.h as i32);
        if self.output.current_mode().is_none_or(|m| m.size != size.into()) {
            self.image = self.renderer.create_buffer(Fourcc::Xrgb8888, size.into())?;
            self.output.change_current_state(Some(smithay::output::Mode { size: size.into(), refresh: mode.rate as i32 }), None, None, None);
            self.damage = OutputDamageTracker::from_output(&self.output);
        }
        let monitor = Monitor { id: "TEST-1".into(), name: "Headless".into(), modes: self.modes.clone() };
        Ok(Some(Shown { all: vec![monitor], monitor: "TEST-1".into(), mode, mm: 0 }))
    }
}
