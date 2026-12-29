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

use super::{Backend, FRAME};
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
}

pub fn new(w: u32, h: u32) -> Result<(Headless, Output)> {
    let output = super::output((w, h), "headless", (0, 0), 60_000);
    let mut renderer = PixmanRenderer::new()?;
    let image = renderer.create_buffer(Fourcc::Xrgb8888, (w as i32, h as i32).into())?;
    Ok((Headless { renderer, image, damage: OutputDamageTracker::from_output(&output), pics: Pictures::default(), last: Instant::now() }, output))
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
}
