//! egui front end — identical look and behaviour on Windows, Linux and macOS.

use crate::analyze::Analysis;
use crate::disk::{self, DiskInfo};
use crate::image::{self, ImageMeta};
use crate::job::{self, Progress};
use crate::util::{human, human_duration};
use crate::theme::{self, amber, green, red};
use crate::visuals;
use eframe::egui::{self, RichText};
use std::path::PathBuf;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Mutex};
use std::time::Duration;

type Shared<T> = Arc<Mutex<Option<T>>>;

#[derive(PartialEq, Clone, Copy)]
enum Tab {
    Backup,
    Restore,
    Diagnostics,
    Recovery,
    Settings,
}

fn spawn_analysis(d: DiskInfo) -> Shared<Result<Analysis, String>> {
    let slot = Arc::new(Mutex::new(None));
    let s2 = slot.clone();
    std::thread::spawn(move || {
        let r = disk::open_read(&d)
            .and_then(|mut dev| crate::analyze::analyze(&mut dev, &d.model))
            .map_err(|e| format!("{e:#}"));
        *s2.lock().unwrap() = Some(r);
    });
    slot
}

/// Compare the reported size with standard retail capacities.
fn capacity_note(size: u64) -> (String, bool) {
    const STD: [u64; 12] = [1, 2, 4, 8, 16, 32, 64, 128, 256, 512, 1024, 2048];
    let gb = size as f64 / 1e9;
    let nominal = STD.iter().copied().find(|&s| gb <= s as f64 * 1.001).unwrap_or(2048);
    let ratio = gb / nominal as f64;
    if ratio >= 0.89 {
        (format!("Reported size matches a {nominal} GB card ({:.1}% of nominal — normal)", ratio * 100.0), true)
    } else {
        (
            format!("Reported size {gb:.2} GB is unusual for a {nominal} GB card ({:.0}% of nominal) — check the label", ratio * 100.0),
            false,
        )
    }
}

struct Confirm {
    understood: bool,
}

pub struct App {
    tab: Tab,
    elevated: bool,
    disks: Vec<DiskInfo>,
    disk_err: Option<String>,
    // backup
    b_sel: Option<String>,
    analysis: Shared<Result<Analysis, String>>,
    analysed: Option<String>,
    b_folder: PathBuf,
    b_name: String,
    b_name_edited: bool,
    b_skip_free: bool,
    b_verify: bool,
    b_rescue: bool,
    b_shrink: bool,
    // restore
    r_image: Option<PathBuf>,
    r_meta: Option<ImageMeta>,
    r_size: Option<u64>,
    r_sel: Option<String>,
    r_expand: bool,
    r_verify: bool,
    confirm: Option<Confirm>,
    // diagnostics
    d_sel: Option<String>,
    d_analysis: Shared<Result<Analysis, String>>,
    d_analysed: Option<String>,
    d_details: Option<disk::CardDetails>,
    scan: Arc<Mutex<job::ScanMap>>,
    scan_disk: Option<String>,
    fake: Arc<Mutex<crate::fakecheck::FakeMap>>,
    fake_disk: Option<String>,
    fake_confirm: Option<Confirm>,
    /// Which non-destructive write test the confirm window is for.
    wtest: WTest,
    bench: Arc<Mutex<Option<crate::bench::BenchResult>>>,
    bench_disk: Option<String>,
    lost: Arc<Mutex<Option<Vec<job::LostFs>>>>,
    lost_disk: Option<String>,
    cap: Arc<Mutex<crate::capacity::CapMap>>,
    cap_disk: Option<String>,
    cap_confirm: Option<Confirm>,
    fmt_confirm: Option<Confirm>,
    rebuild_confirm: Option<Confirm>,
    fatfix_confirm: Option<Confirm>,
    fmt_label: String,
    fmt_overwrite: bool,
    /// None = what the SD spec uses for the card's size
    fmt_kind: Option<crate::sdformat::FsKind>,
    // job
    job: Option<Arc<Progress>>,
    job_name: String,
    last: Option<Result<String, String>>,
    log: Vec<String>,
    // settings
    settings: theme::Settings,
    sys_fonts: Vec<theme::SysFont>,
    /// Problem with the chosen font (the built-in one is used instead).
    font_err: Option<String>,
    /// Result of the last save.
    settings_saved: Option<Result<PathBuf, String>>,
    /// Tab of the running job (stays reachable while other tabs are locked).
    job_tab: Option<Tab>,
    /// Speed of the running job, for the curve.
    speed: visuals::Speed,
    /// Sample data on screen; no real card is looked at.
    demo: bool,
}


fn default_folder() -> PathBuf {
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")).map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    let docs = home.join("Documents");
    if docs.is_dir() { docs } else { home }
}

/// Optional start-up state (used for documentation screenshots):
/// `--tab restore` and `--image <file>`.
#[derive(Default, Clone)]
pub struct Start {
    pub tab: Option<String>,
    pub image: Option<PathBuf>,
    pub folder: Option<PathBuf>,
    /// Test builds only: sample data (`idle`, or the name of a job).
    #[cfg(feature = "dev-unelevated")]
    pub demo: Option<String>,
}

impl Start {
    pub fn from_args(args: &[String]) -> Self {
        let mut s = Start::default();
        let mut it = args.iter();
        while let Some(a) = it.next() {
            match a.as_str() {
                #[cfg(feature = "dev-unelevated")]
                "--demo" => s.demo = it.next().cloned(),
                "--tab" => s.tab = it.next().cloned(),
                "--image" => s.image = it.next().map(PathBuf::from),
                "--folder" => s.folder = it.next().map(PathBuf::from),
                _ => {}
            }
        }
        s
    }
}

impl App {
    fn new(cc: &eframe::CreationContext, start: Start) -> Self {
        let settings = theme::Settings::load();
        let sys_fonts = theme::find_system_fonts();
        theme::apply_style(&cc.egui_ctx, &settings);
        let font_err = theme::apply_font(&cc.egui_ctx, &settings.font, &sys_fonts).err();
        let mut app = App {
            tab: Tab::Backup,
            elevated: disk::is_elevated(),
            disks: vec![],
            disk_err: None,
            b_sel: None,
            analysis: Arc::new(Mutex::new(None)),
            analysed: None,
            b_folder: default_folder(),
            b_name: String::new(),
            b_name_edited: false,
            b_skip_free: true,
            b_verify: true,
            b_rescue: false,
            b_shrink: true,
            r_image: None,
            r_meta: None,
            r_size: None,
            r_sel: None,
            r_expand: false,
            r_verify: true,
            confirm: None,
            d_sel: None,
            d_analysis: Arc::new(Mutex::new(None)),
            d_analysed: None,
            d_details: None,
            scan: Arc::new(Mutex::new(job::ScanMap::default())),
            scan_disk: None,
            fake: Arc::new(Mutex::new(Default::default())),
            fake_disk: None,
            fake_confirm: None,
            wtest: WTest::Fake,
            bench: Arc::new(Mutex::new(None)),
            bench_disk: None,
            lost: Arc::new(Mutex::new(None)),
            lost_disk: None,
            cap: Arc::new(Mutex::new(Default::default())),
            cap_disk: None,
            cap_confirm: None,
            fmt_confirm: None,
            rebuild_confirm: None,
            fatfix_confirm: None,
            fmt_label: String::new(),
            fmt_overwrite: false,
            fmt_kind: None,
            job: None,
            job_name: String::new(),
            last: None,
            log: vec![],
            settings,
            sys_fonts,
            font_err,
            settings_saved: None,
            job_tab: None,
            speed: Default::default(),
            demo: false,
        };
        app.refresh();
        match start.tab.as_deref() {
            Some("restore") => {
                app.tab = Tab::Restore;
                app.r_sel = app.disks.first().map(|d| d.path.clone());
            }
            Some("diagnostics") => app.tab = Tab::Diagnostics,
            Some("recovery") => app.tab = Tab::Recovery,
            Some("settings") => app.tab = Tab::Settings,
            _ => {}
        }
        #[cfg(feature = "dev-unelevated")]
        if let Some(d) = &start.demo {
            app.sample_data(d);
        }
        if let Some(f) = start.folder {
            app.b_folder = f;
        }
        if let Some(p) = start.image {
            app.pick_image(p);
        }
        app
    }

    fn refresh(&mut self) {
        if self.demo {
            return;
        }
        match disk::list_disks() {
            Ok(d) => {
                self.disks = d;
                self.disk_err = None;
            }
            Err(e) => self.disk_err = Some(format!("{e:#}")),
        }
        let keep = |sel: &mut Option<String>, disks: &[DiskInfo]| {
            if sel.as_ref().is_some_and(|p| !disks.iter().any(|d| &d.path == p)) {
                *sel = None;
            }
        };
        keep(&mut self.b_sel, &self.disks);
        keep(&mut self.r_sel, &self.disks);
        keep(&mut self.d_sel, &self.disks);
        if self.b_sel.is_none() {
            self.b_sel = self.disks.first().map(|d| d.path.clone());
        }
        if self.d_sel.is_none() {
            self.d_sel = self.disks.first().map(|d| d.path.clone());
        }
        self.analysed = None; // re-analyse current selection
        self.d_analysed = None;
    }

