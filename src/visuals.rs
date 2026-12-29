//! Pictures: the card, the image file, the layout bar, the moving scene of a running job.
//!
//! Everything is drawn from the current theme's own colours (checked for contrast in
//! `theme.rs`), so it works in the dark, light and high-contrast themes alike.
//! Colour is never the only sign: every picture has its numbers next to it.

use crate::analyze::Analysis;
use crate::theme::{self, pal, sz};
use crate::util::{human, human_duration};
use eframe::egui::{self, pos2, vec2, Align2, Color32, FontId, Painter, Pos2, Rect, RichText, Sense, Shape, Stroke};
use std::collections::VecDeque;

pub fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let m = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t.clamp(0.0, 1.0)).round() as u8;
    Color32::from_rgb(m(a.r(), b.r()), m(a.g(), b.g()), m(a.b(), b.b()))
}

/// Raised box around a group of things that belong together.
pub fn panel<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    let p = pal();
    egui::Frame::none()
        .fill(p.window)
        .stroke(Stroke::new(p.border_w, p.border))
        .rounding(10.0)
        .inner_margin(egui::Margin::same(12.0))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        })
        .inner
}

/// Section title with a small coloured sign in front.
pub fn section(ui: &mut egui::Ui, icon: &str, title: &str) {
    ui.horizontal(|ui| {
        let s = sz(24.0);
        let (r, _) = ui.allocate_exact_size(vec2(s, s), Sense::hover());
        ui.painter().rect_filled(r, s * 0.28, pal().accent);
        ui.painter().text(r.center(), Align2::CENTER_CENTER, icon, FontId::proportional(s * 0.62), pal().accent_text);
        ui.label(RichText::new(title).strong().size(sz(16.0)));
    });
}

// ------------------------------------------------------------------ objects

/// Outline with one cut corner at the top right.
fn cut_box(r: Rect, cut: f32) -> Vec<Pos2> {
    vec![r.left_top(), pos2(r.right() - cut, r.top()), pos2(r.right(), r.top() + cut), r.right_bottom(), r.left_bottom()]
}

/// Window that fills from the bottom up.
fn level(p: &Painter, r: Rect, f: f32, col: Color32) {
    p.rect_filled(r, 3.0, pal().field);
    let f = f.clamp(0.0, 1.0);
    if f > 0.0 {
        p.rect_filled(Rect::from_min_max(pos2(r.left(), r.bottom() - (r.height() * f).max(1.5)), r.right_bottom()), 3.0, col);
    }
    p.rect_stroke(r, 3.0, Stroke::new(1.0_f32, pal().border));
}

/// Box of the given height with the shape of an SD card, centred on `c`.
fn card_rect(c: Pos2, h: f32) -> Rect {
    Rect::from_center_size(c, vec2(h * 0.76, h))
}

/// An SD card; `fill` = how much of it holds data.
pub fn sd_card(p: &Painter, r: Rect, fill: f32) {
    let c = pal();
    let cut = r.width() * 0.22;
    p.add(Shape::convex_polygon(cut_box(r, cut), c.accent, Stroke::new(c.border_w.max(1.5), c.border_strong)));
    let w = (r.width() - cut) / 6.5;
    // Gold contacts, or the text colour where the card itself is yellow.
    let gold = if theme::contrast(c.warn, c.accent) >= 2.0 { c.warn } else { c.accent_text };
    for i in 0..5 {
        let x = r.left() + w * (0.6 + 1.2 * i as f32);
        p.rect_filled(Rect::from_min_size(pos2(x, r.top() + r.height() * 0.07), vec2(w * 0.72, r.height() * 0.17)), 1.5, gold);
    }
    level(p, Rect::from_min_max(pos2(r.left() + r.width() * 0.13, r.top() + r.height() * 0.36), pos2(r.right() - r.width() * 0.13, r.bottom() - r.height() * 0.08)), fill, c.ok);
}

