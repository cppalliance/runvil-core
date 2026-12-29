//! A section entry's frozen sets: the section's offers, what the entry's
//! render is asked of them, the merge that builds the sets at the entry's
//! first loop round from each catalog Pack's tools per set, as the render
//! answered them, and the section's adhoc tools, plus the Engine's two
//! discovery tools beside a Dynamic Set, inside the scope validation
//! boundary pair, and the schema a round advertises each Static Set tool
//! under.

use std::collections::BTreeSet;
use std::sync::Arc;

use runvil_engine_types::emitter::Emitter;
use runvil_engine_types::event_lifecycle;
use runvil_engine_types::tools::ToolCatalog;
use runvil_lua::{OfferMode, OfferedTool, RenderedTools, SectionVm, ToolBinding, ToolSet};
use runvil_tools::{BoundTool, ToolSet as ModelToolSet};
use runvil_types::{PackId, ToolDescriptor, ToolId};
use serde::Serialize;
use serde_json::Value;

use crate::execute::PackToolSets;
use crate::{Result, error};

/// One Pack's tools for `set`, to change.
fn set_mut<T>(sets: &mut PackToolSets<T>, set: OfferMode) -> &mut Vec<T> {
    match set {
        OfferMode::Static => &mut sets.static_set,
        OfferMode::Dynamic => &mut sets.dynamic_set,
    }
}

/// A section's offers, as its render and its merge read them: the tools
/// each set's offers name, in offer order, and each catalog Pack those
/// tools come from, once, in the order the section first offered one of
/// its tools, into either set.
#[derive(Debug)]
pub(super) struct SectionOffers {
    static_tools: Vec<OfferedTool>,
    dynamic_tools: Vec<OfferedTool>,
    /// Each catalog Pack the offers name, once, in the order the section
    /// first offered one of its tools, into either set. This is the only
    /// copy of that order: [`offered_packs`] takes each Pack's slot from
    /// it, so nothing else may produce or reorder the sequence.
    packs: Vec<PackId>,
}

impl SectionOffers {
    /// Expands the live offers before the section freezes its tools.
    pub(super) fn read(vm: &SectionVm) -> Result<Self> {
        let static_tools = vm.current_static_set()?;
        let dynamic_tools = vm.current_dynamic_set(&static_tools)?;
        let packs = vm.current_catalog_packs()?;
        Ok(Self {
            static_tools,
            dynamic_tools,
            packs,
        })
    }
}

#[cfg(test)]
impl SectionOffers {
    /// The offers of a section that made every offer of `static_tools`
    /// before any offer of `dynamic_tools`.
    pub(super) fn static_first(
        static_tools: &[OfferedTool],
        dynamic_tools: &[OfferedTool],
    ) -> Self {
        let mut packs: Vec<PackId> = Vec::new();
        for tool in static_tools.iter().chain(dynamic_tools) {
            if let OfferedTool::Catalog(id, _) = tool
                && !packs.iter().any(|pack| pack.contains(id))
            {
                packs.push(id.pack());
            }
        }
        Self {
            static_tools: static_tools.to_vec(),
            dynamic_tools: dynamic_tools.to_vec(),
            packs,
        }
    }
}

/// Each catalog Pack `offers` names in `SectionOffers::packs` order, with
/// the catalog tools offered from it into each set, in offer order: what a
/// render is asked.
pub(super) fn offered_packs(offers: &SectionOffers) -> Vec<PackToolSets<ToolDescriptor>> {
    group_packs(offers, ToolDescriptor::clone)
}

/// Validation reads the same groups as the render request, but borrows
/// the descriptors and their schemas until the answer has been checked.
fn validation_packs(offers: &SectionOffers) -> Vec<PackToolSets<&ToolDescriptor>> {
    group_packs(offers, std::convert::identity)
}

fn group_packs<'a, T>(
    offers: &'a SectionOffers,
    descriptor: impl Fn(&'a ToolDescriptor) -> T,
) -> Vec<PackToolSets<T>> {
    let mut packs: Vec<PackToolSets<T>> = offers
        .packs
        .iter()
        .map(|pack| PackToolSets::new(pack.clone(), Vec::new(), Vec::new()))
        .collect();
    for (set, tools) in [
        (OfferMode::Static, &offers.static_tools),
        (OfferMode::Dynamic, &offers.dynamic_tools),
    ] {
        for tool in tools {
            let OfferedTool::Catalog(id, info) = tool else {
                continue;
            };
            if let Some(slot) = packs.iter_mut().find(|held| held.pack.contains(id)) {
                set_mut(slot, set).push(descriptor(info));
            }
        }
    }
    packs
}

