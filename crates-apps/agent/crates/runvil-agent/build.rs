//! Embeds the Runvil application icon into the Windows `runvil.exe` binary.

fn main() {
    use std::env;
    use std::fs;
    use std::path::PathBuf;
    use std::process::Command;

    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=../../../../icons/runvil.ico");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows")
        || env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc")
    {
        return;
    }

    let manifest_dir = PathBuf::from(
        env::var_os("CARGO_MANIFEST_DIR").unwrap_or_else(|| panic!("CARGO_MANIFEST_DIR unset")),
    );
    let icon_path = manifest_dir
        .join("..")
        .join("..")
        .join("..")
        .join("..")
        .join("icons")
        .join("runvil.ico");
    assert!(
        icon_path.is_file(),
        "missing Windows icon asset at {}",
        icon_path.display()
    );

    let out_dir = PathBuf::from(env::var_os("OUT_DIR").unwrap_or_else(|| panic!("OUT_DIR unset")));
    let rc_path = out_dir.join("runvil.rc");
    let res_path = out_dir.join("runvil.res");
    let escaped_icon = icon_path.to_string_lossy().replace('\\', "\\\\");
    if let Err(err) = fs::write(&rc_path, format!("1 ICON \"{escaped_icon}\"\n")) {
        panic!("failed to write {}: {err}", rc_path.display());
    }

    let arch = match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("aarch64") => "arm64",
        Ok("x86") => "x86",
        _ => "x64",
    };
    let Some(rc_exe) = find_rc_exe(arch) else {
        #[cfg(windows)]
        panic!("could not locate Windows SDK rc.exe for architecture `{arch}`");
        #[cfg(not(windows))]
        {
            println!(
                "cargo:warning=could not locate rc.exe for `{arch}`; skipping Windows icon embedding"
            );
            return;
        }
    };

    let status = Command::new(&rc_exe)
        .args(["/nologo", "/fo"])
        .arg(&res_path)
        .arg(&rc_path)
        .status()
        .unwrap_or_else(|err| panic!("failed to run {}: {err}", rc_exe.display()));
    assert!(
        status.success(),
        "{} failed with {status}",
        rc_exe.display()
    );

    println!("cargo:rustc-link-arg-bin=runvil={}", res_path.display());
}

fn find_rc_exe(arch: &str) -> Option<std::path::PathBuf> {
    use std::env;
    use std::fs;
    use std::path::PathBuf;

    if let Some(path_var) = env::var_os("PATH") {
        for dir in env::split_paths(&path_var) {
            let candidate = dir.join("rc.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    let pf = PathBuf::from(env::var_os("ProgramFiles(x86)")?);
    let kits_bin = pf.join("Windows Kits").join("10").join("bin");
    let mut versions: Vec<PathBuf> = fs::read_dir(&kits_bin)
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    versions.sort();
    for dir in versions.into_iter().rev() {
        let candidate = dir.join(arch).join("rc.exe");
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}