    fn disk(&self, path: &Option<String>) -> Option<DiskInfo> {
        path.as_ref().and_then(|p| self.disks.iter().find(|d| &d.path == p).cloned())
    }

    fn busy(&self) -> bool {
        self.job.as_ref().is_some_and(|j| j.result.lock().unwrap().is_none())
    }

    fn start_analysis(&mut self) {
        let Some(d) = self.disk(&self.b_sel) else { return };
        if self.analysed.as_deref() == Some(d.path.as_str()) {
            return;
        }
        self.analysed = Some(d.path.clone());
        self.analysis = spawn_analysis(d);
    }

    fn diagnostics_tab(&mut self, ui: &mut egui::Ui) {
        let busy = self.busy();
        visuals::section(ui, "💾", "Card");
        ui.add_enabled_ui(!busy, |ui| {
            Self::disk_combo(ui, "dsel", &self.disks, &mut self.d_sel);
        });
        let Some(d) = self.disk(&self.d_sel) else { return };
        if self.d_analysed.as_deref() != Some(d.path.as_str()) {
            self.d_analysed = Some(d.path.clone());
            self.d_details = Some(disk::card_details(&d));
            self.d_analysis = spawn_analysis(d.clone());
        }
        ui.add_space(4.0);
        let det = self.d_details.clone().unwrap_or_default();
        egui::Grid::new("dinfo").num_columns(2).spacing([18.0, 5.0]).striped(true).show(ui, |ui| {
            ui.label("Model");
            ui.add(egui::Label::new(&d.model).wrap());
            ui.end_row();
            ui.label("Device");
            ui.add(egui::Label::new(format!("{}  ({})", d.id, d.path)).wrap());
            ui.end_row();
            ui.label("Connection");
            ui.label(&d.bus);
            ui.end_row();
            ui.label("Reported size");
            ui.add(egui::Label::new(format!("{}  ({} bytes, {} sectors of {} bytes)", human(d.size), group_digits(d.size), group_digits(d.size / d.sector.max(1) as u64), d.sector)).wrap());
            ui.end_row();
            ui.label("Mounted as");
            ui.label(if d.mounts.is_empty() { "not mounted".to_string() } else { d.mounts.join("  ") });
            ui.end_row();
            ui.label("Write protection");
            match det.read_only {
                Some(false) => ui.colored_label(green(), "Writable"),
                Some(true) => ui.add(egui::Label::new(RichText::new("READ-ONLY. Either the lock switch on the card/adapter is set, or the card has worn out and locked itself \
                     to protect your data. If it isn't the switch: back the card up now, then replace it.").color(red())).wrap()),
                None => ui.label("unknown"),
            };
            ui.end_row();
            for (k, v) in &det.fields {
                ui.label(k);
                ui.label(v);
                ui.end_row();
            }
        });
        ui.add_space(6.0);
        visuals::section(ui, "📏", "Capacity");
        let (note, ok) = capacity_note(d.size);
        ui.colored_label(if ok { green() } else { amber() }, note);
        ui.label(
            RichText::new(
                "A fake card can report any size it likes. Only a write test proves the real capacity. The quick fake check \
                 writes a test pattern to ~256 small areas across the card, reads it back, then puts the original data back.",
            )
            .small()
            .weak(),
        );
        let protected = det.read_only == Some(true);
        let btn = ui.add_enabled(!busy && !protected, egui::Button::new("Quick fake check…"));
        if protected {
            btn.on_disabled_hover_text("The card is write-protected");
        } else if btn.clicked() {
            self.wtest = WTest::Fake;
            self.fake_confirm = Some(Confirm { understood: false });
        }
        if self.fake_disk.as_deref() == Some(d.path.as_str()) {
            draw_fake_map(ui, &self.fake.lock().unwrap());
        }
        ui.add_space(4.0);
        ui.label(
            RichText::new(format!(
                "The full capacity test writes every sector and reads it all back. It catches every kind of fake and \
                 measures real write and read speed, but it ERASES the card and takes a while (roughly {} for this card).",
                crate::capacity::estimate(d.size)
            ))
            .small()
            .weak(),
        );
        let btn = ui.add_enabled(!busy && !protected, egui::Button::new("Full capacity test (erases card)…"));
        if protected {
            btn.on_disabled_hover_text("The card is write-protected");
        } else if btn.clicked() {
            self.cap_confirm = Some(Confirm { understood: false });
        }
        if self.cap_disk.as_deref() == Some(d.path.as_str()) {
            draw_cap_map(ui, &self.cap.lock().unwrap());
        }
        ui.add_space(6.0);
        ui.separator();
        visuals::section(ui, "📊", "Partitions and filesystems");
        let an = self.d_analysis.lock().unwrap().clone();
        match an {
            None => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Reading card layout…");
                });
            }
            Some(Err(e)) => {
                ui.colored_label(red(), e);
            }
            Some(Ok(a)) => {
                show_layout(ui, &a);
                let beyond: Vec<String> = a
                    .table
                    .parts
                    .iter()
                    .filter(|p| p.end() > a.disk_size)
                    .map(|p| format!("#{}", p.num))
                    .collect();
                if !beyond.is_empty() {
                    ui.colored_label(
                        red(),
                        format!(
                            "Partition {} extends past the end of the card. Typical of a fake card, or of an image written to a smaller card.",
                            beyond.join(", ")
                        ),
                    );
                }
                if a.table.parts.is_empty() {
                    ui.colored_label(amber(), "No partition table found. The card may be blank, or its partition table may be damaged.");
                }
                ui.label(format!("A backup of this card will copy {} of {}", human(a.used_bytes()), human(a.disk_size)));
            }
        }
        ui.add_space(6.0);
        ui.separator();
        visuals::section(ui, "🔍", "Surface scan (read-only)");
        ui.label(RichText::new("Reads every sector to find unreadable or slow areas. Nothing is written to the card.").small().weak());
        if ui.add_enabled(!busy, egui::Button::new("Start surface scan")).clicked() {
            let map = Arc::new(Mutex::new(job::ScanMap::default()));
            self.scan = map.clone();
            self.scan_disk = Some(d.path.clone());
            self.job_name = "Surface scan".into();
            self.last = None;
            let dd = d.clone();
            self.job = Some(job::spawn(false, move |p| job::surface_scan(dd, p, &map)));
        }
        if self.scan_disk.as_deref() == Some(d.path.as_str()) {
            draw_scan_map(ui, &self.scan.lock().unwrap());
        }
        ui.add_space(6.0);
        ui.separator();
        visuals::section(ui, "⏱", "Speed benchmark");
        ui.label(
            RichText::new(
                "Measures sequential and random 4K read/write speed and rates the card against the SD speed classes \
                 (C10, U1/U3, V30…) and app classes (A1/A2). Uses a 256 MB area in the middle of the card, which is saved \
                 first and put back afterwards.",
            )
            .small()
            .weak(),
        );
        let btn = ui.add_enabled(!busy && !protected, egui::Button::new("Run benchmark…"));
        if protected {
            btn.on_disabled_hover_text("The card is write-protected");
        } else if btn.clicked() {
            self.wtest = WTest::Bench;
            self.fake_confirm = Some(Confirm { understood: false });
        }
        if self.bench_disk.as_deref() == Some(d.path.as_str()) {
            if let Some(r) = *self.bench.lock().unwrap() {
                show_bench(ui, &r);
            }
        }
    }

    fn recovery_tab(&mut self, ui: &mut egui::Ui) {
        let busy = self.busy();
        visuals::section(ui, "💾", "Card");
        ui.add_enabled_ui(!busy, |ui| {
            Self::disk_combo(ui, "rsel_rec", &self.disks, &mut self.d_sel);
        });
        let Some(d) = self.disk(&self.d_sel) else { return };
        if self.d_analysed.as_deref() != Some(d.path.as_str()) {
            self.d_analysed = Some(d.path.clone());
            self.d_details = Some(disk::card_details(&d));
            self.d_analysis = spawn_analysis(d.clone());
        }
        let protected = self.d_details.as_ref().is_some_and(|x| x.read_only == Some(true));
        ui.add_space(6.0);
        ui.separator();
        visuals::section(ui, "➕", "Rescue image (failing card)");
        ui.label(
            RichText::new(
                "For a card that gives read errors. The card is only read. Pass 1 copies everything that reads easily and skips bad areas; pass 2 goes back for them sector by sector. The result is a raw .img the full size of the card, plus a .map file (GNU ddrescue format). If it stops, run it again with the same file name to continue.",
            )
            .small()
            .weak(),
        );
        if ui.add_enabled(!busy, egui::Button::new("Rescue image…")).clicked() {
            let name = format!("{}_rescue_{}.img", crate::util::sanitize_name(&d.model), chrono::Local::now().format("%Y-%m-%d"));
            if let Some(out) = rfd::FileDialog::new().add_filter("Raw image", &["img"]).set_directory(&self.b_folder).set_file_name(&name).save_file() {
                self.job_name = "Rescue image".into();
                self.last = None;
                let dd = d.clone();
                self.job = Some(job::spawn(false, move |p| job::rescue_card(dd, out, p)));
            }
        }
        ui.add_space(6.0);
        ui.separator();
        visuals::section(ui, "🔧", "Check FAT / exFAT filesystem");
        ui.label(
            RichText::new(
                "Checks FAT12/16/32 and exFAT partitions: boot sector and its backup, both FAT copies (exFAT: the allocation bitmap), the directory tree (broken chains, loops, cross-linked files, wrong sizes), lost clusters and the free-space count. The check only reads. Repair fixes the safe metadata problems (boot sector, FAT copies, clean flag, free count), saves lost data as FOUND.000\\FILEnnnn.CHK files like chkdsk, and saves the original sectors to an undo file first.",
            )
            .small()
            .weak(),
        );
        ui.horizontal(|ui| {
            if ui.add_enabled(!busy, egui::Button::new("Check")).clicked() {
                let dd = d.clone();
                let dir = self.b_folder.clone();
                self.job_name = "FAT check".into();
                self.last = None;
                self.job = Some(job::spawn(false, move |p| job::fat_check(dd, false, dir, p)));
            }
            if ui.add_enabled(!busy && !protected, egui::Button::new("Check and repair…")).clicked() {
                self.fatfix_confirm = Some(Confirm { understood: false });
            }
        });
        ui.add_space(6.0);
        ui.separator();
        visuals::section(ui, "📷", "Recover photos and videos (read-only)");
        ui.label(
            RichText::new(
                "Finds JPEG, PNG, MP4 and MOV files by their content, even after the card was formatted or its filesystem is damaged. Works for files stored in one piece, which is normal for cameras and phones. The card is only read; files are saved to a folder you choose.",
            )
            .small()
            .weak(),
        );
        if ui.add_enabled(!busy, egui::Button::new("Recover photos and videos…")).clicked() {
            if let Some(dir) = rfd::FileDialog::new().set_directory(&self.b_folder).set_title("Folder for recovered files").pick_folder() {
                let out = dir.join(format!("recovered_{}", chrono::Local::now().format("%Y-%m-%d_%H%M%S")));
                self.job_name = "Recover photos and videos".into();
                self.last = None;
                let dd = d.clone();
                self.job = Some(job::spawn(false, move |p| job::carve_card(dd, out, p)));
            }
        }
        ui.add_space(6.0);
        ui.separator();
        visuals::section(ui, "🔎", "Find lost partitions (read-only)");
        ui.label(
            RichText::new(
                "Looks for FAT, exFAT, ext2/3/4 and swap filesystems that the partition table no longer lists, e.g. after an accidental repartition or a damaged table. Quick checks 1 MB-aligned starts; deep reads the whole card. Nothing is written.",
            )
            .small()
            .weak(),
        );
        ui.horizontal(|ui| {
            for (deep, label) in [(false, "Quick scan"), (true, "Deep scan")] {
                if ui.add_enabled(!busy, egui::Button::new(label)).clicked() {
                    let out = Arc::new(Mutex::new(None));
                    self.lost = out.clone();
                    self.lost_disk = Some(d.path.clone());
                    self.job_name = "Find lost partitions".into();
                    self.last = None;
                    let dd = d.clone();
                    self.job = Some(job::spawn(false, move |p| job::find_lost(dd, deep, p, &out)));
                }
            }
        });
        if self.lost_disk.as_deref() == Some(d.path.as_str()) {
            if let Some(found) = self.lost.lock().unwrap().as_ref() {
                if found.is_empty() {
                    ui.label("No filesystems found.");
                }
                egui::Grid::new("lost").num_columns(5).spacing([14.0, 4.0]).striped(true).show(ui, |ui| {
                    for h in ["Type", "Start sector", "Size", "Label", "In table"] {
                        ui.label(RichText::new(h).strong());
                    }
                    ui.end_row();
                    for x in found {
                        ui.label(x.fs.kind);
                        ui.label(RichText::new((x.fs.offset / 512).to_string()).monospace());
                        ui.label(human(x.fs.size));
                        ui.label(&x.fs.label);
                        if x.in_table {
                            ui.label("yes");
                        } else {
                            ui.label(RichText::new("missing").color(amber()).strong());
                        }
                        ui.end_row();
                    }
                });
                if found.iter().any(|x| !x.in_table) {
                    ui.add_space(4.0);
                    let btn = ui.add_enabled(!busy && !protected, egui::Button::new("Rebuild partition table…"));
                    if btn.clicked() {
                        self.rebuild_confirm = Some(Confirm { understood: false });
                    }
                }
            }
        }
        ui.add_space(6.0);
        ui.separator();
        visuals::section(ui, "🗑", "Format (SD specification)");
        {
            use crate::sdformat::FsKind;
            let spec = FsKind::for_size(d.size);
            ui.label(
                RichText::new(format!(
                    "Creates one {} partition laid out the way the SD Association's specification asks (aligned to the card's erase blocks), like the official SD Card Formatter. Quick format: old files become unreachable but are not overwritten.",
                    spec.name()
                ))
                .small()
                .weak(),
            );
            ui.add_enabled_ui(!busy, |ui| {
                ui.horizontal(|ui| {
                    ui.label("Filesystem");
                    let cur = self.fmt_kind.unwrap_or(spec);
                    for k in [FsKind::Fat32, FsKind::ExFat] {
                        let txt = if k == spec { format!("{} (recommended)", k.name()) } else { k.name().to_string() };
                        if ui.radio(cur == k, txt).clicked() {
                            self.fmt_kind = if k == spec { None } else { Some(k) };
                        }
                    }
                });
                ui.horizontal(|ui| {
                    ui.label("Label");
                    ui.add(egui::TextEdit::singleline(&mut self.fmt_label).char_limit(11).desired_width(140.0));
                });
                ui.checkbox(&mut self.fmt_overwrite, format!(
                    "Full erase first — overwrite every sector with zeros (old files can't be recovered; about {})",
                    crate::util::human_duration(d.size as f64 / 20e6) // ~20 MB/s sustained write
                ));
            });
            let btn = ui.add_enabled(!busy && !protected, egui::Button::new("Format card…"));
            if protected {
                btn.on_disabled_hover_text("The card is write-protected");
            } else if btn.clicked() {
                self.fmt_confirm = Some(Confirm { understood: false });
            }
        }
    }
    fn pick_image(&mut self, p: PathBuf) {
        self.r_meta = image::load_meta(&p);
        self.r_size = self.r_meta.as_ref().map(|m| m.image_size).or_else(|| {
            if image::is_xz(&p) {
                image::xz_uncompressed_size(&p)
            } else {
                (!image::is_gzip(&p)).then(|| std::fs::metadata(&p).map(|m| m.len()).ok()).flatten()
            }
        });
        self.r_image = Some(p);
    }

    // ------------------------------------------------------------- panels

    fn top(&mut self, ui: &mut egui::Ui) {
        ui.add_space(6.0);
        let busy = self.busy();
        // While a job runs only its own tab (and Settings) can be opened.
        if !busy {
            self.job_tab = None;
        } else if self.job_tab.is_none() && self.tab != Tab::Settings {
            self.job_tab = Some(self.tab);
        }
        const TABS: [(Tab, &str); 5] = [
            (Tab::Backup, "  Backup  "),
            (Tab::Restore, "  Restore  "),
            (Tab::Diagnostics, "  Diagnostics  "),
            (Tab::Recovery, "  Recovery  "),
            (Tab::Settings, "  ⚙ Settings  "),
        ];
        const REFRESH: &str = "⟳ Refresh cards";
        // Items: heading, the tabs, refresh. Measure them and start a new row when the
        // next one does not fit, so large text or a wide font never overlaps or clips.
        let st = ui.style().clone();
        let tab_font = egui::FontId::proportional(theme::sz(16.0));
        let measure = |s: &str, f: egui::FontId| ui.fonts(|fo| fo.layout_no_wrap(s.to_string(), f, egui::Color32::WHITE).size().x);
        let pad = 2.0 * st.spacing.button_padding.x + st.spacing.item_spacing.x;
        let mut widths = vec![measure("SD Card Utility", egui::TextStyle::Heading.resolve(&st)) + 20.0 + st.spacing.item_spacing.x];
        widths.extend(TABS.iter().map(|(_, n)| measure(n, tab_font.clone()) + pad));
        widths.push(measure(REFRESH, egui::TextStyle::Button.resolve(&st)) + pad + 12.0);
        let avail = ui.available_width();
        let mut rows: Vec<Vec<usize>> = vec![vec![]];
        let mut x = 0.0;
        for (i, w) in widths.iter().enumerate() {
            if x + w > avail && !rows.last().unwrap().is_empty() {
                rows.push(vec![]);
                x = 0.0;
            }
            rows.last_mut().unwrap().push(i);
            x += w;
        }
        for row in rows {
            ui.horizontal(|ui| {
                for i in row {
                    match i {
                        0 => {
                            ui.heading("SD Card Utility");
                            ui.add_space(20.0);
                        }
                        6 => {
                            ui.add_space(12.0);
                            if ui.add_enabled(!busy, egui::Button::new(REFRESH)).clicked() {
                                self.refresh();
                            }
                        }
                        _ => {
                            let (t, name) = TABS[i - 1];
                            let en = !busy || t == Tab::Settings || self.job_tab == Some(t);
                            let r = ui.add_enabled_ui(en, |ui| ui.selectable_value(&mut self.tab, t, RichText::new(name).size(theme::sz(16.0)))).inner;
                            if t == Tab::Settings {
                                r.on_hover_text("Theme, font and text size");
                            }
                        }
                    }
                }
            });
        }
        if !self.elevated {
            ui.colored_label(red(), "Administrator / root rights are required to access SD cards.");
            #[cfg(unix)]
            if ui.button("Restart with administrator rights").clicked() {
                relaunch_elevated();
            }
        }
        if let Some(e) = &self.disk_err {
            ui.colored_label(red(), e);
        }
        ui.add_space(4.0);
    }

    fn disk_combo(ui: &mut egui::Ui, id: &str, disks: &[DiskInfo], sel: &mut Option<String>) -> bool {
        let before = sel.clone();
        let text = sel
            .as_ref()
            .and_then(|p| disks.iter().find(|d| &d.path == p))
            .map(|d| d.label())
            .unwrap_or_else(|| if disks.is_empty() { "No SD card found — insert one and press Refresh".into() } else { "Select a card".into() });
        egui::ComboBox::from_id_salt(id).width(ui.available_width().min(640.0)).selected_text(text).show_ui(ui, |ui| {
            for d in disks {
                ui.selectable_value(sel, Some(d.path.clone()), d.label());
            }
        });
        *sel != before
    }

    fn backup_tab(&mut self, ui: &mut egui::Ui) {
        let busy = self.busy();
        visuals::section(ui, "💾", "Source card");
        ui.add_enabled_ui(!busy, |ui| {
            if Self::disk_combo(ui, "bsrc", &self.disks, &mut self.b_sel) {
                self.b_name_edited = false;
            }
        });
        self.start_analysis();
        let an = self.analysis.lock().unwrap().clone();
        ui.add_space(4.0);
        match &an {
            None if self.b_sel.is_some() => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Reading card layout…");
                });
            }
            None => {}
            Some(Err(e)) => {
                ui.colored_label(red(), e);
            }
            Some(Ok(a)) => {
                if !self.b_name_edited {
                    self.b_name = a.suggested_name.clone();
                }
                show_layout(ui, a);
                ui.add_space(4.0);
                let read = if self.b_skip_free { a.used_bytes() } else { a.image_end };
                ui.label(format!(
                    "Image size {}  ·  data to copy {}  ·  card {}",
                    human(a.image_end),
                    human(read),
                    human(a.disk_size)
                ));
            }
        }
        ui.separator();
        ui.add_enabled_ui(!busy, |ui| {
            ui.checkbox(&mut self.b_skip_free, "Skip free space — copy only used data (recommended)");
            ui.checkbox(&mut self.b_verify, "Verify image after backup");
            ui.checkbox(&mut self.b_rescue, "Rescue mode — for a failing card: read around errors, store unreadable sectors as zeros")
                .on_hover_text("Slower on damaged areas. The log and the .json sidecar list every unreadable range.");
            ui.checkbox(&mut self.b_shrink, "Shrink Linux partition to its minimum — the image also fits smaller cards")
                .on_hover_text("PiShrink-style: the last ext4 partition is shrunk in memory on its way into the image (the card itself is never written). Tick \"Expand\" when restoring to get the space back. Falls back to a normal backup if the filesystem cannot be shrunk.");
            ui.add_space(4.0);
            egui::Grid::new("bout").num_columns(2).spacing([10.0, 8.0]).show(ui, |ui| {
                ui.label("Save to folder");
                ui.horizontal(|ui| {
                    ui.label(RichText::new(self.b_folder.display().to_string()).monospace());
                    if ui.button("Browse…").clicked() {
                        if let Some(f) = rfd::FileDialog::new().set_directory(&self.b_folder).pick_folder() {
                            self.b_folder = f;
                        }
                    }
                });
                ui.end_row();
                ui.label("File name");
                ui.horizontal(|ui| {
                    if ui.add(egui::TextEdit::singleline(&mut self.b_name).desired_width(360.0)).changed() {
                        self.b_name_edited = true;
                    }
                    ui.label(".img.gz");
                    if self.b_name_edited && ui.small_button("use detected name").clicked() {
                        self.b_name_edited = false;
                    }
                });
                ui.end_row();
            });
        });
        let out = self.b_folder.join(format!("{}.img.gz", crate::util::sanitize_name(&self.b_name)));
        let ready = matches!(an, Some(Ok(_))) && !self.b_name.trim().is_empty() && !busy;
        ui.add_space(8.0);
        if out.exists() {
            ui.colored_label(amber(), format!("{} already exists and will be replaced.", out.display()));
        }
        if ui.add_enabled(ready, egui::Button::new(RichText::new("  Start backup  ").size(theme::sz(17.0)).color(theme::pal().accent_text)).fill(theme::pal().accent).min_size(egui::vec2(180.0, 36.0))).clicked() {
            let opts = job::BackupOpts { disk: self.disk(&self.b_sel).unwrap(), out, skip_free: self.b_skip_free, verify: self.b_verify, rescue: self.b_rescue, shrink: self.b_shrink };
            self.job_name = "Backup".into();
            self.last = None;
            self.job = Some(job::spawn(false, move |p| job::backup(opts, p)));
        }
    }

    fn restore_tab(&mut self, ui: &mut egui::Ui) {
        let busy = self.busy();
        visuals::section(ui, "📄", "Image file");
        ui.add_enabled_ui(!busy, |ui| {
            ui.horizontal(|ui| {
                let t = self.r_image.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| "No image selected".into());
                ui.label(RichText::new(t).monospace());
                if ui.button("Browse…").clicked() {
                    if let Some(p) = rfd::FileDialog::new()
                        .add_filter("Disk images", &["gz", "xz", "img"])
                        .set_directory(&self.b_folder)
                        .pick_file()
                    {
                        self.pick_image(p);
                    }
                }
            });
        });
        if let Some(m) = &self.r_meta {
            egui::Grid::new("rmeta").num_columns(2).spacing([14.0, 4.0]).show(ui, |ui| {
                ui.label("System");
                ui.label(m.os_name.clone().unwrap_or_else(|| "unknown".into()) + if m.raspberry_pi { " (Raspberry Pi)" } else { "" });
                ui.end_row();
                ui.label("Created");
                ui.label(m.created.get(..16).unwrap_or(&m.created).replace('T', " "));
                ui.end_row();
                ui.label("Source card");
                ui.label(format!("{} ({})", m.source_model, human(m.source_size)));
                ui.end_row();
                ui.label("Image size");
                ui.label(format!("{}  ·  data {}", human(m.image_size), human(m.used.iter().map(|(s, e)| e - s).sum())));
                ui.end_row();
            });
        } else if let Some(p) = &self.r_image {
            match self.r_size {
                Some(s) if image::is_xz(p) => ui.label(format!(
                    "xz-compressed image ({} file), {} when unpacked; it is unpacked while writing",
                    human(std::fs::metadata(p).map(|m| m.len()).unwrap_or(0)),
                    human(s)
                )),
                Some(s) => ui.label(format!("Raw image, {}", human(s))),
                None => ui.label(format!(
                    "Compressed image without info file ({}); its full size is measured before writing.",
                    human(std::fs::metadata(p).map(|m| m.len()).unwrap_or(0))
                )),
            };
        }
        ui.separator();
        visuals::section(ui, "💾", "Target card");
        ui.add_enabled_ui(!busy, |ui| {
            Self::disk_combo(ui, "rdst", &self.disks, &mut self.r_sel);
        });
        let target = self.disk(&self.r_sel);
        let mut fits = true;
        if let (Some(t), Some(s)) = (&target, self.r_size) {
            fits = s <= t.size;
            visuals::fit_bar(ui, s, t.size);
        }
        ui.add_enabled_ui(!busy, |ui| {
            ui.checkbox(&mut self.r_expand, "Expand last partition to fill the card (ext4, e.g. Raspberry Pi OS)")
                .on_hover_text("After writing, grows the last partition and its ext4 filesystem to use the whole card, then checks it. Raspberry Pi OS can also do this itself on first boot.");
            ui.checkbox(&mut self.r_verify, "Verify card after writing");
            if self.r_meta.as_ref().is_some_and(|m| m.shrunk) && !self.r_expand {
                ui.colored_label(amber(), "This image was shrunk: tick Expand to use the whole card.");
            }
        });
        ui.add_space(8.0);
        let ready = self.r_image.is_some() && target.is_some() && fits && !busy;
        if ui
            .add_enabled(ready, egui::Button::new(RichText::new("  Restore to card…  ").size(theme::sz(17.0)).color(theme::pal().accent_text)).fill(theme::pal().accent).min_size(egui::vec2(200.0, 36.0)))
            .clicked()
        {
            self.confirm = Some(Confirm { understood: false });
        }
    }

    fn confirm_window(&mut self, ctx: &egui::Context) {
        let Some(c) = &mut self.confirm else { return };
        let Some(t) = self.r_sel.as_ref().and_then(|p| self.disks.iter().find(|d| &d.path == p)).cloned() else {
            self.confirm = None;
            return;
        };
        let mut go = false;
        let mut close = false;
        egui::Window::new("Erase card?")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .show(ctx, |ui| {
                ui.label(RichText::new("Everything on this card will be permanently erased:").strong());
                ui.label(RichText::new(t.label()).monospace().color(amber()));
                ui.add_space(6.0);
                ui.checkbox(&mut c.understood, "I understand — erase it and restore the image");
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.add_enabled(c.understood, egui::Button::new(RichText::new("Erase and restore").color(theme::pal().danger_text)).fill(theme::pal().danger)).clicked() {
                        go = true;
                    }
                    if ui.button("Cancel").clicked() {
                        close = true;
                    }
                });
            });
        if go {
            let opts = job::RestoreOpts { image: self.r_image.clone().unwrap(), disk: t, expand: self.r_expand, verify: self.r_verify };
            self.job_name = "Restore".into();
            self.last = None;
            self.job = Some(job::spawn(false, move |p| job::restore(opts, p)));
        }
        if go || close {
            self.confirm = None;
        }
    }

    fn fake_confirm_window(&mut self, ctx: &egui::Context) {
        if self.fake_confirm.is_none() {
            return;
        }
        let Some(t) = self.disk(&self.d_sel) else {
            self.fake_confirm = None;
            return;
        };
        let Some(c) = &mut self.fake_confirm else { return };
        let mut go = false;
        let mut close = false;
        let (what, button) = match self.wtest {
            WTest::Fake => ("about 64 MB of test data is written", "Start fake check"),
            WTest::Bench => ("a 256 MB test area is saved, overwritten during the benchmark", "Start benchmark"),
        };
        egui::Window::new("Write-test this card?")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .show(ctx, |ui| {
                ui.label(RichText::new(t.label()).monospace().color(amber()));
                ui.add_space(4.0);
                ui.label(format!("The card's volumes are dismounted, {what}, and the original data is put back afterwards."));
                ui.label(
                    RichText::new(
                        "On a genuine card nothing is lost. On a fake card, files may already be damaged, and pulling the \
                         card or losing power during the test can corrupt it. Back it up first if it holds anything you need.",
                    )
                    .color(amber()),
                );
                ui.add_space(6.0);
                ui.checkbox(&mut c.understood, "I have a backup, or nothing on this card matters");
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.add_enabled(c.understood, egui::Button::new(button)).clicked() {
                        go = true;
                    }
                    if ui.button("Cancel").clicked() {
                        close = true;
                    }
                });
            });
        if go {
            self.last = None;
            match self.wtest {
                WTest::Fake => {
                    let map = Arc::new(Mutex::new(crate::fakecheck::FakeMap::default()));
                    self.fake = map.clone();
                    self.fake_disk = Some(t.path.clone());
                    self.job_name = "Fake check".into();
                    self.job = Some(job::spawn(false, move |p| crate::fakecheck::fake_check(t, p, &map)));
                }
                WTest::Bench => {
                    let out = Arc::new(Mutex::new(None));
                    self.bench = out.clone();
                    self.bench_disk = Some(t.path.clone());
                    self.job_name = "Benchmark".into();
                    self.job = Some(job::spawn(false, move |p| crate::bench::benchmark(t, p, &out)));
                }
            }
        }
        if go || close {
            self.fake_confirm = None;
        }
    }

    fn fmt_confirm_window(&mut self, ctx: &egui::Context) {
        if self.fmt_confirm.is_none() {
            return;
        }
        let Some(t) = self.disk(&self.d_sel) else {
            self.fmt_confirm = None;
            return;
        };
        let kind = self.fmt_kind.unwrap_or(crate::sdformat::FsKind::for_size(t.size));
        let overwrite = self.fmt_overwrite;
        let Some(c) = &mut self.fmt_confirm else { return };
        let mut go = false;
        let mut close = false;
        egui::Window::new("Format card?")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .show(ctx, |ui| {
                ui.label(RichText::new("Everything on this card will be erased:").strong());
                ui.label(RichText::new(t.label()).monospace().color(amber()));
                ui.add_space(4.0);
                ui.label(format!("A new partition table and an empty {} filesystem are written.", kind.name()));
                if overwrite {
                    ui.label("Every sector is overwritten with zeros first.");
                }
                ui.add_space(6.0);
                ui.checkbox(&mut c.understood, "I understand — erase and format this card");
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(c.understood, egui::Button::new(RichText::new("Erase and format").color(theme::pal().danger_text)).fill(theme::pal().danger))
                        .clicked()
                    {
                        go = true;
                    }
                    if ui.button("Cancel").clicked() {
                        close = true;
                    }
                });
            });
        if go {
            let label = self.fmt_label.clone();
            self.job_name = "Format".into();
            self.last = None;
            self.job = Some(job::spawn(false, move |p| job::format_card(t, kind, label, overwrite, p)));
        }
        if go || close {
            self.fmt_confirm = None;
        }
    }

    fn rebuild_confirm_window(&mut self, ctx: &egui::Context) {
        if self.rebuild_confirm.is_none() {
            return;
        }
        let Some(t) = self.disk(&self.d_sel) else {
            self.rebuild_confirm = None;
            return;
        };
        let found: Vec<crate::findpart::Found> = self.lost.lock().unwrap().iter().flatten().map(|x| x.fs.clone()).collect();
        let preview = crate::findpart::build_mbr(&found, t.size, &[0u8; 512]);
        let Some(c) = &mut self.rebuild_confirm else { return };
        let mut go = false;
        let mut close = false;
        egui::Window::new("Rebuild partition table?")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .show(ctx, |ui| {
                ui.label(RichText::new(t.label()).monospace().color(amber()));
                ui.add_space(4.0);
                match &preview {
                    Ok(m) => {
                        ui.label("Sector 0 will be replaced by a new MBR listing:");
                        for i in 0..4 {
                            let e = &m[446 + i * 16..462 + i * 16];
                            if e[4] != 0 {
                                let s0 = u32::from_le_bytes(e[8..12].try_into().unwrap());
                                let n = u32::from_le_bytes(e[12..16].try_into().unwrap());
                                ui.label(RichText::new(format!("  #{}  type 0x{:02X}  start sector {s0}  {}", i + 1, e[4], human(n as u64 * 512))).monospace());
                            }
                        }
                        ui.label(
                            RichText::new(format!(
                                "Filesystem data is not touched. The current sector 0 is saved to {} first, so this can be undone.",
                                self.b_folder.display()
                            ))
                            .small(),
                        );
                    }
                    Err(e) => {
                        ui.label(RichText::new(format!("No table can be built: {e}")).color(amber()));
                    }
                }
                ui.add_space(6.0);
                ui.checkbox(&mut c.understood, "I understand — replace this card's partition table");
                ui.horizontal(|ui| {
                    if ui.add_enabled(c.understood && preview.is_ok(), egui::Button::new("Rebuild table")).clicked() {
                        go = true;
                    }
                    if ui.button("Cancel").clicked() {
                        close = true;
                    }
                });
            });
        if go {
            let dir = self.b_folder.clone();
            self.job_name = "Rebuild partition table".into();
            self.last = None;
            self.lost_disk = None;
            self.job = Some(job::spawn(false, move |p| job::rebuild_table(t, found, dir, p)));
        }
        if go || close {
            self.rebuild_confirm = None;
        }
    }

    fn fatfix_confirm_window(&mut self, ctx: &egui::Context) {
        if self.fatfix_confirm.is_none() {
            return;
        }
        let Some(t) = self.disk(&self.d_sel) else {
            self.fatfix_confirm = None;
            return;
        };
        let Some(c) = &mut self.fatfix_confirm else { return };
        let (mut go, mut close) = (false, false);
        egui::Window::new("Repair FAT / exFAT filesystem?")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .show(ctx, |ui| {
                ui.label(RichText::new(t.label()).monospace().color(amber()));
                ui.add_space(4.0);
                ui.label("Only filesystem metadata is changed: the boot sector or its backup, the second FAT copy, the clean flag, the free-space count, and a FOUND.000 folder for lost data. File data is not touched.");
                ui.label(RichText::new(format!("The original sectors are saved to {} first.", self.b_folder.display())).small());
                ui.label(
                    RichText::new("Lost data is saved as FOUND.000\\FILEnnnn.CHK files; nothing is deleted. Cross-linked files are only reported. Copy off anything important first.").color(amber()),
                );
                ui.add_space(6.0);
                ui.checkbox(&mut c.understood, "Repair this card's filesystem");
                ui.horizontal(|ui| {
                    if ui.add_enabled(c.understood, egui::Button::new("Repair")).clicked() {
                        go = true;
                    }
                    if ui.button("Cancel").clicked() {
                        close = true;
                    }
                });
            });
        if go {
            let dir = self.b_folder.clone();
            self.job_name = "FAT repair".into();
            self.last = None;
            self.job = Some(job::spawn(false, move |p| job::fat_check(t, true, dir, p)));
        }
        if go || close {
            self.fatfix_confirm = None;
        }
    }

    fn cap_confirm_window(&mut self, ctx: &egui::Context) {
        if self.cap_confirm.is_none() {
            return;
        }
        let Some(t) = self.disk(&self.d_sel) else {
            self.cap_confirm = None;
            return;
        };
        let Some(c) = &mut self.cap_confirm else { return };
        let mut go = false;
        let mut close = false;
        egui::Window::new("Erase card and test its full capacity?")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .show(ctx, |ui| {
                ui.label(RichText::new("Everything on this card will be permanently erased:").strong());
                ui.label(RichText::new(t.label()).monospace().color(amber()));
                ui.add_space(4.0);
                ui.label(format!(
                    "Every sector is written with a test pattern, then read back and checked. Estimated time: {}. \
                     The card is left blank and must be formatted afterwards.",
                    crate::capacity::estimate(t.size)
                ));
                ui.add_space(6.0);
                ui.checkbox(&mut c.understood, "I understand — erase this card and test it");
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(c.understood, egui::Button::new(RichText::new("Erase and test").color(theme::pal().danger_text)).fill(theme::pal().danger))
                        .clicked()
                    {
                        go = true;
                    }
                    if ui.button("Cancel").clicked() {
                        close = true;
                    }
                });
            });
        if go {
            let map = Arc::new(Mutex::new(crate::capacity::CapMap::default()));
            self.cap = map.clone();
            self.cap_disk = Some(t.path.clone());
            self.job_name = "Capacity test".into();
            self.last = None;
            self.job = Some(job::spawn(false, move |p| crate::capacity::capacity_test(t, p, &map)));
        }
        if go || close {
            self.cap_confirm = None;
        }
    }

    /// The picture of the running job, above its tab.
    fn job_scene(&self, ui: &mut egui::Ui) {
        let Some(j) = &self.job else { return };
        let phase = j.phase.lock().unwrap().clone();
        let done = j.done.load(Relaxed);
        let secs = j.phase_start.lock().unwrap().elapsed().as_secs_f64();
        let run = visuals::Running {
            job: &self.job_name,
            phase: &phase,
            done,
            total: j.total.load(Relaxed),
            speed: done as f64 / secs.max(0.1),
            time: (ui.input(|i| i.time) % 3600.0) as f32,
            motion: self.settings.motion,
        };
        visuals::scene(ui, &run, &self.speed);
        ui.add_space(8.0);
    }

    fn status(&mut self, ui: &mut egui::Ui) {
        ui.add_space(4.0);
        if let Some(j) = self.job.clone() {
            self.log = j.log.lock().unwrap().clone();
            if let Some(r) = j.result.lock().unwrap().clone() {
                self.last = Some(r);
                self.job = None;
                self.speed.clear();
                self.refresh();
            } else {
                let ph = j.phase.lock().unwrap().clone();
                let done = j.done.load(Relaxed);
                let tot = j.total.load(Relaxed);
                let el = j.phase_start.lock().unwrap().elapsed().as_secs_f64();
                let speed = done as f64 / el.max(0.1);
                self.speed.note(ui.input(|i| i.time), done);
                let f = if tot > 0 { (done as f32 / tot as f32).min(1.0) } else { 0.0 };
                // The numbers stand above the bar: inside it, large letters were cut off.
                ui.horizontal_wrapped(|ui| {
                    ui.spinner();
                    ui.label(RichText::new(visuals::title(&self.job_name, &ph)).strong());
                    // The picture on the job's own tab already shows them.
                    if tot > 0 && self.job_tab != Some(self.tab) {
                        let eta = if speed > 0.0 { (tot - done.min(tot)) as f64 / speed } else { f64::NAN };
                        ui.label(format!("{:.1}%  ·  {} / {}  ·  {}/s  ·  {} left", f * 100.0, human(done), human(tot), human(speed as u64), human_duration(eta)));
                    }
                });
                ui.horizontal(|ui| {
                    let w = (ui.available_width() - theme::sz(90.0)).max(60.0);
                    ui.add(egui::ProgressBar::new(f).animate(tot == 0).desired_width(w));
                    if ui.button("Cancel").clicked() {
                        j.cancel.store(true, Relaxed);
                    }
                });
            }
        }
        match &self.last {
            Some(Ok(m)) => {
                ui.colored_label(green(), format!("✔ {m}"));
            }
            Some(Err(e)) => {
                ui.colored_label(red(), format!("✖ {e}"));
            }
            None => {}
        }
        egui::CollapsingHeader::new("Log").default_open(false).show(ui, |ui| {
            egui::ScrollArea::vertical().max_height(160.0).stick_to_bottom(true).auto_shrink([false, true]).show(ui, |ui| {
                for l in &self.log {
                    ui.label(RichText::new(l).monospace().size(theme::sz(12.0)));
                }
            });
        });
        ui.add_space(4.0);
    }
}

