fn main() {
    let style = slint_build::CompilerConfiguration::new().with_style("fluent-dark".into());
    slint_build::compile_with_config("ui/app.slint", style).expect("interface Slint");
    println!("cargo:rerun-if-changed=assets/icon.ico");
    // Pelo alvo, e não pela máquina: o executável do Windows também é gerado no Linux.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        if !cfg!(windows) {
            res.set_windres_path("x86_64-w64-mingw32-windres");
            res.set_ar_path("x86_64-w64-mingw32-ar");
        }
        res.set_icon("assets/icon.ico");
        res.set("ProductName", "SpotiRust");
        res.set("FileDescription", "SpotiRust");
        res.set("InternalName", "SpotiRust");
        res.set("OriginalFilename", "SpotiRust.exe");
        if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
            // DLLs do sistema só do System32, já na abertura; pilha protegida pelo processador.
            println!("cargo:rustc-link-arg-bins=/DEPENDENTLOADFLAG:0x800");
            println!("cargo:rustc-link-arg-bins=/CETCOMPAT");
        }
        res.compile().expect("ícone do executável");
    }
}
