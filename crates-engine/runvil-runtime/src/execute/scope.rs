//! A section entry's frozen sets: the section's offers, what the entry's
//! render is asked of them, the merge that builds the sets at the entry's
//! first loop round from each catalog Pack's tools per set, as the render
//! answered them, and the section's adhoc tools, plus the Engine's two
//! discovery tools beside a Dynamic Set, inside the scope validation
//! boundary pair, and the schema a round advertises each Static Set tool
//! under.

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::sync::Arc;

use runvil_engine_types::emitter::Emitter;
use runvil_engine_types::event_lifecycle;
use runvil_engine_types::tools::ToolCatalog;
use runvil_lua::{
    DiscoveryTool, OfferMode, OfferedTool, RenderedTools, SectionVm, ToolBinding, ToolSet,
};
use runvil_types::{PackId, ToolDescriptor, ToolId, validate_tool_schema};
use serde::Serialize;
use serde_json::{Value, json};

use crate::execute::PackToolSets;
use crate::{Result, error};

/// The most Dynamic Set wire names the search tool's description lists.
const LISTED_NAMES: usize = 100;

/// The longest `pattern` a search compiles, in characters.
pub(super) const PATTERN_LIMIT: usize = 256;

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
                && !packs.contains(&id.pack())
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
            if let Some(slot) = packs.iter_mut().find(|held| held.pack == id.pack()) {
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
    let set = |bindings: &'a [ToolBinding]| {
        bindings
            .iter()
            .map(|binding| FrozenBinding {
                id: binding.id(),
                alias: binding.alias(),
                vendor: tools.vendor_for(binding.id()),
                script_callable: binding.info().pack() == Some("adhoc")
                    || (!binding.model_only_call() && tools.catalog().get(binding.id()).is_some()),
                stop: binding.stop(),
                info: binding.info(),
            })
            .collect()
    };
    serde_json::to_value(FrozenTools {
        entry,
        static_set: set(&rendered.static_set),
        dynamic_set: set(&rendered.dynamic_set),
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
    dynamic_set.retain(|tool| {
        !static_set
            .iter()
            .any(|held| held.binding.id() == tool.binding.id())
    });
    if !dynamic_set.is_empty() {
        static_set.extend(discovery_tools(&dynamic_set)?);
    }
    refuse_clash(&static_set, &dynamic_set)?;
    for tool in static_set.iter().chain(&dynamic_set) {
        validate_binding_schema(&tool.binding)?;
    }
    let bindings = |set: Vec<Laid>| set.into_iter().map(|tool| tool.binding).collect();
    Ok(RenderedTools {
        static_set: bindings(static_set),
        dynamic_set: bindings(dynamic_set),
    })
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
                let pack = id.pack();
                if let Some(answer) = rendered.iter_mut().find(|answer| answer.pack == pack) {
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

/// Binds both discovery tools, in the order they join the Static Set, for
/// a section entry whose Dynamic Set is `dynamic_set`: the search tool's
/// description ends with the Dynamic Set's wire names, sorted, the first
/// [`LISTED_NAMES`] of them and then how many more there are.
///
/// # Errors
/// Returns an `Internal` failure should a discovery tool's id not parse.
fn discovery_tools(dynamic_set: &[Laid]) -> Result<Vec<Laid>> {
    let mut names: Vec<&str> = dynamic_set
        .iter()
        .map(|tool| tool.binding.alias())
        .collect();
    names.sort_unstable();
    let search = DiscoveryTool::Search.wire_name();
    let call = DiscoveryTool::Call.wire_name();
    let shown = names[..names.len().min(LISTED_NAMES)].join(", ");
    let listed = if names.len() > LISTED_NAMES {
        let more = names.len() - LISTED_NAMES;
        format!("{shown}, and {more} more; call {search} to search")
    } else {
        shown
    };
    DiscoveryTool::ALL
        .into_iter()
        .map(|tool| {
            let (description, parameters) = match tool {
                DiscoveryTool::Search => (
                    format!(
                        "Lists and searches the dynamic tools, which {call} calls: pass toolName \
                         for one tool's description and input schema, pattern for a regex \
                         search of their names, or neither to list them all ({listed})"
                    ),
                    json!({
                        "type": "object",
                        "properties": {
                            "toolName": {
                                "type": "string",
                                "description": "A dynamic tool's name, for its description and input schema."
                            },
                            "pattern": {
                                "type": "string",
                                "description": format!(
                                    "A regex of at most {PATTERN_LIMIT} characters matched against dynamic tool \
                                     names; (?i) makes it case-insensitive."
                                )
                            }
                        }
                    }),
                ),
                DiscoveryTool::Call => (
                    format!(
                        "Calls a dynamic tool: pass its name from {search} as toolName and its \
                         arguments as arguments."
                    ),
                    json!({
                        "type": "object",
                        "properties": {
                            "toolName": {
                                "type": "string",
                                "description": format!("The dynamic tool's name, from {search}.")
                            },
                            "arguments": {
                                "type": "object",
                                "description": "The tool's arguments, as its input schema describes them."
                            }
                        },
                        "required": ["toolName"]
                    }),
                ),
            };
            let id = ToolId::parse(tool.id())
                .map_err(|_| error::make_internal_error("a discovery tool's id is a tool id"))?;
            let info = id
                .clone()
                .into_tool_info(description, parameters)
                .with_wire_name(tool.wire_name());
            Ok(Laid {
                binding: ToolBinding::new(tool.wire_name(), id, Arc::new(info)),
                adhoc: false,
            })
        })
        .collect()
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

/// Refuses the first wire name a later tool takes again, across the
/// Static Set and then the Dynamic Set.
fn refuse_clash(static_set: &[Laid], dynamic_set: &[Laid]) -> Result<()> {
    let sited = static_set
        .iter()
        .map(|tool| (tool, OfferMode::Static))
        .chain(dynamic_set.iter().map(|tool| (tool, OfferMode::Dynamic)));
    let mut taken: BTreeMap<&str, (&ToolId, OfferMode)> = BTreeMap::new();
    for (tool, set) in sited {
        let wire_name = tool.binding.alias();
        let id = tool.binding.id();
        match taken.entry(wire_name) {
            Entry::Occupied(first) => {
                let &(first_id, first_set) = first.get();
                return Err(error::make_tool_sets_error(format!(
                    "the tools {} and {} share the wire name {wire_name:?}, and a wire name names \
                     one tool across a section's Static Set and Dynamic Set; offer only one of them",
                    error::tool_in_set(first_id, first_set),
                    error::tool_in_set(id, set)
                )));
            }
            Entry::Vacant(slot) => {
                slot.insert((id, set));
            }
        }
    }
    Ok(())
}

/// Validates that `binding` has a wire name matching
/// `[A-Za-z][A-Za-z0-9_-]{0,63}` and an object parameter schema, so an
/// invalid tool is refused rather than sent to the model.
///
/// # Errors
/// Returns a `ToolSchemaInvalid` failure that names the refusal.
pub(super) fn validate_binding_schema(binding: &ToolBinding) -> Result<()> {
    validate_tool_schema(binding.alias(), binding.schema())
        .map_err(|refusal| error::make_bind_schema_error(binding.alias(), &refusal))
}

#[cfg(test)]
#[path = "scope-tests.rs"]
mod tests;