#[derive(Clone, Copy, PartialEq)]
enum WTest {
    Fake,
    Bench,
}

fn show_bench(ui: &mut egui::Ui, r: &crate::bench::BenchResult) {
    use crate::bench::{app_class, speed_class};
    let mbps = |b: f64| if b > 0.0 { format!("{:.1} MB/s", b / 1e6) } else { "…".into() };
    let iops = |x: f64| if x > 0.0 { format!("{x:.0} IOPS  ({:.2} MB/s)", x * 4096.0 / 1e6) } else { "…".into() };
    let seq = r.seq_read.max(r.seq_write).max(1.0);
    let rnd = r.rand_read.max(r.rand_write).max(1.0);
    egui::Grid::new("bench").num_columns(3).spacing([18.0, 4.0]).striped(true).show(ui, |ui| {
        ui.label("Sequential read");
        ui.label(mbps(r.seq_read));
        visuals::small_bar(ui, (r.seq_read / seq) as f32, green());
        ui.end_row();
        ui.label("Sequential write");
        ui.label(mbps(r.seq_write));
        visuals::small_bar(ui, (r.seq_write / seq) as f32, green());
        ui.end_row();
        ui.label("Random 4K read");
        ui.label(iops(r.rand_read));
        visuals::small_bar(ui, (r.rand_read / rnd) as f32, theme::pal().link);
        ui.end_row();
        ui.label("Random 4K write");
        ui.label(iops(r.rand_write));
        visuals::small_bar(ui, (r.rand_write / rnd) as f32, theme::pal().link);
        ui.end_row();
        if r.rand_write > 0.0 {
            ui.label("Meets");
            ui.label(RichText::new(format!("{}  ·  {}", speed_class(r.seq_write), app_class(r))).strong());
            ui.end_row();
        }
    });
}

