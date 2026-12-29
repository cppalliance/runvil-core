//! Deliver a recorded answer through the same verb as the Harness.

use std::ffi::c_void;
use std::ptr;

use runvil_plugin_sys::{
    RV_CALLER_MODEL, RV_CALLER_SCRIPT, RV_MAX_RESULT, RV_PACK_OBSERVE_REPLAY, RV_RESULT_BACKEND,
    RV_RESULT_INVALID_ARGUMENTS, RV_RESULT_OTHER, RV_RESULT_TRANSPORT, RV_RESULT_TRUSTED,
    RV_RESULT_UNTRUSTED, RvPackObserveReplayArgs, RvStatus, RvStr, RvToolResult,
};

use super::session::{self, OBSERVE_REPLAY, Verb};
use super::{Failure, PackRun};
use crate::entry::{rv_str, size_field};
use crate::{Caller, ReplayCall, ReplayOutcome, ToolErrorKind};

/// # Safety
/// The Plugin lends the refusal text to this call on the calling thread.
unsafe extern "C" fn refuse(ctx: *mut c_void, reason: RvStr) -> RvStatus {
    session::refuse(ctx, &OBSERVE_REPLAY, reason)
}

fn result(outcome: ReplayOutcome<'_>) -> Result<Option<RvToolResult>, Failure> {
    let (kind, text) = match outcome {
        ReplayOutcome::Success { text, trusted } => (
            if trusted {
                RV_RESULT_TRUSTED
            } else {
                RV_RESULT_UNTRUSTED
            },
            text,
        ),
        ReplayOutcome::Error { kind, message } => (
            match kind {
                ToolErrorKind::InvalidArguments => RV_RESULT_INVALID_ARGUMENTS,
                ToolErrorKind::Backend => RV_RESULT_BACKEND,
                ToolErrorKind::Transport => RV_RESULT_TRANSPORT,
                ToolErrorKind::Other => RV_RESULT_OTHER,
            },
            message,
        ),
        ReplayOutcome::Dropped => return Ok(None),
    };
    if text.len() > RV_MAX_RESULT {
        return Err(Failure::Rejected(
            "replay answer exceeds RV_MAX_RESULT".into(),
        ));
    }
    Ok(Some(RvToolResult {
        size: size_field::<RvToolResult>(),
        kind,
        text: rv_str(text),
    }))
}

