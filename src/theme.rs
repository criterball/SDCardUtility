//! Look and feel: colour themes, font choice and text size, saved between runs.
//!
//! Every theme is built for readability: body text has at least 7:1 contrast with
//! its background (WCAG AAA), status colours and dimmed text at least 4.5:1, and
//! borders / map cells at least 3:1, so controls stay visible for people with low
//! vision. A unit test checks all of this for every theme.

use eframe::egui::{self, Color32, FontData, FontDefinitions, FontFamily, Stroke};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use std::sync::RwLock;

pub struct Palette {
    pub id: &'static str,
    pub name: &'static str,
    pub note: &'static str,
    pub dark: bool,
    /// Panel background.
    pub bg: Color32,
    /// Dialog / popup background.
    pub window: Color32,
    /// Text fields and other sunken areas.
    pub field: Color32,
    pub faint: Color32,
    pub text: Color32,
    pub button: Color32,
    pub button_hover: Color32,
    pub button_active: Color32,
    pub border: Color32,
    pub border_strong: Color32,
    pub border_w: f32,
    /// Selected tab / selection background and the text drawn on it.
    pub accent: Color32,
    pub accent_text: Color32,
    pub link: Color32,
    pub ok: Color32,
    pub warn: Color32,
    pub err: Color32,
    /// Map cells: not reached yet / done but not verified.
    pub map_empty: Color32,
    pub map_done: Color32,
    /// Destructive buttons ("Erase and restore").
    pub danger: Color32,
    pub danger_text: Color32,
}

