//! Deterministic, hierarchical identifiers for an Engine run's chains, tasks,
//! effects, and events.
//!
//! Every non-root chain (a `call` child, an `execute` chain, or a spawned
//! task) gets a dot-separated path made by extending its parent's ID with the
//! parent's local child counter, which all three kinds of child chain share.
//! The main walk is the root chain `"0"`. A task's ID equals its chain's ID,
//! and a store created by `execute` uses the ID of the chain that `execute`
//! starts. A section entry's ID (`sys.id` in Lua) extends its chain's path
//! with a separate per-chain entry counter. Because every counter is local to
//! the chain that advances it, two runs of the same prompt with the same inputs
//! allocate identical IDs regardless of how their chains interleave.
//!
//! ## When to reach for each type
//!
//! - Use [`ChainId`] for chains and `execute` stores.
//! - Use [`TaskId`] when storing or passing task identity so task-keyed maps
//!   reject unconverted chain IDs.
//! - Use [`Provenance`] as the deterministic replay key stamped on every effect
//!   and event the Engine emits.
//! - Use [`AbandonReason`] when reporting why a live task entered the
//!   `abandoned` terminal state.
//!
//! ## When to pick something else
//!
//! - To correlate a model round's effect with its content events, use
//!   [`InferenceRoundId`](runvil_types::InferenceRoundId) instead.
//! - To match one in-flight effect reply during a single run, use the
//!   runtime's `EffectId` handle instead; it is counted across the whole run
//!   and can differ when chains interleave.
//!
//! ## Encoding and ordering
//!
//! Paths serialize as decimal `u32` components joined by dots (`"0"`, `"0.2"`,
//! `"0.2.0"`), so run depth and fanout width remain unbounded while IDs stay
//! readable in logs and UIs. Component ordering places a chain before its
//! descendants and orders siblings by index. A chain's owned tasks are its
//! direct children, so sorting their IDs recovers spawn order.

use std::fmt;
use std::str::FromStr;

use runvil_types::{Error, make_invalid_id_error};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Hierarchical identifier for one execution chain, stored as a path starting
/// at the root index followed by child indices.
///
/// One instance names the main walk, a `call` child, an `execute` chain (and
/// any store it creates), or a spawned task's chain. It displays and
/// serializes as dot-separated decimal `u32` components such as `"0.2.0"`, and
/// orders a chain before its descendants and siblings by index.
///
/// Callers parsing external text should validate through
/// [`FromStr`] or [`Deserialize`]. When keying task tables,
/// convert to [`TaskId`] via `From<ChainId>` so chain IDs and task IDs remain
/// distinct types.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ChainId(Vec<u32>);

impl ChainId {
    /// Returns the root chain ID (`"0"`), which identifies the run's main
    /// walk.
    ///
    /// Every other chain ID in the run extends this path via [`Self::child`].
    /// Call this once for the top-level walk rather than to identify a `call`,
    /// `execute`, or spawned task.
    #[must_use]
    pub fn root() -> Self {
        Self(vec![0])
    }

    /// Returns the child chain ID formed by appending `index` to this chain's
    /// path.
    ///
    /// In the Engine, `call` children, `execute` chains, and spawned tasks all
    /// draw `index` from the parent chain's single shared child counter so
    /// sibling order stays deterministic. Supplying distinct `index` values is
    /// the caller's responsibility; this method appends `index` directly.
    /// Choose [`Self::entry`] instead when naming a section entry inside this
    /// chain.
    #[must_use]
    pub fn child(&self, index: u32) -> Self {
        let mut components = Vec::with_capacity(self.0.len() + 1);
        components.extend_from_slice(&self.0);
        components.push(index);
        Self(components)
    }

    /// Returns the dot-separated path string for this chain's section entry at
    /// `index`, exposed in Lua as `sys.id`.
    ///
    /// Returns a `String` rather than a [`ChainId`] because a section entry
    /// names a step inside this chain rather than starting a child chain.
    /// Choose [`Self::child`] for a `call`, `execute`, or spawned task.
    /// Because the runtime keeps separate counters for child chains and section
    /// entries, treat entry IDs and child chain IDs as separate namespaces
    /// rather than comparing them as globally unique paths.
    #[must_use]
    pub fn entry(&self, index: u32) -> String {
        format!("{self}.{index}")
    }
}

