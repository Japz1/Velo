/// Menanamkan ikon dan metadata aplikasi ke resource biner Windows saat kompilasi.
fn main() {
    println!("cargo:rerun-if-changed=../../assets/icon.ico");
    if std::env::var_os("CARGO_CFG_WINDOWS").is_some() {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("../../assets/icon.ico");
        res.set("ProductName", "Velo");
        res.set("CompanyName", "VDayoh");
        res.set("LegalCopyright", "Copyright (c) 2026 VDayoh");
        res.set("FileDescription", "Velo");
        res.compile().expect("embed Windows icon resource");
    }
}
