//! Surfaces drawn by a `ui-host`. Porthole keeps their finished layers, so it can scroll, fade and move them without
//! asking the program that drew them.

use std::{collections::BTreeMap, os::fd::OwnedFd, time::Instant};

use anyhow::{Result, bail};
use porthole_ipc::{Layer, Paint, Rect, Shared, Target};
use smithay::{
    backend::{allocator::Fourcc, renderer::element::memory::MemoryRenderBuffer},
    utils::{Rectangle, Transform},
};

/// Largest buffer side. A mad app shouldn't take all memory.
const MAX_SIDE: u32 = 16384;

pub struct Buf {
    shared: Shared,
    pub mem: MemoryRenderBuffer,
    pub w: u32,
    pub h: u32,
    pub scale: f32,
    pub top: i32,
}

/// What a layer's animation changes.
#[derive(Clone, Copy, PartialEq)]
struct Pose {
    opacity: f32,
    dx: f32,
    dy: f32,
    scale: f32,
}

impl Pose {
    fn of(l: &Layer) -> Self {
        Self { opacity: l.opacity, dx: l.dx, dy: l.dy, scale: l.scale }
    }

    fn mix(self, o: Pose, t: f32) -> Pose {
        let f = |a: f32, b: f32| a + (b - a) * t;
        Pose { opacity: f(self.opacity, o.opacity), dx: f(self.dx, o.dx), dy: f(self.dy, o.dy), scale: f(self.scale, o.scale) }
    }
}

struct L {
    info: Layer,
    buf: Option<Buf>,
    scroll: f32,
    scroll_to: f32,
    from: Pose,
    since: Instant,
}

impl L {
    fn progress(&self, now: Instant) -> f32 {
        if self.info.ms <= 0.0 {
            return 1.0;
        }
        (now.saturating_duration_since(self.since).as_secs_f32() * 1000.0 / self.info.ms).min(1.0)
    }

    fn pose(&self, now: Instant) -> Pose {
        match self.progress(now) {
            1.0 => Pose::of(&self.info),
            t => self.from.mix(Pose::of(&self.info), ease(self.info.easing, t)),
        }
    }

    fn room(&self) -> f32 {
        self.info.viewport.map_or(0.0, |v| (self.info.h - v.1).max(0.0))
    }
}

fn ease([x1, y1, x2, y2]: [f32; 4], t: f32) -> f32 {
    let at = |a: f32, b: f32, s: f32| 3.0 * a * s * (1.0 - s).powi(2) + 3.0 * b * s * s * (1.0 - s) + s.powi(3);
    let (mut lo, mut hi) = (0.0, 1.0);
    for _ in 0..16 {
        let mid = (lo + hi) / 2.0;
        if at(x1, x2, mid) < t { lo = mid } else { hi = mid }
    }
    at(y1, y2, (lo + hi) / 2.0)
}

/// A piece of a surface where it is now, in the surface's units.
pub struct Piece<'a> {
    pub buf: &'a Buf,
    pub at: Rect,
    /// What part of `at` can be seen.
    pub clip: Rect,
    pub opacity: f32,
}

struct Spot {
    x: f32,
    y: f32,
    scale: f32,
    clip: Rect,
    opacity: f32,
}

pub fn meet(a: Rect, b: Rect) -> Rect {
    let (x, y) = (a.x.max(b.x), a.y.max(b.y));
    Rect::new(x, y, ((a.x + a.w).min(b.x + b.w) - x).max(0.0), ((a.y + a.h).min(b.y + b.h) - y).max(0.0))
}

pub struct Surface {
    pub target: Target,
    pub want: (f32, f32),
    pub sent: Option<(f32, f32, f32, bool)>,
    pub active: bool,
    pub cursor: porthole_ipc::Cursor,
    layers: BTreeMap<u64, L>,
    /// Identities of the scroll marks.
    pub marks: [crate::state::Fill; 4],
}

