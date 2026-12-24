fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        let version = env!("CARGO_PKG_VERSION");
        res.set_icon("assets/icon.ico");
        res.set("ProductName", "AirClip");
        res.set("FileDescription", "AirClip");
        res.set("OriginalFilename", "AirClip.exe");
        res.set("InternalName", "AirClip");
        res.set("CompanyName", "AirClip");
        res.set("LegalCopyright", "Copyright AirClip contributors");
        res.set("ProductVersion", version);
        res.set("FileVersion", version);
        if let Err(e) = res.compile() {
            panic!("failed to embed Windows icon resource: {e}");
        }
    }
}
