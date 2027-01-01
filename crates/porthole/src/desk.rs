//! Where windows are. A space has its own size, and a screen shows all of it, scaled to fit.

use std::collections::HashMap;

use porthole_ipc::{Rect, State, View, Win};

use crate::draw::BAR;

/// Height of the bar at the bottom, in units.
pub const PANEL: f32 = 44.0;
pub const MIN: (f32, f32) = (220.0, 120.0);

pub struct Desk {
    pub screen: (f32, f32),
    /// Pixels per unit of this screen.
    pub scale: f32,
    pub view: View,
    /// Serial of the user's last change to a window.
    changed: HashMap<u64, u64>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Edges {
    pub left: bool,
    pub right: bool,
    pub top: bool,
    pub bottom: bool,
}

impl Edges {
    pub fn any(self) -> bool {
        self.left || self.right || self.top || self.bottom
    }
}

impl Desk {
    pub fn new(screen: (u32, u32), scale: f32) -> Self {
        Self { screen: (screen.0 as f32, screen.1 as f32), scale, view: View::default(), changed: HashMap::new() }
    }

    /// Room for a space, in units.
    pub fn room(&self) -> (u32, u32) {
        ((self.screen.0 / self.scale) as u32, ((self.screen.1 / self.scale) - PANEL).max(1.0) as u32)
    }

    pub fn panel(&self) -> Rect {
        let h = (PANEL * self.scale).round();
        Rect::new(0.0, self.screen.1 - h, self.screen.0, h)
    }

    /// Pixels per unit of the space.
    pub fn zoom(&self) -> f32 {
        let (w, h) = self.view.size;
        if w <= 0.0 || h <= 0.0 {
            return self.scale;
        }
        let k = (self.screen.0 / w).min((self.screen.1 - self.panel().h) / h);
        // A space made for this screen is shown pixel by pixel.
        if (k / self.scale - 1.0).abs() < 0.01 { self.scale } else { k }
    }

    fn origin(&self) -> (f32, f32) {
        let k = self.zoom();
        let left = |side: f32, size: f32| ((side - size * k) / 2.0).max(0.0).round();
        (left(self.screen.0, self.view.size.0), left(self.screen.1 - self.panel().h, self.view.size.1))
    }

    pub fn to_space(&self, x: f32, y: f32) -> (f32, f32) {
        let (o, k) = (self.origin(), self.zoom());
        ((x - o.0) / k, (y - o.1) / k)
    }

    pub fn to_screen(&self, r: Rect) -> Rect {
        let (o, k) = (self.origin(), self.zoom());
        let (x, y) = ((o.0 + r.x * k).round(), (o.1 + r.y * k).round());
        Rect::new(x, y, (o.0 + (r.x + r.w) * k).round() - x, (o.1 + (r.y + r.h) * k).round() - y)
    }

    /// A window with its bar, in units of the space.
    pub fn frame(&self, w: &Win) -> Rect {
        match w.state {
            State::Normal | State::Minimized => w.rect,
            State::Maximized => Rect::new(0.0, 0.0, self.view.size.0, self.view.size.1),
            State::Fullscreen => {
                let (a, b) = (self.to_space(0.0, 0.0), self.to_space(self.screen.0, self.screen.1));
                Rect::new(a.0, a.1, b.0 - a.0, b.1 - a.1)
            }
        }
    }

    /// Units of the space that fill the screen.
    pub fn whole(&self) -> (i32, i32) {
        let (a, b) = (self.to_space(0.0, 0.0), self.to_space(self.screen.0, self.screen.1));
        ((b.0 - a.0).round() as i32, (b.1 - a.1).round() as i32)
    }

    pub fn get(&self, id: u64) -> Option<&Win> {
        self.view.windows.iter().find(|w| w.id == id)
    }

    /// Visible windows, nearest first.
    pub fn order(&self) -> Vec<&Win> {
        let mut v: Vec<_> = self.view.windows.iter().filter(|w| w.state != State::Minimized).collect();
        v.sort_by_key(|w| std::cmp::Reverse((w.z, w.id)));
        v
    }

    /// Takes over what the session says, except for windows the user has changed since.
    pub fn apply(&mut self, mut view: View) {
        self.changed.retain(|_, s| *s > view.seen);
        if view.space == self.view.space {
            for w in &mut view.windows {
                if let Some(mine) = self.changed.get(&w.id).and_then(|_| self.get(w.id)) {
                    (w.rect, w.z, w.state) = (mine.rect, mine.z, mine.state);
                }
            }
        }
        self.view = view;
    }

    /// Changes a window here and now. The session hears of it with this serial.
    pub fn change(&mut self, id: u64, serial: u64, f: impl FnOnce(&mut Win)) {
        if let Some(w) = self.view.windows.iter_mut().find(|w| w.id == id) {
            f(w);
            self.changed.insert(id, serial);
        }
    }

    pub fn top(&self) -> u64 {
        self.view.windows.iter().map(|w| w.z).max().unwrap_or(0)
    }