/// Builds a section entry's frozen sets with [`merge_tool_sets`] inside
/// the validation boundary pair, reported through `emitter` under
/// `section`.
///
/// # Errors
/// Returns the merge's error.
pub(super) fn freeze_tool_sets(
    offers: &SectionOffers,
    rendered: Vec<PackToolSets<ToolDescriptor>>,
    catalog: &ToolCatalog,
    emitter: &Emitter,
    section: &str,
) -> Result<RenderedTools> {
    emitter.report(section, event_lifecycle::TOOL_SCOPE_VALIDATION_STARTED);
    let result = merge_tool_sets(offers, rendered, catalog);
    emitter.report(
        section,
        if result.is_ok() {
            event_lifecycle::TOOL_SCOPE_VALIDATION_SUCCEEDED
        } else {
            event_lifecycle::TOOL_SCOPE_VALIDATION_FAILED
        },
    );
    result
}

#[derive(Serialize)]
struct FrozenBinding<'a> {
    id: &'a ToolId,
    alias: &'a str,
    vendor: Option<&'a str>,
    script_callable: bool,
    stop: bool,
    #[serde(flatten)]
    info: &'a ToolDescriptor,
}

#[derive(Serialize)]
struct FrozenTools<'a> {
    entry: &'a str,
    static_set: Vec<FrozenBinding<'a>>,
    dynamic_set: Vec<FrozenBinding<'a>>,
}

/// Projects the bindings of the issued round, after shadowing, catalog
/// flag restoration and discovery tool insertion. A render can add a tool
/// outside the catalog even when its `model_only_call` flag is false.
pub(super) fn frozen_tools<'a>(
    entry: &str,
    rendered: &'a RenderedTools,
    tools: &'a ToolSet,
) -> Result<Value> {
    let set = |bindings: &'a [BoundTool]| {
        bindings
            .iter()
            .map(|bound| {
                let info = bound.descriptor();
                FrozenBinding {
                    id: bound.id(),
                    alias: bound.wire_name(),
                    vendor: tools.vendor_for(bound.id()),
                    script_callable: info.pack() == Some("adhoc")
                        || (!info.model_only_call && tools.catalog().get(bound.id()).is_some()),
                    stop: rendered.is_stop(bound.id()),
                    info,
                }
            })
            .collect()
    };
    serde_json::to_value(FrozenTools {
        entry,
        static_set: set(rendered.static_set()),
        dynamic_set: set(rendered.dynamic_set()),
    })
    .map_err(|cause| {
        error::make_internal_error("the section's frozen tools failed to serialize")
            .with_cause(&cause)
    })
}

/// One tool laid into a set before the rules run: its binding, and whether
/// it is an adhoc tool.
struct Laid {
    binding: ToolBinding,
    adhoc: bool,
}