/// One cell per fake-check test area, left = start of card, right = end.
fn draw_fake_map(ui: &mut egui::Ui, m: &crate::fakecheck::FakeMap) {
    use crate::fakecheck::AreaState::*;
    if m.areas.is_empty() {
        return;
    }
    let w = ui.available_width().min(640.0);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(w, 18.0), egui::Sense::hover());
    let cw = w / m.areas.len() as f32;
    let painter = ui.painter();
    for (i, &(_, s)) in m.areas.iter().enumerate() {
        let col = match s {
            Pending => theme::pal().map_empty,
            Good => green(),
            Aliased => amber(),
            Lost | Error => red(),
        };
        let x = rect.left() + i as f32 * cw;
        painter.rect_filled(egui::Rect::from_min_max(egui::pos2(x, rect.top()), egui::pos2(x + cw.max(1.0), rect.bottom())), 0.0, col);
    }
    ui.horizontal(|ui| {
        ui.label(RichText::new(format!("0  …  {}", human(m.size))).small().weak());
        ui.colored_label(green(), RichText::new("■ kept data").small());
        ui.colored_label(amber(), RichText::new("■ wrapped onto lower area").small());
        ui.colored_label(red(), RichText::new("■ data lost / error").small());
    });
}

/// 40 x 10 grid; each cell is 1/400 of the card.
fn draw_cap_map(ui: &mut egui::Ui, m: &crate::capacity::CapMap) {
    if m.cells.is_empty() {
        return;
    }
    let cols = 40;
    let rows = m.cells.len().div_ceil(cols);
    let w = ui.available_width().min(640.0);
    let cw = w / cols as f32;
    let ch = 12.0;
    let (resp, painter) = ui.allocate_painter(egui::vec2(w, ch * rows as f32), egui::Sense::hover());
    let o = resp.rect.min;
    for (i, c) in m.cells.iter().enumerate() {
        let (r, col) = (i / cols, i % cols);
        let rect = egui::Rect::from_min_size(o + egui::vec2(col as f32 * cw, r as f32 * ch), egui::vec2(cw - 1.5, ch - 1.5));
        let color = if c.lost + c.errors > 0 {
            red()
        } else if c.overwritten > 0 {
            amber()
        } else if c.checked >= c.bytes && c.bytes > 0 {
            green()
        } else if c.written >= c.bytes {
            theme::pal().map_done
        } else {
            theme::pal().map_empty
        };
        painter.rect_filled(rect, 1.5, color);
    }
    ui.horizontal_wrapped(|ui| {
        ui.colored_label(green(), "■ verified");
        ui.colored_label(amber(), "■ overwritten by a wrapped write");
        ui.colored_label(red(), "■ data lost / unreadable");
        ui.colored_label(theme::pal().map_done, "■ written");
        ui.colored_label(theme::pal().map_empty, "■ not yet");
    });
}

