//! Lucide icons (ISC), the same library T3 Code ships. The SVG sources live in
//! `assets/icons`; this module flattens their path data into polylines and
//! strokes them with egui's painter, so icons scale with the UI and need no
//! SVG renderer in the binary.

use egui::{Color32, Painter, Pos2, Rect, Stroke, pos2};

pub const MIC: &str = include_str!("../assets/icons/mic.svg");
pub const PAPERCLIP: &str = include_str!("../assets/icons/paperclip.svg");
pub const ARROW_UP: &str = include_str!("../assets/icons/arrow-up.svg");
pub const SEARCH: &str = include_str!("../assets/icons/search.svg");
pub const FOLDER_OPEN: &str = include_str!("../assets/icons/folder-open.svg");
pub const SQUARE_PEN: &str = include_str!("../assets/icons/square-pen.svg");
pub const SETTINGS: &str = include_str!("../assets/icons/settings.svg");
pub const GIT_PULL_REQUEST: &str = include_str!("../assets/icons/git-pull-request.svg");
pub const CIRCLE_ALERT: &str = include_str!("../assets/icons/circle-alert.svg");
pub const INFO: &str = include_str!("../assets/icons/info.svg");
pub const CHART: &str = include_str!("../assets/icons/chart-no-axes-column.svg");
pub const CIRCLE_DOT: &str = include_str!("../assets/icons/circle-dot.svg");
pub const DOWNLOAD: &str = include_str!("../assets/icons/download.svg");
pub const CHECK: &str = include_str!("../assets/icons/check.svg");
pub const CLOCK: &str = include_str!("../assets/icons/clock.svg");
pub const X: &str = include_str!("../assets/icons/x.svg");
pub const PANEL_LEFT: &str = include_str!("../assets/icons/panel-left.svg");
pub const PANEL_RIGHT: &str = include_str!("../assets/icons/panel-right.svg");
pub const PANEL_BOTTOM: &str = include_str!("../assets/icons/panel-bottom.svg");
pub const ARROW_LEFT: &str = include_str!("../assets/icons/arrow-left.svg");
pub const ARROW_RIGHT: &str = include_str!("../assets/icons/arrow-right.svg");
pub const CHEVRON_RIGHT: &str = include_str!("../assets/icons/chevron-right.svg");
pub const CLOUD: &str = include_str!("../assets/icons/cloud.svg");
pub const MINUS: &str = include_str!("../assets/icons/minus.svg");
pub const SQUARE: &str = include_str!("../assets/icons/square.svg");
pub const FILE_TEXT: &str = include_str!("../assets/icons/file-text.svg");
pub const COPY: &str = include_str!("../assets/icons/copy.svg");
pub const LINK: &str = include_str!("../assets/icons/link.svg");
/// T3's branch/fork glyph: lucide `reply`, a left arrow with the tail
/// curving down at its right end (measured 10x7 px of ink at 14.4 px).
pub const REPLY: &str = include_str!("../assets/icons/reply.svg");
pub const GIT_FORK: &str = include_str!("../assets/icons/git-fork.svg");

struct Poly {
    pts: Vec<Pos2>,
    closed: bool,
}

fn attr<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let key = format!("{name}=\"");
    let start = tag.find(&key)? + key.len();
    let end = tag[start..].find('"')? + start;
    Some(&tag[start..end])
}

fn num(tag: &str, name: &str) -> f32 {
    attr(tag, name).and_then(|v| v.parse().ok()).unwrap_or(0.0)
}

fn bezier(p0: Pos2, c1: Pos2, c2: Pos2, p3: Pos2, out: &mut Vec<Pos2>) {
    for i in 1..=14 {
        let t = i as f32 / 14.0;
        let u = 1.0 - t;
        let x = u * u * u * p0.x + 3.0 * u * u * t * c1.x + 3.0 * u * t * t * c2.x + t * t * t * p3.x;
        let y = u * u * u * p0.y + 3.0 * u * u * t * c1.y + 3.0 * u * t * t * c2.y + t * t * t * p3.y;
        out.push(pos2(x, y));
    }
}