/// Merges a section entry's offers into its frozen sets.
///
/// `offers` holds each set's offers in offer order, and `rendered` is
/// each catalog Pack's tools per set, as a render answers them. Each set
/// keeps offer order: a Pack's rendered tools sit as one block where that
/// Pack's first tool was offered into the set, in the order they arrive,
/// and an adhoc tool keeps its own place. The rules run in this order:
///
/// - The render answered what [`offered_packs`] asks of these offers: the
///   same Packs in the same order, with no tool for a set a Pack was not
///   offered into. Every rendered tool's id starts with its Pack's id, a
///   rendered run catalog tool is one the section offered in that set and
///   keeps the parameters it was offered with, and a tool repeated within
///   a set keeps its first copy. Each tool binds under its wire name, and
///   a catalog id keeps the catalog's flags and output kind, so a render
///   changes only a catalog tool's wire name and description, while a
///   model-only tool binds with the flags its render gave it.
/// - Within a set, a Pack tool whose wire name an adhoc tool of that set
///   takes is dropped.
/// - A Dynamic Set tool whose id the Static Set holds is dropped.
/// - When the Dynamic Set still holds a tool, the two discovery tools
///   join the end of the Static Set.
/// - A wire name used twice across both sets fails the merge.
/// - Every tool must have a valid wire name and an object parameter
///   schema.
///
/// # Errors
/// Returns a `ToolSetsInvalid` failure naming the rule and the Packs or
/// tools that broke it, or a `ToolSchemaInvalid` failure for a tool no
/// round could advertise.
pub(super) fn merge_tool_sets(
    offers: &SectionOffers,
    rendered: Vec<PackToolSets<ToolDescriptor>>,
    catalog: &ToolCatalog,
) -> Result<RenderedTools> {
    let asked = validation_packs(offers);
    let mut rendered = check_render(&asked, rendered, catalog)?;
    let (static_tools, dynamic_tools) = (&offers.static_tools, &offers.dynamic_tools);
    let mut static_set = lay_out(static_tools, OfferMode::Static, &mut rendered, catalog);
    let mut dynamic_set = lay_out(dynamic_tools, OfferMode::Dynamic, &mut rendered, catalog);
    drop_shadowed(&mut static_set, static_tools);
    drop_shadowed(&mut dynamic_set, dynamic_tools);

    let mut stop_ids = BTreeSet::new();
    let mut builder = ModelToolSet::builder();
    for (set, mode) in [
        (static_set, OfferMode::Static),
        (dynamic_set, OfferMode::Dynamic),
    ] {
        for laid in set {
            if laid.binding.stop() {
                stop_ids.insert(laid.binding.id().clone());
            }
            builder.offer((**laid.binding.info()).clone(), mode);
        }
    }
    let tools = builder.build()?;
    Ok(RenderedTools::new(tools, stop_ids))
}

/// One Pack's validated rendered tools per set, paired with their parsed
/// [`ToolId`]s.
type CheckedPack = PackToolSets<(ToolId, ToolDescriptor)>;

/// One Pack's validated rendered tools for `set`, to drain.
fn checked_set_mut(sets: &mut CheckedPack, set: OfferMode) -> &mut Vec<(ToolId, ToolDescriptor)> {
    match set {
        OfferMode::Static => &mut sets.static_set,
        OfferMode::Dynamic => &mut sets.dynamic_set,
    }
}

/// Checks a render's answer against what it was `asked`, and returns it
/// with each tool a set repeats kept at its first copy.
///
/// # Errors
/// Returns a `ToolSetsInvalid` failure for an answer whose Packs differ
/// from the ones asked, in order, or naming the first rendered tool a
/// Pack's answer may not hold.
fn check_render(
    asked: &[PackToolSets<&ToolDescriptor>],
    answered: Vec<PackToolSets<ToolDescriptor>>,
    catalog: &ToolCatalog,
) -> Result<Vec<CheckedPack>> {
    if asked
        .iter()
        .map(|sets| &sets.pack)
        .ne(answered.iter().map(|sets| &sets.pack))
    {
        fn names<T>(all: &[PackToolSets<T>]) -> Vec<String> {
            all.iter().map(|sets| sets.pack.to_string()).collect()
        }
        return Err(error::make_tool_sets_error(format!(
            "the render answered the Packs [{}] where the section offered the Packs [{}]; a \
             render answers each offered Pack once, in offer order",
            names(&answered).join(", "),
            names(asked).join(", ")
        )));
    }
    answered
        .into_iter()
        .zip(asked)
        .map(|(sets, offered)| {
            let PackToolSets {
                pack,
                static_set,
                dynamic_set,
            } = sets;
            let kept_static = check_set(
                &pack,
                OfferMode::Static,
                &offered.static_set,
                static_set,
                catalog,
            )?;
            let kept_dynamic = check_set(
                &pack,
                OfferMode::Dynamic,
                &offered.dynamic_set,
                dynamic_set,
                catalog,
            )?;
            Ok(PackToolSets::new(pack, kept_static, kept_dynamic))
        })
        .collect()
}

