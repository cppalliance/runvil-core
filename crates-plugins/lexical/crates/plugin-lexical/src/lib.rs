//! `plugin-lexical` - the `lexical` Plugin for Runvil. It inserts one Pack,
//! `runvil/lexical`, which installs a native Lua prelude providing the sealed
//! read-only `lexical` table for deterministic UTF-8 text normalization,
//! tokenization, string similarity, fuzzy matching, chunking, BM25 ranking,
//! query-focused excerpts, TF-IDF cosine similarity, clustering, near-duplicate
//! filtering, and keyword extraction.
//!
//! Prompts declare this Pack with `uses: [lexical]` (or `uses: [runvil/lexical]`).
//!
//! ## Invariants
//!
//! - Production code depends only on `runvil-plugin-sdk` and writes no `unsafe`.
//! - The Pack offers zero catalog tools; its API lives in its native Lua
//!   prelude installed through `RV_PACK_OPEN`.
//! - Every function is pure, synchronous, deterministic, and stateless over
//!   UTF-8 strings and contiguous 1-based string sequences, using `BTreeMap`
//!   and explicit tie-breakers so output never depends on hash randomization.

use runvil_plugin_sdk::{
    BoxFuture, LuaError, LuaPrelude, LuaValue, Pack, PackInfo, Plugin, Refusal, ToolCall,
    ToolError, ToolErrorKind, ToolInfo, ToolOutput,
};

mod chunk;
mod corpus;
mod lua;
mod normalize;
mod similarity;
mod stem;

/// The `lexical` Plugin instance held by the Host while the Plugin is loaded.
#[derive(Debug)]
pub struct Lexical;

impl Plugin for Lexical {
    const NAME: &'static str = "lexical";
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");
    const PACKS: &'static [PackInfo] = &[PackInfo::new("runvil/lexical")
        .description(
            "Deterministic text normalization, tokenization, fuzzy matching, chunking, BM25, and TF-IDF deduplication",
        )
        .help(include_str!("../../../docs/plugin-lexical.md"))];

    fn load(_resources: &str) -> Result<Lexical, Refusal> {
        Ok(Lexical)
    }

    fn new_pack(&self, pack: &str, _resources: &str) -> Result<Box<dyn Pack>, Refusal> {
        if pack != "runvil/lexical" {
            return Err(Refusal::new(format!(
                "the Plugin lexical makes no instance of the Pack {pack}"
            )));
        }
        Ok(Box::new(LexicalPack))
    }
}

/// One run's instance of the `runvil/lexical` Pack.
struct LexicalPack;

impl Pack for LexicalPack {
    fn tools(&self) -> Vec<ToolInfo> {
        Vec::new()
    }

    fn call<'a>(&'a self, call: ToolCall<'a>) -> BoxFuture<'a, Result<ToolOutput, ToolError>> {
        let name = call.tool().to_owned();
        Box::pin(async move {
            Err(ToolError::new(
                ToolErrorKind::Other,
                format!("runvil/lexical offers no tools; cannot call {name}"),
            ))
        })
    }

    fn open<'a>(
        &self,
        lua: &LuaPrelude<'a>,
        env: LuaValue<'a>,
        _pack_id: &str,
    ) -> Result<(), LuaError> {
        lua::install(lua, env)
    }
}

#[cfg(feature = "dll")]
runvil_plugin_sdk::export_plugin!(Lexical);

#[cfg(test)]
mod tests {
    use runvil_plugin_sdk::Plugin;
    use runvil_plugin_sdk::sys::RV_OK;
    use runvil_plugin_sdk::testing;

    use super::Lexical;

    #[test]
    fn plugin_loads_with_name_version_and_pack_and_unloads() {
        let loaded = testing::load::<Lexical>().expect("plugin loads");
        assert_eq!(loaded.name(), "lexical");
        assert_eq!(loaded.version(), env!("CARGO_PKG_VERSION"));
        let packs: Vec<(&str, &str)> = loaded
            .packs()
            .iter()
            .map(|pack| (pack.name.as_str(), pack.description.as_str()))
            .collect();
        assert_eq!(
            packs,
            [(
                "runvil/lexical",
                "Deterministic text normalization, tokenization, fuzzy matching, chunking, BM25, and TF-IDF deduplication"
            )]
        );
        assert_eq!(loaded.unload(), RV_OK);
    }

    #[test]
    fn help_and_execution_offer_no_tools() {
        assert!(Lexical.tools("runvil/lexical").is_empty());
        let loaded = testing::load::<Lexical>().expect("plugin loads");
        let pack = loaded.new_pack("runvil/lexical").expect("pack constructs");
        assert_eq!(pack.tools(), []);
    }

    #[test]
    fn pack_help_embeds_prelude_reference() {
        let loaded = testing::load::<Lexical>().expect("plugin loads");
        let help = loaded.pack_help("runvil/lexical").expect("pack help");
        assert!(help.starts_with("# `lexical` Native Lua Prelude"));
        assert!(help.contains("lexical.bm25"));
        assert_eq!(
            loaded
                .tool_help("runvil/lexical", "bm25")
                .expect("tool help"),
            ""
        );
    }
}