/// 40 x 10 grid; each cell is 1/400 of the card. Colour = read speed relative to the median.
fn draw_scan_map(ui: &mut egui::Ui, m: &job::ScanMap) {
    if m.cells.is_empty() {
        return;
    }
    let mut speeds: Vec<f64> = m.cells.iter().filter(|c| c.secs > 0.0).map(|c| c.bytes as f64 / c.secs).collect();
    speeds.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let median = speeds.get(speeds.len() / 2).copied().unwrap_or(1.0);
    let cols = 40;
    let rows = m.cells.len().div_ceil(cols);
    let w = ui.available_width().min(640.0);
    let cw = w / cols as f32;
    let ch = 12.0;
    let (resp, painter) = ui.allocate_painter(egui::vec2(w, ch * rows as f32), egui::Sense::hover());
    let o = resp.rect.min;
    for (i, c) in m.cells.iter().enumerate() {
        let (r, col) = (i / cols, i % cols);
        let rect = egui::Rect::from_min_size(o + egui::vec2(col as f32 * cw, r as f32 * ch), egui::vec2(cw - 1.5, ch - 1.5));
        let color = if c.bad_sectors > 0 {
            red()
        } else if c.secs == 0.0 {
            theme::pal().map_empty
        } else if (c.bytes as f64 / c.secs) < median * 0.4 {
            amber()
        } else {
            green()
        };
        painter.rect_filled(rect, 1.5, color);
    }
    ui.horizontal(|ui| {
        ui.colored_label(green(), "■ OK");
        ui.colored_label(amber(), "■ slow (<40% of typical speed)");
        ui.colored_label(red(), "■ unreadable sectors");
        ui.colored_label(theme::pal().map_empty, "■ not scanned yet");
    });
    if m.bad_total > 0 {
        let list: Vec<String> = m.bad.iter().take(10).map(|b| format!("sector {}", b / 512)).collect();
        ui.colored_label(red(), format!("{} unreadable sectors, e.g. {}", m.bad_total, list.join(", ")));
    }
}

