// Puts the app icon and a manifest (run as the current user, never elevated) into the Windows exe, with the `windres` that
// comes with the MinGW compiler (same way as `client/build.rs`). Without windres the build still works, only without them.
fn main() {
    let var = |n: &str| std::env::var(n).unwrap_or_default();
    println!("cargo:rerun-if-changed=../client/assets/icon.ico");
    println!("cargo:rerun-if-changed=setup.manifest");
    println!("cargo:rerun-if-changed=../win-install.ps1"); // embedded as the fallback copy
    if var("CARGO_CFG_TARGET_OS") != "windows" || var("CARGO_CFG_TARGET_ENV") != "gnu" {
        return;
    }
    let out = std::path::PathBuf::from(var("OUT_DIR"));
    let windres = if var("HOST").contains("windows") { "windres" } else { "x86_64-w64-mingw32-windres" };
    let built = std::fs::copy("../client/assets/icon.ico", out.join("icon.ico"))
        .and_then(|_| std::fs::copy("setup.manifest", out.join("setup.manifest")))
        .and_then(|_| std::fs::write(out.join("setup.rc"), "1 ICON \"icon.ico\"\n1 24 \"setup.manifest\"\n"))
        .and_then(|_| std::process::Command::new(windres).args(["setup.rc", "-O", "coff", "-o", "setup.o"]).current_dir(&out).status());
    match built {
        Ok(s) if s.success() => println!("cargo:rustc-link-arg-bins={}", out.join("setup.o").display()),
        other => println!("cargo:warning=the exe gets no icon ({windres}: {other:?})"),
    }
}