    /// Keeps enough of a window in reach to pull it back.
    pub fn moved(&self, start: Rect, dx: f32, dy: f32) -> Rect {
        let (w, h) = self.view.size;
        let x = (start.x + dx).clamp(80.0 - start.w, (w - 80.0).max(80.0 - start.w));
        Rect { x: x.round(), y: (start.y + dy).clamp(0.0, (h - BAR).max(0.0)).round(), ..start }
    }

    pub fn resized(&self, s: Rect, e: Edges, dx: f32, dy: f32) -> Rect {
        let (mut x, mut y, mut x2, mut y2) = (s.x, s.y, s.x + s.w, s.y + s.h);
        if e.left {
            x = (x + dx).min(x2 - MIN.0);
        }
        if e.right {
            x2 = (x2 + dx).max(x + MIN.0);
        }
        if e.top {
            y = (y + dy).max(0.0).min(y2 - MIN.1);
        }
        if e.bottom {
            y2 = (y2 + dy).max(y + MIN.1);
        }
        Rect::new(x.round(), y.round(), (x2 - x).round(), (y2 - y).round())
    }

    /// Where a window goes that is dropped at the edge of the space.
    pub fn snap(&self, x: f32, y: f32) -> Option<Result<Rect, State>> {
        let (w, h) = self.view.size;
        if y <= 1.0 {
            Some(Err(State::Maximized))
        } else if x <= 1.0 {
            Some(Ok(Rect::new(0.0, 0.0, (w / 2.0).floor(), h)))
        } else if x >= w - 2.0 {
            Some(Ok(Rect::new((w / 2.0).floor(), 0.0, (w / 2.0).ceil(), h)))
        } else {
            None
        }
    }
}

/// Which edges of a frame are here, a little outside included.
pub fn edges(r: Rect, x: f32, y: f32, reach: f32) -> Edges {
    let near = Rect::new(r.x - reach, r.y - reach, r.w + 2.0 * reach, r.h + 2.0 * reach);
    if !near.contains(x, y) {
        return Edges::default();
    }
    let corner = reach * 2.5;
    let (l, t) = (x - r.x, y - r.y);
    let (rt, b) = (r.x + r.w - x, r.y + r.h - y);
    let side = |d: f32| d < 1.0;
    let mut e = Edges { left: side(l), right: side(rt), top: side(t), bottom: side(b) };
    if e.left || e.right {
        (e.top, e.bottom) = (t < corner, b < corner);
    } else if e.top || e.bottom {
        (e.left, e.right) = (l < corner, rt < corner);
    }
    e
}

#[cfg(test)]
mod tests {
    use porthole_ipc::WinKind;

    use super::*;

    fn win(id: u64, z: u64) -> Win {
        Win { id, title: String::new(), kind: WinKind::Native, rect: Rect::new(10.0, 10.0, 300.0, 200.0), z, state: State::Normal }
    }

    #[test]
    fn a_visitor_sees_the_whole_space() {
        let mut d = Desk::new((1280, 764), 1.0);
        assert_eq!(d.room(), (1280, 720));
        d.apply(View { space: 1, size: (1280.0, 720.0), windows: vec![win(1, 1)], seen: 0 });
        assert_eq!(d.to_screen(d.frame(&d.view.windows[0])), Rect::new(10.0, 10.0, 300.0, 200.0));
        // A tall space on a wide screen, in the middle.
        d.apply(View { space: 2, size: (720.0, 1440.0), windows: vec![win(1, 1)], seen: 0 });
        assert_eq!(d.zoom(), 0.5);
        let r = d.to_screen(Rect::new(0.0, 0.0, 720.0, 1440.0));
        assert_eq!(r, Rect::new(460.0, 0.0, 360.0, 720.0));
        assert_eq!(d.to_space(460.0, 720.0), (0.0, 1440.0));
    }

    #[test]
    fn late_news_does_not_undo_a_drag() {
        let mut d = Desk::new((1280, 764), 1.0);
        let v = |x: f32, seen| {
            let mut w = win(1, 1);
            w.rect.x = x;
            View { space: 1, size: (1280.0, 720.0), windows: vec![w], seen }
        };
        d.apply(v(10.0, 0));
        d.change(1, 5, |w| w.rect.x = 90.0);
        d.apply(v(50.0, 4));
        assert_eq!(d.view.windows[0].rect.x, 90.0);
        d.apply(v(70.0, 5));
        assert_eq!(d.view.windows[0].rect.x, 70.0);
    }

    #[test]
    fn windows_stay_in_reach() {
        let mut d = Desk::new((1280, 764), 1.0);
        d.apply(View { space: 1, size: (1280.0, 720.0), windows: vec![], seen: 0 });
        let r = Rect::new(100.0, 100.0, 300.0, 200.0);
        assert_eq!(d.moved(r, -9000.0, -9000.0), Rect { x: -220.0, y: 0.0, ..r });
        assert_eq!(d.moved(r, 9000.0, 9000.0), Rect { x: 1200.0, y: 686.0, ..r });
        let e = edges(r, 98.0, 99.0, 6.0);
        assert!(e.left && e.top && !e.right && !e.bottom);
        assert_eq!(d.resized(r, e, 500.0, 500.0), Rect::new(180.0, 180.0, 220.0, 120.0));
        assert!(!edges(r, 200.0, 200.0, 6.0).any());
    }
}