/// An image file on the computer.
pub fn image_file(p: &Painter, r: Rect, fill: f32) {
    let c = pal();
    let cut = r.width() * 0.28;
    p.add(Shape::convex_polygon(cut_box(r, cut), c.button, Stroke::new(c.border_w.max(1.5), c.border_strong)));
    let k = pos2(r.right() - cut, r.top());
    p.add(Shape::convex_polygon(vec![k, pos2(r.right(), r.top() + cut), pos2(k.x, r.top() + cut)], c.border, Stroke::NONE));
    p.text(pos2(r.left() + r.width() * 0.36, r.top() + r.height() * 0.17), Align2::CENTER_CENTER, "IMG", FontId::proportional(r.height() * 0.15), c.text);
    level(p, Rect::from_min_max(pos2(r.left() + r.width() * 0.13, r.top() + r.height() * 0.36), pos2(r.right() - r.width() * 0.13, r.bottom() - r.height() * 0.08)), fill, c.link);
}

// ------------------------------------------------------------------- layout

fn part_col(i: usize) -> Color32 {
    let c = pal();
    [c.link, c.ok, c.warn, c.map_done][i % 4]
}

/// The whole card as one bar: every partition with its used part, and what is not used by any.
pub fn layout_bar(ui: &mut egui::Ui, a: &Analysis) {
    let c = pal();
    let used: u64 = a.used_bytes();
    ui.horizontal(|ui| {
        let h = sz(74.0);
        let (r, _) = ui.allocate_exact_size(vec2(h * 0.8, h + 4.0), Sense::hover());
        sd_card(ui.painter(), card_rect(r.center(), h), used as f32 / a.disk_size.max(1) as f32);
        ui.add_space(6.0);
        ui.vertical(|ui| {
            ui.label(RichText::new(format!("{} of data on a {} card", human(used), human(a.disk_size))).strong().size(sz(17.0)));
            let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), sz(22.0)), Sense::hover());
            let p = ui.painter_at(r.expand(2.0));
            p.rect_filled(r, 5.0, c.field);
            let x = |b: u64| r.left() + r.width() * (b as f64 / a.disk_size.max(1) as f64).min(1.0) as f32;
            for (i, (part, fs)) in a.table.parts.iter().zip(&a.fs).filter(|(p, _)| !p.container).enumerate() {
                let col = part_col(i);
                // Even a tiny partition stays visible.
                let (x0, x1) = (x(part.start), x(part.end()).max(x(part.start) + 5.0).min(r.right()));
                let seg = Rect::from_min_max(pos2(x0, r.top()), pos2(x1, r.bottom()));
                p.rect_filled(seg, 3.0, mix(col, c.bg, 0.72));
                let share = fs.used.as_ref().map_or(1.0, |u| u.total() as f32 / part.size.max(1) as f32).min(1.0);
                p.rect_filled(Rect::from_min_max(seg.min, pos2(x0 + (seg.width() * share).max(2.0), seg.bottom())), 3.0, col);
                p.rect_stroke(seg, 3.0, Stroke::new(1.0_f32, col));
            }
            p.rect_stroke(r, 5.0, Stroke::new(c.border_w, c.border));
            ui.horizontal_wrapped(|ui| {
                for (i, (part, fs)) in a.table.parts.iter().zip(&a.fs).filter(|(p, _)| !p.container).enumerate() {
                    let name = if fs.label.is_empty() { format!("partition {}", part.num) } else { fs.label.clone() };
                    ui.colored_label(part_col(i), "■");
                    ui.label(match &fs.used {
                        Some(u) => format!("{name}: {} used of {}", human(u.total()), human(part.size)),
                        None => format!("{name}: {}", human(part.size)),
                    });
                }
                let free = a.disk_size.saturating_sub(a.table.end);
                if free > 1 << 20 {
                    ui.label(RichText::new(format!("□ {} not in any partition", human(free))).weak());
                }
            });
        });
    });
}