impl fmt::Display for ChainId {
    /// Formats the chain path as decimal components separated by dots, such as
    /// `"0.2.0"`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (position, component) in self.0.iter().enumerate() {
            if position > 0 {
                f.write_str(".")?;
            }
            write!(f, "{component}")?;
        }
        Ok(())
    }
}

impl FromStr for ChainId {
    type Err = Error;

    /// Parses a dot-separated path of ASCII decimal `u32` components, such as
    /// `"0.2.0"`, into a [`ChainId`].
    ///
    /// Rejects empty strings, empty components (such as `"."`, `"0."`, `".0"`,
    /// or `"0..1"`), signs (`+`, `-`), whitespace, non-digits, and values
    /// larger than `u32::MAX`. Components with leading zeros parse as their
    /// `u32` value (so `"0.042"` equals `"0.42"`).
    ///
    /// # Errors
    ///
    /// Returns an [`Error`] with code
    /// [`ErrorCode::InvalidValue`](runvil_types::ErrorCode::InvalidValue) and
    /// [`ErrorFact::Name`](runvil_types::ErrorFact::Name) set to the rejected
    /// `input`. Parsing is pure and safe to retry with corrected text.
    fn from_str(input: &str) -> Result<Self, Self::Err> {
        let reject = || {
            make_invalid_id_error(
                format!(
                    "invalid chain id `{input}`: required a dot-separated path of decimal \
                     components"
                ),
                input,
            )
        };
        if input.is_empty() {
            return Err(reject());
        }
        input
            .split('.')
            .map(|component| {
                // A component is plain decimal digits: no sign, no blank,
                // no leading `+`, which `u32::from_str` would otherwise
                // accept.
                if component.is_empty() || !component.bytes().all(|byte| byte.is_ascii_digit()) {
                    return Err(reject());
                }
                component.parse::<u32>().map_err(|_| reject())
            })
            .collect::<Result<Vec<u32>, Error>>()
            .map(Self)
    }
}

impl Serialize for ChainId {
    /// Serializes this chain ID as its dot-separated decimal path string.
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for ChainId {
    /// Deserializes a [`ChainId`] from a dot-separated decimal path string or
    /// valid UTF-8 bytes without forcing an owned intermediate copy.
    ///
    /// Applies the same syntax and `u32` range checks as
    /// [`FromStr::from_str`], turning parse
    /// failures or invalid UTF-8 bytes into a deserializer error without
    /// mutating caller state.
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_str(crate::text::TextVisitor(str::parse::<ChainId>))
    }
}

/// Identifier for one task, wrapping the [`ChainId`] of the chain that runs
/// it.
///
/// A task and its chain share the same path. Wrapping it in a distinct type
/// prevents accidentally mixing raw chain IDs and task IDs in maps, events, or
/// APIs; callers convert explicitly via `From<ChainId>` or parse directly with
/// [`FromStr`]. Values order identically to their inner
/// [`ChainId`].
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TaskId(ChainId);

impl From<ChainId> for TaskId {
    /// Wraps `chain` as a [`TaskId`] without changing its path.
    fn from(chain: ChainId) -> Self {
        Self(chain)
    }
}

impl fmt::Display for TaskId {
    /// Formats the task ID as its underlying dot-separated chain path.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl FromStr for TaskId {
    type Err = Error;

    /// Parses a dot-separated decimal path into a [`TaskId`] using the same
    /// rules as [`ChainId`].
    ///
    /// # Errors
    ///
    /// Delegates to [`ChainId`]'s parser, returning the same
    /// [`ErrorCode::InvalidValue`](runvil_types::ErrorCode::InvalidValue)
    /// failure (with `"invalid chain id ..."` wording and
    /// [`ErrorFact::Name`](runvil_types::ErrorFact::Name) set to `input`).
    /// Parsing is pure and safe to retry with corrected text.
    fn from_str(input: &str) -> Result<Self, Self::Err> {
        input.parse().map(Self)
    }
}

impl Serialize for TaskId {
    /// Serializes this task ID as its dot-separated decimal path string.
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for TaskId {
    /// Deserializes a [`TaskId`] from a dot-separated decimal path string or
    /// valid UTF-8 bytes using [`ChainId`]'s deserializer and validation rules.
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        ChainId::deserialize(deserializer).map(Self)
    }
}

