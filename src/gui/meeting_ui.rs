//! The meeting dock, ported from omoffice (frontend/src/features/meetings: MeetingDock, MeetingPanel, MeetingTile,
//! MeetingControls, MeetingChat). Same structure and measurements (CSS px x display scale), same controls:
//! a floating draggable card that snaps to one of eight slots (or full window), a header with a fullscreen toggle,
//! one tile per attendee in a gallery grid or pinned + sidebar, hover buttons (mute / camera off / pin), a status line,
//! the controls row (leave, noise cancellation, camera, mic, share screen) and the chat toggle with its column.
use crate::app::{Frame, State};
use crate::gui::icon;
use crate::gui::icons::{self, Shape};
use crate::gui::render::Text;
use crate::gui::theme::{self, Rgb};
use tiny_skia::{FillRule, FilterQuality, Paint, Path, PathBuilder, Pattern, Pixmap, PixmapMut, PixmapPaint, SpreadMode, Stroke, Transform};

pub use crate::meeting::*;

#[derive(Clone, Copy, Debug, Default)]
pub struct R {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}
impl R {
    pub fn contains(&self, px: f32, py: f32) -> bool {
        px >= self.x && px <= self.x + self.w && py >= self.y && py <= self.y + self.h
    }
}

pub struct Layout {
    pub dock: R,
    pub header: R,
    pub full_btn: R,
    pub tiles: Vec<(TileSpec, R, bool)>, // spec, rect, pinned
    pub status: (f32, f32),
    pub controls: Vec<(Ctl, R)>,
    pub chat_col: Option<R>,
    pub send_btn: Option<R>,
    pub input: Option<R>,
    pub bar: R,
    /// The tiles area, and the sidebar column inside it (pinned layout) with how far it can scroll.
    pub area: R,
    pub side: Option<R>,
    pub max_scroll: f32,
    /// The pinned tile fills the dock: nothing else is laid out.
    pub tile_full: bool,
}

fn slot_pos(slot: Slot, dw: f32, dh: f32, w: f32, h: f32, margin: f32) -> (f32, f32) {
    let (left, center, right) = (margin, (w - dw) / 2.0, w - dw - margin);
    let (top, mid, bot) = (margin, (h - dh) / 2.0, h - dh - margin);
    match slot {
        Slot::TopLeft => (left, top),
        Slot::TopCenter => (center, top),
        Slot::TopRight => (right, top),
        Slot::MidLeft => (left, mid),
        Slot::MidRight => (right, mid),
        Slot::BotLeft => (left, bot),
        Slot::BotCenter => (center, bot),
        Slot::BotRight => (right, bot),
    }
}

/// Which slot a dropped dock centre is nearest to (the 3x3 grid without its centre square).
pub fn nearest_slot(cx: f32, cy: f32, w: f32, h: f32) -> Slot {
    let col = if cx < w / 3.0 { 0 } else if cx < 2.0 * w / 3.0 { 1 } else { 2 };
    let row = if cy < h / 3.0 { 0 } else if cy < 2.0 * h / 3.0 { 1 } else { 2 };
    match (row, col) {
        (0, 0) => Slot::TopLeft,
        (0, 1) => Slot::TopCenter,
        (0, _) => Slot::TopRight,
        (1, 1) => if cx < w / 2.0 { Slot::MidLeft } else { Slot::MidRight },
        (1, 0) => Slot::MidLeft,
        (1, _) => Slot::MidRight,
        (_, 0) => Slot::BotLeft,
        (_, 1) => Slot::BotCenter,
        _ => Slot::BotRight,
    }
}

fn text_w(text: &mut Text, s: &str, px: f32) -> f32 {
    text.width(s, px)
}

