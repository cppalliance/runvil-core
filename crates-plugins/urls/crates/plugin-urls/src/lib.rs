//! `plugin-urls` - the `urls` Plugin for runvil. It inserts one Pack,
//! `runvil/urls`, which installs a native Lua prelude providing the `urls`
//! table for RFC 3986 URL parsing, serialization, validation, public-web
//! checks, normalization, canonicalization, deduplication, and
//! relative-reference resolution.
//!
//! `cargo build -p plugin-urls --release` writes `plugin_urls.dll` on
//! Windows, `libplugin_urls.so` on Linux, and `libplugin_urls.dylib` on
//! macOS to `target/release`; that one file is what goes in a Host's
//! Plugin directory.
//!
//! ## Invariants
//!
//! - Production code uses `runvil-plugin-sdk` and writes no `unsafe`.
//! - The Pack offers no tools; its functionality lives in its native Lua
//!   prelude.

use runvil_plugin_sdk::{
    BoxFuture, LuaError, LuaPrelude, LuaValue, Pack, PackInfo, Plugin, Refusal, ToolCall,
    ToolError, ToolErrorKind, ToolInfo, ToolOutput,
};

mod lua;
mod model;
mod ops;
mod parse;
mod serialize;

/// The `urls` Plugin instance held by the Host while the Plugin is loaded.
#[derive(Debug)]
pub struct Urls;

impl Plugin for Urls {
    const NAME: &'static str = "urls";
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");
    const PACKS: &'static [PackInfo] = &[PackInfo::new("runvil/urls")
        .description("Parses, serializes, validates, normalizes, and resolves RFC 3986 URLs")
        .help(include_str!("../../../docs/plugin-urls.md"))];

    fn load(_resources: &str) -> Result<Urls, Refusal> {
        Ok(Urls)
    }

    fn new_pack(&self, pack: &str, _resources: &str) -> Result<Box<dyn Pack>, Refusal> {
        if pack != "runvil/urls" {
            return Err(Refusal::new(format!(
                "the Plugin urls makes no instance of the Pack {pack}"
            )));
        }
        Ok(Box::new(UrlsPack))
    }
}

/// One run's instance of the `runvil/urls` Pack.
struct UrlsPack;

impl Pack for UrlsPack {
    fn tools(&self) -> Vec<ToolInfo> {
        Vec::new()
    }

    fn call<'a>(&'a self, call: ToolCall<'a>) -> BoxFuture<'a, Result<ToolOutput, ToolError>> {
        let name = call.tool().to_owned();
        Box::pin(async move {
            Err(ToolError::new(
                ToolErrorKind::Other,
                format!("runvil/urls offers no tools; cannot call {name}"),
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
runvil_plugin_sdk::export_plugin!(Urls);

#[cfg(test)]
mod tests {
    use runvil_plugin_sdk::Plugin;
    use runvil_plugin_sdk::sys::RV_OK;
    use runvil_plugin_sdk::testing;

    use super::Urls;

    #[test]
    fn plugin_loads_with_name_version_and_pack_and_unloads() {
        let loaded = testing::load::<Urls>().unwrap();
        assert_eq!(loaded.name(), "urls");
        assert_eq!(loaded.version(), env!("CARGO_PKG_VERSION"));
        let packs: Vec<(&str, &str)> = loaded
            .packs()
            .iter()
            .map(|pack| (pack.name.as_str(), pack.description.as_str()))
            .collect();
        assert_eq!(
            packs,
            [(
                "runvil/urls",
                "Parses, serializes, validates, normalizes, and resolves RFC 3986 URLs"
            )]
        );
        assert_eq!(loaded.unload(), RV_OK);
    }

    #[test]
    fn help_and_execution_offer_no_tools() {
        assert_eq!(Urls.tools("runvil/urls"), []);
        let loaded = testing::load::<Urls>().unwrap();
        let pack = loaded.new_pack("runvil/urls").unwrap();
        assert_eq!(pack.tools(), []);
    }

    #[test]
    fn pack_help_returns_embedded_markdown_and_tool_help_is_empty() {
        let loaded = testing::load::<Urls>().unwrap();
        assert_eq!(
            loaded.pack_help("runvil/urls").unwrap(),
            include_str!("../../../docs/plugin-urls.md")
        );
        assert_eq!(loaded.tool_help("runvil/urls", "any").unwrap(), "");
    }
}
