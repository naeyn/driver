fn main() {
    // The app icon (resources/driver.ico) for the exe, the window and the taskbar.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        println!("cargo:rerun-if-changed=resources/driver.rc");
        println!("cargo:rerun-if-changed=resources/driver.ico");
        embed_resource::compile("resources/driver.rc", embed_resource::NONE).manifest_optional().unwrap();
    }
}
