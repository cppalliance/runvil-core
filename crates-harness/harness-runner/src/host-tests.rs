//! Tests for `Host::parse` and `HostBuilder::build`.

use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::sync::Arc;

use runvil_engine::Prompt;
use runvil_plugin::{Pack, PackInfo, ToolContext};
use runvil_types::{
    BoxFuture, Error, ErrorCode, ErrorFact, PackId, SourceSpan, ToolDescriptor, ToolOutput,
};
use serde_json::Value;

use super::{Host, HostBuilder};
use crate::prompt_finders::PromptSet;

struct Idle;

impl Pack for Idle {
    fn tools(&self) -> Vec<ToolDescriptor> {
        Vec::new()
    }

    fn call<'a>(
        &'a self,
        _cx: ToolContext<'a>,
        _args: Value,
    ) -> BoxFuture<'a, Result<ToolOutput, Error>> {
        Box::pin(async {
            Err(Error::from_text(
                ErrorCode::ToolOther,
                "idle answers no call",
            ))
        })
    }
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "the PackFactory signature fixes the return type"
)]
fn builds(_id: &PackId) -> Result<Arc<dyn Pack>, Error> {
    Ok(Arc::new(Idle))
}

fn fails(_id: &PackId) -> Result<Arc<dyn Pack>, Error> {
    Err(Error::from_text(
        ErrorCode::ToolOther,
        "the broken backend is down",
    ))
}

fn host(sources: &[(&str, String)]) -> Arc<Host> {
    let sources: BTreeMap<String, String> = sources
        .iter()
        .map(|(name, source)| ((*name).to_owned(), source.clone()))
        .collect();
    let finder = move |name: &str| {
        sources
            .get(name)
            .cloned()
            .ok_or_else(|| missing_prompt(name))
    };
    Host::builder(Arc::new(finder))
        .with_rust_plugin(|packs| {
            packs.insert(PackInfo::new("acme/kit"), builds).unwrap();
            packs.insert(PackInfo::new("acme/broken"), fails).unwrap();
            packs
                .insert_unavailable(
                    PackInfo::new("acme/offline"),
                    Error::from_text(ErrorCode::ToolOther, "offline takes no configuration"),
                )
                .unwrap();
            Ok(())
        })
        .build()
}

fn builder() -> HostBuilder {
    Host::builder(Arc::new(PromptSet::new()))
}

fn fqns(host: &Host) -> Vec<&str> {
    host.packs().map(|info| info.fqn.as_ref()).collect()
}

fn missing_prompt(name: &str) -> Error {
    let code = ErrorCode::NotFound;
    Error::new(code, format!("no prompt named {name}"), code.prose())
}

fn declaring(uses: &str) -> String {
    format!(
        "---\nname: research\ndescription: d\nrunvil: 0\n{uses}---\n\n\
         ## Only\n\nDone.\n"
    )
}

#[test]
fn host_parse_accepts_installed_or_factory_refusing_packs_and_links_graphs() {
    for uses in ["uses:\n  - acme/kit\n", "uses:\n  - acme/broken\n"] {
        let h = host(&[("research.md", declaring(uses))]);
        let prompt = h.parse("research.md").expect("parses");
        assert_eq!(prompt.file(), "research.md");
        assert_eq!(prompt.frontmatter().name(), "research");
    }

    let h = host(&[
        (
            "research.md",
            declaring("uses:\n  - acme/kit\nprompts: [review.md]\n"),
        ),
        (
            "review.md",
            declaring("uses:\n  - acme/broken\nprompts: [research.md]\n"),
        ),
    ]);
    let prompt = h.parse("research.md").expect("cyclic linked prompts parse");
    let linked: Vec<&str> = prompt.linked().map(|linked| linked.file()).collect();
    assert_eq!(linked, ["review.md"]);
}

#[test]
fn concurrent_requests_resolve_root_and_links_with_their_own_finder() {
    let h = host(&[("research.md", declaring(""))]);
    let barrier = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        for label in ["first", "second"] {
            let h = &h;
            let barrier = &barrier;
            scope.spawn(move || {
                let finder = |name: &str| match name {
                    "research.md" => {
                        barrier.wait();
                        Ok(declaring("prompts: [review.md]\n").replace("research", label))
                    }
                    "review.md" => Ok(declaring("").replace("research", label)),
                    _ => Err(missing_prompt(name)),
                };
                let prompt = h.parse_with(&finder, "research.md").unwrap();
                assert_eq!(prompt.frontmatter().name(), label);
                assert_eq!(prompt.linked().next().unwrap().frontmatter().name(), label);
            });
        }
    });
    assert_eq!(
        h.parse("research.md").unwrap().frontmatter().name(),
        "research"
    );
}