fn group_digits(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn show_layout(ui: &mut egui::Ui, a: &Analysis) {
    if let Some(n) = &a.os_name {
        ui.label(RichText::new(format!("Detected: {n}{}", if a.is_rpi { "  (Raspberry Pi)" } else { "" })).color(green()));
    } else if a.is_rpi {
        ui.label(RichText::new("Detected: Raspberry Pi card").color(green()));
    }
    if a.disk_size > 0 {
        visuals::panel(ui, |ui| visuals::layout_bar(ui, a));
        ui.add_space(4.0);
    }
    egui::Grid::new("parts").striped(true).num_columns(6).spacing([16.0, 3.0]).show(ui, |ui| {
        for h in ["#", "Type", "Size", "Filesystem", "Label", "Used"] {
            ui.label(RichText::new(h).strong());
        }
        ui.end_row();
        for (p, f) in a.table.parts.iter().zip(&a.fs) {
            ui.label(p.num.to_string());
            ui.label(&p.type_name);
            ui.label(human(p.size));
            ui.label(&f.kind);
            ui.label(&f.label);
            ui.label(f.used.as_ref().map(|r| human(r.total())).unwrap_or_else(|| if p.container { "".into() } else { "copied in full".into() }));
            ui.end_row();
        }
    });
    for n in &a.notes {
        ui.colored_label(amber(), n);
    }
}

// ------------------------------------------------------------------ settings

fn font_label(sel: &theme::FontSel, sys: &[theme::SysFont]) -> String {
    use theme::FontSel::*;
    match sel {
        Builtin => "Built-in (default)".into(),
        BuiltinMono => "Built-in monospace (Hack)".into(),
        System(n) => match sys.iter().find(|f| &f.name == n) {
            Some(f) if f.mono => format!("{n} (monospace)"),
            _ => n.clone(),
        },
        File(p) => format!("File: {}", p.file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_default()),
    }
}

const CARD_W: f32 = 185.0;

/// A clickable sample of a theme, drawn in that theme's own colours.
fn theme_card(ui: &mut egui::Ui, t: &theme::Palette, selected: bool) -> egui::Response {
    let cur = theme::pal();
    let stroke = if selected { egui::Stroke::new(3.0_f32, cur.border_strong) } else { egui::Stroke::new(1.0_f32, cur.border) };
    egui::Frame::none()
        .fill(t.bg)
        .stroke(stroke)
        .rounding(6.0)
        .inner_margin(egui::Margin::same(10.0))
        .show(ui, |ui| {
            ui.set_width(theme::sz(CARD_W));
            ui.vertical(|ui| {
                let name = if selected { format!("✔ {}", t.name) } else { t.name.to_string() };
                ui.label(RichText::new(name).color(t.text).strong());
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Aa").color(t.text).size(theme::sz(20.0)));
                    for col in [t.ok, t.warn, t.err, t.accent] {
                        let (r, _) = ui.allocate_exact_size(egui::vec2(theme::sz(14.0), theme::sz(14.0)), egui::Sense::hover());
                        ui.painter().rect_filled(r, 2.0, col);
                    }
                });
            });
        })
        .response
        .interact(egui::Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(t.note)
}

