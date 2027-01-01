//! Application-owned settings for the linked RAG Plugin.
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

/// Only the application authorizes startup downloads. Per-Host policy
/// governs subsequent requests. Neither enters a prompt or journal.
#[derive(Clone, Eq, PartialEq, Ord, PartialOrd)]
pub(super) struct Settings {
    directory: Option<PathBuf>,
    runtime: Option<PathBuf>,
    downloads: bool,
}

impl Settings {
    pub(super) fn for_process(downloads: bool) -> Self {
        let library = if cfg!(windows) {
            "onnxruntime.dll"
        } else if cfg!(target_os = "macos") {
            "libonnxruntime.dylib"
        } else {
            "libonnxruntime.so"
        };
        let directory = std::env::var_os("RUNVIL_EMBEDDINGS_DIR")
            .map(PathBuf::from)
            .or_else(|| std::env::home_dir().map(|home| home.join(".runvil/embeddings")));
        let env_runtime = std::env::var_os("RUNVIL_ONNX_RUNTIME");
        let exe = std::env::current_exe().ok();
        let appimage = std::env::var_os("APPIMAGE");
        let runtime = resolve_runtime_with(
            env_runtime.as_deref(),
            exe.as_deref(),
            appimage.as_deref(),
            library,
        );
        Self {
            directory,
            runtime,
            downloads,
        }
    }

    pub(super) fn value(&self, offline: bool, hub: Option<&Value>, prefetch: bool) -> Value {
        let policy = if self.downloads && !offline {
            "on_demand"
        } else {
            "cache_only"
        };
        let mut rag = json!({"download_policy": policy});
        if let Some(dir) = &self.directory {
            rag["embeddings_dir"] = json!(dir);
            if prefetch && !offline && self.downloads && dir.is_absolute() {
                rag["prefetch_dir"] = json!(dir);
            }
        }
        if let Some(path) = &self.runtime {
            rag["runtime_path"] = json!(path);
        }
        if !offline && let Some(hub) = hub {
            rag["hub"] = hub.clone();
        }
        rag
    }

    pub(super) fn provide(
        &self,
        resources: &mut runvil_harness::harness::HostResources,
        offline: bool,
        hub: Option<&Value>,
        prefetch: bool,
    ) -> Result<(), runvil_types::Error> {
        let value = self.value(offline, hub, prefetch);
        resources.provide("runvil/rag", move || Some(value.clone()))
    }
}

fn resolve_runtime_with(
    env_runtime: Option<&OsStr>,
    current_exe: Option<&Path>,
    appimage: Option<&OsStr>,
    library: &str,
) -> Option<PathBuf> {
    if let Some(raw) = env_runtime.filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(raw));
    }

    let relative = Path::new("runvil-runtime").join(library);
    if let Some(exe) = current_exe {
        if let Some(parent) = exe.parent() {
            let sibling = parent.join(&relative);
            if sibling.is_file() {
                return Some(sibling);
            }
        }
        if let Some(bin_dir) = macos_app_sibling_bin_dir(exe) {
            let candidate = bin_dir.join(&relative);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    if let Some(parent) = appimage_dir(appimage) {
        for candidate in [parent.join(&relative), parent.join("bin").join(&relative)] {
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    current_exe.map(|exe| exe.with_file_name("runvil-runtime").join(library))
}

fn macos_app_sibling_bin_dir(current_exe: &Path) -> Option<PathBuf> {
    let macos_dir = current_exe.parent()?;
    if macos_dir.file_name() != Some(OsStr::new("MacOS")) {
        return None;
    }
    let contents_dir = macos_dir.parent()?;
    if contents_dir.file_name() != Some(OsStr::new("Contents")) {
        return None;
    }
    let app_bundle = contents_dir.parent()?;
    let ext = app_bundle.extension()?.to_str()?;
    if !ext.eq_ignore_ascii_case("app") {
        return None;
    }
    Some(app_bundle.parent()?.join("bin"))
}

fn appimage_dir(appimage: Option<&OsStr>) -> Option<PathBuf> {
    let raw = appimage.filter(|val| !val.is_empty())?;
    let path = Path::new(raw);
    if !path.is_file() {
        return None;
    }
    path.parent().map(Path::to_path_buf)
}

#[test]
fn resolve_runtime_checks_env_sibling_macos_app_and_appimage() {
    let dir = tempfile::tempdir().expect("tempdir");
    let lib = "libonnxruntime.so";
    let install_root = dir.path().join("Runvil");
    let macos_dir = install_root
        .join("Runvil Workshop.app")
        .join("Contents")
        .join("MacOS");
    let sibling_runtime_dir = install_root.join("bin").join("runvil-runtime");
    let appimage_dir = dir.path().join("appimage");
    let appimage_runtime_dir = appimage_dir.join("runvil-runtime");
    std::fs::create_dir_all(&macos_dir).expect("macos dir");
    std::fs::create_dir_all(&sibling_runtime_dir).expect("sibling runtime dir");
    std::fs::create_dir_all(&appimage_runtime_dir).expect("appimage runtime dir");

    let explicit = dir.path().join("custom-onnx.so");
    let app_exe = macos_dir.join("rv-workshop");
    let bundle_runtime = sibling_runtime_dir.join(lib);
    let appimage_file = appimage_dir.join("rv-workshop.AppImage");
    let appimage_runtime = appimage_runtime_dir.join(lib);

    for file in [
        &explicit,
        &app_exe,
        &bundle_runtime,
        &appimage_file,
        &appimage_runtime,
    ] {
        std::fs::write(file, b"fixture").expect("write fixture");
    }

    // 1. Explicit env wins.
    assert_eq!(
        resolve_runtime_with(
            Some(explicit.as_os_str()),
            Some(&app_exe),
            Some(appimage_file.as_os_str()),
            lib,
        ),
        Some(explicit)
    );

    // 2. macOS .app sibling bin/runvil-runtime/<lib> wins over APPIMAGE.
    assert_eq!(
        resolve_runtime_with(None, Some(&app_exe), Some(appimage_file.as_os_str()), lib),
        Some(bundle_runtime.clone())
    );

    // 3. APPIMAGE parent/runvil-runtime/<lib> resolves when .app sibling is absent.
    std::fs::remove_file(&bundle_runtime).expect("remove bundle runtime");
    assert_eq!(
        resolve_runtime_with(None, Some(&app_exe), Some(appimage_file.as_os_str()), lib),
        Some(appimage_runtime)
    );

    // 4. Non-existent APPIMAGE file falls back to direct sibling default path.
    let missing_appimage = appimage_dir.join("missing.AppImage");
    assert_eq!(
        resolve_runtime_with(
            None,
            Some(&app_exe),
            Some(missing_appimage.as_os_str()),
            lib
        ),
        Some(macos_dir.join("runvil-runtime").join(lib))
    );
}

#[test]
fn prefetch_is_only_authorized_at_fresh_online_startup() {
    let dir = std::env::temp_dir();
    for (downloads, offline, prefetch, expected_policy, expect_dir) in [
        (true, false, true, "on_demand", true),
        (false, false, true, "cache_only", false),
        (true, true, true, "cache_only", false),
        (true, false, false, "on_demand", false),
    ] {
        let settings = Settings {
            directory: Some(dir.clone()),
            runtime: None,
            downloads,
        };
        let value = settings.value(offline, Some(&json!({"token": "secret"})), prefetch);
        assert_eq!(value["download_policy"], expected_policy);
        assert_eq!(
            value.get("prefetch_dir").cloned(),
            expect_dir.then(|| json!(dir))
        );
        assert_eq!(value.get("hub").is_some(), !offline);
    }
}