pub fn layout(st: &State, text: &mut Text, w: f32, h: f32) -> Option<Layout> {
    if !visible(st) {
        return None;
    }
    let u = st.ui;
    let d = &st.dock;
    let f = crate::gui::panels::frame(st, w, h);
    if !f.main_shown {
        return None; // a narrow window shows another panel
    }
    let m = f.main; // the dock lives on the map, in the main panel
    let (sb, top, mw, mh) = (m.x, m.y, m.w, m.h);
    let full = d.full || f.mobile; // a phone-sized window has no room for a floating card
    let (dw, dh) = if full { (mw, mh) } else { ((500.0 * u).min(0.7 * mw), (300.0 * u).min(0.7 * mh)) };
    let (dx, dy) = if full {
        (sb, top)
    } else if let Some(dr) = d.drag {
        dr.pos
    } else {
        let (x, y) = slot_pos(d.slot, dw, dh, mw, mh, 16.0 * u);
        (x + sb, y + top)
    };
    let dock = R { x: dx, y: dy, w: dw, h: dh };
    let header = R { x: dx, y: dy, w: dw, h: 37.0 * u };
    let full_btn = R { x: dx + dw - 12.0 * u - 30.0 * u, y: dy + (37.0 * u - 26.0 * u) / 2.0, w: 30.0 * u, h: 26.0 * u };
    let bar_h = 59.0 * u; // p-3 + 34px buttons + border
    let bar = R { x: dx, y: dy + dh - bar_h, w: dw, h: bar_h };

    // chat column on the right (w-chat = 20rem, 10rem when compact)
    let chat_w = if d.chat_open { Some(if d.full { 320.0 * u } else { 160.0 * u }) } else { None };
    let body_top = dy + header.h;
    let body_h = dh - header.h - bar_h;
    let chat_col = chat_w.map(|cw| R { x: dx + dw - cw, y: body_top, w: cw, h: body_h });
    let main_w = dw - chat_w.unwrap_or(0.0);

    // tiles area: p-3, then the status line (mt-3 + 16px)
    let pad = 12.0 * u;
    let status_h = 28.0 * u;
    let area = R { x: dx + pad, y: body_top + pad, w: main_w - 2.0 * pad, h: body_h - 2.0 * pad - status_h };
    let specs = tiles(st);
    let gap = 8.0 * u;
    let pinned_idx = d.pinned.as_ref().and_then(|p| specs.iter().position(|t| &t.id == p));
    if let (true, Some(pi)) = (d.tile_full, pinned_idx) {
        let whole = R { x: sb, y: top, w: mw, h: mh };
        let spec = specs.into_iter().nth(pi)?;
        return Some(Layout { dock: whole, header: R::default(), full_btn: R::default(), tiles: vec![(spec, whole, true)], status: (0.0, 0.0), controls: vec![], chat_col: None, send_btn: None, input: None, bar: R::default(), area: whole, side: None, max_scroll: 0.0, tile_full: true });
    }
    let mut out = Vec::new();
    let (mut max_scroll, mut side) = (0.0f32, None);
    match pinned_idx {
        Some(pi) => {
            let side_w = (192.0 * u).min(area.w * 0.45);
            let main = R { x: area.x, y: area.y, w: area.w - side_w - gap, h: area.h };
            let th = side_w * 9.0 / 16.0;
            let n_side = specs.len().saturating_sub(1);
            let content = if n_side > 0 { n_side as f32 * (th + gap) - gap } else { 0.0 };
            max_scroll = (content - area.h).max(0.0);
            let mut y = area.y - d.scroll.clamp(0.0, max_scroll);
            for (i, s) in specs.into_iter().enumerate() {
                if i == pi {
                    out.push((s, main, true));
                } else {
                    out.push((s, R { x: area.x + area.w - side_w, y, w: side_w, h: th }, false));
                    y += th + gap;
                }
            }
            side = Some(R { x: area.x + area.w - side_w, y: area.y, w: side_w, h: area.h });
        }
        None => {
            let n = specs.len().max(1);
            let aspects: Vec<f32> = specs.iter().filter_map(|t| t.video_key.as_ref()).filter_map(|k| st.call.tiles.iter().find(|t| &t.key == k)).filter(|t| t.img.h > 0).map(|t| t.img.w as f32 / t.img.h as f32).collect();
            let (cols, rows) = grid(n, &aspects, area, gap);
            let (cw, ch) = ((area.w - gap * (cols as f32 - 1.0)) / cols as f32, (area.h - gap * (rows as f32 - 1.0)) / rows as f32);
            for (i, s) in specs.into_iter().enumerate() {
                let (c, r) = (i % cols, i / cols);
                out.push((s, R { x: area.x + c as f32 * (cw + gap), y: area.y + r as f32 * (ch + gap), w: cw, h: ch }, false));
            }
        }
    }

    // controls row: noise cancellation, low data, camera, mic, hand, share on the left; chat toggle and leave on the right
    let bh = 34.0 * u;
    let by = bar.y + 12.0 * u + 1.0 * u;
    let (fs, icon_sz, gp) = (14.0 * u, 14.0 * u, 6.0 * u);
    let mut x = dx + 12.0 * u;
    let mut controls = Vec::new();
    let icon_w = 12.0 * u + icon_sz + 12.0 * u + 2.0;
    let share_label = if st.call.share { "Stop sharing screen" } else { "Share screen" };
    // the label goes when the row would not fit
    let labelled = 12.0 * u + icon_sz + gp + text_w(text, share_label, fs) + 12.0 * u + 2.0;
    let chat_btn = 18.0 * u + 16.0 * u + 2.0;
    let share_w = if 24.0 * u + 6.0 * (icon_w + 8.0 * u) + labelled + 2.0 * (8.0 * u + chat_btn) > dw { icon_w } else { labelled };
    // a phone has no screen to share, no recorder (whisper), and no noise cancellation (its own echo canceller and
    // noise suppression run instead)
    let row: &[(Ctl, f32)] = if cfg!(target_os = "android") {
        &[(Ctl::LowData, icon_w), (Ctl::Cam, icon_w), (Ctl::Mic, icon_w), (Ctl::Hand, icon_w)]
    } else {
        &[(Ctl::NoiseCancel, icon_w), (Ctl::LowData, icon_w), (Ctl::Cam, icon_w), (Ctl::Mic, icon_w), (Ctl::Hand, icon_w), (Ctl::Record, icon_w), (Ctl::Share, share_w)]
    };
    // leave in the corner, the chat toggle next to it (not on a phone: the Chat tab has it)
    let right: &[Ctl] = if f.mobile { &[Ctl::Leave] } else { &[Ctl::Leave, Ctl::Chat] };
    // a narrow dock: thinner buttons, closer together, so they end before the ones on the right
    let room = dw - 24.0 * u - right.len() as f32 * (chat_btn + 8.0 * u);
    let n = row.len() as f32;
    let tight = row.iter().map(|&(_, wd)| wd + 8.0 * u).sum::<f32>() - 8.0 * u > room;
    let gap_x = if tight { 4.0 * u } else { 8.0 * u }; // gap-2
    for &(c, wd) in row {
        let wd = if tight { wd.min((room - gap_x * (n - 1.0)) / n) } else { wd };
        controls.push((c, R { x, y: by, w: wd, h: bh }));
        x += wd + gap_x;
    }
    for (i, &c) in right.iter().enumerate() {
        let x = dx + dw - 12.0 * u - chat_btn - i as f32 * (chat_btn + 8.0 * u);
        controls.push((c, R { x, y: bar.y + (bar_h - chat_btn) / 2.0, w: chat_btn, h: chat_btn }));
    }

    let (mut send_btn, mut input) = (None, None);
    if let Some(c) = chat_col {
        let (fh, send_w) = (34.0 * u, 52.0 * u);
        let y = c.y + c.h - fh - 8.0 * u;
        send_btn = Some(R { x: c.x + c.w - 8.0 * u - send_w, y, w: send_w, h: fh });
        input = Some(R { x: c.x + 8.0 * u, y, w: c.w - 16.0 * u - send_w - 4.0 * u, h: fh });
    }
    Some(Layout { dock, header, full_btn, tiles: out, status: (dx + pad, body_top + body_h - 10.0 * u), controls, chat_col, send_btn, input, bar, area, side, max_scroll, tile_full: false })
}