impl App {
    /// Apply changed settings at once and save them.
    fn settings_changed(&mut self, ctx: &egui::Context, font: bool) {
        theme::apply_style(ctx, &self.settings);
        if font {
            self.font_err = theme::apply_font(ctx, &self.settings.font, &self.sys_fonts).err();
        }
        self.settings_saved = Some(self.settings.save());
    }

    fn settings_tab(&mut self, ui: &mut egui::Ui) {
        use theme::FontSel;
        let ctx = ui.ctx().clone();
        let h2 = |s: &str| RichText::new(s).strong().size(theme::sz(17.0));
        ui.heading("Settings");
        ui.label("Changes apply at once and are saved automatically.");
        ui.add_space(8.0);

        // ---- theme
        ui.label(h2("Colour theme"));
        ui.label(RichText::new("All themes use strong contrast; the two high-contrast ones go further, for low vision.").weak());
        let mut new_theme = None;
        // As many cards per row as fit (frames do not wrap by themselves).
        let gap = ui.spacing().item_spacing.x;
        let card = theme::sz(CARD_W) + 26.0;
        let per = (((ui.available_width() + gap) / (card + gap)).floor() as usize).max(1);
        for (title, dark) in [("Dark", true), ("Light", false)] {
            ui.label(RichText::new(title).strong());
            let list: Vec<_> = theme::THEMES.iter().filter(|t| t.dark == dark).collect();
            for row in list.chunks(per) {
                ui.horizontal(|ui| {
                    for t in row {
                        if theme_card(ui, t, self.settings.theme == t.id).clicked() {
                            new_theme = Some(t.id);
                        }
                    }
                });
            }
        }
        if let Some(id) = new_theme {
            self.settings.theme = id.into();
            self.settings_changed(&ctx, false);
        }
        let p = theme::pal();
        ui.label(format!("{}  Text contrast {:.1}:1 (7:1 or more is the highest standard, WCAG AAA).", p.note, theme::contrast(p.text, p.bg)));
        if ui.checkbox(&mut self.settings.motion, "Moving pictures while a job runs").changed() {
            self.settings_changed(&ctx, false);
        }
        ui.add_space(12.0);

        // ---- text
        ui.label(h2("Text"));
        let mut pick: Option<FontSel> = None;
        egui::Grid::new("text_settings").num_columns(2).spacing([14.0, 10.0]).show(ui, |ui| {
            ui.label("Font");
            ui.horizontal_wrapped(|ui| {
                egui::ComboBox::from_id_salt("font")
                    .width(theme::sz(330.0))
                    .selected_text(font_label(&self.settings.font, &self.sys_fonts))
                    .show_ui(ui, |ui| {
                        let cur = self.settings.font.clone();
                        if ui.selectable_label(cur == FontSel::Builtin, "Built-in (default)").clicked() {
                            pick = Some(FontSel::Builtin);
                        }
                        if ui
                            .selectable_label(cur == FontSel::BuiltinMono, "Built-in monospace (Hack) — every letter the same width")
                            .clicked()
                        {
                            pick = Some(FontSel::BuiltinMono);
                        }
                        for f in &self.sys_fonts {
                            let mut l = f.name.to_string();
                            if f.mono {
                                l.push_str(" (monospace)");
                            }
                            if !f.note.is_empty() {
                                l.push_str(" — ");
                                l.push_str(f.note);
                            }
                            if ui.selectable_label(cur == FontSel::System(f.name.into()), l).clicked() {
                                pick = Some(FontSel::System(f.name.into()));
                            }
                        }
                    });
                if ui.button("Font file…").on_hover_text("Use any .ttf or .otf font file, e.g. OpenDyslexic").clicked() {
                    if let Some(p) = rfd::FileDialog::new().add_filter("Fonts", &["ttf", "otf", "ttc"]).pick_file() {
                        pick = Some(FontSel::File(p));
                    }
                }
            });
            ui.end_row();

            ui.label("Text size");
            ui.horizontal(|ui| {
                let mut size = self.settings.size;
                let mut apply = false;
                if ui.button(RichText::new(" A− ").strong()).on_hover_text("Smaller text").clicked() {
                    size -= 1.0;
                    apply = true;
                }
                let r = ui.add(egui::Slider::new(&mut size, theme::MIN_SIZE..=theme::MAX_SIZE).step_by(0.5).suffix(" pt"));
                if ui.button(RichText::new(" A+ ").strong()).on_hover_text("Larger text").clicked() {
                    size += 1.0;
                    apply = true;
                }
                if ui.button("Default").clicked() {
                    size = theme::DEFAULT_SIZE;
                    apply = true;
                }
                // While dragging only the number changes; the layout follows on release,
                // so the slider does not jump away from the pointer.
                apply |= r.drag_stopped() || (r.changed() && !r.dragged());
                self.settings.size = size.clamp(theme::MIN_SIZE, theme::MAX_SIZE);
                if apply {
                    self.settings_changed(&ctx, false);
                }
            });
            ui.end_row();
        });
        if let Some(f) = pick {
            self.settings.font = f;
            self.settings_changed(&ctx, true);
        }
        if let Some(e) = &self.font_err {
            ui.colored_label(red(), format!("Font problem: {e}. The built-in font is used instead."));
        }
        if !self.sys_fonts.iter().any(|f| f.note.starts_with("designed")) {
            ui.label(
                RichText::new(
                    "Tip: OpenDyslexic (for dyslexia) and Atkinson Hyperlegible (for low vision) are free fonts. \
                     Install one and it appears in this list, or choose its file with \"Font file…\".",
                )
                .weak(),
            );
        }
        ui.add_space(8.0);

        // ---- preview
        egui::Frame::group(ui.style()).inner_margin(egui::Margin::same(12.0)).show(ui, |ui| {
            ui.set_width(ui.available_width().min(760.0));
            ui.label(RichText::new("Preview").strong());
            ui.label("The quick brown fox jumps over the lazy dog. 0123456789");
            ui.label("Easily confused: b d p q   I l 1 |   O 0   rn m   5 S   8 B");
            ui.label(RichText::new("Monospace: Disk 3   63.86 GB   start sector 8192").monospace());
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(green(), "■ OK");
                ui.colored_label(amber(), "■ Warning");
                ui.colored_label(red(), "■ Error");
                ui.label(RichText::new("dimmed hint text").weak());
            });
            ui.horizontal(|ui| {
                let _ = ui.button("Button");
                let mut on = true;
                ui.checkbox(&mut on, "Checkbox");
                let _ = ui.add(egui::Button::new(RichText::new("Erase").color(theme::pal().danger_text)).fill(theme::pal().danger));
            });
        });
        ui.add_space(10.0);

        ui.horizontal_wrapped(|ui| {
            if ui.button("Reset all settings").clicked() {
                self.settings = theme::Settings::default();
                self.settings_changed(&ctx, true);
            }
            match &self.settings_saved {
                Some(Ok(p)) => {
                    ui.label(RichText::new(format!("Saved to {}", p.display())).weak());
                }
                Some(Err(e)) => {
                    ui.colored_label(red(), format!("Could not save settings: {e}"));
                }
                None => {
                    ui.label(RichText::new(format!("Settings file: {}", theme::settings_path().display())).weak());
                }
            }
        });
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        egui::TopBottomPanel::top("top").show(ctx, |ui| self.top(ui));
        egui::TopBottomPanel::bottom("status").show(ctx, |ui| self.status(ui));
        egui::CentralPanel::default().show(ctx, |ui| {
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                if self.job_tab == Some(self.tab) {
                    self.job_scene(ui);
                }
                match self.tab {
                    Tab::Backup => self.backup_tab(ui),
                    Tab::Restore => self.restore_tab(ui),
                    Tab::Diagnostics => self.diagnostics_tab(ui),
                    Tab::Recovery => self.recovery_tab(ui),
                    Tab::Settings => self.settings_tab(ui),
                }
            });
        });
        self.confirm_window(ctx);
        self.fake_confirm_window(ctx);
        self.cap_confirm_window(ctx);
        self.fmt_confirm_window(ctx);
        self.rebuild_confirm_window(ctx);
        self.fatfix_confirm_window(ctx);
        let analysing = (self.analysis.lock().unwrap().is_none() && self.analysed.is_some())
            || (self.d_analysis.lock().unwrap().is_none() && self.d_analysed.is_some());
        if self.job.is_some() || analysing {
            let moving = self.job.is_some() && self.settings.motion && self.job_tab == Some(self.tab);
            ctx.request_repaint_after(Duration::from_millis(if moving { 40 } else { 150 }));
        }
    }
}

