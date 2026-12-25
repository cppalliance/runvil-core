//! Offline projection of `cppalliance/runvil-cloud-providers`, schema 1,
//! `cloud-provider-models.json`, generated 2026-12-21T12:15:43.570891733Z.
//! <https://api.github.com/repos/cppalliance/runvil-cloud-providers/releases/assets/915708311>
//! SHA-256: 29ba3b8a745d8c94b006d7041e37f852c12d238e1071b7b4bd5d0a950e83c03d
//!
//! To refresh, check the asset digest and compare `providers[slug].models`
//! by exact chat `id`, `context_window`, `max_output` and Anthropic's
//! `effort_levels` and `thinking.adaptive`. `thinking.enabled` there means
//! support for the manual mode, not the default. Sparse lists (notably
//! OpenAI) and stale rows (Groq, MiniMax, StepFun) need vendor sources.
//! The tables cite the supplements reviewed 2026-12-24. Recheck aliases,
//! accepted combinations and transport limits before updating the pin.

use std::num::NonZeroU32;
use std::sync::LazyLock;

use runvil_types::ControlSupport::{Supported, Unsupported, WithoutThinking};
use runvil_types::ThinkingMode::{Always, Never, Switchable};
use runvil_types::{
    ContextKind, ModelControls, ModelInfo, ModelKind, Temperature, ThinkingMode, ThinkingOn,
};

use crate::Dialect;

mod compatible;
mod native;

#[cfg(test)]
#[path = "profiles-tests.rs"]
mod tests;

/// Applies built-in chat facts for a canonical provider slug, its built-in
/// API and the exact upstream name in `info.id`. The local server namespace
/// need not match the provider. Unknown routes and other workloads are unchanged.
///
/// Call only for the built-in API version, before overlaying endpoint data
/// and local limits. This function does no discovery or network I/O.
pub fn apply_profile(provider: &str, dialect: Dialect, info: &mut ModelInfo) {
    if info.kind.is_some_and(|kind| kind != ModelKind::Chat) {
        return;
    }
    // The same deployments have different tool restrictions on Chat Completions.
    let responses = dialect == Dialect::OpenAiResponses && provider == "openai";
    let route_dialect = if responses { Dialect::OpenAi } else { dialect };
    let Some(profile) = ROUTES
        .iter()
        .find(|route| route.provider == provider && route.dialect == route_dialect)
        .and_then(|route| {
            route
                .models
                .iter()
                .find(|row| row.ids.contains(&info.id.name()))
        })
    else {
        return;
    };
    info.kind = Some(ModelKind::Chat);
    info.provider = Some(provider.to_owned());
    info.context = profile.context;
    info.max_output = profile.output;
    info.thinking = Some(profile.mode);
    info.adaptive_thinking = profile.adaptive;
    info.effort_levels = profile.levels.iter().map(|s| (*s).to_owned()).collect();
    info.default_effort = profile.default.map(str::to_owned);
    info.controls.clone_from(&profile.controls);
    if responses && info.controls.tools == WithoutThinking {
        info.controls.tools = Supported;
    }
}

static ROUTES: LazyLock<Vec<Route>> = LazyLock::new(|| {
    vec![
        Route {
            provider: "gemini",
            dialect: Dialect::Gemini,
            models: native::gemini(),
        },
        Route {
            provider: "anthropic",
            dialect: Dialect::Anthropic,
            models: native::anthropic(),
        },
        chat("openai", native::openai()),
        chat("openrouter", compatible::openrouter()),
        chat("qwen", compatible::qwen()),
        chat("xai", compatible::xai()),
        chat("deepseek", compatible::deepseek()),
        chat("mistral", compatible::mistral()),
        chat("cohere", compatible::cohere()),
        chat("moonshot", compatible::moonshot()),
        chat("minimax", compatible::minimax()),
        chat("groq", compatible::groq()),
        chat("stepfun", compatible::stepfun()),
    ]
});

struct Route {
    provider: &'static str,
    dialect: Dialect,
    models: Vec<Profile>,
}

fn chat(provider: &'static str, models: Vec<Profile>) -> Route {
    Route {
        provider,
        dialect: Dialect::OpenAi,
        models,
    }
}

type Names = &'static [&'static str];
const STANDARD: Names = &["low", "medium", "high"];
const EXTENDED: Names = &["low", "medium", "high", "xhigh"];
const FULL: Names = &["low", "medium", "high", "xhigh", "max"];

struct Profile {
    ids: Names,
    context: Option<NonZeroU32>,
    output: Option<NonZeroU32>,
    mode: ThinkingMode,
    adaptive: bool,
    levels: Names,
    default: Option<&'static str>,
    controls: ModelControls,
}

fn model(ids: Names, mode: ThinkingMode) -> Profile {
    Profile {
        ids,
        context: None,
        output: None,
        mode,
        adaptive: false,
        levels: &[],
        default: None,
        controls: ModelControls::default(),
    }
}

#[expect(
    clippy::expect_used,
    reason = "only catalog literals, checked by the route fixtures"
)]
fn tokens(n: u32) -> NonZeroU32 {
    NonZeroU32::new(n).expect("positive profile limit")
}

impl Profile {
    fn context(mut self, window: u32) -> Self {
        self.context = Some(tokens(window));
        self
    }

    fn limits(mut self, window: u32, output: u32) -> Self {
        self.output = Some(tokens(output));
        self.context(window)
    }

    fn effort(mut self, levels: Names, default: Option<&'static str>) -> Self {
        self.levels = levels;
        self.default = default;
        self
    }

    fn budget(mut self, min: u32, max: u32) -> Self {
        self.controls.budget_range = Some(tokens(min)..=tokens(max));
        self
    }

    fn controls(mut self, set: impl FnOnce(&mut ModelControls)) -> Self {
        set(&mut self.controls);
        self
    }
}
