use std::{env, fs, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=app.rc");
    println!("cargo:rerun-if-changed=assets/kou-movement.ico");
    println!("cargo:rerun-if-env-changed=RC");
    println!("cargo:rerun-if-env-changed=WindowsSdkVerBinPath");
    let sdk_compiler = || {
        let root = PathBuf::from(env::var_os("ProgramFiles(x86)")?).join("Windows Kits/10/bin");
        fs::read_dir(root)
            .ok()?
            .filter_map(Result::ok)
            .map(|entry| entry.path().join("x64/rc.exe"))
            .filter(|path| path.is_file())
            .max()
    };
    let compiler = env::var_os("RC")
        .map(PathBuf::from)
        .or_else(|| {
            env::var_os("WindowsSdkVerBinPath")
                .map(|root| PathBuf::from(root).join("x64/rc.exe"))
                .filter(|path| path.is_file())
        })
        .or_else(sdk_compiler)
        .unwrap_or_else(|| PathBuf::from("rc.exe"));
    let resource = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("kou-movement.res");
    let status = Command::new(compiler)
        .arg("/nologo")
        .arg("/fo")
        .arg(&resource)
        .arg("app.rc")
        .status()
        .expect("Windows SDK resource compiler is required");
    assert!(
        status.success(),
        "Compiling the Windows icon resource failed"
    );
    println!(
        "cargo:rustc-link-arg-bin=kou-movement={}",
        resource.display()
    );
    println!("cargo:rustc-link-arg-bin=kou-cli={}", resource.display());
}
