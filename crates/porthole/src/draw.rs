//! The few things Porthole draws itself: title bars, placeholders, the backdrop and the pointer.

use ab_glyph::{Font, FontVec, PxScale, ScaleFont};
use porthole_ipc::{Cursor, Rect};
use smithay::{
    backend::{allocator::Fourcc, renderer::element::memory::MemoryRenderBuffer},
    utils::Transform,
};
use tiny_skia::{Color, FillRule, FilterQuality, GradientStop, LinearGradient, Paint, Path, PathBuilder, Pixmap, PixmapPaint, Point, PremultipliedColorU8, SpreadMode, Stroke};

pub const BAR: f32 = 34.0;
const BAR_ON: [u8; 3] = [0x2e, 0x2b, 0x33];
const BAR_OFF: [u8; 3] = [0x25, 0x23, 0x29];
const FG: [u8; 3] = [0xec, 0xe8, 0xef];
const DIM: [u8; 3] = [0x8d, 0x87, 0x96];
const ACCENT: [u8; 3] = [0xf0, 0xa0, 0x4b];

/// Buttons in the title bar, from the right.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Btn {
    Close,
    Maximize,
    Minimize,
}

pub const BTNS: [Btn; 3] = [Btn::Close, Btn::Maximize, Btn::Minimize];

/// Where a button is in a bar of this width.
pub fn button(b: Btn, w: f32) -> Rect {
    let i = BTNS.iter().position(|x| *x == b).unwrap() as f32;
    Rect::new(w - (i + 1.0) * 34.0, 0.0, 34.0, BAR)
}

pub fn move_here(w: f32, h: f32) -> Rect {
    Rect::new(w / 2.0 - 60.0, h / 2.0 + 44.0, 120.0, 32.0)
}

fn color(c: [u8; 3]) -> Color {
    Color::from_rgba8(c[0], c[1], c[2], 255)
}

fn fill(c: [u8; 3]) -> Paint<'static> {
    let mut p = Paint::default();
    p.set_color(color(c));
    p
}

fn rounded(r: Rect, k: f32) -> Option<Path> {
    let mut p = PathBuilder::new();
    let (x, y, x2, y2) = (r.x, r.y, r.x + r.w, r.y + r.h);
    p.move_to(x + k, y);
    p.line_to(x2 - k, y);
    p.quad_to(x2, y, x2, y + k);
    p.line_to(x2, y2 - k);
    p.quad_to(x2, y2, x2 - k, y2);
    p.line_to(x + k, y2);
    p.quad_to(x, y2, x, y2 - k);
    p.line_to(x, y + k);
    p.quad_to(x, y, x + k, y);
    p.close();
    p.finish()
}

pub fn buffer(p: &Pixmap) -> MemoryRenderBuffer {
    MemoryRenderBuffer::from_slice(p.data(), Fourcc::Abgr8888, (p.width() as i32, p.height() as i32), 1, Transform::Normal, None)
}

pub struct Draw {
    fonts: Vec<FontVec>,
}

impl Draw {
    pub fn new() -> Self {
        let mut db = fontdb::Database::new();
        db.load_system_fonts();
        let mut fonts = vec![];
        for name in ["Adwaita Sans", "Inter", "Noto Sans", "Cantarell", "DejaVu Sans", "Noto Sans CJK JP"] {
            let q = fontdb::Query { families: &[fontdb::Family::Name(name)], weight: fontdb::Weight(600), ..Default::default() };
            if let Some(id) = db.query(&q)
                && let Some(Ok(mut f)) = db.with_face_data(id, |d, i| FontVec::try_from_vec_and_index(d.to_vec(), i))
            {
                use ab_glyph::VariableFont;
                f.set_variation(b"wght", 600.0);
                fonts.push(f);
            }
        }
        if fonts.is_empty() {
            tracing::warn!("no font found, titles stay empty");
        }
        Self { fonts }
    }

