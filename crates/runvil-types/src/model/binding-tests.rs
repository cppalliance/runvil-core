//! Model aliases and catalog defaults.

use super::*;
use crate::ThinkingSupport;

fn ctx(window: u32) -> NonZeroU32 {
    NonZeroU32::new(window).expect("test context window is non-zero")
}

fn test_id(name: &str) -> ModelId {
    ModelId::new("test", name).expect("test model alias is valid")
}

fn role_target(name: &str) -> ModelTarget {
    ModelTarget::role(ModelRole::new(name).expect("test role name is valid"))
}

fn binding(alias: &str) -> ModelBinding {
    ModelBinding::new(
        role_target(alias),
        "a model",
        test_id(alias),
        ModelBindingOptions::new(),
        ctx(8_192),
    )
}

#[track_caller]
fn window(tokens: u32) -> NonZeroU32 {
    NonZeroU32::new(tokens).expect("a fixture window is non-zero")
}

#[test]
fn is_alias_follows_the_alias_grammar() {
    let len_63 = "z".repeat(63);
    let len_64 = "z".repeat(64);
    let len_65 = "a".repeat(65);
    for name in [
        "a",
        "A",
        "search",
        "web_fetch",
        "web-fetch2",
        "a_b-1",
        &len_63,
        &len_64,
    ] {
        assert!(is_alias(name), "{name:?} must be an alias");
    }
    for name in [
        "",
        "1search",
        "_search",
        "-search",
        "web fetch",
        "web.fetch",
        "web/fetch",
        "\u{e9}",
        &len_65,
    ] {
        assert!(!is_alias(name), "{name:?} must not be an alias");
    }
}

#[test]
fn a_model_set_compares_as_a_total_equivalence() {
    fn assert_eq_impl<T: Eq>() {}
    assert_eq_impl::<SamplingTemperature>();
    assert_eq_impl::<ModelBindingOptions>();
    assert_eq_impl::<ModelBinding>();
    assert_eq_impl::<ModelBindings>();
}

#[test]
fn render_info_returns_the_catalog_info_a_binding_holds_through_with_invocation() {
    let info = ModelDescriptor::new(
        ModelId::new("test", "catalog-model").expect("a fixture model id"),
        "The catalog's description",
        window(65_536),
        ThinkingSupport::Switchable,
    )
    .with_provider("acme");
    let binding = ModelBinding::new(
        role_target("writer"),
        "The role's description",
        info.id().clone(),
        ModelBindingOptions::new(),
        window(4096),
    )
    .with_catalog_info(info.clone());
    assert_eq!(binding.render_info(), info);
    let used = binding.with_invocation(ModelBindingOptions::new().with_thinking(Some(true)));
    assert_eq!(
        used.render_info(),
        info,
        "new request settings keep the catalog info"
    );
}

#[test]
fn a_binding_built_with_new_leaves_thinking_unknown() {
    let id = ModelId::new("test", "raw-model").expect("a fixture model id");
    let bare = ModelBinding::new(
        role_target("raw-model"),
        "raw-model",
        id.clone(),
        ModelBindingOptions::new(),
        window(8192),
    );
    let expected = ModelDescriptor::new(id, "raw-model", window(8192), None);
    assert_eq!(bare.render_info(), expected);
    assert_eq!(
        bare.with_provider("acme").render_info(),
        expected.with_provider("acme"),
        "the fallback names the binding's provider"
    );
}

#[test]
fn provider_prefers_the_catalog_and_falls_back_to_the_field() {
    let info = ModelDescriptor::new(
        ModelId::new("test", "catalog-model").expect("a fixture model id"),
        "The catalog's description",
        window(65_536),
        ThinkingSupport::Switchable,
    )
    .with_provider("acme");
    let from_catalog = ModelBinding::new(
        role_target("writer"),
        "The role's description",
        info.id().clone(),
        ModelBindingOptions::new(),
        window(4096),
    )
    .with_catalog_info(info.clone());
    assert_eq!(
        from_catalog.provider(),
        Some("acme"),
        "a held catalog's provider answers even when with_provider was never called"
    );
    let from_field = ModelBinding::new(
        role_target("writer"),
        "The role's description",
        ModelId::new("test", "field-model").expect("a fixture model id"),
        ModelBindingOptions::new(),
        window(4096),
    )
    .with_provider("acme");
    assert_eq!(
        from_field.provider(),
        Some("acme"),
        "a catalog-less binding still reports the provider its setter stored"
    );
    let both = ModelBinding::new(
        role_target("writer"),
        "The role's description",
        ModelId::new("test", "both-model").expect("a fixture model id"),
        ModelBindingOptions::new(),
        window(4096),
    )
    .with_provider("field-provider")
    .with_catalog_info(info);
    assert_eq!(
        both.provider(),
        Some("acme"),
        "the catalog outranks the field when a binding holds both, the order the accessor's docs state"
    );
}

