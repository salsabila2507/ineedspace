// Embed the app icon into the Windows exe (regression) so Explorer,
// taskbar and shortcuts show the red/blue mark, not a blank page.
// Non-Windows builds do nothing.
fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    println!("cargo:rerun-if-changed=assets/icon.rc");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let windres = std::env::var("WINDRES")
            .unwrap_or_else(|_| "x86_64-w64-mingw32-windres".into());
        let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap())
            .join("icon.res");
        let status = std::process::Command::new(&windres)
            .args(["assets/icon.rc", "-O", "coff", "-o"])
            .arg(&out)
            .status();
        match status {
            Ok(s) if s.success() => {
                println!("cargo:rustc-link-arg-bins={}", out.display());
            }
            other => {
                // Icon is cosmetic; never fail the build for it,
                // but say so plainly in build output.
                println!("cargo:warning=icon resource not embedded: {other:?}");
            }
        }
    }
}