const fn c(hex: u32) -> Color32 {
    Color32::from_rgb((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
}

pub static THEMES: [Palette; 9] = [
    Palette {
        id: "dark",
        name: "Dark",
        note: "Default. Light text on a dark grey background.",
        dark: true,
        bg: c(0x1E1F22),
        window: c(0x26282C),
        field: c(0x121315),
        faint: c(0x26282C),
        text: c(0xEDEDED),
        button: c(0x34373C),
        button_hover: c(0x42464D),
        button_active: c(0x474B52),
        border: c(0x7A808A),
        border_strong: c(0xD0D4DA),
        border_w: 1.0,
        accent: c(0x245A93),
        accent_text: c(0xFFFFFF),
        link: c(0x8CC4FF),
        ok: c(0x5FD38A),
        warn: c(0xF2C14E),
        err: c(0xFF7B72),
        map_empty: c(0x686C74),
        map_done: c(0xA4AAB2),
        danger: c(0xB3261E),
        danger_text: c(0xFFFFFF),
    },
    Palette {
        id: "light",
        name: "Light",
        note: "Dark text on a light background.",
        dark: false,
        bg: c(0xF6F7F9),
        window: c(0xFFFFFF),
        field: c(0xFFFFFF),
        faint: c(0xECEEF1),
        text: c(0x141414),
        button: c(0xE1E4E8),
        button_hover: c(0xD3D7DD),
        button_active: c(0xC2C8D0),
        border: c(0x737983),
        border_strong: c(0x23272C),
        border_w: 1.0,
        accent: c(0x1A4F8C),
        accent_text: c(0xFFFFFF),
        link: c(0x0B57A4),
        ok: c(0x1A7334),
        warn: c(0x7F5300),
        err: c(0xAE231B),
        map_empty: c(0x878C94),
        map_done: c(0x464B53),
        danger: c(0xAE231B),
        danger_text: c(0xFFFFFF),
    },
    Palette {
        id: "hc-dark",
        name: "High contrast dark",
        note: "White and yellow on black, thick borders. For low vision.",
        dark: true,
        bg: c(0x000000),
        window: c(0x0A0A0A),
        field: c(0x000000),
        faint: c(0x1A1A1A),
        text: c(0xFFFFFF),
        button: c(0x1A1A1A),
        button_hover: c(0x333333),
        button_active: c(0x4D4D4D),
        border: c(0xFFFFFF),
        border_strong: c(0xFFFF00),
        border_w: 2.0,
        accent: c(0xFFFF00),
        accent_text: c(0x000000),
        link: c(0x66D9FF),
        ok: c(0x3DFF8A),
        warn: c(0xFFD700),
        err: c(0xFF7070),
        map_empty: c(0x767676),
        map_done: c(0xCFCFCF),
        danger: c(0xC00000),
        danger_text: c(0xFFFFFF),
    },
    Palette {
        id: "hc-light",
        name: "High contrast light",
        note: "Black on white, thick borders. For low vision.",
        dark: false,
        bg: c(0xFFFFFF),
        window: c(0xFFFFFF),
        field: c(0xFFFFFF),
        faint: c(0xF0F0F0),
        text: c(0x000000),
        button: c(0xF0F0F0),
        button_hover: c(0xDDDDDD),
        button_active: c(0xC8C8C8),
        border: c(0x000000),
        border_strong: c(0x0000C0),
        border_w: 2.0,
        accent: c(0x0033A0),
        accent_text: c(0xFFFFFF),
        link: c(0x0000C0),
        ok: c(0x005A00),
        warn: c(0x6B4200),
        err: c(0xA00000),
        map_empty: c(0x8A8A8A),
        map_done: c(0x3A3A3A),
        danger: c(0xA00000),
        danger_text: c(0xFFFFFF),
    },
    Palette {
        id: "sepia",
        name: "Cream (sepia)",
        note: "Dark brown on cream, less glare. Many readers with dyslexia find it easier.",
        dark: false,
        bg: c(0xF4ECD8),
        window: c(0xFBF5E6),
        field: c(0xFFFAEE),
        faint: c(0xEADFC6),
        text: c(0x241A10),
        button: c(0xE6DABE),
        button_hover: c(0xDACCAA),
        button_active: c(0xCDBD98),
        border: c(0x7A684C),
        border_strong: c(0x3A2C1C),
        border_w: 1.0,
        accent: c(0x6B3E14),
        accent_text: c(0xFFFFFF),
        link: c(0x1F4E8C),
        ok: c(0x2A632A),
        warn: c(0x6E4600),
        err: c(0x962619),
        map_empty: c(0x8C7E64),
        map_done: c(0x4E4232),
        danger: c(0x962619),
        danger_text: c(0xFFFFFF),
    },
    Palette {
        id: "midnight",
        name: "Midnight blue",
        note: "Soft light text on dark blue.",
        dark: true,
        bg: c(0x0F1724),
        window: c(0x162032),
        field: c(0x0A111C),
        faint: c(0x162032),
        text: c(0xE6EDF7),
        button: c(0x22304A),
        button_hover: c(0x2C3D5C),
        button_active: c(0x37496C),
        border: c(0x6A7EA0),
        border_strong: c(0xC9D6EA),
        border_w: 1.0,
        accent: c(0x24508F),
        accent_text: c(0xFFFFFF),
        link: c(0x8EC5FF),
        ok: c(0x6BDB97),
        warn: c(0xF5C65A),
        err: c(0xFF8A80),
        map_empty: c(0x5E6E8A),
        map_done: c(0xA9B6CA),
        danger: c(0xB3261E),
        danger_text: c(0xFFFFFF),
    },
    Palette {
        id: "navy",
        name: "Navy and gold",
        note: "White text on very dark blue, gold highlights.",
        dark: true,
        bg: c(0x0A1220),
        window: c(0x14223A),
        field: c(0x060C18),
        faint: c(0x14223A),
        text: c(0xF6F9FF),
        button: c(0x1E3050),
        button_hover: c(0x283E64),
        button_active: c(0x324C78),
        border: c(0x7C96C0),
        border_strong: c(0xFFC460),
        border_w: 1.0,
        accent: c(0xFFC460),
        accent_text: c(0x12141A),
        link: c(0x88C2FF),
        ok: c(0x80E09C),
        warn: c(0xFFD97A),
        err: c(0xFF8C8C),
        map_empty: c(0x5F759E),
        map_done: c(0xB6C2D6),
        danger: c(0xB3261E),
        danger_text: c(0xFFFFFF),
    },
    Palette {
        id: "purple",
        name: "Purple",
        note: "Soft white text on dark purple.",
        dark: true,
        bg: c(0x1C1428),
        window: c(0x2C203E),
        field: c(0x120C1C),
        faint: c(0x2C203E),
        text: c(0xFAF7FF),
        button: c(0x3A2A54),
        button_hover: c(0x4A3669),
        button_active: c(0x593F80),
        border: c(0x9A80C0),
        border_strong: c(0xD8B8FF),
        border_w: 1.0,
        accent: c(0x6A35A8),
        accent_text: c(0xFFFFFF),
        link: c(0xCDB0FF),
        ok: c(0x84E0A8),
        warn: c(0xFFD97A),
        err: c(0xFF8C96),
        map_empty: c(0x7E6AA0),
        map_done: c(0xC8B8E0),
        danger: c(0xB3261E),
        danger_text: c(0xFFFFFF),
    },
    Palette {
        id: "matrix",
        name: "Matrix",
        note: "Bright green on black, like an old terminal, but readable.",
        dark: true,
        bg: c(0x0A100C),
        window: c(0x121E16),
        field: c(0x050A06),
        faint: c(0x121E16),
        text: c(0xDCFFE4),
        button: c(0x1A3322),
        button_hover: c(0x234630),
        button_active: c(0x2A5238),
        border: c(0x5CB07A),
        border_strong: c(0x9CFFB4),
        border_w: 1.0,
        accent: c(0x1C5A30),
        accent_text: c(0xFFFFFF),
        link: c(0x8CDCFF),
        ok: c(0x8CFFA0),
        warn: c(0xF0E68C),
        err: c(0xFF8C78),
        map_empty: c(0x4E7C5C),
        map_done: c(0x9CD0AE),
        danger: c(0xB3261E),
        danger_text: c(0xFFFFFF),
    },
];

pub fn theme(id: &str) -> &'static Palette {
    THEMES.iter().find(|t| t.id == id).unwrap_or(&THEMES[0])
}

static CUR: RwLock<&'static Palette> = RwLock::new(&THEMES[0]);
/// Text scale relative to the default size, as f32 bits.
static SCALE: AtomicU32 = AtomicU32::new(0x3F80_0000); // 1.0

pub fn pal() -> &'static Palette {
    *CUR.read().unwrap()
}
pub fn green() -> Color32 {
    pal().ok
}
pub fn amber() -> Color32 {
    pal().warn
}
pub fn red() -> Color32 {
    pal().err
}
/// A size given for the default text size, scaled to the user's choice.
pub fn sz(points: f32) -> f32 {
    points * f32::from_bits(SCALE.load(Relaxed))
}