/// Deterministic replay key for one effect or event: its nearest enclosing
/// task and its sequence position within that task.
///
/// The Engine stamps this automatically on emitted effects and events. Because
/// `call` and `execute` block their parent, they run sequentially and share
/// the parent's `task` ID. Within one task, effects and events share the `seq`
/// counter so they order cleanly against each other.
///
/// Two runs of the same prompt with the same inputs and answers produce the
/// same [`Provenance`] values regardless of how tasks interleave, letting logs
/// slice by task, order items within a task, and replay against a recording.
/// For tracking a single in-flight effect reply during one run, use the
/// runtime's `EffectId` handle instead, which is counted globally and can vary
/// between runs.
///
/// Orders by `task` path first, then by `seq`. Because this type is
/// `#[non_exhaustive]`, construct it with [`Self::new`].
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Provenance {
    /// Nearest enclosing task whose chain emitted the effect or event (`"0"`
    /// for the main walk and any `call` or `execute` it runs).
    pub task: TaskId,
    /// Per-task position shared by the task's effects and events.
    pub seq: u32,
}

impl Provenance {
    /// Constructs the replay key for the item at sequence position `seq`
    /// inside `task`.
    ///
    /// Assigning consecutive, unique `seq` values per task is the caller's
    /// duty; this constructor stores both fields without advancing a counter.
    #[must_use]
    pub fn new(task: TaskId, seq: u32) -> Provenance {
        Provenance { task, seq }
    }
}

/// Why a live task entered the `abandoned` terminal state when its owner chain
/// ended before the task finished.
///
/// The Engine ends a task whenever its owner ends, recording `abandoned`
/// separately from `canceled` so logs and UIs distinguish losing an owner from
/// being stopped deliberately. Use [`Self::why`] to render a short phrase for
/// trace output.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum AbandonReason {
    /// The owner finished normally (via `return` or reaching the end of its
    /// walk) or the idle cap closed it with its latest reply while leaving the
    /// task live.
    ///
    /// When a returning owner leaves a task active (rather than idle after a
    /// `tasks.reply`), the Engine replaces the owner's outcome with a
    /// `tasks_live` error naming the leaked task IDs. When the idle cap closes
    /// the owner, its outcome stays its latest reply.
    OwnerReturned,
    /// The owner ended with a failure other than hitting the tool-loop round
    /// cap.
    OwnerFailed,
    /// The owner's model tool loop exceeded its round cap.
    ///
    /// Reported separately from [`Self::OwnerFailed`] so reports and UIs can
    /// identify the round cap as the specific cause.
    ToolLoopExhausted,
    /// The owner was aborted from outside, such as when the owner was
    /// explicitly canceled or its own owner ended first.
    OwnerAborted,
    /// The run itself ended while the task was still live, such as because the
    /// caller canceled the run, an answer was fatal, the event stamp limit ran
    /// out, or the scheduler stalled.
    RunTerminated,
}

impl AbandonReason {
    /// Returns the short lowercase phrase used by
    /// [`Event::TaskAbandoned`](crate::event::Event::TaskAbandoned) trace
    /// lines: `"the section ended"`, `"the owner failed"`, `"the tool loop was
    /// exhausted"`, `"the owner was aborted"`, or `"the run ended"`.
    #[must_use]
    pub fn why(self) -> &'static str {
        match self {
            AbandonReason::OwnerReturned => "the section ended",
            AbandonReason::OwnerFailed => "the owner failed",
            AbandonReason::ToolLoopExhausted => "the tool loop was exhausted",
            AbandonReason::OwnerAborted => "the owner was aborted",
            AbandonReason::RunTerminated => "the run ended",
        }
    }
}

#[cfg(test)]
mod tests {
    //! Tests for `ChainId`, `TaskId`, and `Provenance` rendering, parsing, and
    //! ordering, and the phrase each `AbandonReason` renders.

    use serde::Deserialize;
    use serde::de::{self, Visitor, value};

    use super::{AbandonReason, ChainId, Provenance, TaskId};
    use crate::test_support::assert_wire;

    #[test]
    fn the_root_chain_is_zero_and_children_extend_it_by_index() {
        let root = ChainId::root();
        assert_eq!(root.to_string(), "0");
        assert_eq!(root.child(0).to_string(), "0.0");
        assert_eq!(root.child(2).child(1).to_string(), "0.2.1");
    }