/// Columns and rows of the gallery for `n` tiles in `area`. Up to three tiles sit in one row or one column, whichever
/// gives cells closest to the shape of the videos (`aspects`, width / height; 16:9 when nobody has one); more tiles make
/// a square-ish grid.
fn grid(n: usize, aspects: &[f32], area: R, gap: f32) -> (usize, usize) {
    if n > 3 {
        let cols = (n as f32).sqrt().ceil() as usize;
        return (cols, n.div_ceil(cols));
    }
    let default = [16.0 / 9.0];
    let aspects = if aspects.is_empty() { &default[..] } else { aspects };
    let gaps = gap * (n as f32 - 1.0);
    // how far the cells are from the videos' shapes: the sum of |log(cell / video)|, so 2x too wide = 2x too tall
    let off = |cw: f32, ch: f32| aspects.iter().map(|a| ((cw / ch.max(1.0)) / a).ln().abs()).sum::<f32>();
    let row = off((area.w - gaps) / n as f32, area.h);
    let column = off(area.w, (area.h - gaps) / n as f32);
    if column < row { (1, n) } else { (n, 1) }
}

fn tile_buttons(spec: &TileSpec, pinned: bool, tile_full: bool) -> Vec<TileBtn> {
    // omoffice: self and content tiles only get pin; other attendees also get mute (SoWork has no way to switch off someone else's camera).
    // The pinned (focused) tile also gets fullscreen, which is all there is while it fills the area.
    if tile_full {
        return vec![TileBtn::Fullscreen];
    }
    let mut v = if spec.is_self || spec.content { vec![] } else if spec.hand.is_some() { vec![TileBtn::Mute, TileBtn::LowerHand] } else { vec![TileBtn::Mute] };
    if pinned {
        v.push(TileBtn::Fullscreen);
    }
    v.push(TileBtn::Pin);
    v
}

fn tile_button_rects(r: R, n: usize, u: f32) -> Vec<R> {
    let (bw, bh, gap) = (28.0 * u, 24.0 * u, 8.0 * u);
    let total = n as f32 * bw + (n as f32 - 1.0) * gap;
    (0..n).map(|i| R { x: r.x + (r.w - total) / 2.0 + i as f32 * (bw + gap), y: r.y + (r.h - bh) / 2.0, w: bw, h: bh }).collect()
}