// ------------------------------------------------------------------ settings

pub const DEFAULT_SIZE: f32 = 14.5;
pub const MIN_SIZE: f32 = 11.0;
pub const MAX_SIZE: f32 = 30.0;

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug, Default)]
#[serde(tag = "kind", content = "value")]
pub enum FontSel {
    /// egui's built-in proportional font.
    #[default]
    Builtin,
    /// The built-in monospace font (Hack) for all text.
    BuiltinMono,
    /// A font found on this computer, by family name.
    System(String),
    /// A font file the user picked.
    File(PathBuf),
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(default)]
pub struct Settings {
    pub theme: String,
    pub font: FontSel,
    pub size: f32,
    /// Moving pictures while a job runs.
    pub motion: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings { theme: THEMES[0].id.into(), font: FontSel::Builtin, size: DEFAULT_SIZE, motion: true }
    }
}

/// Portable first: next to the program when that folder is writable, else the
/// user's settings folder.
pub fn settings_path() -> PathBuf {
    // Never write inside a macOS .app bundle (it would break the code signature).
    let in_bundle = std::env::current_exe().map(|e| e.to_string_lossy().contains(".app/Contents/MacOS/")).unwrap_or(false);
    if let Some(dir) = std::env::current_exe().ok().filter(|_| !in_bundle).and_then(|e| e.parent().map(Path::to_path_buf)) {
        let p = dir.join("SDCardUtility.settings.json");
        if p.exists() || dir_writable(&dir) {
            return p;
        }
    }
    config_dir().join("settings.json")
}

fn dir_writable(dir: &Path) -> bool {
    let probe = dir.join(".sdcu_write_test");
    let ok = std::fs::write(&probe, b"x").is_ok();
    let _ = std::fs::remove_file(&probe);
    ok
}

fn config_dir() -> PathBuf {
    let home = || std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    if cfg!(windows) {
        std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(home).join("SDCardUtility")
    } else if cfg!(target_os = "macos") {
        home().join("Library/Application Support/SDCardUtility")
    } else {
        std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| home().join(".config")).join("sdcardutility")
    }
}

impl Settings {
    pub fn load() -> Self {
        std::fs::read(settings_path())
            .ok()
            .and_then(|b| serde_json::from_slice::<Settings>(&b).ok())
            .map(|mut s| {
                s.size = s.size.clamp(MIN_SIZE, MAX_SIZE);
                s
            })
            .unwrap_or_default()
    }
    pub fn save(&self) -> Result<PathBuf, String> {
        let p = settings_path();
        if let Some(d) = p.parent() {
            std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
        }
        let j = serde_json::to_vec_pretty(self).map_err(|e| e.to_string())?;
        std::fs::write(&p, j).map_err(|e| format!("{}: {e}", p.display()))?;
        Ok(p)
    }
}