    #[test]
    fn a_section_entry_is_the_chain_id_extended_by_the_entry_index() {
        let chain = ChainId::root().child(3);
        assert_eq!(chain.entry(0), "0.3.0");
        assert_eq!(chain.entry(7), "0.3.7");
        // A parent and its child chain never share an entry id: the paths
        // differ in length.
        assert_ne!(ChainId::root().entry(3), chain.entry(0));
    }

    #[test]
    fn a_rendered_id_parses_back_to_the_same_value() {
        let chain = ChainId::root().child(12).child(0);
        let parsed: ChainId = chain.to_string().parse().expect("a rendered id parses");
        assert_eq!(parsed, chain);
        let task: TaskId = "0.12.0".parse().expect("a task id parses");
        assert_eq!(task, TaskId::from(chain));
    }

    #[test]
    fn malformed_paths_are_rejected() {
        for input in [
            "",
            ".",
            "0.",
            ".0",
            "0..1",
            "a",
            "0.-1",
            "0.+1",
            "0. 1",
            "99999999999",
        ] {
            let error = input
                .parse::<ChainId>()
                .expect_err("a malformed path is rejected");
            assert_eq!(
                error.to_string(),
                format!(
                    "invalid chain id `{input}`: required a dot-separated path of decimal components"
                )
            );
        }
    }

    /// Reject an owned string request even though the input is available as a slice.
    struct BorrowedPath<'a>(&'a str);

    impl<'de> de::Deserializer<'de> for BorrowedPath<'de> {
        type Error = value::Error;

        fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
            visitor.visit_borrowed_str(self.0)
        }

        fn deserialize_string<V: Visitor<'de>>(self, _: V) -> Result<V::Value, Self::Error> {
            Err(de::Error::custom("unnecessary owned task path"))
        }

        serde::forward_to_deserialize_any! {
            bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str bytes byte_buf
            option unit unit_struct newtype_struct seq tuple tuple_struct map struct enum
            identifier ignored_any
        }
    }

    #[test]
    fn task_paths_parse_directly_from_borrowed_text() {
        let text = format!("0.{}42", "0".repeat(4096));
        let task = TaskId::deserialize(BorrowedPath(&text)).expect("a borrowed path parses");
        assert_eq!(task, TaskId::from(ChainId::root().child(42)));
    }

    #[test]
    fn chain_paths_accept_utf8_bytes_and_escaped_json() {
        let bytes = value::BorrowedBytesDeserializer::<value::Error>::new(b"0.42");
        let chain = ChainId::deserialize(bytes).expect("a UTF-8 path parses");
        assert_eq!(chain, ChainId::root().child(42));
        let bad = value::BorrowedBytesDeserializer::<value::Error>::new(b"0.\xff");
        assert!(ChainId::deserialize(bad).is_err());
        let escaped: ChainId = serde_json::from_str(r#""0\u002e42""#).expect("escaped dot");
        assert_eq!(escaped, chain);
    }

    #[test]
    fn ids_serialize_as_their_path_text() {
        let chain = ChainId::root().child(2);
        assert_wire(&chain, "\"0.2\"");
        let task: TaskId = serde_json::from_str("\"0.2\"").expect("a task id deserializes");
        assert_eq!(task, TaskId::from(chain));
        assert!(
            serde_json::from_str::<ChainId>("\"0.x\"").is_err(),
            "a malformed path fails to deserialize"
        );
    }

    #[test]
    fn provenance_orders_by_task_then_sequence_and_round_trips() {
        let task: TaskId = "0.2".parse().expect("a task id parses");
        let first = Provenance::new(task.clone(), 0);
        let later = Provenance::new(task, 7);
        let other_task = Provenance::new("0.3".parse().expect("a task id parses"), 0);
        assert!(first < later, "within one task the sequence orders");
        assert!(
            later < other_task,
            "the task path orders before the sequence"
        );
        assert_wire(&later, r#"{"task":"0.2","seq":7}"#);
    }

    #[test]
    fn every_abandon_reason_renders_its_own_phrase() {
        let phrases = [
            (AbandonReason::OwnerReturned, "the section ended"),
            (AbandonReason::OwnerFailed, "the owner failed"),
            (
                AbandonReason::ToolLoopExhausted,
                "the tool loop was exhausted",
            ),
            (AbandonReason::OwnerAborted, "the owner was aborted"),
            (AbandonReason::RunTerminated, "the run ended"),
        ];
        for (reason, phrase) in phrases {
            assert_eq!(reason.why(), phrase, "{reason:?}");
        }
    }
}
