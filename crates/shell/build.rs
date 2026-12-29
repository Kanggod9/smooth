//! Gives the program its icon, its manifest and what Explorer says about it.
fn main() {
    println!("cargo:rerun-if-changed=res");
    let mut r = winresource::WindowsResource::new();
    r.set_icon("res/smooth.ico")
        .set_manifest_file("res/smooth.manifest")
        .set("ProductName", "Smooth")
        .set("FileDescription", "Smooth")
        .set("CompanyName", "Smooth contributors")
        .set("OriginalFilename", "smooth.exe")
        .set("InternalName", "smooth")
        .set("LegalCopyright", "Smooth contributors, GPL-3.0");
    if let Err(e) = r.compile() {
        // The program works without it, for those who build without the resource compiler.
        println!("cargo:warning=no icon: {e}");
    } else {
        use_own_manifest();
    }
}

/// Some native MinGW GCC builds add a second manifest with the same resource
/// ID as ours. Keep Smooth's per-monitor DPI settings and all other link rules.
fn use_own_manifest() {
    use std::{env, fs, path::PathBuf, process::Command};
    let target = env::var("TARGET").unwrap();
    if !target.ends_with("-windows-gnu") || env::var("HOST").unwrap() != target {
        return;
    }
    let gcc = env::var_os("RUSTC_LINKER").unwrap_or_else(|| "gcc".into());
    let Ok(dump) = Command::new(gcc).arg("-dumpspecs").output() else { return };
    if !dump.status.success() {
        return;
    }
    const DEFAULT: &str = "%{!shared:%:if-exists(default-manifest.o%s)}";
    let specs = String::from_utf8_lossy(&dump.stdout);
    let mut lines = specs.lines();
    let Some(line) = lines.find(|s| *s == "*endfile:").and_then(|_| lines.next()).filter(|s| s.contains(DEFAULT)) else { return };
    let path = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("smooth.specs");
    fs::write(&path, format!("*endfile:\n{}\n\n", line.replace(DEFAULT, ""))).unwrap();
    // The shell's integration tests link the same resources as the program.
    println!("cargo:rustc-link-arg=-specs={}", path.display());
}