pub fn hit(st: &State, text: &mut Text, px: f32, py: f32, w: f32, h: f32) -> Option<Hit> {
    let l = layout(st, text, w, h)?;
    if !l.dock.contains(px, py) {
        return None;
    }
    if !l.tile_full {
        if l.full_btn.contains(px, py) {
            return Some(Hit::Ctl(Ctl::FullToggle));
        }
        if l.header.contains(px, py) {
            return Some(Hit::Header);
        }
        for (c, r) in &l.controls {
            if r.contains(px, py) {
                return Some(Hit::Ctl(*c));
            }
        }
        if l.send_btn.is_some_and(|r| r.contains(px, py)) {
            return Some(Hit::Ctl(Ctl::Send));
        }
    }
    for (spec, r, pinned) in &l.tiles {
        let clipped = !*pinned && l.side.is_some() && !l.area.contains(px, py);
        if r.contains(px, py) && !clipped {
            let btns = tile_buttons(spec, *pinned, l.tile_full);
            for (b, br) in btns.iter().zip(tile_button_rects(*r, btns.len(), st.ui)) {
                if br.contains(px, py) {
                    return Some(Hit::TileBtn(spec.id.clone(), *b));
                }
            }
            return Some(Hit::Tile(spec.id.clone()));
        }
    }
    Some(Hit::Inside)
}

// ---- drawing

fn paint(rgb: Rgb, a: u8) -> Paint<'static> {
    let mut p = Paint::default();
    p.set_color_rgba8(rgb[0], rgb[1], rgb[2], a);
    p.anti_alias = true;
    p
}

fn rr(r: R, radius: f32) -> Option<Path> {
    icon::rounded_rect(r.x, r.y, r.w, r.h, radius)
}

fn fill_rr(pm: &mut PixmapMut<'_>, r: R, radius: f32, rgb: Rgb, a: u8) {
    if let Some(p) = rr(r, radius) {
        pm.fill_path(&p, &paint(rgb, a), FillRule::Winding, Transform::identity(), None);
    }
}

fn stroke_rr(pm: &mut PixmapMut<'_>, r: R, radius: f32, rgb: Rgb, width: f32) {
    let h = width / 2.0;
    if let Some(p) = rr(R { x: r.x + h, y: r.y + h, w: r.w - width, h: r.h - width }, (radius - h).max(0.0)) {
        pm.stroke_path(&p, &paint(rgb, 255), &Stroke { width, ..Stroke::default() }, Transform::identity(), None);
    }
}

fn faux_bold(pm: &mut PixmapMut<'_>, text: &mut Text, s: &str, x: f32, y: f32, px: f32, rgb: Rgb, align: f32) {
    text.draw(pm, s, x, y, px, rgb, align);
    text.draw(pm, s, x + 0.6, y, px, rgb, align);
}

/// A camera/screen frame filling a rounded rect: `cover` crops to fill (cameras), otherwise letterboxes (screens).
fn draw_video(pm: &mut PixmapMut<'_>, img: &Frame, r: R, radius: f32, cover: bool, mirror: bool) {
    let (iw, ih) = (img.w as f32, img.h as f32);
    let s = if cover { (r.w / iw).max(r.h / ih) } else { (r.w / iw).min(r.h / ih) };
    let (dw, dh) = (iw * s, ih * s);
    let (ox, oy) = (r.x + (r.w - dw) / 2.0, r.y + (r.h - dh) / 2.0);
    let tf = if mirror { Transform::from_scale(-s, s).post_translate(ox + dw, oy) } else { Transform::from_scale(s, s).post_translate(ox, oy) };
    // a picture shown at about its own size needs no filtering
    let quality = if (s - 1.0).abs() < 0.02 { FilterQuality::Nearest } else { FilterQuality::Bilinear };
    let pat = Pattern::new(img.px(), SpreadMode::Pad, quality, 1.0, tf);
    let id = Transform::identity();
    if !cover {
        // letterboxed: a plain rectangle, no edge smoothing
        let p = Paint { shader: pat, anti_alias: false, ..Paint::default() };
        if let Some(rect) = tiny_skia::Rect::from_xywh(ox, oy, dw, dh) {
            pm.fill_rect(rect, &p, id, None);
        }
        return;
    }
    // Rounded corners only matter in the top and bottom `radius` rows. Smooth those two strips as paths and fill the
    // middle with a plain rectangle: smoothing the whole tile costs several times more.
    let band = radius.min(r.h / 2.0).max(0.0);
    let smooth = Paint { shader: pat.clone(), anti_alias: true, ..Paint::default() };
    if band >= 1.0 {
        for y in [r.y, r.y + r.h - 2.0 * band] {
            if let Some(path) = rr(R { x: r.x, y, w: r.w, h: 2.0 * band }, radius) {
                pm.fill_path(&path, &smooth, FillRule::Winding, id, None);
            }
        }
        let (x0, x1) = (r.x.ceil(), (r.x + r.w).floor());
        if let Some(mid) = tiny_skia::Rect::from_ltrb(x0, r.y + band, x1, r.y + r.h - band) {
            pm.fill_rect(mid, &Paint { shader: pat, anti_alias: false, ..Paint::default() }, id, None);
        }
    } else if let Some(path) = rr(r, radius) {
        pm.fill_path(&path, &smooth, FillRule::Winding, id, None);
    }
}

