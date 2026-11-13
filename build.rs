fn main() {
    println!("cargo:rerun-if-changed=res/app.manifest");
    println!("cargo:rerun-if-changed=res/app.rc");
    println!("cargo:rerun-if-changed=res/app.ico");
    // Embeds app.manifest (requireAdministrator) so Windows shows the UAC prompt.
    // `--features dev-unelevated` skips it for offline tests on image files.
    if std::env::var("CARGO_CFG_WINDOWS").is_ok() && std::env::var("CARGO_FEATURE_DEV_UNELEVATED").is_err() {
        #[cfg(windows)]
        embed_resource::compile("res/app.rc", embed_resource::NONE);
    }
}