#[allow(clippy::too_many_arguments)]
fn arc(p0: Pos2, rx: f32, ry: f32, rot_deg: f32, large: bool, sweep: bool, p1: Pos2, out: &mut Vec<Pos2>) {
    if rx == 0.0 || ry == 0.0 || p0 == p1 {
        out.push(p1);
        return;
    }
    let phi = rot_deg.to_radians();
    let (cp, sp) = (phi.cos(), phi.sin());
    let dx = (p0.x - p1.x) / 2.0;
    let dy = (p0.y - p1.y) / 2.0;
    let x1 = cp * dx + sp * dy;
    let y1 = -sp * dx + cp * dy;
    let (mut rx, mut ry) = (rx.abs(), ry.abs());
    let lam = (x1 * x1) / (rx * rx) + (y1 * y1) / (ry * ry);
    if lam > 1.0 {
        let s = lam.sqrt();
        rx *= s;
        ry *= s;
    }
    let num = rx * rx * ry * ry - rx * rx * y1 * y1 - ry * ry * x1 * x1;
    let den = rx * rx * y1 * y1 + ry * ry * x1 * x1;
    let mut co = (num / den).max(0.0).sqrt();
    if large == sweep {
        co = -co;
    }
    let cxp = co * rx * y1 / ry;
    let cyp = -co * ry * x1 / rx;
    let cx = cp * cxp - sp * cyp + (p0.x + p1.x) / 2.0;
    let cy = sp * cxp + cp * cyp + (p0.y + p1.y) / 2.0;
    let ang = |ux: f32, uy: f32, vx: f32, vy: f32| {
        let a = (ux * vy - uy * vx).atan2(ux * vx + uy * vy);
        a
    };
    let th1 = ang(1.0, 0.0, (x1 - cxp) / rx, (y1 - cyp) / ry);
    let mut dth = ang((x1 - cxp) / rx, (y1 - cyp) / ry, (-x1 - cxp) / rx, (-y1 - cyp) / ry);
    if !sweep && dth > 0.0 {
        dth -= std::f32::consts::TAU;
    } else if sweep && dth < 0.0 {
        dth += std::f32::consts::TAU;
    }
    let steps = ((dth.abs() / 0.2).ceil() as usize).max(2);
    for i in 1..=steps {
        let t = th1 + dth * (i as f32 / steps as f32);
        let (ct, st) = (t.cos(), t.sin());
        out.push(pos2(cp * rx * ct - sp * ry * st + cx, sp * rx * ct + cp * ry * st + cy));
    }
}

struct Scan<'a> {
    b: &'a [u8],
    i: usize,
}

impl Scan<'_> {
    fn skip(&mut self) {
        while self.i < self.b.len() && (self.b[self.i] == b' ' || self.b[self.i] == b',' || self.b[self.i] == b'\n') {
            self.i += 1;
        }
    }
    fn number(&mut self) -> Option<f32> {
        self.skip();
        let s = self.i;
        if self.i < self.b.len() && (self.b[self.i] == b'-' || self.b[self.i] == b'+') {
            self.i += 1;
        }
        let mut dot = false;
        while self.i < self.b.len() {
            let c = self.b[self.i];
            if c.is_ascii_digit() {
                self.i += 1;
            } else if c == b'.' && !dot {
                dot = true;
                self.i += 1;
            } else {
                break;
            }
        }
        if self.i == s {
            return None;
        }
        std::str::from_utf8(&self.b[s..self.i]).ok()?.parse().ok()
    }
    fn flag(&mut self) -> Option<bool> {
        self.skip();
        let c = *self.b.get(self.i)?;
        self.i += 1;
        Some(c == b'1')
    }
    fn more(&mut self) -> bool {
        self.skip();
        self.i < self.b.len() && !(self.b[self.i].is_ascii_alphabetic())
    }
}

