fn main() {
    let style = slint_build::CompilerConfiguration::new().with_style("fluent-dark".into());
    slint_build::compile_with_config("ui/app.slint", style).expect("interface Slint");
    #[cfg(windows)]
    {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/icon.ico");
        res.set("ProductName", "SpotiRust");
        res.set("FileDescription", "SpotiRust");
        res.compile().expect("ícone do executável");
    }
}