#[test]
fn same_weights_different_invocation_compare_unequal_and_binding_keeps_context() {
    let id = test_id("analyst");
    let a = ModelBinding::new(
        role_target("cool"),
        "careful analysis",
        id.clone(),
        ModelBindingOptions::new()
            .with_temperature(Some(SamplingTemperature::new(0.0).expect("0.0 is valid")))
            .with_thinking(Some(false)),
        ctx(131_072),
    );
    let b = ModelBinding::new(
        role_target("warm"),
        "careful analysis",
        id,
        ModelBindingOptions::new()
            .with_temperature(Some(SamplingTemperature::new(0.7).expect("0.7 is valid")))
            .with_thinking(Some(false)),
        ctx(131_072),
    );
    assert_eq!(a.id(), b.id());
    assert_ne!(a.invocation(), b.invocation());

    let remote = ModelBinding::new(
        role_target("remote"),
        "a remote model",
        test_id("remote"),
        ModelBindingOptions::new(),
        ctx(64_000),
    );
    assert_eq!(remote.id().name(), "remote");
    assert_eq!(remote.context().map(NonZeroU32::get), Some(64_000));
}

#[test]
fn a_model_set_grows_by_push_and_finds_a_binding_by_alias() {
    let mut set = ModelBindings::default();
    assert!(set.bindings().is_empty());
    assert_eq!(set.binding("default"), None);
    set.push(binding("default"));
    set.push(binding("strong"));
    assert_eq!(
        set.bindings()
            .iter()
            .map(ModelBinding::alias)
            .collect::<Vec<_>>(),
        ["default", "strong"],
        "push keeps the order bindings were added"
    );
    assert_eq!(
        set.binding("strong").map(ModelBinding::alias),
        Some("strong")
    );
    assert_eq!(set.binding("fast"), None);
    let mut expected = ModelBindings::default();
    expected.push(binding("default"));
    expected.push(binding("strong"));
    assert_eq!(set, expected);
}

#[test]
fn model_binding_forwards_max_output_and_prefers_held_catalog() {
    let direct_limit = window(4_096);
    let catalog_limit = window(16_384);
    let standalone = binding("fast")
        .with_max_output(direct_limit)
        .with_provider("local");
    assert_eq!(standalone.max_output(), Some(direct_limit));
    assert_eq!(standalone.render_info().max_output(), Some(direct_limit));
    assert_eq!(standalone.render_info().provider(), Some("local"));

    let catalog_info = ModelDescriptor::new(
        test_id("fast"),
        "catalog model",
        window(32_768),
        ThinkingSupport::Switchable,
    )
    .with_max_output(catalog_limit)
    .with_provider("cloud");
    let with_catalog = standalone.with_catalog_info(catalog_info.clone());
    assert_eq!(
        with_catalog.max_output(),
        Some(catalog_limit),
        "held catalog max_output takes precedence over standalone field"
    );
    assert_eq!(with_catalog.render_info(), catalog_info);
}

#[test]
fn model_binding_tracks_role_and_catalog_targets_across_rebind() {
    let first = ModelDescriptor::new(
        ModelId::new("openai", "alpha").expect("valid id"),
        "Alpha",
        window(16_384),
        ThinkingSupport::Switchable,
    );
    let second = ModelDescriptor::new(
        ModelId::new("anthropic", "beta").expect("valid id"),
        "Beta",
        window(32_768),
        ThinkingSupport::Switchable,
    );

    let role = ModelRole::new("writer").expect("valid role");
    let anon = ModelBinding::anonymous(role.clone(), Some(true));
    assert_eq!(anon.target(), &ModelTarget::role(role.clone()));
    assert_eq!(anon.alias(), "writer");
    assert!(anon.deployment().is_none());

    let bound = anon.rebind(first.clone()).expect("role rebinds to first");
    assert_eq!(bound.target(), &ModelTarget::role(role.clone()));
    assert_eq!(bound.alias(), "writer");
    assert_eq!(bound.deployment(), Some(first.id()));

    let rebound = bound
        .rebind(second.clone())
        .expect("role rebinds to second");
    assert_eq!(rebound.target(), &ModelTarget::role(role));
    assert_eq!(rebound.alias(), "writer");
    assert_eq!(rebound.deployment(), Some(second.id()));

    let catalog = ModelBinding::catalog(first.clone());
    assert_eq!(catalog.target(), &ModelTarget::catalog(first.id().clone()));
    assert_eq!(catalog.alias(), "openai/alpha");
    assert_eq!(catalog.deployment(), Some(first.id()));
}
