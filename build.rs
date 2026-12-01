fn main() {
    let config = slint_build::CompilerConfiguration::new().with_style("fluent-dark".into());
    slint_build::compile_with_config("ui/app.slint", config).expect("compile Snail X interface");

    let target = std::env::var("TARGET").expect("Cargo target");
    if target.ends_with("-windows-msvc") {
        embed_windows_icon(&target);
    }
}

fn embed_windows_icon(target: &str) {
    use std::path::PathBuf;
    use std::process::Command;

    println!("cargo:rerun-if-changed=assets/logo.ico");
    println!("cargo:rerun-if-changed=assets/snailx.rc");
    let output = PathBuf::from(std::env::var_os("OUT_DIR").expect("Cargo output directory"))
        .join("snailx.res");
    let mut compiler = find_msvc_tools::find(target, "rc.exe")
        .or_else(|| {
            let sdk = find_msvc_tools::find_windows_sdk(target)?;
            let compiler = sdk
                .path()
                .map(|directory| directory.join("rc.exe"))
                .find(|path| path.is_file())?;
            Some(Command::new(compiler))
        })
        .expect("Windows SDK resource compiler (rc.exe)");
    let status = compiler
        .arg("/nologo")
        .arg("/fo")
        .arg(&output)
        .arg("assets/snailx.rc")
        .status()
        .expect("run Windows resource compiler");
    assert!(status.success(), "compile Windows icon");
    println!("cargo:rustc-link-arg-bin=snailx={}", output.display());
}
