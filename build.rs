// Puts the OpenDive icon into opendive.exe (Explorer, taskbar and tray use it).
fn main() {
    println!("cargo:rerun-if-changed=assets/opendive.rc");
    println!("cargo:rerun-if-changed=assets/icon.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        embed_resource::compile("assets/opendive.rc", embed_resource::NONE)
            .manifest_optional()
            .unwrap();
    }
}
