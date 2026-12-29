//! Application-owned settings for the linked RAG Plugin.
use std::path::PathBuf;

use runvil_harness::PluginSet;
use runvil_harness::harness::PluginSource;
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
        let runtime = std::env::var_os("RUNVIL_ONNX_RUNTIME")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::current_exe()
                    .ok()
                    .map(|exe| exe.with_file_name("runvil-runtime").join(library))
            });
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

// Only the shipped linked implementation can be reconstructed. Check its whole
// catalog so a new mutable tool or sibling Pack fails closed until reviewed.
pub(super) fn restores(set: &PluginSet, slot: usize) -> bool {
    let Some((_, plugin)) = set.plugin_slots().find(|(index, _)| *index == slot) else {
        return false;
    };
    if !matches!(plugin.source(), PluginSource::Linked)
        || plugin.name() != "rag"
        || plugin.packs().len() != 1
        || plugin.packs()[0].fqn.as_ref() != "runvil/rag"
    {
        return false;
    }
    let Ok((tools, _)) = plugin.catalog("runvil/rag") else {
        return false;
    };
    let expected = [
        ("create", true),
        ("add", true),
        ("query", true),
        ("remove", true),
        ("clear", true),
    ];
    tools.len() == expected.len()
        && expected.iter().all(|(name, observed)| {
            tools
                .iter()
                .any(|tool| tool.name == *name && tool.observe_replay == *observed)
        })
}