#[test]
fn host_parse_refuses_uninstalled_and_unavailable_packs_across_single_and_diamond_linked_prompts() {
    for (label, sources, expected_msg) in [
        (
            "uninstalled pack",
            vec![(
                "research.md",
                declaring("uses:\n  - acme/kit\n  - acme/gone\n"),
            )],
            "the environment cannot satisfy this prompt:\n\
             - gone is unavailable: acme/gone is not installed",
        ),
        (
            "inserted unavailable pack",
            vec![("research.md", declaring("uses:\n  - acme/offline\n"))],
            "the environment cannot satisfy this prompt:\n\
             - offline is unavailable: offline takes no configuration",
        ),
        (
            "linked prompt refusals deduplicated",
            vec![
                (
                    "research.md",
                    declaring("uses:\n  - acme/gone\nprompts: [review.md]\n"),
                ),
                (
                    "review.md",
                    declaring("uses:\n  - acme/kit\n  - acme/offline\n  - acme/gone\n  - web\n"),
                ),
            ],
            "the environment cannot satisfy this prompt:\n\
             - gone is unavailable: acme/gone is not installed\n\
             - review.md: offline is unavailable: offline takes no configuration\n\
             - review.md: web is unavailable: runvil/web is not installed",
        ),
        (
            "diamond linked graph reports leaf refusal once",
            vec![
                ("research.md", declaring("prompts: [b.md, c.md]\n")),
                ("b.md", declaring("prompts: [d.md]\n")),
                ("c.md", declaring("prompts: [d.md]\n")),
                ("d.md", declaring("uses:\n  - acme/gone\n")),
            ],
            "the environment cannot satisfy this prompt:\n\
             - d.md: gone is unavailable: acme/gone is not installed",
        ),
    ] {
        let h = host(&sources);
        let error = h.parse("research.md").expect_err(label);
        assert_eq!(
            error.code,
            ErrorCode::RequirementsUnmet,
            "{label}: {error:?}"
        );
        assert_eq!(error.message, expected_msg, "{label}");
    }
}

#[test]
fn finder_and_syntax_failures_propagate_before_uses_checks() {
    // Missing root prompt
    let h = host(&[]);
    assert_eq!(h.parse("absent.md"), Err(missing_prompt("absent.md")));

    // A missing linked prompt points to the `prompts:` line.
    let h = host(&[("research.md", declaring("prompts: [absent.md]\n"))]);
    let mut expected = missing_prompt("absent.md");
    expected.at = Some(SourceSpan::line(
        "research.md",
        NonZeroU32::new(5).expect("5 is non-zero"),
    ));
    assert_eq!(h.parse("research.md"), Err(expected));

    // Syntax error returned before `uses:` check
    let bad_source = declaring("uses:\n  - acme/gone\n").replace("## Only", "##");
    let expected = Prompt::parse(&|_: &str| Ok(bad_source.clone()), "research.md")
        .expect_err("empty heading fails to parse");
    let h = host(&[("research.md", bad_source)]);
    assert_eq!(h.parse("research.md"), Err(expected));
}

#[test]
fn host_builder_runs_plugins_in_order_and_records_plugin_reports() {
    let bare = builder().build();
    assert_eq!(fqns(&bare), ["runvil/subagents", "runvil/user"]);
    assert!(bare.plugin_reports().is_empty());

    let ordered = builder()
        .with_rust_plugin(|packs| packs.insert(PackInfo::new("acme/web"), builds))
        .with_rust_plugin(|packs| packs.insert(PackInfo::new("runvil/web"), builds))
        .build();
    assert_eq!(
        fqns(&ordered),
        ["acme/web", "runvil/subagents", "runvil/user"]
    );
    let [first, second] = ordered.plugin_reports() else {
        panic!("expected two reports");
    };
    assert!(first.plugins().is_empty() && first.failures().is_empty());
    let [refusal] = second.failures() else {
        panic!("expected one refusal");
    };
    assert_eq!(
        refusal.facts.get(&ErrorFact::Reason),
        Some(&Value::from("pack_id_taken"))
    );
    assert_eq!(
        refusal.message,
        "Pack `runvil/web` cannot take the Pack id web, which `acme/web` holds"
    );

    let failure = Error::from_text(ErrorCode::ToolOther, "the kit's second Pack has no backend");
    let returned = failure.clone();
    let partial = builder()
        .with_rust_plugin(move |packs| {
            packs.insert(PackInfo::new("acme/kit"), builds)?;
            Err(returned)
        })
        .build();
    assert_eq!(
        fqns(&partial),
        ["acme/kit", "runvil/subagents", "runvil/user"]
    );
    let [report] = partial.plugin_reports() else {
        panic!("expected one report");
    };
    assert!(report.plugins().is_empty());
    assert_eq!(report.failures(), [failure]);

    assert_eq!(
        fqns(&host(&[])),
        [
            "acme/broken",
            "acme/kit",
            "acme/offline",
            "runvil/subagents",
            "runvil/user",
        ]
    );
}