// --------------------------------------------------------------------- fonts

pub struct SysFont {
    pub name: &'static str,
    pub mono: bool,
    pub note: &'static str,
    pub path: PathBuf,
}

/// Fonts worth offering, by lower-case file name. Accessibility fonts first.
const KNOWN: &[(&str, bool, &str, &[&str])] = &[
    ("OpenDyslexic", false, "designed for dyslexia", &["opendyslexic-regular.otf", "opendyslexic-regular.ttf", "opendyslexic3-regular.ttf"]),
    ("OpenDyslexic Mono", true, "designed for dyslexia", &["opendyslexicmono-regular.otf", "opendyslexicmono-regular.ttf"]),
    ("Atkinson Hyperlegible", false, "designed for low vision", &["atkinsonhyperlegible-regular.ttf", "atkinsonhyperlegible-regular.otf", "atkinsonhyperlegiblenext-regular.ttf", "atkinsonhyperlegiblenext-regular.otf"]),
    ("Atkinson Hyperlegible Mono", true, "designed for low vision", &["atkinsonhyperlegiblemono-regular.ttf", "atkinsonhyperlegiblemono-regular.otf"]),
    ("Lexend", false, "designed for easier reading", &["lexend-regular.ttf"]),
    ("Verdana", false, "wide and clear", &["verdana.ttf"]),
    ("Tahoma", false, "", &["tahoma.ttf"]),
    ("Comic Sans MS", false, "often recommended for dyslexia", &["comic.ttf", "comic sans ms.ttf"]),
    ("Century Gothic", false, "", &["gothic.ttf"]),
    ("Segoe UI", false, "", &["segoeui.ttf"]),
    ("Arial", false, "", &["arial.ttf"]),
    ("Calibri", false, "", &["calibri.ttf"]),
    ("DejaVu Sans", false, "", &["dejavusans.ttf"]),
    ("Noto Sans", false, "", &["notosans-regular.ttf"]),
    ("Liberation Sans", false, "", &["liberationsans-regular.ttf"]),
    ("Cascadia Mono", true, "", &["cascadiamono.ttf"]),
    ("Consolas", true, "", &["consola.ttf"]),
    ("Lucida Console", true, "", &["lucon.ttf"]),
    ("Courier New", true, "", &["cour.ttf", "courier new.ttf"]),
    ("DejaVu Sans Mono", true, "", &["dejavusansmono.ttf"]),
    ("Liberation Mono", true, "", &["liberationmono-regular.ttf"]),
    ("Noto Sans Mono", true, "", &["notosansmono-regular.ttf"]),
    ("Menlo", true, "", &["menlo.ttc"]),
];

fn font_dirs() -> Vec<PathBuf> {
    let mut v = Vec::new();
    let env = |k: &str| std::env::var_os(k).map(PathBuf::from);
    if cfg!(windows) {
        v.push(env("WINDIR").unwrap_or_else(|| PathBuf::from(r"C:\Windows")).join("Fonts"));
        if let Some(l) = env("LOCALAPPDATA") {
            v.push(l.join(r"Microsoft\Windows\Fonts"));
        }
    } else if cfg!(target_os = "macos") {
        v.extend(["/System/Library/Fonts", "/System/Library/Fonts/Supplemental", "/Library/Fonts"].map(PathBuf::from));
        if let Some(h) = env("HOME") {
            v.push(h.join("Library/Fonts"));
        }
    } else {
        v.extend(["/usr/share/fonts", "/usr/local/share/fonts"].map(PathBuf::from));
        if let Some(h) = env("HOME") {
            v.push(h.join(".local/share/fonts"));
            v.push(h.join(".fonts"));
        }
    }
    v
}

fn walk(dir: &Path, depth: u32, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            if depth > 0 {
                walk(&p, depth - 1, out);
            }
        } else {
            out.push(p);
        }
    }
}

/// Known fonts installed on this computer.
pub fn find_system_fonts() -> Vec<SysFont> {
    let mut files = Vec::new();
    for d in font_dirs() {
        walk(&d, 4, &mut files);
    }
    let mut out = Vec::new();
    for &(name, mono, note, names) in KNOWN {
        if let Some(p) = files.iter().find(|p| {
            p.file_name().map(|f| f.to_string_lossy().to_lowercase()).is_some_and(|f| names.contains(&f.as_str()))
        }) {
            out.push(SysFont { name, mono, note, path: p.clone() });
        }
    }
    out
}

