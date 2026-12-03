//! Puts `assets/vexdesk.ico` into vexdesk.exe as its icon, the one Explorer,
//! shortcuts and a pinned taskbar button show. The running window sets its
//! own icon too (see `src/icon.rs`).

fn main() {
    println!("cargo:rerun-if-changed=assets/vexdesk.ico");
    // cfg(windows) because winresource is a build dependency on Windows
    // hosts only; the target check skips it for a non-Windows target there.
    #[cfg(windows)]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/vexdesk.ico");
        // The name Task Manager and the exe's Properties show, spelled as
        // the app is rather than as the crate is.
        res.set("FileDescription", "VexDesk");
        res.set("ProductName", "VexDesk");
        res.compile().expect("cannot embed the icon in vexdesk.exe");
    }
}
