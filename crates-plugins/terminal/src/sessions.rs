//! Keeps live process handles private to one Pack and one launch grant.

use std::collections::HashMap;
use std::hash::{BuildHasher, RandomState};
use std::sync::{Arc, Mutex, PoisonError};

use runvil_plugin_sdk::{Caller, PermissionRequest, ToolCall, ToolError, ToolOutput};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::api::{Exec, Input, invalid};
use crate::session::Session;
use crate::workspace::{self, Grant};

struct Entry {
    session: Session,
    grant: Grant,
    _permit: OwnedSemaphorePermit,
}

pub(crate) struct Sessions {
    slots: Arc<Semaphore>,
    entries: Mutex<HashMap<u64, Entry>>,
}

impl Default for Sessions {
    fn default() -> Self {
        Self {
            slots: Arc::new(Semaphore::new(16)),
            entries: Mutex::default(),
        }
    }
}

impl Sessions {
    pub(crate) fn reserve(&self) -> Result<OwnedSemaphorePermit, ToolError> {
        Arc::clone(&self.slots)
            .try_acquire_owned()
            .map_err(|_| invalid("Collect a terminal result before starting another command."))
    }

    pub(crate) async fn launch(
        &self,
        call: ToolCall<'_>,
        args: &Exec,
        grant: Grant,
        permit: OwnedSemaphorePermit,
        session: Session,
    ) -> Result<ToolOutput, ToolError> {
        // IDs fit exactly in a JSON number. A restored transcript cannot
        // reattach to a new run's first command by repeating an ordinal.
        let id = (RandomState::new().hash_one(()) >> 12) + 1;
        let ms = match (args.yield_time_ms, call.caller(), args.tty) {
            (None, Caller::Script, false) => None,
            (wait, _, _) => Some(wait.unwrap_or(10_000).clamp(250, 30_000)),
        };
        let entry = Entry {
            session,
            grant,
            _permit: permit,
        };
        self.collect(call, id, entry, ms, args.max_output_tokens)
            .await
    }

    pub(crate) async fn follow(&self, call: ToolCall<'_>) -> Result<ToolOutput, ToolError> {
        let input = Input::parse(call.arguments())?;
        let grant = workspace::scope(call.resources()).map_err(crate::plugin::backend)?;
        let id = input.session_id;
        let take = || {
            let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
            if entries.get(&id).is_none_or(|e| e.grant != grant) {
                return Err(invalid("Unavailable, busy or expired terminal session."));
            }
            Ok(entries.remove(&id).expect("checked under the same lock"))
        };
        // A waiting approval must not hold a registry lock. Check the
        // original grant again when taking ownership after the decision.
        let poll = input.chars.is_empty();
        if !poll {
            if self
                .entries
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(&id)
                .is_none_or(|e| e.grant != grant || !e.session.interactive())
            {
                return Err(invalid(
                    "Expected a live tty=true session under its original grant.",
                ));
            }
            call.request_permission(|| {
                PermissionRequest::new("terminal.run", format!("Terminal {id}"))
                    .detail("Input", &input.chars)
            })
            .await?;
        }
        let entry = take()?;
        let ms = if poll {
            input.yield_time_ms.unwrap_or(5000).clamp(250, 300_000)
        } else {
            entry
                .session
                .write(input.chars)
                .await
                .map_err(crate::plugin::backend)?;
            input.yield_time_ms.unwrap_or(250).clamp(250, 30_000)
        };
        self.collect(call, id, entry, Some(ms), input.max_output_tokens)
            .await
    }

    async fn collect(
        &self,
        call: ToolCall<'_>,
        id: u64,
        mut entry: Entry,
        ms: Option<u64>,
        tokens: Option<usize>,
    ) -> Result<ToolOutput, ToolError> {
        // Cancellation drops the checked-out session and stops its process.
        let result = entry
            .session
            .wait(call, tokens, ms, id)
            .await
            .map_err(crate::plugin::backend)?;
        if result.get("session_id").is_some() {
            let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
            if entries.contains_key(&id) {
                return Err(crate::plugin::backend(
                    "Terminal ID conflict. Check effects before retrying.",
                ));
            }
            entries.insert(id, entry);
        }
        Ok(ToolOutput::untrusted(result.to_string()))
    }
}
