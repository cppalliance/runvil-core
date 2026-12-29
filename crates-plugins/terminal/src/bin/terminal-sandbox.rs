//! Starts one command under the native OS policy, outside the Host process.

use std::path::Path;

#[cfg(windows)]
#[path = "../windows.rs"]
mod platform;

#[cfg(target_os = "linux")]
#[path = "../linux.rs"]
mod platform;
#[cfg(target_os = "macos")]
#[path = "../macos.rs"]
mod platform;

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
mod platform {
    use std::path::Path;

    pub(super) fn run(_: &Path, _: &[String], _: &Path, _: &Path, _: bool) -> Result<i32, String> {
        Err("This platform does not have a terminal sandbox yet.".into())
    }
}

fn main() {
    let request: Vec<_> = std::env::args().skip(1).collect();
    let [status, root, scratch, access, shell, args @ ..] = &request[..] else {
        eprintln!("Expected a Runvil terminal launch request");
        std::process::exit(125);
    };
    let result = platform::run(
        Path::new(shell),
        args,
        Path::new(root),
        Path::new(scratch),
        access == "write",
    );
    match result {
        Ok(code) => std::process::exit(code),
        Err(message) => {
            // Keep launcher errors separate from arbitrary output and exit codes.
            let _ = std::fs::write(status, message);
            std::process::exit(125);
        }
    }
}
