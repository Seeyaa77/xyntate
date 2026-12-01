// Embeds the app icon and the version block into the exe. It shells out to windres on
// the GNU toolchain and to rc.exe on MSVC, so no runtime dependency is added.
fn main() {
    println!("cargo:rerun-if-changed=../assets/xyntate.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let v = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".into());
    let v4 = format!("{v}.0");
    let mut res = winresource::WindowsResource::new();
    res.set_icon("../assets/xyntate.ico");
    res.set("ProductName", "xyntate");
    res.set("FileDescription", "xyntate - failover proxy in front of 9router");
    res.set("OriginalFilename", "xyntate.exe");
    res.set("InternalName", "xyntate");
    res.set("CompanyName", "xyntate");
    res.set("LegalCopyright", "MIT");
    res.set("FileVersion", &v4);
    res.set("ProductVersion", &v4);
    res.compile().expect("windows resource");
}