/// Checks the tools `pack`'s render returned for `set`, which the section
/// offered `offered` from it into, and returns them with each repeat
/// dropped.
///
/// # Errors
/// Returns a `ToolSetsInvalid` failure naming the first tool that lacks a
/// valid tool id, sits in a set the Pack was not offered into, sits under
/// another Pack's id, is a run catalog tool the section did not offer in
/// `set`, or is an offered tool whose parameters differ from the ones it
/// was offered with.
fn check_set(
    pack: &PackId,
    set: OfferMode,
    offered: &[&ToolDescriptor],
    tools: Vec<ToolDescriptor>,
    catalog: &ToolCatalog,
) -> Result<Vec<(ToolId, ToolDescriptor)>> {
    let mut kept: Vec<(ToolId, ToolDescriptor)> = Vec::with_capacity(tools.len());
    for tool in tools {
        let id = ToolId::from_tool_info(&tool).map_err(|cause| {
            error::make_tool_sets_error(format!(
                "the {pack} Pack's render returned `{}` in the {set}, which is not a valid tool id",
                tool.qualified_name()
            ))
            .with_cause(&cause)
        })?;
        if offered.is_empty() {
            return Err(error::make_tool_sets_error(format!(
                "the {pack} Pack's render returned {}, a set the section did not offer the \
                 {pack} Pack into; a render returns tools only for the sets the section offered \
                 its Pack into",
                error::tool_in_set(&id, set)
            )));
        }
        if !pack.contains(&id) {
            return Err(error::make_tool_sets_error(format!(
                "the {pack} Pack's render returned {}; a Pack renders only tools whose id \
                 starts with its own Pack id",
                error::tool_in_set(&id, set)
            )));
        }
        let held = offered
            .iter()
            .find(|held| held.pack == tool.pack && held.name == tool.name);
        if held.is_none() && catalog.get(&id).is_some() {
            return Err(error::make_tool_sets_error(format!(
                "the render returned {}, a run catalog tool the section did not offer in that \
                 set; a render returns a catalog tool only into a set the section offered it in",
                error::tool_in_set(&id, set)
            )));
        }
        if let Some(held) = held
            && held.input_schema != tool.input_schema
        {
            return Err(error::make_tool_sets_error(format!(
                "the {pack} Pack's render returned {} with other parameters than the section \
                 offered it with; a render keeps a catalog tool's parameters, so it returns \
                 other parameters as a tool under a name of its own",
                error::tool_in_set(&id, set)
            )));
        }
        if !kept.iter().any(|(held_id, _)| *held_id == id) {
            kept.push((id, tool));
        }
    }
    Ok(kept)
}

/// Lays `offers` out as `set`: each adhoc tool at its place, and each
/// Pack's rendered tools for `set` where that Pack's first tool sits.
fn lay_out(
    offers: &[OfferedTool],
    set: OfferMode,
    rendered: &mut [CheckedPack],
    catalog: &ToolCatalog,
) -> Vec<Laid> {
    let mut laid = Vec::with_capacity(offers.len());
    for offer in offers {
        match offer {
            OfferedTool::Adhoc(binding) => laid.push(Laid {
                binding: binding.clone(),
                adhoc: true,
            }),
            OfferedTool::Catalog(id, _) => {
                if let Some(answer) = rendered.iter_mut().find(|answer| answer.pack.contains(id)) {
                    let block = std::mem::take(checked_set_mut(answer, set));
                    laid.extend(block.into_iter().map(|(id, tool)| Laid {
                        binding: bind(id, tool, catalog),
                        adhoc: false,
                    }));
                }
            }
        }
    }
    laid
}

/// Binds a rendered tool under its wire name, with the catalog's output
/// kind and flags when its id is a catalog tool's.
fn bind(id: ToolId, mut tool: ToolDescriptor, catalog: &ToolCatalog) -> ToolBinding {
    if let Some(known) = catalog.get(&id) {
        tool.structured_output = known.structured_output;
        tool.describes_tools = known.describes_tools;
        tool.model_only_call = known.model_only_call;
        tool.survives_stop = known.survives_stop;
        tool.changes_files = known.changes_files;
        tool.observe_replay = known.observe_replay;
    } else {
        tool.observe_replay = false;
    }
    let alias = tool.effective_wire_name().into_owned();
    tool.wire_name = Some(alias.clone());
    ToolBinding::new(alias, id, Arc::new(tool))
}

/// Drops each Pack tool of `set` whose wire name an adhoc tool in `offers`
/// takes.
fn drop_shadowed(set: &mut Vec<Laid>, offers: &[OfferedTool]) {
    set.retain(|tool| {
        tool.adhoc
            || !offers.iter().any(|offer| {
                matches!(offer, OfferedTool::Adhoc(adhoc) if adhoc.alias() == tool.binding.alias())
            })
    });
}

#[cfg(test)]
#[path = "scope-tests.rs"]
mod tests;