    /// A line of text on a dark ground, for the top of the screen.
    pub fn sign(&self, s: &str, k: f32) -> Option<Pixmap> {
        let (px, h) = (13.0 * k, (34.0 * k).round());
        let w = (self.text(None, s, 0.0, 0.0, px, 900.0 * k, FG) + 32.0 * k).round();
        let mut p = Pixmap::new(w as u32, h as u32)?;
        p.fill_path(&rounded(Rect::new(0.0, 0.0, w, h), 10.0 * k)?, &fill(BAR_ON), FillRule::Winding, tiny_skia::Transform::identity(), None);
        self.text(Some(&mut p), s, 16.0 * k, h / 2.0, px, w, FG);
        Some(p)
    }

    /// Writes one line. `x` is its left side and `y` its middle. Returns its width.
    fn text(&self, to: Option<&mut Pixmap>, s: &str, x: f32, y: f32, px: f32, max: f32, c: [u8; 3]) -> f32 {
        let Some(first) = self.fonts.first() else { return 0.0 };
        let scale = PxScale::from(px * 1.2);
        let line = first.as_scaled(scale);
        let base = y + (line.ascent() + line.descent()) / 2.0;
        let mut glyphs = vec![];
        let mut at = x;
        for ch in s.chars().filter(|c| !c.is_control()) {
            let f = self.fonts.iter().find(|f| f.glyph_id(ch).0 != 0).unwrap_or(first);
            let g = f.glyph_id(ch);
            let w = f.as_scaled(scale).h_advance(g);
            if at + w - x > max {
                break;
            }
            glyphs.push((f, g.with_scale_and_position(scale, ab_glyph::point(at, base))));
            at += w;
        }
        let Some(to) = to else { return at - x };
        let (w, h) = (to.width() as i32, to.height() as i32);
        for (f, g) in glyphs {
            let Some(o) = f.outline_glyph(g) else { continue };
            let b = o.px_bounds();
            o.draw(|gx, gy, v| {
                let (px, py) = (b.min.x as i32 + gx as i32, b.min.y as i32 + gy as i32);
                if px < 0 || py < 0 || px >= w || py >= h {
                    return;
                }
                let p = &mut to.pixels_mut()[(py * w + px) as usize];
                let v = v.clamp(0.0, 1.0);
                let mix = |a: u8, b: u8| (a as f32 * (1.0 - v) + b as f32 * v) as u8;
                let a = mix(p.alpha(), 255);
                let of = |x: u8, y: u8| mix(x, y).min(a);
                *p = PremultipliedColorU8::from_rgba(of(p.red(), c[0]), of(p.green(), c[1]), of(p.blue(), c[2]), a).unwrap();
            });
        }
        at - x
    }

    /// A title bar of `w` units, at `k` pixels per unit.
    pub fn bar(&self, title: &str, w: f32, k: f32, active: bool, hover: Option<Btn>, square: bool) -> Option<Pixmap> {
        let mut p = Pixmap::new((w * k).round().max(1.0) as u32, (BAR * k).round() as u32)?;
        let (pw, ph) = (p.width() as f32, p.height() as f32);
        let radius = if square { 0.0 } else { 9.0 * k };
        let shape = rounded(Rect::new(0.0, 0.0, pw, ph + radius + 1.0), radius)?;
        p.fill_path(&shape, &fill(if active { BAR_ON } else { BAR_OFF }), FillRule::Winding, Transform2::identity(), None);
        self.text(Some(&mut p), title, 14.0 * k, ph / 2.0, 13.0 * k, pw - 132.0 * k, if active { FG } else { DIM });
        for b in BTNS {
            let r = button(b, w);
            if r.x < 0.0 {
                continue;
            }
            let (cx, cy, s) = ((r.x + r.w / 2.0) * k, ph / 2.0, 4.5 * k);
            let hot = hover == Some(b);
            if hot && let Some(c) = PathBuilder::from_circle(cx, cy, 11.0 * k) {
                p.fill_path(&c, &fill(if b == Btn::Close { [0xc8, 0x4f, 0x43] } else { [0x4a, 0x45, 0x52] }), FillRule::Winding, Transform2::identity(), None);
            }
            let mut l = PathBuilder::new();
            match b {
                Btn::Close => {
                    l.move_to(cx - s, cy - s);
                    l.line_to(cx + s, cy + s);
                    l.move_to(cx + s, cy - s);
                    l.line_to(cx - s, cy + s);
                }
                Btn::Maximize => l.push_rect(tiny_skia::Rect::from_ltrb(cx - s, cy - s, cx + s, cy + s)?),
                Btn::Minimize => {
                    l.move_to(cx - s, cy + s * 0.7);
                    l.line_to(cx + s, cy + s * 0.7);
                }
            }
            let stroke = Stroke { width: 1.3 * k, ..Default::default() };
            p.stroke_path(&l.finish()?, &fill(if active || hot { FG } else { DIM }), &stroke, Transform2::identity(), None);
        }
        Some(p)
    }

