//! A handle names an immutable snapshot in this daemon. Admitted jobs keep
//! their own clone across close, expiry and transport changes.

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use agent_host::{Origin, Workspace};
use serde_json::json;

use super::{Args, ToolContext, ToolOutcome, string};

const CAPACITY: usize = 16;
const IDLE: Duration = Duration::from_secs(3600);

type Entries = BTreeMap<String, (Instant, Workspace)>;

#[derive(Default)]
pub(crate) struct Workspaces(Mutex<Entries>);

impl Workspaces {
    fn live(&self) -> MutexGuard<'_, Entries> {
        let mut entries = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        entries.retain(|_, (used, _)| used.elapsed() < IDLE);
        entries
    }

    fn lookup(&self, id: &str) -> Result<Workspace, ToolOutcome> {
        let mut entries = self.live();
        let (used, workspace) = entries.get_mut(id).ok_or_else(unknown)?;
        *used = Instant::now();
        Ok(workspace.clone())
    }
}

fn unknown() -> ToolOutcome {
    ToolOutcome::err(
        "workspace.unknown",
        "Unknown, closed or expired workspace on this daemon.",
        "Use runvil_open to take a new snapshot. Check any earlier job before repeating work.",
    )
}

pub(super) fn select(ctx: &ToolContext, args: &Args) -> Result<Origin, ToolOutcome> {
    if let Some(source) = string(args, "source") {
        return Ok(Origin::Source(source.to_owned()));
    }
    if let Some(path) = string(args, "workspace") {
        return Ok(Origin::Directory(path.into()));
    }
    let Some(id) = string(args, "workspace_id") else {
        return Ok(Origin::File);
    };
    let ws = ctx.workspaces.lookup(id)?;
    if let Some(name) = string(args, "prompt")
        && !ws.info().prompts.iter().any(|p| p == name)
    {
        return Err(ToolOutcome::err(
            "workspace.prompt",
            "Unknown workspace prompt.",
            "Choose an exact name from runvil_get_workspace.",
        ));
    }
    Ok(Origin::Workspace(ws))
}

pub(super) async fn handle(ctx: &ToolContext, name: &str, args: &Args) -> ToolOutcome {
    if name == "open" {
        let path = string(args, "directory").unwrap_or_default();
        let ws = match ctx.runtime.open_workspace(path).await {
            Ok(ws) => ws,
            Err(error) => {
                return ToolOutcome::err(
                    "workspace.open",
                    error.message,
                    "Check the directory and runvil.toml, then open again.",
                );
            }
        };
        let mut entries = ctx.workspaces.live();
        if entries.len() >= CAPACITY {
            return ToolOutcome::err(
                "workspace.limit",
                format!("This daemon already holds {CAPACITY} workspaces."),
                "Release an unused workspace with runvil_close.",
            );
        }
        let id = format!("ws_{:032x}", rand::random::<u128>());
        let result = json!({"workspace_id":id,"prompts":ws.info().prompts});
        entries.insert(id, (Instant::now(), ws));
        return ToolOutcome::ok(result);
    }
    let id = string(args, "workspace_id").unwrap_or_default();
    if name == "close" {
        return if ctx.workspaces.live().remove(id).is_some() {
            ToolOutcome::ok(json!({"closed":true}))
        } else {
            unknown()
        };
    }
    match ctx.workspaces.lookup(id) {
        Ok(ws) => {
            let mut result = json!(ws.info());
            result["workspace_id"] = json!(id);
            ToolOutcome::ok(result)
        }
        Err(error) => error,
    }
}
