//! Icons of the program: 1 for its file, 2 for the one near the clock (see panel.rs)

fn main() {
    println!("cargo:rerun-if-changed=ui");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut resource = winresource::WindowsResource::new();
        resource.set_icon_with_id("ui/companion.ico", "1").set_icon_with_id("ui/tray.ico", "2");
        resource.set("ProductName", "Blackglass Companion").set("FileDescription", "Blackglass Companion");
        resource.compile().expect("icons");
    }
}