    /// What stands in for a window that runs on another PC.
    pub fn placeholder(&self, title: &str, host: &str, icon: Option<&str>, w: f32, h: f32, k: f32, hover: bool) -> Option<Pixmap> {
        let mut p = Pixmap::new((w * k).round().max(1.0) as u32, (h * k).round().max(1.0) as u32)?;
        p.fill(color([0x1d, 0x1b, 0x20]));
        let (cx, cy) = (w / 2.0, h / 2.0);
        let at = Rect::new((cx - 32.0) * k, (cy - 84.0) * k, 64.0 * k, 64.0 * k);
        let picture = icon.and_then(|f| Pixmap::load_png(f).ok());
        if let Some(i) = &picture {
            let size = at.w / i.width().max(i.height()) as f32;
            let paint = PixmapPaint { quality: FilterQuality::Bilinear, ..Default::default() };
            p.draw_pixmap(0, 0, i.as_ref(), &paint, Transform2::from_row(size, 0.0, 0.0, size, at.x, at.y), None);
        } else {
            p.fill_path(&rounded(at, 14.0 * k)?, &fill([0x5a, 0x50, 0x68]), FillRule::Winding, Transform2::identity(), None);
        }
        let mut line = |s: &str, y: f32, px: f32, c| {
            let width = self.text(None, s, 0.0, 0.0, px * k, (w - 24.0) * k, c);
            self.text(Some(&mut p), s, cx * k - width / 2.0, y * k, px * k, (w - 24.0) * k, c);
        };
        let letter: String = title.chars().next().into_iter().flat_map(char::to_uppercase).collect();
        if picture.is_none() {
            line(&letter, cy - 52.0, 28.0, FG);
        }
        line(title, cy + 2.0, 16.0, FG);
        line(&format!("Running on {host}"), cy + 24.0, 13.0, DIM);
        let b = move_here(w, h);
        let r = Rect::new(b.x * k, b.y * k, b.w * k, b.h * k);
        p.fill_path(&rounded(r, 8.0 * k)?, &fill(if hover { [0xf7, 0xb0, 0x66] } else { ACCENT }), FillRule::Winding, Transform2::identity(), None);
        let width = self.text(None, "Move here", 0.0, 0.0, 13.0 * k, b.w * k, FG);
        self.text(Some(&mut p), "Move here", cx * k - width / 2.0, (b.y + b.h / 2.0) * k, 13.0 * k, b.w * k, [0x2a, 0x1a, 0x05]);
        Some(p)
    }
}

type Transform2 = tiny_skia::Transform;

