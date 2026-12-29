#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod analyze;
mod bench;
mod cli;
mod device;
mod disk;
mod capacity;
mod carve;
mod fakecheck;
mod exfatcheck;
mod fatcheck;
mod findpart;
mod fs;
mod gui;
mod image;
mod job;
mod overlay;
mod partition;
mod rescue;
mod rescuemap;
mod sdformat;
mod theme;
mod util;
mod visuals;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(|s| s == "--cli").unwrap_or(false) {
        #[cfg(windows)]
        unsafe {
            // Release builds are GUI-subsystem; reattach to the calling console if there is one.
            windows_sys::Win32::System::Console::AttachConsole(u32::MAX);
        }
        std::process::exit(cli::run(args[1..].to_vec()));
    }
    if args.first().is_some_and(|s| s == "--version") {
        println!("SD Card Utility {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    if let Err(e) = gui::run(gui::Start::from_args(&args)) {
        eprintln!("GUI error: {e}");
    }
}