/// Made-up card and job for screenshots and tests of the screens. Nothing real is read or written.
#[cfg(feature = "dev-unelevated")]
impl App {
    fn sample_data(&mut self, what: &str) {
        use crate::partition::{Part, Scheme, Table};
        let part = |num, start, size, name: &str| Part {
            num, start, size, type_name: name.into(), mbr_type: 0x83, gpt_type: String::new(), name: String::new(), container: false,
        };
        let parts = vec![part(1, 4 << 20, 536_870_912, "FAT32"), part(2, 541_065_216, 31_000_000_000, "Linux")];
        let used = [(4u64 << 20, 86_720_000u64), (541_065_216, 5_400_000_000)].map(|(s, n)| crate::util::Ranges(vec![(s, s + n)]));
        let fs = ["FAT32|bootfs", "ext4|rootfs"].iter().zip(&used).map(|(k, u)| {
            let (kind, label) = k.split_once('|').unwrap();
            crate::fs::FsInfo { kind: kind.into(), label: label.into(), used: Some(u.clone()), ..Default::default() }
        });
        let a = Analysis {
            disk_size: 63_864_569_856,
            fs: fs.collect(),
            image_end: 31_541_065_216,
            used: crate::util::Ranges(used.iter().flat_map(|r| r.0.clone()).collect()),
            os_name: Some("RaspberryPiOS_trixie".into()),
            is_rpi: true,
            suggested_name: "RaspberryPiOS_trixie_sample".into(),
            notes: vec![],
            table: Table { scheme: Scheme::Mbr, parts, end: 31_541_065_216 },
        };
        let d = DiskInfo { path: "sample".into(), id: "Sample".into(), model: "Sample card".into(), size: a.disk_size, sector: 512, bus: "USB".into(), mounts: vec!["E:".into()] };
        self.demo = true;
        self.elevated = true;
        self.disk_err = None;
        let sel = Some(d.path.clone());
        self.disks = vec![d];
        (self.b_sel, self.r_sel, self.d_sel) = (sel.clone(), sel.clone(), sel.clone());
        (self.analysed, self.d_analysed, self.bench_disk) = (sel.clone(), sel.clone(), sel);
        self.analysis = Arc::new(Mutex::new(Some(Ok(a.clone()))));
        self.d_analysis = Arc::new(Mutex::new(Some(Ok(a))));
        self.r_image = Some("RaspberryPiOS_trixie_sample.img.gz".into());
        self.r_size = Some(if what == "toolarge" { 128_000_000_000 } else { 31_541_065_216 });
        self.bench = Arc::new(Mutex::new(Some(crate::bench::BenchResult { seq_read: 92.4e6, seq_write: 38.1e6, rand_read: 2410.0, rand_write: 612.0 })));
        let (name, phase) = match what {
            "backup" => ("Backup", "Reading card"),
            "verify" => ("Backup", "Verifying image file"),
            "restore" => ("Restore", "Writing card"),
            "scan" => ("Surface scan", "Surface scan (read-only)"),
            _ => return,
        };
        let p = Arc::new(Progress::new(false));
        p.phase(phase, 5_486_720_000);
        p.done.store(2_500_000_000, Relaxed);
        *p.phase_start.lock().unwrap() -= Duration::from_secs(34);
        self.speed.past = (0..120).map(|i| 72e6 + 9e6 * (i as f32 * 0.35).sin() - if (60..72).contains(&i) { 30e6 } else { 0.0 }).collect();
        self.job_name = name.into();
        let q = p.clone();
        std::thread::spawn(move || {
            while q.done.load(Relaxed) < 5_400_000_000 {
                std::thread::sleep(Duration::from_millis(50));
                q.done.fetch_add(3_600_000, Relaxed);
            }
        });
        self.job = Some(p);
    }
}

#[cfg(unix)]
fn relaunch_elevated() {
    let Ok(exe) = std::env::current_exe() else { return };
    // An AppImage is mounted for its own user only; root must start the file itself.
    #[cfg(target_os = "linux")]
    let exe = std::env::var_os("APPIMAGE").map(PathBuf::from).unwrap_or(exe);
    #[cfg(target_os = "linux")]
    let r = {
        let mut c = std::process::Command::new("pkexec");
        c.arg("env");
        for k in ["DISPLAY", "XAUTHORITY", "WAYLAND_DISPLAY", "XDG_RUNTIME_DIR"] {
            if let Ok(v) = std::env::var(k) {
                c.arg(format!("{k}={v}"));
            }
        }
        c.arg(&exe).spawn()
    };
    #[cfg(target_os = "macos")]
    let r = std::process::Command::new("osascript")
        .arg("-e")
        .arg(format!("do shell script \"'{}' > /dev/null 2>&1 &\" with administrator privileges", exe.display()))
        .spawn();
    if r.is_ok() {
        std::process::exit(0);
    }
}

pub fn run(start: Start) -> eframe::Result<()> {
    let opts = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("SD Card Utility")
            .with_inner_size([920.0, 680.0])
            .with_min_inner_size([640.0, 480.0])
            .with_icon(egui::IconData { rgba: include_bytes!("../res/icon128.rgba").to_vec(), width: 128, height: 128 }),
        ..Default::default()
    };
    eframe::run_native("SD Card Utility", opts, Box::new(move |cc| Ok(Box::new(App::new(cc, start)))))
}