impl Surface {
    pub fn new(target: Target, want: (f32, f32)) -> Self {
        Self { target, want, sent: None, active: false, cursor: porthole_ipc::Cursor::Default, layers: BTreeMap::new(), marks: Default::default() }
    }

    pub fn is_drawn(&self) -> bool {
        self.layers.values().any(|l| l.buf.is_some())
    }

    pub fn commit(&mut self, layers: Vec<Layer>, paints: Vec<Paint>, removed: Vec<u64>, fds: Vec<OwnedFd>) -> Result<()> {
        let now = Instant::now();
        for k in removed {
            self.layers.remove(&k);
        }
        for info in layers {
            let nums = [info.x, info.y, info.w, info.h, info.opacity, info.dx, info.dy, info.scale, info.ms];
            if nums.iter().any(|n| !n.is_finite()) {
                bail!("a layer has no place");
            }
            match self.layers.get_mut(&info.key) {
                Some(l) => {
                    if Pose::of(&l.info) != Pose::of(&info) {
                        l.from = l.pose(now);
                        l.since = now;
                    }
                    let to = info.scroll_to;
                    l.info = info;
                    if let Some(to) = to {
                        (l.scroll, l.scroll_to) = (to, to);
                    }
                    let room = l.room();
                    (l.scroll, l.scroll_to) = (l.scroll.clamp(0.0, room), l.scroll_to.clamp(0.0, room));
                }
                None => {
                    let scroll = info.scroll_to.unwrap_or(0.0);
                    self.layers.insert(info.key, L { from: Pose::of(&info), buf: None, scroll, scroll_to: scroll, since: now, info });
                }
            }
        }
        let mut fds = fds.into_iter();
        for p in paints {
            let Some(l) = self.layers.get_mut(&p.key) else { bail!("pixels for a layer that doesn't exist") };
            if p.w == 0 || p.h == 0 || p.w > MAX_SIDE || p.h > MAX_SIDE {
                bail!("a buffer of {} by {}", p.w, p.h);
            }
            let (w, h) = (p.w as usize, p.h as usize);
            let mut all = false;
            if p.fresh {
                let Some(fd) = fds.next() else { bail!("a new buffer without its memory") };
                let shared = Shared::open(&fd, w * h * 4)?;
                let mem = match l.buf.take() {
                    Some(b) if (b.w, b.h) == (p.w, p.h) => b.mem,
                    _ => MemoryRenderBuffer::new(Fourcc::Abgr8888, (p.w as i32, p.h as i32), 1, Transform::Normal, None),
                };
                l.buf = Some(Buf { shared, mem, w: p.w, h: p.h, scale: p.scale, top: p.top });
                all = true;
            }
            let Some(b) = l.buf.as_mut().filter(|b| (b.w, b.h) == (p.w, p.h)) else { bail!("a buffer of another size") };
            (b.scale, b.top) = (p.scale, p.top);
            let [dx, dy, dw, dh] = if all { [0, 0, p.w, p.h] } else { p.damage };
            let (dx, dy) = (dx.min(p.w) as usize, dy.min(p.h) as usize);
            let (dw, dh) = ((dw as usize).min(w - dx), (dh as usize).min(h - dy));
            // The surface waits for `Done` before it writes again.
            let src = unsafe { b.shared.bytes() };
            let _ = b.mem.render().draw(|dst| {
                for y in dy..dy + dh {
                    let at = (y * w + dx) * 4;
                    dst[at..at + dw * 4].copy_from_slice(&src[at..at + dw * 4]);
                }
                Ok::<_, ()>(vec![Rectangle::new((dx as i32, dy as i32).into(), (dw as i32, dh as i32).into())])
            });
        }
        Ok(())
    }

    /// Moves scrolling and animations along. Returns the layers that scrolled, and whether there is more to come.
    pub fn step(&mut self, now: Instant, dt: f32) -> (Vec<(u64, f32)>, bool) {
        let (mut scrolled, mut more) = (vec![], false);
        for (k, l) in &mut self.layers {
            more |= l.progress(now) < 1.0;
            if l.scroll != l.scroll_to {
                l.scroll += (l.scroll_to - l.scroll) * (1.0 - (-dt / 0.045).exp());
                if (l.scroll - l.scroll_to).abs() < 0.5 {
                    l.scroll = l.scroll_to;
                }
                more |= l.scroll != l.scroll_to;
                scrolled.push((*k, l.scroll));
            }
        }
        (scrolled, more)
    }

