//! Private help lookup Plugin for the optimizer.

use std::collections::{BTreeMap, btree_map::Entry};
use std::sync::{Arc, Mutex};

use runvil_help::Snapshot;
use runvil_plugin_sdk::{
    BoxFuture, FileType, Pack, PackInfo, Plugin, PluginHost, PluginRun, Refusal, ToolCall,
    ToolError, ToolErrorKind, ToolInfo, ToolOutput, export_plugin,
};
use serde::Deserialize;
use serde_json::json;

#[cfg(test)]
mod tests;

const PACK: &str = "runvil/helpbench";

struct Helpbench;

export_plugin!(Helpbench);

impl Plugin for Helpbench {
    const NAME: &'static str = "helpbench";
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");
    const PACKS: &'static [PackInfo] = &[PackInfo::new(PACK)
        .description("Compare help lookups against frozen trial generations.")
        .help(include_str!("../README.md"))];

    fn load(_: &str) -> Result<Self, Refusal> {
        Ok(Self)
    }

    fn attach_host(&self, _: &str) -> Result<Option<Box<dyn PluginHost>>, Refusal> {
        Ok(Some(Box::new(Self)))
    }

    fn tools(&self, _: &str) -> Vec<ToolInfo> {
        catalog()
    }
}

impl PluginHost for Helpbench {
    fn begin_run(&self, _: &str) -> Result<Box<dyn PluginRun>, Refusal> {
        Ok(Box::new(Generations::default()))
    }
}

#[derive(Clone, Default)]
struct Generations(Arc<Mutex<BTreeMap<String, Arc<Snapshot>>>>);

impl PluginRun for Generations {
    fn new_pack(&self, pack: &str, _: &str) -> Result<Box<dyn Pack>, Refusal> {
        if pack != PACK {
            return Err(Refusal::new(format!("Expected {PACK}, got {pack}.")));
        }
        Ok(Box::new(self.clone()))
    }
}

fn catalog() -> Vec<ToolInfo> {
    let generation = json!({"type":"string","pattern":"^[a-zA-Z0-9_-]+$"});
    let lifecycle = json!({
        "type":"object", "properties":{"generation":generation},
        "required":["generation"], "additionalProperties":false
    });
    vec![
        ToolInfo::new(
            "prepare",
            "Freeze a complete help tree before trials.",
            lifecycle.clone(),
        ),
        ToolInfo::new(
            "lookup",
            "Read topics from a frozen generation. Use [] for the index.",
            json!({
                "type":"object", "properties":{
                    "generation":generation, "topics":{"type":"array","items":{"type":"string"}}
                },
                "required":["generation","topics"], "additionalProperties":false
            }),
        ),
        ToolInfo::new(
            "release",
            "Discard a generation after trials finish.",
            lifecycle,
        ),
    ]
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Lifecycle {
    generation: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Lookup {
    generation: String,
    topics: Vec<String>,
}

fn invalid(message: impl Into<String>) -> ToolError {
    ToolError::new(ToolErrorKind::InvalidArguments, message)
}

fn backend(message: impl Into<String>) -> ToolError {
    ToolError::new(ToolErrorKind::Backend, message)
}

fn arguments<T: serde::de::DeserializeOwned>(call: &ToolCall<'_>) -> Result<T, ToolError> {
    serde_json::from_str(call.arguments()).map_err(|error| {
        invalid(format!(
            "Invalid helpbench/{} arguments: {error}",
            call.tool()
        ))
    })
}

fn validate(generation: &str) -> Result<(), ToolError> {
    if generation.is_empty()
        || !generation
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(invalid(
            "Use a nonempty generation of ASCII letters, digits, underscores or hyphens.",
        ));
    }
    Ok(())
}

impl Pack for Generations {
    fn tools(&self) -> Vec<ToolInfo> {
        catalog()
    }

    fn call<'a>(&'a self, call: ToolCall<'a>) -> BoxFuture<'a, Result<ToolOutput, ToolError>> {
        Box::pin(async move {
            let snapshots = || {
                self.0
                    .lock()
                    .map_err(|_| backend("Help snapshot state failed. Start a fresh run."))
            };
            match call.tool() {
                "prepare" => {
                    let Lifecycle { generation } = arguments(&call)?;
                    validate(&generation)?;
                    let snapshot = load(&call, &generation).await?;
                    match snapshots()?.entry(generation) {
                        Entry::Vacant(slot) => {
                            slot.insert(Arc::new(snapshot));
                        }
                        Entry::Occupied(slot) => {
                            return Err(invalid(format!(
                                "Generation {} is already prepared. Use a fresh generation.",
                                slot.key()
                            )));
                        }
                    }
                }
                "lookup" => {
                    let Lookup { generation, topics } = arguments(&call)?;
                    validate(&generation)?;
                    // Drop the lock before rendering so trials can run concurrently.
                    let snapshot = snapshots()?.get(&generation).cloned().ok_or_else(|| {
                        invalid(format!("Prepare generation {generation} before lookup."))
                    })?;
                    let text = snapshot.render(&topics).unwrap_or_else(|error| error.prose);
                    return Ok(ToolOutput::untrusted(text));
                }
                "release" => {
                    let Lifecycle { generation } = arguments(&call)?;
                    validate(&generation)?;
                    snapshots()?.remove(&generation);
                }
                tool => return Err(invalid(format!("Unknown helpbench tool {tool}."))),
            }
            Ok(ToolOutput::trusted("ok"))
        })
    }
}

async fn load(call: &ToolCall<'_>, generation: &str) -> Result<Snapshot, ToolError> {
    let root = if generation == "baseline" {
        "/help".to_owned()
    } else {
        format!("/help-work/{generation}")
    };
    let mut files = BTreeMap::new();
    let mut directories = vec![String::new()];
    while let Some(prefix) = directories.pop() {
        let dir = format!("{root}/{prefix}");
        let entries = call
            .list(dir.trim_end_matches('/'))
            .await
            .map_err(|error| backend(format!("Cannot list {dir}: {}", error.text())))?;
        for entry in entries {
            let name = entry.name;
            if matches!(name.as_str(), "" | "." | "..") || name.contains(['/', '\\', ':', '\0']) {
                return Err(backend(format!(
                    "Invalid entry {name:?} in {dir}. Use a single file name."
                )));
            }
            let key = format!("{prefix}{name}");
            match entry.stat.file_type {
                FileType::Directory => directories.push(format!("{key}/")),
                FileType::File if name == "AGENTS.md" || !name.ends_with(".md") => continue,
                FileType::File => {
                    let path = format!("{root}/{key}");
                    let bytes = call.read(&path).await.map_err(|error| {
                        backend(format!("Cannot read {path}: {}", error.text()))
                    })?;
                    if files.insert(key, bytes).is_some() {
                        return Err(backend(format!(
                            "Duplicate help page {path}. Keep one copy."
                        )));
                    }
                }
                _ => {
                    return Err(backend(format!(
                        "Expected a file or directory at {root}/{key}. Replace links with regular files."
                    )));
                }
            }
        }
    }
    Snapshot::new(files).map_err(|error| backend(format!("{root}: {}", error.prose)))
}