/// Image size against card size.
pub fn fit_bar(ui: &mut egui::Ui, image: u64, card: u64) {
    let c = pal();
    let most = image.max(card).max(1) as f32;
    let col = if image <= card { c.ok } else { c.err };
    ui.horizontal(|ui| {
        let h = sz(58.0);
        let (r, _) = ui.allocate_exact_size(vec2(h * 2.3, h + 4.0), Sense::hover());
        let p = ui.painter();
        image_file(p, card_rect(pos2(r.left() + h * 0.4, r.center().y), h), 1.0);
        sd_card(p, card_rect(pos2(r.right() - h * 0.4, r.center().y), h), image as f32 / card.max(1) as f32);
        arrow(p, r.center(), sz(8.0), c.text);
        ui.add_space(6.0);
        ui.vertical(|ui| {
            if image <= card {
                ui.colored_label(col, format!("✔ Fits: image {} on card {}", human(image), human(card)));
            } else {
                ui.colored_label(col, format!("✖ Too large: image {} does not fit on card {}", human(image), human(card)));
            }
            let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), sz(18.0)), Sense::hover());
            let p = ui.painter();
            p.rect_filled(r, 4.0, c.field);
            p.rect_filled(Rect::from_min_size(r.min, vec2((r.width() * image as f32 / most).max(3.0), r.height())), 4.0, col);
            p.rect_stroke(r, 4.0, Stroke::new(c.border_w, c.border));
            if image > card {
                let x = r.left() + r.width() * card as f32 / most;
                p.vline(x, r.y_range(), Stroke::new(3.0_f32, c.text));
            }
        });
    });
}

fn arrow(p: &Painter, c: Pos2, s: f32, col: Color32) {
    p.add(Shape::convex_polygon(vec![c + vec2(-s * 0.6, -s), c + vec2(s * 0.8, 0.0), c + vec2(-s * 0.6, s)], col, Stroke::NONE));
}

/// One bar of a comparison (benchmark).
pub fn small_bar(ui: &mut egui::Ui, f: f32, col: Color32) {
    let (r, _) = ui.allocate_exact_size(vec2(sz(190.0), sz(12.0)), Sense::hover());
    let p = ui.painter();
    p.rect_filled(r, 4.0, pal().field);
    if f > 0.0 {
        p.rect_filled(Rect::from_min_size(r.min, vec2((r.width() * f.min(1.0)).max(3.0), r.height())), 4.0, col);
    }
    p.rect_stroke(r, 4.0, Stroke::new(1.0_f32, pal().border));
}

// -------------------------------------------------------------- running job

/// What the scene shows.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Act {
    CardToFile,
    FileToCard,
    /// Reading or testing in place.
    LookAtCard,
    LookAtFile,
}

pub fn act(job: &str, phase: &str) -> Act {
    match job {
        "Backup" if phase == "Reading card" => Act::CardToFile,
        "Backup" if phase == "Verifying image file" => Act::LookAtFile,
        "Rescue image" => Act::CardToFile,
        "Restore" if phase == "Writing card" => Act::FileToCard,
        "Restore" if phase == "Measuring compressed image" => Act::LookAtFile,
        _ => Act::LookAtCard,
    }
}

/// Speed over the last minutes, one point every half second.
#[derive(Default)]
pub struct Speed {
    pub past: VecDeque<f32>,
    last: Option<(f64, u64)>,
}

impl Speed {
    const KEEP: usize = 240;
    pub fn clear(&mut self) {
        *self = Speed::default();
    }
    pub fn note(&mut self, now: f64, done: u64) {
        match self.last {
            // A new phase starts counting from zero again.
            Some((_, d)) if done < d => self.last = Some((now, done)),
            Some((t, d)) if now - t >= 0.5 => {
                self.past.push_back(((done - d) as f64 / (now - t)) as f32);
                if self.past.len() > Self::KEEP {
                    self.past.pop_front();
                }
                self.last = Some((now, done));
            }
            Some(_) => {}
            None => self.last = Some((now, done)),
        }
    }
}