/// Check a font file before handing it to egui (which panics on a bad font).
pub fn load_font_file(p: &Path) -> Result<Vec<u8>, String> {
    use ab_glyph::Font;
    let b = std::fs::read(p).map_err(|e| format!("cannot read {}: {e}", p.display()))?;
    let f = ab_glyph::FontRef::try_from_slice_and_index(&b, 0).map_err(|_| format!("{} is not a usable font file", p.display()))?;
    if "AaZz09".chars().any(|ch| f.glyph_id(ch).0 == 0) {
        return Err(format!("{} has no Latin letters", p.display()));
    }
    Ok(b)
}

/// Install the chosen font. Built-in fonts stay behind it as fallback for symbols.
/// On error the built-in font is used and the message is returned.
pub fn apply_font(ctx: &egui::Context, sel: &FontSel, sys: &[SysFont]) -> Result<(), String> {
    let mut defs = FontDefinitions::default();
    let mut err = Ok(());
    let (bytes, mono) = match sel {
        FontSel::Builtin => (None, false),
        FontSel::BuiltinMono => {
            let hack = defs.families[&FontFamily::Monospace][0].clone();
            defs.families.get_mut(&FontFamily::Proportional).unwrap().insert(0, hack);
            (None, false)
        }
        FontSel::System(name) => match sys.iter().find(|f| f.name == name) {
            Some(f) => match load_font_file(&f.path) {
                Ok(b) => (Some(b), f.mono),
                Err(e) => {
                    err = Err(e);
                    (None, false)
                }
            },
            None => {
                err = Err(format!("the font '{name}' is not installed on this computer"));
                (None, false)
            }
        },
        FontSel::File(p) => match load_font_file(p) {
            Ok(b) => (Some(b), false),
            Err(e) => {
                err = Err(e);
                (None, false)
            }
        },
    };
    if let Some(b) = bytes {
        defs.font_data.insert("user".into(), FontData::from_owned(b));
        defs.families.get_mut(&FontFamily::Proportional).unwrap().insert(0, "user".into());
        if mono {
            defs.families.get_mut(&FontFamily::Monospace).unwrap().insert(0, "user".into());
        }
    }
    ctx.set_fonts(defs);
    err
}

// ------------------------------------------------------------------- styling

/// Apply theme colours and text sizes (fonts are separate: `apply_font`).
pub fn apply_style(ctx: &egui::Context, s: &Settings) {
    let p = theme(&s.theme);
    *CUR.write().unwrap() = p;
    SCALE.store((s.size / DEFAULT_SIZE).to_bits(), Relaxed);

    let mut v = if p.dark { egui::Visuals::dark() } else { egui::Visuals::light() };
    v.override_text_color = None;
    v.panel_fill = p.bg;
    v.window_fill = p.window;
    v.window_stroke = Stroke::new(p.border_w, p.border);
    v.extreme_bg_color = p.field;
    v.faint_bg_color = p.faint;
    v.code_bg_color = p.field;
    v.hyperlink_color = p.link;
    v.warn_fg_color = p.warn;
    v.error_fg_color = p.err;
    v.selection.bg_fill = p.accent;
    v.selection.stroke = Stroke::new(p.border_w.max(1.0), p.accent_text);
    let w = &mut v.widgets;
    // egui fades dimmed text halfway towards this colour.
    w.noninteractive.weak_bg_fill = fade_target(p);
    w.noninteractive.bg_fill = p.bg;
    w.noninteractive.bg_stroke = Stroke::new(p.border_w, p.border);
    w.noninteractive.fg_stroke = Stroke::new(1.0_f32, p.text);
    for (wv, fill, stroke, sw) in [
        (&mut w.inactive, p.button, p.border, p.border_w),
        (&mut w.hovered, p.button_hover, p.border_strong, p.border_w + 0.5),
        (&mut w.active, p.button_active, p.border_strong, p.border_w + 0.5),
        (&mut w.open, p.button_active, p.border_strong, p.border_w),
    ] {
        wv.bg_fill = fill;
        wv.weak_bg_fill = fill;
        wv.bg_stroke = Stroke::new(sw, stroke);
        wv.fg_stroke = Stroke::new(1.5_f32, p.text);
    }
    ctx.set_visuals(v);

    let base = s.size.clamp(MIN_SIZE, MAX_SIZE);
    ctx.style_mut(|st| {
        st.spacing.item_spacing = egui::vec2(8.0, 7.0);
        st.spacing.button_padding = egui::vec2(10.0, 5.0);
        st.spacing.interact_size.y = st.spacing.interact_size.y.max(base + 6.0);
        st.spacing.icon_width = (base + 2.0).max(14.0);
        st.spacing.icon_width_inner = st.spacing.icon_width * 0.6;
        for (ts, f) in st.text_styles.iter_mut() {
            f.size = match ts {
                egui::TextStyle::Heading => base * 1.52,
                egui::TextStyle::Small => (base * 0.78).max(10.0),
                _ => base,
            };
        }
    });
}

