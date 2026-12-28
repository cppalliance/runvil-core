//! Tests for `Host::parse` and `HostBuilder::build`.

use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::sync::Arc;

use runvil_engine::Prompt;
use runvil_plugin_sdk as sdk;
use runvil_types::{Error, ErrorCode, ErrorFact, SourceSpan};

use super::{Host, HostBuilder};
use crate::prompt_finders::PromptSet;

struct Kit;
impl sdk::Plugin for Kit {
    const NAME: &'static str = "kit";
    const VERSION: &'static str = "1";
    const PACKS: &'static [sdk::PackInfo] = &[
        sdk::PackInfo::new("acme/kit"),
        sdk::PackInfo::new("acme/broken"),
    ];
    fn load(_: &str) -> Result<Self, sdk::Refusal> {
        Ok(Self)
    }
    fn new_pack(&self, pack: &str, _: &str) -> Result<Box<dyn sdk::Pack>, sdk::Refusal> {
        if pack == "acme/broken" {
            return Err(sdk::Refusal::new("the broken backend is down"));
        }
        Ok(Box::new(Self))
    }
}
impl sdk::Pack for Kit {
    fn tools(&self) -> Vec<sdk::ToolInfo> {
        Vec::new()
    }
    fn call<'a>(
        &'a self,
        _: sdk::ToolCall<'a>,
    ) -> sdk::BoxFuture<'a, Result<sdk::ToolOutput, sdk::ToolError>> {
        Box::pin(async { Err(sdk::ToolError::new(sdk::ToolErrorKind::Other, "idle")) })
    }
}
struct Offline;
impl sdk::Plugin for Offline {
    const NAME: &'static str = "offline";
    const VERSION: &'static str = "1";
    const PACKS: &'static [sdk::PackInfo] = &[sdk::PackInfo::new("acme/offline")];
    fn load(_: &str) -> Result<Self, sdk::Refusal> {
        Ok(Self)
    }
    fn attach_host(&self, _: &str) -> Result<Option<Box<dyn sdk::PluginHost>>, sdk::Refusal> {
        Err(sdk::Refusal::new("offline takes no configuration"))
    }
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
        .with_plugin(sdk::entry::<Kit>)
        .with_plugin(sdk::entry::<Offline>)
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
fn host_parse_accepts_installed_or_creation_refusing_packs_and_links_graphs() {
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
fn version_checks_use_one_snapshot_of_a_cyclic_diamond_before_pack_checks() {
    let host = builder().build();
    let sources = std::sync::Mutex::new(BTreeMap::from([
        (
            "root.md",
            declaring("prompts: [b.md, c.md]\nuses: [gone]\n"),
        ),
        ("b.md", declaring("prompts: [leaf.md]\n")),
        ("c.md", declaring("prompts: [leaf.md]\n")),
        (
            "leaf.md",
            declaring("prompts: [root.md]\n").replace("runvil: 0", "runvil: 3"),
        ),
    ]));
    let finder = |name: &str| Ok(sources.lock().unwrap().remove(name).expect("read once"));
    let error = host.parse_with(&finder, "root.md").unwrap_err();
    assert!(sources.lock().unwrap().is_empty());
    assert_eq!(error.code, ErrorCode::UnsupportedVersion);
    assert_eq!(
        error.at,
        Some(SourceSpan::line("leaf.md", NonZeroU32::new(4).unwrap()))
    );
}

#[test]
fn version_checks_distinguish_missing_and_malformed_declarations() {
    for value in ["null", "", "-1", "0.1", "later"] {
        let source = declaring("").replace("runvil: 0", &format!("runvil: {value}"));
        let error = host(&[("root.md", source)]).parse("root.md").unwrap_err();
        assert_eq!(error.code, ErrorCode::FrontmatterInvalid, "{value}");
    }
    let source = declaring("").replace("runvil: 0\n", "");
    let prompt = Prompt::parse(&move |_: &str| Ok(source.clone()), "root.md").unwrap();
    let error = builder().build().check_prompt(&prompt).unwrap_err();
    assert_eq!(error.code, ErrorCode::StructureInvalid);
    assert_eq!(error.facts[&ErrorFact::Path], "root.md");
    assert!(error.prose.contains("runvil: 0"));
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
            "attachment refused",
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
        assert_eq!(error.facts[&ErrorFact::Reason], "packs_unavailable");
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
fn shared_hosts_without_a_default_finder_accept_request_prompts() {
    let (set, _) = crate::PluginSet::builder().build();
    let host = Host::from_plugins(set).build_selected(&[]).unwrap();
    assert_eq!(fqns(&host), ["runvil/subagents", "runvil/user"]);
    let missing = host.parse("research.md").unwrap_err();
    assert_eq!(missing.code, ErrorCode::NotFound);
    assert_eq!(missing.facts[&ErrorFact::Name], "research.md");
    host.parse_with(&|_: &str| Ok(declaring("")), "research.md")
        .unwrap();
}

// Inherent methods take precedence over these zero-argument probes. Adding
// a mixed-mode method breaks compilation here, without compiling doctests.
#[test]
// lint-allow(smoke-test): compile-time proof that inherent methods do not shadow probe traits
fn builders_exclude_the_other_modes_methods() {
    trait PrivateProbe: Sized {
        fn build_selected(self) {}
        fn with_plugins(self) {}
    }
    trait SharedProbe: Sized {
        fn with_plugin(self) {}
        fn with_plugin_dir(self) {}
        fn with_plugin_file(self) {}
    }
    impl PrivateProbe for HostBuilder {}
    impl SharedProbe for super::SharedHostBuilder {}

    builder().build_selected();
    builder().with_plugins();
    let (set, _) = crate::PluginSet::builder().build();
    Host::from_plugins(Arc::clone(&set)).with_plugin();
    Host::from_plugins(Arc::clone(&set)).with_plugin_dir();
    Host::from_plugins(set).with_plugin_file();
}

#[test]
fn host_builder_runs_plugins_in_order_and_records_plugin_reports() {
    struct Web;
    impl sdk::Plugin for Web {
        const NAME: &'static str = "web";
        const VERSION: &'static str = "1";
        const PACKS: &'static [sdk::PackInfo] = &[sdk::PackInfo::new("acme/web")];
        fn load(_: &str) -> Result<Self, sdk::Refusal> {
            Ok(Self)
        }
    }
    struct Partial;
    impl sdk::Plugin for Partial {
        const NAME: &'static str = "partial";
        const VERSION: &'static str = "1";
        const PACKS: &'static [sdk::PackInfo] = &[
            sdk::PackInfo::new("acme/kit"),
            sdk::PackInfo::new("runvil/web"),
        ];
        fn load(_: &str) -> Result<Self, sdk::Refusal> {
            Ok(Self)
        }
    }
    let bare = builder().build();
    assert_eq!(fqns(&bare), ["runvil/subagents", "runvil/user"]);
    assert!(bare.plugin_reports().is_empty());

    let ordered = builder()
        .with_plugin(sdk::entry::<Web>)
        .with_plugin(sdk::entry::<Partial>)
        .build();
    assert_eq!(
        fqns(&ordered),
        ["acme/kit", "acme/web", "runvil/subagents", "runvil/user"]
    );
    let [first, second] = ordered.plugin_reports() else {
        panic!("expected two reports")
    };
    assert_eq!(first.plugins()[0].name(), "web");
    assert!(first.failures().is_empty());
    assert_eq!(second.plugins()[0].name(), "partial");
    let [refusal] = second.failures() else {
        panic!("expected one refusal")
    };
    assert_eq!(refusal.facts[&ErrorFact::Reason], "pack");
    assert_eq!(refusal.facts[&ErrorFact::Name], "runvil/web");
    assert!(refusal.to_string().contains("acme/web"));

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
fn host_help_on_selected_build_shows_only_selected_plugins_and_builtins() {
    struct Alpha;
    impl sdk::Plugin for Alpha {
        const NAME: &'static str = "alpha";
        const VERSION: &'static str = "1.0.0";
        const PACKS: &'static [sdk::PackInfo] = &[sdk::PackInfo::new("acme/alpha")];
        fn load(_resources: &str) -> Result<Self, sdk::Refusal> {
            Ok(Self)
        }
    }

    struct Beta;
    impl sdk::Plugin for Beta {
        const NAME: &'static str = "beta";
        const VERSION: &'static str = "1.0.0";
        const PACKS: &'static [sdk::PackInfo] = &[sdk::PackInfo::new("acme/beta")];
        fn load(_resources: &str) -> Result<Self, sdk::Refusal> {
            Ok(Self)
        }
    }

    let (set, _) = crate::PluginSet::builder()
        .with_plugin(sdk::entry::<Alpha>)
        .with_plugin(sdk::entry::<Beta>)
        .with_plugin(sdk::entry::<Offline>)
        .build();

    // Pre-attachment `help(&set, ...)` shows all three Packs.
    let full_index = crate::help(&set, &[]).expect("full help index");
    assert!(full_index.contains("`acme/alpha`"));
    assert!(full_index.contains("`acme/beta`"));
    assert!(full_index.contains("`acme/offline`"));

    // Selected Host shows only `acme/alpha` plus the two built-in Packs.
    let selected = ["alpha".to_owned()];
    let host = Host::from_plugins(set)
        .build_selected(&selected)
        .expect("selected Host builds");
    let host_index = host.help(&[]).expect("selected Host index");
    assert!(host_index.contains("`acme/alpha`"));
    assert!(host_index.contains("`runvil/subagents`"));
    assert!(host_index.contains("`runvil/user`"));
    assert!(!host_index.contains("`acme/beta`"));
    assert!(!host_index.contains("`acme/offline`"));
    assert!(host.help(&["beta".into()]).is_err());
}