    fn spot(&self, key: u64, now: Instant, depth: u8) -> Option<Spot> {
        let l = self.layers.get(&key)?;
        let up = match l.info.parent {
            Some(p) if depth < 32 => {
                let s = self.spot(p, now, depth + 1)?;
                Spot { y: s.y - self.layers[&p].scroll * s.scale, ..s }
            }
            Some(_) => return None,
            None => Spot { x: 0.0, y: 0.0, scale: 1.0, clip: Rect::new(-1e6, -1e6, 2e6, 2e6), opacity: 1.0 },
        };
        let (i, p) = (&l.info, l.pose(now));
        let size = i.viewport.unwrap_or((i.w, i.h));
        let at = |o: f32, p: f32, side: f32, k: f32| o + up.scale * (p + (1.0 - k) * side / 2.0);
        let (x, y) = (at(up.x, i.x + p.dx, size.0, p.scale), at(up.y, i.y + p.dy, size.1, p.scale));
        let scale = up.scale * p.scale;
        let clip = match i.viewport {
            Some((w, h)) => meet(up.clip, Rect::new(x, y, w * scale, h * scale)),
            None => up.clip,
        };
        Some(Spot { x, y, scale, clip, opacity: up.opacity * p.opacity })
    }

    fn order(&self) -> Vec<u64> {
        let mut k: Vec<_> = self.layers.iter().map(|(k, l)| (std::cmp::Reverse(l.info.order), *k)).collect();
        k.sort();
        k.into_iter().map(|k| k.1).collect()
    }