impl PackRun<'_> {
    /// Deliver one accepted recorded answer to the instance when its catalog
    /// entry enables observation. For an ordinary tool this does nothing.
    ///
    /// # Errors
    /// Returns a failure for an unknown catalog tool, oversized record,
    /// refused restoration or contract violation.
    pub fn observe_replay(&self, record: ReplayCall<'_>) -> Result<(), Failure> {
        let Some(tool) = self.tools.iter().find(|t| t.name == record.tool) else {
            return Err(Failure::Rejected(
                "no catalog entry for the replayed tool".into(),
            ));
        };
        if !tool.observe_replay {
            return Ok(());
        }
        if [record.arguments, record.section, record.entry, record.model]
            .iter()
            .any(|s| s.len() > RV_MAX_RESULT)
        {
            return Err(Failure::Rejected(
                "replay input exceeds RV_MAX_RESULT".into(),
            ));
        }
        let answer = result(record.outcome)?;
        let mut call = self.new_call(RV_PACK_OBSERVE_REPLAY);
        let (status, mut session) = session::open(Verb::ObserveReplay, |ctx| {
            let args = RvPackObserveReplayArgs {
                size: size_field::<RvPackObserveReplayArgs>(),
                caller: match record.caller {
                    Caller::Model => RV_CALLER_MODEL,
                    Caller::Script => RV_CALLER_SCRIPT,
                },
                ctx,
                tool: rv_str(record.tool),
                arguments: rv_str(record.arguments),
                section: rv_str(record.section),
                entry: rv_str(record.entry),
                model: rv_str(record.model),
                result: answer.as_ref().map_or(ptr::null(), ptr::from_ref),
                refuse,
            };
            call.args = (&raw const args).cast();
            // SAFETY: the call, args, answer and every borrowed string live for
            // this synchronous call. The run owns the Pack and loaded Plugin.
            unsafe { (self.run.loaded().entry)(&raw mut call) }
        });
        session.rejection(status)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use std::sync::Mutex;

    use super::*;
    use crate::testing::load;
    use crate::{
        BoxFuture, Pack, PackInfo, Plugin, Refusal, ToolCall, ToolError, ToolInfo, ToolOutput,
    };

    struct Fixture;
    struct Log(Mutex<Vec<String>>);

    impl Plugin for Fixture {
        const NAME: &'static str = "replay";
        const VERSION: &'static str = "1";
        const PACKS: &'static [PackInfo] = &[
            PackInfo::new("example/log"),
            PackInfo::new("example/missing"),
        ];

        fn load(_resources: &str) -> Result<Self, Refusal> {
            Ok(Self)
        }

        fn new_pack(&self, name: &str, _resources: &str) -> Result<Box<dyn Pack>, Refusal> {
            if name == "example/missing" {
                return Ok(Box::new(Self));
            }
            Ok(Box::new(Log(Mutex::default())))
        }
    }

    impl Pack for Fixture {
        fn tools(&self) -> Vec<ToolInfo> {
            vec![
                ToolInfo::new("append", "Append", json!({"type":"object"}))
                    .with_observe_replay(true),
            ]
        }

        fn call<'a>(&'a self, _: ToolCall<'a>) -> BoxFuture<'a, Result<ToolOutput, ToolError>> {
            unreachable!("replay cannot perform a live call")
        }
    }

    impl Pack for Log {
        fn tools(&self) -> Vec<ToolInfo> {
            let mut tools = Pack::tools(&Fixture);
            tools.push(ToolInfo::new("read", "Read", json!({"type":"object"})));
            tools
        }

        fn observe_replay(&self, record: ReplayCall<'_>) -> Result<(), Refusal> {
            match record.arguments {
                r#"{"panic":true}"# => panic!("private panic payload"),
                r#"{"refuse":true}"# => return Err(Refusal::new("cannot restore this receipt")),
                _ => {}
            }
            self.0.lock().unwrap().push(format!("{record:?}"));
            Ok(())
        }

        fn call<'a>(&'a self, call: ToolCall<'a>) -> BoxFuture<'a, Result<ToolOutput, ToolError>> {
            assert_eq!(call.tool(), "read");
            Box::pin(async { Ok(ToolOutput::trusted(self.0.lock().unwrap().join("\n"))) })
        }
    }

    fn saved() -> ReplayCall<'static> {
        ReplayCall {
            tool: "append",
            arguments: r#"{"item":"α"}"#,
            caller: Caller::Script,
            section: "Collect",
            entry: "0.3",
            model: "",
            outcome: ReplayOutcome::Dropped,
        }
    }

    #[test]
    fn only_opted_in_tools_receive_the_original_answer_and_origin() {
        let loaded = load::<Fixture>().unwrap();
        let pack = loaded.new_pack("example/log").unwrap();
        let mut records = vec![saved()];
        for trusted in [true, false] {
            records.push(ReplayCall {
                caller: Caller::Model,
                model: r#"{"model":"some-model"}"#,
                outcome: ReplayOutcome::Success {
                    text: "saved α",
                    trusted,
                },
                ..saved()
            });
        }
        for kind in [
            ToolErrorKind::InvalidArguments,
            ToolErrorKind::Backend,
            ToolErrorKind::Transport,
            ToolErrorKind::Other,
        ] {
            records.push(ReplayCall {
                outcome: ReplayOutcome::Error {
                    kind,
                    message: "missing",
                },
                ..saved()
            });
        }
        for record in &records {
            pack.observe_replay(*record).unwrap();
            pack.observe_replay(ReplayCall {
                tool: "read",
                ..*record
            })
            .unwrap();
        }
        let seen = pack.call("read", "{}").unwrap().unwrap();
        let expected: Vec<_> = records.iter().map(|record| format!("{record:?}")).collect();
        assert_eq!(seen.text(), expected.join("\n"));
        assert!(
            pack.observe_replay(ReplayCall {
                tool: "alias",
                ..saved()
            })
            .is_err()
        );
    }

    #[test]
    fn refusal_panic_and_missing_observer_fail_closed() {
        let loaded = load::<Fixture>().unwrap();
        let pack = loaded.new_pack("example/log").unwrap();
        for (arguments, expected) in [
            (
                r#"{"panic":true}"#,
                "the Pack panicked while observing replay",
            ),
            (r#"{"refuse":true}"#, "cannot restore this receipt"),
        ] {
            assert_eq!(
                pack.observe_replay(ReplayCall {
                    arguments,
                    ..saved()
                }),
                Err(Failure::Refused(expected.to_owned()))
            );
        }
        let missing = loaded.new_pack("example/missing").unwrap();
        assert!(matches!(
            missing.observe_replay(saved()),
            Err(Failure::Refused(_))
        ));
    }
}
