//! The OpenAI chat-completions wire code: the capped body reader, the SSE
//! read loop and live deltas, and the strict turn parse it finishes through.
//!
//! The scanner and accumulator in [`stream`] and the body walk in [`parse`]
//! stay module-private, reached only through [`stream::read_completion_stream`],
//! so every completion this crate returns passed the one byte cap, the one
//! `[DONE]` rule, and the one turn rule set.

mod parse;
pub(crate) mod stream;