fn parse_path(d: &str, polys: &mut Vec<Poly>) {
    let mut sc = Scan { b: d.as_bytes(), i: 0 };
    let mut cur = pos2(0.0, 0.0);
    let mut start = cur;
    let mut pts: Vec<Pos2> = Vec::new();
    let mut last_ctrl: Option<Pos2> = None;
    let mut cmd = b'M';
    loop {
        sc.skip();
        if sc.i >= sc.b.len() {
            break;
        }
        let c = sc.b[sc.i];
        if c.is_ascii_alphabetic() {
            cmd = c;
            sc.i += 1;
        }
        let rel = cmd.is_ascii_lowercase();
        let up = cmd.to_ascii_uppercase();
        let off = if rel { cur } else { pos2(0.0, 0.0) };
        match up {
            b'M' => {
                if pts.len() > 1 {
                    polys.push(Poly { pts: std::mem::take(&mut pts), closed: false });
                }
                pts.clear();
                let (Some(x), Some(y)) = (sc.number(), sc.number()) else { break };
                cur = pos2(off.x + x, off.y + y);
                start = cur;
                pts.push(cur);
                cmd = if rel { b'l' } else { b'L' };
                last_ctrl = None;
            }
            b'L' => {
                let (Some(x), Some(y)) = (sc.number(), sc.number()) else { break };
                cur = pos2(off.x + x, off.y + y);
                pts.push(cur);
                last_ctrl = None;
            }
            b'H' => {
                let Some(x) = sc.number() else { break };
                cur = pos2(off.x + x, cur.y);
                pts.push(cur);
                last_ctrl = None;
            }
            b'V' => {
                let Some(y) = sc.number() else { break };
                cur = pos2(cur.x, off.y + y);
                pts.push(cur);
                last_ctrl = None;
            }
            b'C' => {
                let v: Vec<Option<f32>> = (0..6).map(|_| sc.number()).collect();
                if v.iter().any(Option::is_none) {
                    break;
                }
                let v: Vec<f32> = v.into_iter().flatten().collect();
                let c1 = pos2(off.x + v[0], off.y + v[1]);
                let c2 = pos2(off.x + v[2], off.y + v[3]);
                let p = pos2(off.x + v[4], off.y + v[5]);
                bezier(cur, c1, c2, p, &mut pts);
                cur = p;
                last_ctrl = Some(c2);
            }
            b'S' => {
                let v: Vec<Option<f32>> = (0..4).map(|_| sc.number()).collect();
                if v.iter().any(Option::is_none) {
                    break;
                }
                let v: Vec<f32> = v.into_iter().flatten().collect();
                let c1 = match last_ctrl {
                    Some(l) => pos2(2.0 * cur.x - l.x, 2.0 * cur.y - l.y),
                    None => cur,
                };
                let c2 = pos2(off.x + v[0], off.y + v[1]);
                let p = pos2(off.x + v[2], off.y + v[3]);
                bezier(cur, c1, c2, p, &mut pts);
                cur = p;
                last_ctrl = Some(c2);
            }
            b'Q' => {
                let v: Vec<Option<f32>> = (0..4).map(|_| sc.number()).collect();
                if v.iter().any(Option::is_none) {
                    break;
                }
                let v: Vec<f32> = v.into_iter().flatten().collect();
                let q = pos2(off.x + v[0], off.y + v[1]);
                let p = pos2(off.x + v[2], off.y + v[3]);
                let c1 = pos2(cur.x + 2.0 / 3.0 * (q.x - cur.x), cur.y + 2.0 / 3.0 * (q.y - cur.y));
                let c2 = pos2(p.x + 2.0 / 3.0 * (q.x - p.x), p.y + 2.0 / 3.0 * (q.y - p.y));
                bezier(cur, c1, c2, p, &mut pts);
                cur = p;
                last_ctrl = None;
            }
            b'A' => {
                let (Some(rx), Some(ry), Some(rot)) = (sc.number(), sc.number(), sc.number()) else { break };
                let (Some(large), Some(sweep)) = (sc.flag(), sc.flag()) else { break };
                let (Some(x), Some(y)) = (sc.number(), sc.number()) else { break };
                let p = pos2(off.x + x, off.y + y);
                arc(cur, rx, ry, rot, large, sweep, p, &mut pts);
                cur = p;
                last_ctrl = None;
            }
            b'Z' => {
                if pts.len() > 1 {
                    polys.push(Poly { pts: std::mem::take(&mut pts), closed: true });
                }
                pts.clear();
                cur = start;
                pts.push(cur);
                last_ctrl = None;
            }
            _ => break,
        }
        if up != b'M' && up != b'Z' && !sc.more() {
            // next token is a new command letter or the end; the loop reads it
        }
    }
    if pts.len() > 1 {
        polys.push(Poly { pts, closed: false });
    }
}

fn rounded_rect(x: f32, y: f32, w: f32, h: f32, rx: f32, ry: f32) -> Vec<Pos2> {
    let (rx, ry) = (rx.min(w / 2.0), ry.min(h / 2.0));
    let mut p = Vec::new();
    let corner = |cx: f32, cy: f32, a0: f32, p: &mut Vec<Pos2>| {
        for i in 0..=6 {
            let a = a0 + std::f32::consts::FRAC_PI_2 * (i as f32 / 6.0);
            p.push(pos2(cx + rx * a.cos(), cy + ry * a.sin()));
        }
    };
    use std::f32::consts::PI;
    corner(x + w - rx, y + ry, -PI / 2.0, &mut p);
    corner(x + w - rx, y + h - ry, 0.0, &mut p);
    corner(x + rx, y + h - ry, PI / 2.0, &mut p);
    corner(x + rx, y + ry, PI, &mut p);
    p
}