/// Name of the job and what it is doing, without saying the same twice.
pub fn title(job: &str, phase: &str) -> String {
    if phase.is_empty() {
        job.to_string()
    } else if phase.starts_with(job) {
        phase.to_string()
    } else {
        format!("{job}: {phase}")
    }
}

pub struct Running<'a> {
    pub job: &'a str,
    pub phase: &'a str,
    pub done: u64,
    pub total: u64,
    /// Bytes per second, average of this phase.
    pub speed: f64,
    pub time: f32,
    pub motion: bool,
}

pub fn scene(ui: &mut egui::Ui, j: &Running, hist: &Speed) {
    let c = pal();
    let f = if j.total > 0 { (j.done as f32 / j.total as f32).min(1.0) } else { 0.0 };
    let t = if j.motion { j.time } else { 0.35 };
    panel(ui, |ui| {
        ui.label(RichText::new(title(j.job, j.phase)).strong().size(sz(17.0)));
        let h = sz(96.0);
        let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), h + 10.0), Sense::hover());
        let p = ui.painter();
        let big = FontId::proportional(sz(32.0));
        let pct = if j.total > 0 { format!("{:.0}%", f * 100.0) } else { "…".into() };
        let what = act(j.job, j.phase);
        match what {
            Act::CardToFile | Act::FileToCard => {
                let off = (r.width() * 0.16).max(h * 0.5);
                let a = card_rect(pos2(r.left() + off, r.center().y), h);
                let b = card_rect(pos2(r.right() - off, r.center().y), h);
                if what == Act::CardToFile {
                    sd_card(p, a, 1.0);
                    image_file(p, b, f);
                } else {
                    image_file(p, a, 1.0);
                    sd_card(p, b, f);
                }
                p.text(pos2(r.center().x, r.top() + h * 0.24), Align2::CENTER_CENTER, pct, big, c.text);
                // Blocks of data on their way.
                let (x0, x1) = (a.right() + 14.0, b.left() - 14.0);
                let y = r.top() + h * 0.68;
                p.hline(x0..=x1, y + h * 0.11, Stroke::new(1.5_f32, c.border));
                let s = h * 0.13;
                let n = (((x1 - x0) / (s * 2.4)) as usize).max(1);
                for i in 0..n {
                    let k = (i as f32 / n as f32 + t * 0.16).fract();
                    // Blocks grow when leaving and shrink when arriving.
                    let g = (k.min(1.0 - k) * 9.0).clamp(0.15, 1.0);
                    p.rect_filled(Rect::from_center_size(pos2(x0 + (x1 - x0) * k, y), vec2(s, s) * g), 2.5, part_col(i));
                }
                arrow(p, pos2(x1 + 4.0, y + h * 0.11), sz(6.0), c.border_strong);
            }
            Act::LookAtCard | Act::LookAtFile => {
                let o = card_rect(pos2(r.center().x - h * 0.55, r.center().y), h);
                if what == Act::LookAtCard { sd_card(p, o, f) } else { image_file(p, o, f) }
                // A light passes over it.
                let y = o.top() + o.height() * (0.5 + 0.46 * (t * 1.6).sin());
                p.line_segment([pos2(o.left() - 12.0, y), pos2(o.right() + 12.0, y)], Stroke::new(3.0_f32, c.border_strong));
                p.text(pos2(o.right() + 34.0, r.center().y), Align2::LEFT_CENTER, pct, big, c.text);
            }
        }
        let known = j.total > 0;
        let left = if j.speed > 0.0 { (j.total - j.done.min(j.total)) as f64 / j.speed } else { f64::NAN };
        ui.columns(3, |u| {
            stat(&mut u[0], "Speed", &if known { format!("{}/s", human(j.speed as u64)) } else { "…".into() });
            stat(&mut u[1], "Time left", &if known { human_duration(left) } else { "…".into() });
            stat(&mut u[2], "Done", &if known { format!("{} of {}", human(j.done), human(j.total)) } else { "…".into() });
        });
        curve(ui, hist);
    });
}