#[test]
fn host_parse_logs_the_actual_outcome_at_debug_level() {
    use std::fmt;
    use std::sync::Mutex;

    struct Messages(Arc<Mutex<Vec<String>>>);

    struct MessageVisitor(Option<String>);

    impl tracing::field::Visit for MessageVisitor {
        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
            if field.name() == "message" {
                self.0 = Some(value.to_owned());
            }
        }

        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn fmt::Debug) {
            if field.name() == "message" {
                self.0 = Some(format!("{value:?}"));
            }
        }
    }

    impl tracing::Subscriber for Messages {
        fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
            true
        }

        fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }

        fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

        fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

        fn event(&self, event: &tracing::Event<'_>) {
            let mut visitor = MessageVisitor(None);
            event.record(&mut visitor);
            if let Some(message) = visitor.0 {
                self.0.lock().unwrap().push(message);
            }
        }

        fn enter(&self, _span: &tracing::span::Id) {}

        fn exit(&self, _span: &tracing::span::Id) {}
    }

    let capture = |sources: &[(&str, String)], name: &str| {
        let messages = Arc::new(Mutex::new(Vec::new()));
        let subscriber = Messages(Arc::clone(&messages));
        let h = host(sources);
        let outcome = tracing::subscriber::with_default(subscriber, || h.parse(name));
        let logged = messages.lock().unwrap().clone();
        (outcome.is_ok(), logged)
    };

    assert_eq!(
        capture(&[("ok.md", declaring("uses:\n  - acme/kit\n"))], "ok.md"),
        (true, vec!["prompt parsed".to_owned()])
    );
    assert_eq!(
        capture(
            &[("refused.md", declaring("uses:\n  - acme/gone\n"))],
            "refused.md",
        ),
        (
            false,
            vec!["prompt refused for missing or unavailable packs".to_owned()],
        )
    );
    assert_eq!(
        capture(&[], "missing.md"),
        (false, vec!["prompt failed to parse".to_owned()])
    );
}

#[test]
fn host_help_on_selected_build_shows_only_selected_plugins_and_builtins() {
    use runvil_plugin_sdk as sdk;

    struct Alpha;
    impl sdk::Plugin for Alpha {
        const NAME: &'static str = "alpha";
        const VERSION: &'static str = "1.0.0";
        const PACKS: &'static [sdk::PackInfo] = &[sdk::PackInfo::new("acme/alpha")];
        fn load() -> Result<Self, sdk::Refusal> {
            Ok(Self)
        }
    }

    struct Beta;
    impl sdk::Plugin for Beta {
        const NAME: &'static str = "beta";
        const VERSION: &'static str = "1.0.0";
        const PACKS: &'static [sdk::PackInfo] = &[sdk::PackInfo::new("acme/beta")];
        fn load() -> Result<Self, sdk::Refusal> {
            Ok(Self)
        }
    }

    let (set, _) = crate::PluginSet::builder()
        .with_plugin(sdk::entry::<Alpha>)
        .with_plugin(sdk::entry::<Beta>)
        .with_rust_plugin(|packs| packs.insert(PackInfo::new("rust/extra"), builds))
        .build();

    // Pre-attachment `help(&set, ...)` shows all three Packs.
    let full_index = crate::help(&set, &[]).expect("full help index");
    assert!(full_index.contains("`acme/alpha`"));
    assert!(full_index.contains("`acme/beta`"));
    assert!(full_index.contains("`rust/extra`"));

    // Selected Host shows only `acme/alpha` plus the two built-in Packs.
    let mut selected = BTreeMap::new();
    selected.insert("alpha".to_owned(), serde_json::json!({}));
    let host = builder()
        .with_plugins(set)
        .build_selected(&selected)
        .expect("selected Host builds");
    let host_index = host.help(&[]).expect("selected Host index");
    assert!(host_index.contains("`acme/alpha`"));
    assert!(host_index.contains("`runvil/subagents`"));
    assert!(host_index.contains("`runvil/user`"));
    assert!(!host_index.contains("`acme/beta`"));
    assert!(!host_index.contains("`rust/extra`"));
    assert!(host.help(&["beta".into()]).is_err());
}