/// Where dimmed (`.weak()`) text fades to: 30% of the way from background to text,
/// so dimmed text keeps at least 4.5:1 contrast.
pub fn fade_target(p: &Palette) -> Color32 {
    let m = |a: u8, b: u8| (a as f32 * 0.7 + b as f32 * 0.3).round() as u8;
    Color32::from_rgb(m(p.bg.r(), p.text.r()), m(p.bg.g(), p.text.g()), m(p.bg.b(), p.text.b()))
}

// ---------------------------------------------------------------- contrast

fn lum(c: Color32) -> f64 {
    let ch = |v: u8| {
        let s = v as f64 / 255.0;
        if s <= 0.04045 { s / 12.92 } else { ((s + 0.055) / 1.055).powf(2.4) }
    };
    0.2126 * ch(c.r()) + 0.7152 * ch(c.g()) + 0.0722 * ch(c.b())
}

/// WCAG 2 contrast ratio (1..21).
pub fn contrast(a: Color32, b: Color32) -> f64 {
    let (x, y) = (lum(a), lum(b));
    (x.max(y) + 0.05) / (x.min(y) + 0.05)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What egui does for `.weak()` text: halfway towards the fade colour.
    fn weak(p: &Palette) -> Color32 {
        egui::ecolor::tint_color_towards(p.text, fade_target(p))
    }

    #[test]
    fn every_theme_meets_contrast_targets() {
        let mut bad = Vec::new();
        for p in &THEMES {
            let mut need = |what: &str, a: Color32, b: Color32, min: f64| {
                let r = contrast(a, b);
                if r < min {
                    bad.push(format!("{}: {what} {r:.2} < {min}", p.id));
                }
            };
            for (n, bg) in [("bg", p.bg), ("window", p.window), ("field", p.field), ("faint", p.faint)] {
                need(&format!("text on {n}"), p.text, bg, 7.0);
            }
            for (n, bg) in [("button", p.button), ("hover", p.button_hover), ("active", p.button_active)] {
                need(&format!("text on {n}"), p.text, bg, 7.0);
            }
            need("dimmed text", weak(p), p.bg, 4.5);
            need("selected tab", p.accent_text, p.accent, 7.0);
            need("danger button", p.danger_text, p.danger, 4.5);
            for (n, col) in [("ok", p.ok), ("warn", p.warn), ("err", p.err), ("link", p.link)] {
                need(n, col, p.bg, 4.5);
                need(&format!("{n} on window"), col, p.window, 4.5);
            }
            need("border", p.border, p.bg, 3.0);
            need("button edge", p.border, p.button, 2.5);
            need("map empty", p.map_empty, p.bg, 3.0);
            need("map done", p.map_done, p.bg, 3.0);
            need("map done vs empty", p.map_done, p.map_empty, 1.8);
        }
        assert!(bad.is_empty(), "\n{}", bad.join("\n"));
    }

    #[test]
    fn more_contrast_than_egui_defaults() {
        let d = egui::Visuals::dark();
        let old = contrast(d.widgets.noninteractive.fg_stroke.color, d.panel_fill);
        assert!(contrast(THEMES[0].text, THEMES[0].bg) > old * 1.5);
    }

    #[test]
    fn settings_round_trip() {
        let s = Settings { theme: "sepia".into(), font: FontSel::File("C:\\x\\f.ttf".into()), size: 18.0, motion: false };
        let j = serde_json::to_string(&s).unwrap();
        assert_eq!(serde_json::from_str::<Settings>(&j).unwrap(), s);
        // unknown / missing fields fall back to defaults
        let d: Settings = serde_json::from_str(r#"{"size": 20}"#).unwrap();
        assert_eq!(d.theme, "dark");
        assert_eq!(d.font, FontSel::Builtin);
        assert!(d.motion);
    }
}