    /// Everything to draw, nearest first.
    pub fn pieces(&self, now: Instant) -> Vec<Piece<'_>> {
        let all = self.order().into_iter().filter_map(|k| {
            let (l, s) = (&self.layers[&k], self.spot(k, now, 0)?);
            let b = l.buf.as_ref()?;
            let y = s.y - l.scroll * s.scale + b.top as f32 / b.scale * s.scale;
            let at = Rect::new(s.x, y, b.w as f32 / b.scale * s.scale, b.h as f32 / b.scale * s.scale);
            let clip = meet(at, s.clip);
            (clip.w > 0.0 && clip.h > 0.0 && s.opacity > 0.0).then_some(Piece { buf: b, at, clip, opacity: s.opacity })
        });
        all.collect()
    }

    /// Whether something is painted here.
    pub fn is_solid(&self, x: f32, y: f32) -> bool {
        self.pieces(Instant::now()).iter().any(|p| {
            if !p.clip.contains(x, y) {
                return false;
            }
            let at = |v: f32, o: f32, side: f32, n: u32| (((v - o) / side * n as f32) as u32).min(n - 1) as usize;
            let i = at(y, p.at.y, p.at.h, p.buf.h) * p.buf.w as usize + at(x, p.at.x, p.at.w, p.buf.w);
            // Only a hint, so a surface that is writing meanwhile does no harm.
            unsafe { p.buf.shared.bytes()[i * 4 + 3] > 8 }
        })
    }

    /// Scrolls what is under the pointer, or the list around it once that is at its end.
    pub fn wheel(&mut self, x: f32, y: f32, dy: f32, smooth: bool) -> Option<(u64, f32)> {
        let now = Instant::now();
        for k in self.order() {
            let Some(s) = self.spot(k, now, 0) else { continue };
            let l = self.layers.get_mut(&k).unwrap();
            let (room, to) = (l.room(), (l.scroll_to + dy).clamp(0.0, l.room()));
            if room <= 0.0 || !s.clip.contains(x, y) || to == l.scroll_to {
                continue;
            }
            l.scroll_to = to;
            if !smooth {
                l.scroll = to;
            }
            return Some((k, l.scroll));
        }
        None
    }

    /// Thin marks that show how far each list is scrolled.
    pub fn bars(&self, now: Instant) -> Vec<Rect> {
        let bar = |k: &u64| {
            let l = &self.layers[k];
            let (room, v) = (l.room(), l.info.viewport?);
            let s = self.spot(*k, now, 0).filter(|_| room > 1.0)?;
            let h = (v.1 * v.1 / l.info.h).max(24.0);
            let r = Rect::new(s.x + (v.0 - 6.0) * s.scale, s.y + (v.1 - h) * l.scroll / room * s.scale, 4.0 * s.scale, h * s.scale);
            Some(meet(r, s.clip)).filter(|r| r.w > 0.0 && r.h > 0.0)
        };
        self.layers.keys().filter_map(bar).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layer(key: u64, parent: Option<u64>, r: [f32; 4]) -> Layer {
        Layer {
            key,
            parent,
            order: key as u32,
            x: r[0],
            y: r[1],
            w: r[2],
            h: r[3],
            viewport: None,
            scroll_to: None,
            opacity: 1.0,
            dx: 0.0,
            dy: 0.0,
            scale: 1.0,
            ms: 0.0,
            easing: [0.0, 0.0, 1.0, 1.0],
        }
    }

    fn paint(key: u64, w: u32, h: u32) -> (Paint, OwnedFd) {
        let (mut s, fd) = Shared::create((w * h * 4) as usize).unwrap();
        unsafe { s.bytes_mut().fill(255) };
        (Paint { key, fresh: true, w, h, scale: 1.0, top: 0, damage: [0, 0, w, h] }, fd)
    }

    #[test]
    fn lists_scroll_here_and_carry_what_is_on_them() {
        let mut s = Surface::new(Target::Panel, (100.0, 100.0));
        let list = Layer { viewport: Some((100.0, 50.0)), ..layer(2, Some(1), [0.0, 50.0, 100.0, 200.0]) };
        let (a, b, c) = (paint(1, 100, 100), paint(2, 100, 200), paint(3, 10, 10));
        s.commit(vec![layer(1, None, [0.0, 0.0, 100.0, 100.0]), list, layer(3, Some(2), [5.0, 60.0, 10.0, 10.0])], vec![a.0, b.0, c.0], vec![], vec![a.1, b.1, c.1]).unwrap();
        // The badge on the list starts outside of what can be seen.
        assert_eq!(s.pieces(Instant::now()).len(), 2);
        assert_eq!(s.wheel(10.0, 10.0, 40.0, false), None);
        assert_eq!(s.wheel(10.0, 60.0, 40.0, false), Some((2, 40.0)));
        let p = s.pieces(Instant::now());
        assert_eq!((p.len(), p[0].at.y), (3, 70.0));
        assert_eq!(s.wheel(10.0, 60.0, 4000.0, false), Some((2, 150.0)));
        assert_eq!(s.wheel(10.0, 60.0, 1.0, false), None);
    }

    #[test]
    fn wrong_buffers_are_refused() {
        let mut s = Surface::new(Target::Panel, (100.0, 100.0));
        let (p, fd) = paint(1, 10, 10);
        assert!(s.commit(vec![], vec![p.clone()], vec![], vec![]).is_err());
        s.commit(vec![layer(1, None, [0.0; 4])], vec![], vec![], vec![]).unwrap();
        assert!(s.commit(vec![], vec![Paint { h: 11, ..p.clone() }], vec![], vec![fd]).is_err());
        assert!(s.commit(vec![], vec![Paint { fresh: false, ..p.clone() }], vec![], vec![]).is_err());
        let (p, fd) = paint(1, 10, 10);
        s.commit(vec![], vec![Paint { damage: [9, 9, 900, u32::MAX], ..p }], vec![], vec![fd]).unwrap();
        s.commit(vec![], vec![Paint { fresh: false, damage: [9, 9, 900, u32::MAX], ..paint(1, 10, 10).0 }], vec![], vec![]).unwrap();
    }
}
