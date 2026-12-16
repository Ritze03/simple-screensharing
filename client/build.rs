// Stamps the git commit into the binary (`SSS_GIT_COMMIT`, empty without git) for the header
// of the in-app log dump (`src/logbuf.rs`). No rerun directive: cargo then reruns this
// whenever a file of the package changes, which is when a new commit matters.
fn main() {
    let commit = std::process::Command::new("git")
        .args(["rev-parse", "--short=9", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_owned())
        .unwrap_or_default();
    println!("cargo:rustc-env=SSS_GIT_COMMIT={commit}");

    windows_icon();
}

/// Puts `assets/icon.ico` (exported from the repo's `icon.svg`) into the Windows exe, so Explorer, shortcuts and the taskbar show it.
/// Uses the `windres` that comes with the MinGW compiler; without it the build still works, only without the icon.
// ponytail: gnu target only (the installer's and the Linux cross build's); the MSVC build.ps1 exe has no icon, add rc.exe if that build is ever shipped.
fn windows_icon() {
    let var = |n: &str| std::env::var(n).unwrap_or_default();
    if var("CARGO_CFG_TARGET_OS") != "windows" || var("CARGO_CFG_TARGET_ENV") != "gnu" {
        return;
    }
    println!("cargo:rerun-if-changed=assets/icon.ico");
    let out = std::path::PathBuf::from(var("OUT_DIR"));
    let windres = if var("HOST").contains("windows") { "windres" } else { "x86_64-w64-mingw32-windres" };
    let built = std::fs::copy("assets/icon.ico", out.join("icon.ico"))
        .and_then(|_| std::fs::write(out.join("icon.rc"), "1 ICON \"icon.ico\"\n"))
        .and_then(|_| std::process::Command::new(windres).args(["icon.rc", "-O", "coff", "-o", "icon.o"]).current_dir(&out).status());
    match built {
        Ok(s) if s.success() => println!("cargo:rustc-link-arg-bins={}", out.join("icon.o").display()),
        other => println!("cargo:warning=the exe gets no icon ({windres}: {other:?})"),
    }
}