pub fn backdrop(w: u32, h: u32) -> Option<Pixmap> {
    let mut p = Pixmap::new(w, h)?;
    let stops = [(0.0, [0x3a, 0x2f, 0x45]), (0.55, [0x27, 0x22, 0x30]), (1.0, [0x3c, 0x2a, 0x22])];
    let stops: Vec<_> = stops.iter().map(|(at, c)| GradientStop::new(*at, color(*c))).collect();
    let shader = LinearGradient::new(Point::zero(), Point::from_xy(w as f32, h as f32), stops, SpreadMode::Pad, Transform2::identity())?;
    let paint = Paint { shader, ..Default::default() };
    p.fill_rect(tiny_skia::Rect::from_xywh(0.0, 0.0, w as f32, h as f32)?, &paint, Transform2::identity(), None);
    Some(p)
}

/// The pointer's picture and the point in it that points.
pub fn cursor(c: Cursor, k: f32) -> Option<(Pixmap, (i32, i32))> {
    // Hardware planes are at least this large, and some take no other size.
    let mut p = Pixmap::new(64, 64)?;
    let line = |pts: &[(f32, f32)], close: bool| {
        let mut b = PathBuilder::new();
        for (i, (x, y)) in pts.iter().enumerate() {
            if i == 0 { b.move_to(*x, *y) } else { b.line_to(*x, *y) }
        }
        if close {
            b.close();
        }
        b.finish()
    };
    let arrows = |angle: f32| {
        let pts = [(3.0, 12.0), (8.0, 7.0), (8.0, 10.7), (16.0, 10.7), (16.0, 7.0), (21.0, 12.0), (16.0, 17.0), (16.0, 13.3), (8.0, 13.3), (8.0, 17.0)];
        line(&pts, true).and_then(|p| p.transform(Transform2::from_rotate_at(angle, 12.0, 12.0)))
    };
    let (path, hot) = match c {
        Cursor::Default => (line(&[(2.0, 2.0), (2.0, 18.5), (6.3, 14.6), (9.2, 21.2), (12.2, 19.9), (9.4, 13.5), (15.0, 13.2)], true)?, (2.0, 2.0)),
        Cursor::Pointer => {
            let pts = [(8.0, 2.5), (10.2, 2.5), (10.6, 9.0), (17.5, 10.6), (18.6, 12.2), (17.4, 19.0), (15.8, 21.5), (9.5, 21.5), (4.0, 14.6), (4.6, 13.0), (6.4, 13.2), (7.8, 14.6)];
            (line(&pts, true)?, (9.0, 3.0))
        }
        Cursor::Text => {
            let pts = [(8.0, 3.0), (16.0, 3.0), (16.0, 4.6), (12.8, 4.6), (12.8, 19.4), (16.0, 19.4), (16.0, 21.0), (8.0, 21.0), (8.0, 19.4), (11.2, 19.4), (11.2, 4.6), (8.0, 4.6)];
            (line(&pts, true)?, (12.0, 12.0))
        }
        Cursor::Grab => (PathBuilder::from_circle(12.0, 12.0, 6.0)?, (12.0, 12.0)),
        Cursor::Wait => {
            (line(&[(6.0, 3.0), (18.0, 3.0), (18.0, 5.0), (13.4, 12.0), (18.0, 19.0), (18.0, 21.0), (6.0, 21.0), (6.0, 19.0), (10.6, 12.0), (6.0, 5.0)], true)?, (12.0, 12.0))
        }
        Cursor::ResizeH => (arrows(0.0)?, (12.0, 12.0)),
        Cursor::ResizeV => (arrows(90.0)?, (12.0, 12.0)),
        Cursor::ResizeNwse => (arrows(45.0)?, (12.0, 12.0)),
        Cursor::ResizeNesw => (arrows(-45.0)?, (12.0, 12.0)),
    };
    let at = Transform2::from_scale(k, k);
    let stroke = Stroke { width: 1.8, line_join: tiny_skia::LineJoin::Round, ..Default::default() };
    p.stroke_path(&path, &fill([255; 3]), &stroke, at, None);
    p.fill_path(&path, &fill([0x18, 0x16, 0x1b]), FillRule::Winding, at, None);
    Some((p, ((hot.0 * k) as i32, (hot.1 * k) as i32)))
}