fn stat(ui: &mut egui::Ui, name: &str, value: &str) {
    ui.vertical_centered(|ui| {
        ui.label(RichText::new(name).weak());
        ui.label(RichText::new(value).strong().size(sz(17.0)));
    });
}

fn curve(ui: &mut egui::Ui, hist: &Speed) {
    let c = pal();
    let most = hist.past.iter().copied().fold(0.0_f32, f32::max);
    if hist.past.len() < 2 || most <= 0.0 {
        return;
    }
    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), sz(56.0)), Sense::hover());
    let p = ui.painter_at(r);
    p.rect_filled(r, 5.0, c.field);
    let step = r.width() / (hist.past.len() - 1) as f32;
    let pts: Vec<Pos2> = hist.past.iter().enumerate().map(|(i, v)| pos2(r.left() + i as f32 * step, r.bottom() - 2.0 - (r.height() - 6.0) * v / most)).collect();
    let mut m = egui::Mesh::default();
    let under = mix(c.link, c.field, 0.68);
    for (i, q) in pts.iter().enumerate() {
        m.colored_vertex(*q, under);
        m.colored_vertex(pos2(q.x, r.bottom()), under);
        if i > 0 {
            let k = 2 * i as u32;
            m.add_triangle(k - 2, k - 1, k);
            m.add_triangle(k - 1, k, k + 1);
        }
    }
    p.add(Shape::mesh(m));
    p.add(Shape::line(pts, Stroke::new(2.0_f32, c.link)));
    ui.label(RichText::new(format!("Speed over time, highest {}/s", human(most as u64))).weak().size(sz(12.0)));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scene_follows_the_job() {
        assert_eq!(act("Backup", "Reading card"), Act::CardToFile);
        assert_eq!(act("Backup", "Verifying image file"), Act::LookAtFile);
        assert_eq!(act("Restore", "Writing card"), Act::FileToCard);
        assert_eq!(act("Restore", "Verifying card"), Act::LookAtCard);
        assert_eq!(act("Surface scan", "Surface scan (read-only)"), Act::LookAtCard);
    }

    #[test]
    fn every_section_sign_is_in_the_fonts() {
        let ctx = egui::Context::default();
        let _ = ctx.run(Default::default(), |_| {});
        let signs: Vec<&str> = include_str!("gui.rs").split("visuals::section(ui, \"").skip(1).map(|s| s.split('"').next().unwrap()).collect();
        assert!(signs.len() >= 10);
        for s in signs {
            assert!(ctx.fonts(|f| f.has_glyphs(&FontId::proportional(14.0), s)), "no picture for {s}");
        }
    }

    #[test]
    fn title_says_it_once() {
        assert_eq!(title("Surface scan", "Surface scan (read-only)"), "Surface scan (read-only)");
        assert_eq!(title("Backup", "Reading card"), "Backup: Reading card");
        assert_eq!(title("Backup", ""), "Backup");
    }

    #[test]
    fn card_contacts_show_in_every_theme() {
        for t in &theme::THEMES {
            assert!(theme::contrast(t.warn, t.accent).max(theme::contrast(t.accent_text, t.accent)) >= 2.0, "{}", t.id);
        }
    }

    #[test]
    fn speed_survives_a_new_phase() {
        let mut s = Speed::default();
        s.note(0.0, 0);
        s.note(1.0, 100);
        s.note(1.2, 110); // too soon
        s.note(2.0, 5); // next phase
        s.note(3.0, 55);
        assert_eq!(s.past, [100.0, 50.0]);
        for i in 0..1000u64 {
            s.note(4.0 + i as f64, 100 * (i + 1));
        }
        assert_eq!(s.past.len(), Speed::KEEP);
    }
}
