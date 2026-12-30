fn main() {
    slint_build::compile("ui/app.slint").expect("interface Slint");
    #[cfg(windows)]
    {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/icon.ico");
        res.set("ProductName", "SpotiRust");
        res.set("FileDescription", "SpotiRust");
        res.compile().expect("ícone do executável");
    }
}
