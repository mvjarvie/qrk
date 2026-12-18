fn main() {
    #[cfg(windows)]
    {
        let mut r = winresource::WindowsResource::new();
        r.set_icon("assets/qrk.ico");
        r.set("ProductName", "Qrk");
        r.set("FileDescription", "Qrk");
        if let Err(e) = r.compile() { println!("cargo:warning=icon not embedded: {e}"); }
    }
}