/// A circular picture or the first-letter placeholder, centred in the rect (omoffice `size-12` = 48px).
fn draw_avatar(pm: &mut PixmapMut<'_>, text: &mut Text, pic: Option<&Frame>, initial: &str, cx: f32, cy: f32, size: f32, u: f32) {
    match pic {
        Some(p) => {
            let s = size / p.w as f32;
            let tf = Transform::from_scale(s, s).post_translate(cx - size / 2.0, cy - size / 2.0);
            pm.draw_pixmap(0, 0, p.px(), &PixmapPaint { quality: FilterQuality::Bilinear, ..PixmapPaint::default() }, tf, None);
        }
        None => {
            if let Some(c) = PathBuilder::from_circle(cx, cy, size / 2.0) {
                pm.fill_path(&c, &paint(theme::BRAND, 255), FillRule::Winding, Transform::identity(), None);
            }
            let ch = initial.trim().chars().next().map_or("?".to_string(), |c| c.to_uppercase().to_string());
            faux_bold(pm, text, &ch, cx, cy + 6.0 * u, 18.0 * u, theme::ON_BRAND, 0.5);
        }
    }
}

fn button_icon(pm: &mut PixmapMut<'_>, shapes: &[Shape], r: R, size: f32, rgb: Rgb, alpha_dim: bool) {
    let rgb = if alpha_dim { mix(rgb, theme::SURFACE, 0.5) } else { rgb };
    icon::draw(pm, shapes, r.x + (r.w - size) / 2.0, r.y + (r.h - size) / 2.0, size, rgb);
}

fn mix(a: Rgb, b: Rgb, t: f32) -> Rgb {
    [0, 1, 2].map(|i| (a[i] as f32 * (1.0 - t) + b[i] as f32 * t) as u8)
}