fn parse(svg: &str) -> Vec<Poly> {
    let mut polys = Vec::new();
    let mut rest = svg;
    while let Some(s) = rest.find('<') {
        let Some(e) = rest[s..].find('>') else { break };
        let tag = &rest[s..s + e + 1];
        rest = &rest[s + e + 1..];
        if tag.starts_with("<path") {
            if let Some(d) = attr(tag, "d") {
                parse_path(d, &mut polys);
            }
        } else if tag.starts_with("<line") {
            polys.push(Poly {
                pts: vec![pos2(num(tag, "x1"), num(tag, "y1")), pos2(num(tag, "x2"), num(tag, "y2"))],
                closed: false,
            });
        } else if tag.starts_with("<circle") || tag.starts_with("<ellipse") {
            let (cx, cy) = (num(tag, "cx"), num(tag, "cy"));
            let (rx, ry) = if tag.starts_with("<circle") {
                (num(tag, "r"), num(tag, "r"))
            } else {
                (num(tag, "rx"), num(tag, "ry"))
            };
            let pts = (0..40)
                .map(|i| {
                    let a = std::f32::consts::TAU * i as f32 / 40.0;
                    pos2(cx + rx * a.cos(), cy + ry * a.sin())
                })
                .collect();
            polys.push(Poly { pts, closed: true });
        } else if tag.starts_with("<rect") {
            let rx = attr(tag, "rx").and_then(|v| v.parse().ok()).unwrap_or(0.0);
            let ry = attr(tag, "ry").and_then(|v| v.parse().ok()).unwrap_or(rx);
            let pts = rounded_rect(num(tag, "x"), num(tag, "y"), num(tag, "width"), num(tag, "height"), rx, ry);
            polys.push(Poly { pts, closed: true });
        } else if tag.starts_with("<polyline") || tag.starts_with("<polygon") {
            if let Some(p) = attr(tag, "points") {
                let nums: Vec<f32> = p.split(|c: char| c == ' ' || c == ',').filter_map(|v| v.parse().ok()).collect();
                let pts = nums.chunks(2).filter(|c| c.len() == 2).map(|c| pos2(c[0], c[1])).collect();
                polys.push(Poly { pts, closed: tag.starts_with("<polygon") });
            }
        }
    }
    polys
}

/// Paint a Lucide icon scaled into `rect` (the icon's 24x24 box). `width` is
/// the stroke width in the 24-unit space (Lucide's default is 2, T3 uses 2 at
/// 16-20 px; pass 1.5 for the thinner look).
pub fn paint(painter: &Painter, rect: Rect, svg: &str, color: Color32, width: f32) {
    let scale = rect.width() / 24.0;
    let stroke = Stroke::new(width * scale, color);
    for poly in parse(svg) {
        let pts: Vec<Pos2> = poly
            .pts
            .iter()
            .map(|p| pos2(rect.min.x + p.x * scale, rect.min.y + p.y * scale))
            .collect();
        if poly.closed {
            painter.add(egui::Shape::closed_line(pts.clone(), stroke));
        } else {
            painter.add(egui::Shape::line(pts.clone(), stroke));
        }
        // Round caps and joins: a disc at each vertex end.
        if let (Some(a), Some(b)) = (pts.first(), pts.last()) {
            painter.circle_filled(*a, stroke.width / 2.0, color);
            painter.circle_filled(*b, stroke.width / 2.0, color);
        }
    }
}

/// Allocate a square, paint the icon, and return the response (clickable).
pub fn button(ui: &mut egui::Ui, svg: &str, size: f32, color: Color32) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(size + 8.0, size + 8.0), egui::Sense::click());
    let color = if resp.hovered() { Color32::from_rgb(0x0a, 0x0a, 0x0a) } else { color };
    if resp.hovered() {
        ui.painter().rect_filled(rect, egui::CornerRadius::same(6), Color32::from_rgb(0xf0, 0xee, 0xee));
    }
    paint(ui.painter(), Rect::from_center_size(rect.center(), egui::vec2(size, size)), svg, color, 2.0);
    resp
}
