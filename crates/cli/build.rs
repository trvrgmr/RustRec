fn main() {
    #[cfg(windows)]
    {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("../../assets/rustrec.ico");
        res.set("ProductName", "RustRec");
        res.set("FileDescription", "RustRec CLI & Replay Daemon");
        res.set("OriginalFilename", "rustrec.exe");
        res.set("LegalCopyright", "Copyright (c) 2026 trvrgmr");
        let _ = res.compile();
    }
}