pub fn draw(st: &State, pm: &mut PixmapMut<'_>, text: &mut Text, w: f32, h: f32) {
    let Some(l) = layout(st, text, w, h) else { return };
    let u = st.ui;
    let radius = theme::RADIUS_CARD * u;
    if l.tile_full {
        fill_rr(pm, l.dock, 0.0, [0, 0, 0], 255);
        let (spec, r, pinned) = &l.tiles[0];
        draw_tile(st, pm, text, spec, *r, *pinned, st.dock.hover.recent(), true, u, 0.0);
        return;
    }
    let full = st.dock.full || st.sidebar.mobile;
    let rad = if full { 0.0 } else { radius };

    // shadow, card, border
    if !full {
        for (i, a) in [(6.0, 14u8), (3.0, 20), (1.0, 26)] {
            fill_rr(pm, R { x: l.dock.x - i * u, y: l.dock.y - i * u * 0.3, w: l.dock.w + 2.0 * i * u, h: l.dock.h + 2.0 * i * u }, radius + i * u, [0, 0, 0], a);
        }
    }
    fill_rr(pm, l.dock, rad, theme::SURFACE, 255);

    // header: bg-bg, border-b, "Meeting" + fullscreen toggle
    if let Some(p) = icon::rounded_rect(l.header.x, l.header.y, l.header.w, l.header.h + rad, rad) {
        pm.fill_path(&p, &paint(theme::BG, 255), FillRule::Winding, Transform::identity(), None);
    }
    fill_rr(pm, R { x: l.dock.x, y: l.header.y + l.header.h - 1.0, w: l.dock.w, h: 1.0 }, 0.0, theme::LINE, 255);
    fill_rr(pm, R { x: l.dock.x, y: l.header.y + l.header.h, w: l.dock.w, h: l.dock.h - l.header.h - l.bar.h }, 0.0, theme::SURFACE, 255);
    faux_bold(pm, text, "Meeting", l.header.x + 12.0 * u, l.header.y + 24.0 * u, 14.0 * u, theme::INK, 0.0);
    if let Some(clock) = st.rec_clock() {
        // recording: a red dot and the time, after the title
        let x = l.header.x + 12.0 * u + text_w(text, "Meeting", 14.0 * u) + 14.0 * u;
        let d = 8.0 * u;
        fill_rr(pm, R { x, y: l.header.y + (l.header.h - d) / 2.0, w: d, h: d }, d / 2.0, theme::DANGER, 255);
        text.draw(pm, &format!("REC {clock}"), x + d + 6.0 * u, l.header.y + 23.0 * u, 12.0 * u, theme::DANGER, 0.0);
    }
    stroke_rr(pm, l.full_btn, radius, theme::LINE, 1.0);
    button_icon(pm, if full { icons::MINIMIZE } else { icons::MAXIMIZE }, l.full_btn, 12.0 * u, theme::INK_MUTED, false);

    // controls bar background first (rounded bottom corners over the card), then the body on top
    if let Some(p) = icon::rounded_rect(l.bar.x, l.bar.y - rad, l.bar.w, l.bar.h + rad, rad) {
        pm.fill_path(&p, &paint(theme::BG, 255), FillRule::Winding, Transform::identity(), None);
    }
    if rad > 0.0 {
        fill_rr(pm, R { x: l.bar.x, y: l.bar.y - rad, w: l.bar.w, h: rad }, 0.0, theme::SURFACE, 255);
    }
    fill_rr(pm, R { x: l.bar.x, y: l.bar.y, w: l.bar.w, h: 1.0 }, 0.0, theme::LINE, 255);

    // tiles
    let hover = st.dock.hover.tile.as_deref();
    for (spec, r, pinned) in l.tiles.iter().filter(|t| t.2 || l.side.is_none()) {
        draw_tile(st, pm, text, spec, *r, *pinned, hover == Some(spec.id.as_str()), false, u, radius);
    }
    if let Some(side) = l.side {
        // the sidebar column scrolls and is clipped to the tiles area: draw it on its own canvas, then composite
        if let Some(mut tmp) = Pixmap::new(side.w.ceil().max(1.0) as u32, side.h.ceil().max(1.0) as u32) {
            for (spec, r, _) in l.tiles.iter().filter(|t| !t.2) {
                let local = R { x: r.x - side.x, y: r.y - side.y, w: r.w, h: r.h };
                draw_tile(st, &mut tmp.as_mut(), text, spec, local, false, hover == Some(spec.id.as_str()), false, u, radius);
            }
            pm.draw_pixmap(side.x as i32, side.y as i32, tmp.as_ref(), &PixmapPaint::default(), Transform::identity(), None);
        }
    }
    text.draw(pm, status_label(st), l.status.0, l.status.1, 12.0 * u, theme::INK_MUTED, 0.0);

    // chat column
    if let Some(c) = l.chat_col {
        fill_rr(pm, R { x: c.x, y: c.y, w: 1.0, h: c.h }, 0.0, theme::LINE, 255);
        text.draw(pm, "No messages yet.", c.x + 8.0 * u, c.y + 24.0 * u, 14.0 * u, theme::INK_MUTED, 0.0);
        text.draw(pm, "(chat is not available in this client yet)", c.x + 8.0 * u, c.y + 42.0 * u, 11.0 * u, theme::INK_FAINT, 0.0);
        fill_rr(pm, R { x: c.x, y: c.y + c.h - 34.0 * u - 8.0 * u - 8.0 * u, w: c.w, h: 1.0 }, 0.0, theme::LINE, 255);
        if let Some(i) = l.input {
            fill_rr(pm, i, radius, theme::BG, 255);
            stroke_rr(pm, i, radius, theme::LINE, 1.0);
            text.draw(pm, "Message everyone", i.x + 8.0 * u, i.y + 22.0 * u, 14.0 * u, theme::INK_FAINT, 0.0);
        }
        if let Some(s) = l.send_btn {
            stroke_rr(pm, s, radius, theme::LINE, 1.0);
            text.draw(pm, "Send", s.x + s.w / 2.0, s.y + 22.0 * u, 14.0 * u, mix(theme::BRAND, theme::SURFACE, 0.5), 0.5);
        }
    }

    // controls row
    let joined = st.call.joined.is_some();
    for (c, r) in &l.controls {
        let isz = 14.0 * u;
        let (shapes, label, rgb, dim): (&[Shape], Option<&str>, Rgb, bool) = match c {
            Ctl::NoiseCancel => (if st.noise_cancel { icons::NOISE_CANCEL } else { icons::NOISE_CANCEL_OFF }, None, if st.noise_cancel { theme::INK } else { theme::INK_MUTED }, false),
            Ctl::LowData => (if st.low_data() { icons::WIFI_OFF } else { icons::WIFI }, None, if st.low_data() { theme::BRAND } else { theme::INK_MUTED }, false),
            Ctl::Cam => (if st.call.cam { icons::VIDEO } else { icons::VIDEO_OFF }, None, if st.call.cam { theme::INK } else { theme::INK_MUTED }, !joined || (st.low_data() && !st.call.cam)),
            Ctl::Mic => (if st.call.mic { icons::MIC } else { icons::MIC_OFF }, None, if st.call.mic { theme::INK } else { theme::INK_MUTED }, !joined),
            Ctl::Hand => (icons::HAND, None, if st.call.hand.is_some() { theme::BRAND } else { theme::INK_MUTED }, !joined),
            Ctl::Record => (icons::RECORD, None, if st.call.recording.is_some() { theme::DANGER } else { theme::INK_MUTED }, !joined),
            Ctl::Share => (
                if st.call.share { icons::STOP_CIRCLE } else { icons::MONITOR },
                Some(if st.call.share { "Stop sharing screen" } else { "Share screen" }),
                if st.call.share { theme::INK } else { theme::INK_MUTED },
                !joined,
            ),
            Ctl::Chat => (icons::MESSAGE_CIRCLE, None, if st.chat.open { theme::BRAND } else { theme::INK_MUTED }, false),
            Ctl::Leave => (icons::PHONE_OFF, None, theme::DANGER, false),
            _ => continue,
        };
        stroke_rr(pm, *r, radius, theme::LINE, 1.0);
        let col = if dim { mix(rgb, theme::BG, 0.5) } else { rgb };
        match label.filter(|_| r.w > 12.0 * u + isz + 12.0 * u + 4.0) {
            Some(t) => {
                icon::draw(pm, shapes, r.x + 12.0 * u + 1.0, r.y + (r.h - isz) / 2.0, isz, col);
                text.draw(pm, t, r.x + 12.0 * u + isz + 6.0 * u + 1.0, r.y + r.h / 2.0 + 5.0 * u, 14.0 * u, col, 0.0);
            }
            None => {
                let sz = if matches!(c, Ctl::Chat | Ctl::Leave) { 18.0 * u } else { isz };
                icon::draw(pm, shapes, r.x + (r.w - sz) / 2.0, r.y + (r.h - sz) / 2.0, sz, col);
                if *c == Ctl::Record && st.call.recording.is_some() {
                    let d = sz * 0.4; // the dot filled in while recording
                    fill_rr(pm, R { x: r.x + (r.w - d) / 2.0, y: r.y + (r.h - d) / 2.0, w: d, h: d }, d / 2.0, theme::DANGER, 255);
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_tile(st: &State, pm: &mut PixmapMut<'_>, text: &mut Text, spec: &TileSpec, r: R, pinned: bool, hover: bool, tile_full: bool, u: f32, radius: f32) {
    fill_rr(pm, r, radius, theme::MUTED, 255);
    let video = spec.video_key.as_ref().and_then(|k| st.call.tiles.iter().find(|t| &t.key == k));
    match video {
        Some(t) => draw_video(pm, &t.img, r, radius, !spec.content, spec.is_self),
        None => {
            let pic = spec.user.as_ref().and_then(|id| st.pics.get(id));
            draw_avatar(pm, text, pic, &spec.initial, r.x + r.w / 2.0, r.y + r.h / 2.0, 48.0 * u, u);
        }
    }
    if spec.speaking {
        stroke_rr(pm, r, radius, theme::SPEAKING, 2.0);
    }
    // name label (bottom-left) and muted badge (bottom-right)
    let lw = text.width(&spec.name, 12.0 * u) + 12.0 * u;
    fill_rr(pm, R { x: r.x + 6.0 * u, y: r.y + r.h - 4.0 * u - 20.0 * u, w: lw, h: 20.0 * u }, 4.0 * u, [0, 0, 0], 128);
    text.draw(pm, &spec.name, r.x + 12.0 * u, r.y + r.h - 4.0 * u - 6.0 * u, 12.0 * u, [255, 255, 255], 0.0);
    if spec.muted && !spec.content {
        let c = R { x: r.x + r.w - 4.0 * u - 20.0 * u, y: r.y + r.h - 4.0 * u - 20.0 * u, w: 20.0 * u, h: 20.0 * u };
        if let Some(p) = PathBuilder::from_circle(c.x + 10.0 * u, c.y + 10.0 * u, 10.0 * u) {
            pm.fill_path(&p, &paint([0, 0, 0], 128), FillRule::Winding, Transform::identity(), None);
        }
        icon::draw(pm, icons::MIC_OFF, c.x + 4.0 * u, c.y + 4.0 * u, 12.0 * u, [255, 255, 255]);
    }
    // raised hand (top-left): a pill with the hand and, when several are up, its place in the queue; about a sixth of
    // the tile's short side
    if let Some(n) = spec.hand {
        let h = (r.w.min(r.h) * 0.18).clamp(20.0 * u, 48.0 * u);
        let k = h / 48.0; // everything below is laid out for a 48 px pill
        let label = if crate::meeting::hand_queue(st).len() > 1 { n.to_string() } else { String::new() };
        let (isz, fs) = (28.0 * k, 24.0 * k);
        let w = if label.is_empty() { h } else { (10.0 + 28.0 + 6.0 + 14.0) * k + text.width(&label, fs) };
        let pill = R { x: r.x + 6.0 * u, y: r.y + 6.0 * u, w, h };
        fill_rr(pm, pill, h / 2.0, theme::BRAND, 255);
        let ix = if label.is_empty() { pill.x + (h - isz) / 2.0 } else { pill.x + 10.0 * k };
        icon::draw(pm, icons::HAND, ix, pill.y + (h - isz) / 2.0, isz, [255, 255, 255]);
        text.draw(pm, &label, pill.x + (10.0 + 28.0 + 6.0) * k, pill.y + h / 2.0 + 8.5 * k, fs, [255, 255, 255], 0.0);
    }
    // hover overlay: bg-black/40 with the tile's buttons
    if hover {
        fill_rr(pm, r, radius, [0, 0, 0], 102);
        let btns = tile_buttons(spec, pinned, tile_full);
        for (b, br) in btns.iter().zip(tile_button_rects(r, btns.len(), u)) {
            let disabled = match b {
                TileBtn::Mute => spec.muted,
                TileBtn::Pin | TileBtn::Fullscreen | TileBtn::LowerHand => false,
            };
            let a = if disabled { 115 } else { 230 };
            fill_rr(pm, br, radius, theme::SURFACE, a);
            let (shapes, col) = match b {
                TileBtn::Mute => (icons::MIC_OFF, theme::INK),
                TileBtn::LowerHand => (icons::HAND, theme::BRAND),
                TileBtn::Fullscreen => (if tile_full { icons::MINIMIZE } else { icons::MAXIMIZE }, theme::INK),
                TileBtn::Pin => (if pinned { icons::MINIMIZE } else { icons::MAXIMIZE }, if pinned { theme::BRAND } else { theme::INK }),
            };
            let col = if disabled { mix(col, theme::SURFACE, 0.5) } else { col };
            icon::draw(pm, shapes, br.x + (br.w - 12.0 * u) / 2.0, br.y + (br.h - 12.0 * u) / 2.0, 12.0 * u, col);
        }
    }
}

// ---- interaction

/// Start dragging the dock by its header (mini mode only).
pub fn begin_drag(st: &mut State, text: &mut Text, px: f32, py: f32, w: f32, h: f32) {
    if st.dock.full || st.sidebar.mobile {
        return;
    }
    if let Some(l) = layout(st, text, w, h) {
        st.dock.drag = Some(Drag { grab: (px - l.dock.x, py - l.dock.y), pos: (l.dock.x, l.dock.y) });
    }
}

pub fn drag_to(st: &mut State, px: f32, py: f32) {
    if let Some(d) = &mut st.dock.drag {
        d.pos = (px - d.grab.0, py - d.grab.1);
        st.dirty = true;
    }
}

/// Drop: snap to the slot nearest the dock's centre.
pub fn end_drag(st: &mut State, w: f32, h: f32) {
    if let Some(d) = st.dock.drag.take() {
        let u = st.ui;
        let m = st.main_rect_for(w, h);
        let (dw, dh) = ((500.0 * u).min(0.7 * m.w), (300.0 * u).min(0.7 * m.h));
        st.dock.slot = nearest_slot(d.pos.0 - m.x + dw / 2.0, d.pos.1 - m.y + dh / 2.0, m.w, m.h);
        st.dirty = true;
    }
}

/// Track which tile the pointer is over (drives the hover overlay).
pub fn update_hover(st: &mut State, text: &mut Text, px: f32, py: f32, w: f32, h: f32) {
    if st.dock.tile_full {
        st.dock.hover.moved = Some(std::time::Instant::now());
        st.dirty = true;
    }
    let new = match hit(st, text, px, py, w, h) {
        Some(Hit::Tile(id)) | Some(Hit::TileBtn(id, _)) => Some(id),
        _ => None,
    };
    if new != st.dock.hover.tile {
        st.dock.hover.tile = new;
        st.dirty = true;
    }
}

/// Mouse wheel over the dock: scrolls the pinned layout's sidebar. Returns true if the wheel was consumed.
pub fn wheel(st: &mut State, text: &mut Text, px: f32, py: f32, w: f32, h: f32, dy: f32) -> bool {
    let Some(l) = layout(st, text, w, h) else { return false };
    if !l.dock.contains(px, py) {
        return false;
    }
    if l.side.is_some_and(|s| s.contains(px, py)) {
        st.dock.scroll = (st.dock.scroll - dy).clamp(0.0, l.max_scroll);
        st.dirty = true;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn up_to_three_tiles_go_side_by_side_or_stacked() {
        let wide = R { x: 0.0, y: 0.0, w: 1600.0, h: 500.0 };
        let tall = R { x: 0.0, y: 0.0, w: 600.0, h: 1000.0 };
        assert_eq!(grid(2, &[16.0 / 9.0], wide, 8.0), (2, 1), "two landscape cameras in a wide area: side by side");
        assert_eq!(grid(2, &[16.0 / 9.0, 4.0 / 3.0], tall, 8.0), (1, 2), "in a tall area: stacked");
        assert_eq!(grid(3, &[], tall, 8.0), (1, 3), "no video yet: assume 16:9");
        assert_eq!(grid(3, &[9.0 / 16.0; 3], tall, 8.0), (3, 1), "portrait phone cameras side by side");
        assert_eq!(grid(1, &[], tall, 8.0), (1, 1));
        assert_eq!(grid(5, &[], wide, 8.0), (3, 2), "more tiles make a grid");
    }
}
