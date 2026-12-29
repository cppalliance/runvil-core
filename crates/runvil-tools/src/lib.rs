//! Model-facing static and dynamic tool sets, discovery tool generation,
//! and call resolution independent of the prompt Engine and Lua runtime.
//!
//! A host chooses whether each [`ToolDescriptor`] is offered statically
//! (advertised directly to the model) or dynamically (hidden behind
//! `GetDynamicTools` and `CallDynamicTool`), builds an immutable [`ToolSet`],
//! advertises [`ToolSet::offers`] to the model, and resolves client
//! [`ToolCall`]s against that same snapshot through [`ToolSet::resolve`].

mod discovery;

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::fmt;
use std::sync::{Arc, LazyLock};

use runvil_types::{
    Error, ErrorCode, ErrorFact, ToolCall, ToolDescriptor, ToolExecutor, ToolId, ToolOffer,
    ToolOutput, ToolReply, ToolReplyPart, make_failure_error, validate_tool_schema, with_fact,
};
use serde_json::Value;

pub use crate::discovery::{DESCRIPTION_LIMIT, LISTED_NAMES, PATTERN_LIMIT, REGEX_SIZE_LIMIT};

/// Which of a [`ToolSet`]'s two sets a tool is offered into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OfferMode {
    /// The Static Set, advertised directly on every model round.
    Static,
    /// The Dynamic Set, discovered through `GetDynamicTools` and invoked
    /// through `CallDynamicTool`.
    Dynamic,
}

impl fmt::Display for OfferMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Static => "Static Set",
            Self::Dynamic => "Dynamic Set",
        })
    }
}

/// One of the two built-in discovery tools appended to the end of the Static
/// Set whenever the Dynamic Set holds at least one tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscoveryTool {
    /// `dynamic/search`, advertised under wire name `GetDynamicTools`.
    Search,
    /// `dynamic/call`, advertised under wire name `CallDynamicTool`.
    Call,
}

impl DiscoveryTool {
    /// Both discovery tools, in the order they join the Static Set.
    pub const ALL: [Self; 2] = [Self::Search, Self::Call];

    /// The vendor both discovery tools report.
    pub const VENDOR: &'static str = "runvil";

    /// The tool's canonical ID under the reserved Pack ID `dynamic`.
    #[must_use]
    pub fn id(self) -> &'static str {
        match self {
            Self::Search => "dynamic/search",
            Self::Call => "dynamic/call",
        }
    }

    /// The wire name advertised to the model.
    #[must_use]
    pub fn wire_name(self) -> &'static str {
        match self {
            Self::Search => "GetDynamicTools",
            Self::Call => "CallDynamicTool",
        }
    }

    /// Returns the discovery tool whose canonical ID matches `id`, if any.
    #[must_use]
    pub fn of(id: &ToolId) -> Option<Self> {
        if id == search_tool_id() {
            Some(Self::Search)
        } else if id == call_tool_id() {
            Some(Self::Call)
        } else {
            None
        }
    }

    pub(crate) fn tool_id(self) -> ToolId {
        match self {
            Self::Search => search_tool_id().clone(),
            Self::Call => call_tool_id().clone(),
        }
    }
}

fn search_tool_id() -> &'static ToolId {
    static SEARCH_ID: LazyLock<ToolId> =
        LazyLock::new(|| ToolId::parse("dynamic/search").unwrap_or_else(|_| unreachable!()));
    &SEARCH_ID
}

fn call_tool_id() -> &'static ToolId {
    static CALL_ID: LazyLock<ToolId> =
        LazyLock::new(|| ToolId::parse("dynamic/call").unwrap_or_else(|_| unreachable!()));
    &CALL_ID
}

/// One validated tool inside a [`ToolSet`], bound under its effective wire
/// name and canonical [`ToolId`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundTool {
    wire_name: String,
    id: ToolId,
    descriptor: Arc<ToolDescriptor>,
}

impl BoundTool {
    pub(crate) fn new(wire_name: String, id: ToolId, descriptor: Arc<ToolDescriptor>) -> Self {
        Self {
            wire_name,
            id,
            descriptor,
        }
    }

    /// The wire name the model uses to invoke or discover this tool.
    #[must_use]
    pub fn wire_name(&self) -> &str {
        &self.wire_name
    }

    /// The tool's canonical identity.
    #[must_use]
    pub fn id(&self) -> &ToolId {
        &self.id
    }

    /// The shared [`ToolDescriptor`] with its resolved `wire_name` set.
    #[must_use]
    pub fn descriptor(&self) -> &Arc<ToolDescriptor> {
        &self.descriptor
    }

    /// The description advertised to the model.
    #[must_use]
    pub fn description(&self) -> &str {
        &self.descriptor.description
    }

    /// The JSON Schema object describing this tool's input parameters.
    #[must_use]
    pub fn schema(&self) -> &Value {
        &self.descriptor.input_schema
    }
}

/// Immutable, model-facing snapshot of static tools, dynamic tools, and
/// generated discovery tools.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolSet {
    offers: Vec<ToolOffer>,
    static_set: Vec<BoundTool>,
    dynamic_set: Vec<BoundTool>,
}

impl ToolSet {
    /// Starts constructing a new [`ToolSet`].
    #[must_use]
    pub fn builder() -> ToolSetBuilder {
        ToolSetBuilder::default()
    }

    /// The tool offers to advertise in a model request, in Static Set order.
    #[must_use]
    pub fn offers(&self) -> &[ToolOffer] {
        &self.offers
    }

    /// The bound tools in the Static Set, including `GetDynamicTools` and
    /// `CallDynamicTool` at the end when the Dynamic Set is non-empty.
    #[must_use]
    pub fn static_set(&self) -> &[BoundTool] {
        &self.static_set
    }

    /// The bound tools in the Dynamic Set, after static-precedence filtering.
    #[must_use]
    pub fn dynamic_set(&self) -> &[BoundTool] {
        &self.dynamic_set
    }

    /// Looks up a tool by its wire name across both sets, returning the
    /// [`BoundTool`] and the [`OfferMode`] that holds it.
    #[must_use]
    pub fn binding(&self, wire_name: &str) -> Option<(&BoundTool, OfferMode)> {
        [
            (&self.static_set, OfferMode::Static),
            (&self.dynamic_set, OfferMode::Dynamic),
        ]
        .into_iter()
        .find_map(|(set, mode)| {
            set.iter()
                .find(|bound| bound.wire_name() == wire_name)
                .map(|bound| (bound, mode))
        })
    }

    /// If `call` invokes `CallDynamicTool` with a string `toolName` naming a
    /// tool in the Dynamic Set, returns that target's [`BoundTool`].
    #[must_use]
    pub fn dynamic_target(&self, call: &ToolCall) -> Option<&BoundTool> {
        let (bound, OfferMode::Static) = self.binding(call.name())? else {
            return None;
        };
        if DiscoveryTool::of(bound.id()) != Some(DiscoveryTool::Call) {
            return None;
        }
        let name = call.arguments.get("toolName")?.as_str()?;
        match self.binding(name) {
            Some((target, OfferMode::Dynamic)) => Some(target),
            _ => None,
        }
    }

    /// Resolves a client [`ToolCall`] against this snapshot.
    ///
    /// - Static calls resolve to [`Resolution::Invoke`].
    /// - `GetDynamicTools` searches resolve to [`Resolution::Reply`] with
    ///   untrusted JSON output (or a trusted error refusal).
    /// - `CallDynamicTool` calls resolve to [`Resolution::Invoke`] targeting
    ///   the dynamic tool while preserving the outer `call.id`, or to
    ///   [`Resolution::Reply`] on malformed arguments or unknown targets.
    /// - Direct calls to Dynamic Set tools resolve to a trusted error
    ///   [`Resolution::Reply`] pointing at `CallDynamicTool`.
    /// - Calls naming a wire name absent from both sets resolve to
    ///   [`Resolution::Unbound`].
    ///
    /// # Errors
    /// Returns [`ErrorCode::InvalidValue`] if `call.executor` is not
    /// [`ToolExecutor::Client`], or [`ErrorCode::Internal`] if a discovery
    /// listing fails to serialize.
    pub fn resolve(&self, call: ToolCall) -> Result<Resolution, Error> {
        if call.executor != ToolExecutor::Client {
            return Err(Error::from_text(
                ErrorCode::InvalidValue,
                "only client tool calls can be resolved against a ToolSet",
            ));
        }
        let Some((bound, mode)) = self.binding(call.name()) else {
            return Ok(Resolution::Unbound(call));
        };
        match (mode, DiscoveryTool::of(bound.id())) {
            (OfferMode::Static, None) => Ok(Resolution::Invoke(Invocation {
                binding: bound.clone(),
                call,
            })),
            (OfferMode::Dynamic, _) => Ok(Resolution::Reply(DiscoveryReply {
                call_id: call.id,
                binding: bound.clone(),
                counted_id: DiscoveryTool::Call.id(),
                output: ToolOutput::trusted(format!(
                    "{name:?} is a dynamic tool; call it through {call_name} with toolName {name:?}",
                    name = bound.wire_name(),
                    call_name = DiscoveryTool::Call.wire_name(),
                )),
                is_error: true,
            })),
            (OfferMode::Static, Some(DiscoveryTool::Search)) => {
                discovery::search(self, &call, bound).map(Resolution::Reply)
            }
            (OfferMode::Static, Some(DiscoveryTool::Call)) => {
                Ok(discovery::reach(self, call, bound))
            }
        }
    }
}

/// Builder for an immutable [`ToolSet`].
#[derive(Debug, Default)]
pub struct ToolSetBuilder {
    offered: Vec<(ToolDescriptor, OfferMode)>,
}

impl ToolSetBuilder {
    /// Queues `tool` for inclusion in `mode`.
    ///
    /// Each descriptor must carry a valid `pack` and `name` so
    /// [`ToolId::from_tool_info`] can derive its canonical ID. Repeated IDs
    /// within the same mode keep their first entry; IDs offered in both modes
    /// stay in the Static Set.
    pub fn offer(&mut self, tool: ToolDescriptor, mode: OfferMode) {
        self.offered.push((tool, mode));
    }

    /// Validates all offered tools, applies static precedence, appends
    /// discovery tools when dynamic tools remain, checks wire-name uniqueness,
    /// and validates schemas.
    ///
    /// # Errors
    /// Returns [`ErrorCode::ToolSetsInvalid`] if a descriptor lacks a valid
    /// [`ToolId`], claims the reserved `dynamic` Pack ID, or clashes on wire
    /// name with another tool (including `GetDynamicTools` / `CallDynamicTool`
    /// when the Dynamic Set is non-empty). Returns
    /// [`ErrorCode::ToolSchemaInvalid`] if any tool has an invalid wire name
    /// or non-object parameter schema.
    pub fn build(self) -> Result<ToolSet, Error> {
        let mut static_set: Vec<BoundTool> = Vec::new();
        let mut dynamic_set: Vec<BoundTool> = Vec::new();
        for (mut tool, mode) in self.offered {
            let id = ToolId::from_tool_info(&tool).map_err(|cause| {
                make_tool_sets_error(format!(
                    "offered tool `{}` in the {mode} is not a valid tool id",
                    tool.qualified_name()
                ))
                .with_cause(&cause)
            })?;
            if id.pack().as_str() == "dynamic" {
                return Err(make_tool_sets_error(format!(
                    "the tool {} uses the reserved `dynamic` Pack id; choose another Pack id",
                    tool_in_set(&id, mode)
                )));
            }
            let target = match mode {
                OfferMode::Static => &mut static_set,
                OfferMode::Dynamic => &mut dynamic_set,
            };
            if target.iter().any(|held| held.id() == &id) {
                continue;
            }
            let wire_name = tool.effective_wire_name().into_owned();
            tool.wire_name = Some(wire_name.clone());
            target.push(BoundTool::new(wire_name, id, Arc::new(tool)));
        }
        dynamic_set.retain(|tool| !static_set.iter().any(|held| held.id() == tool.id()));
        if !dynamic_set.is_empty() {
            static_set.extend(discovery::discovery_tools(&dynamic_set));
        }
        refuse_clash(&static_set, &dynamic_set)?;
        for bound in static_set.iter().chain(&dynamic_set) {
            validate_binding_schema(bound)?;
        }
        let offers = static_set
            .iter()
            .map(|bound| ToolOffer::from(bound.descriptor().as_ref()))
            .collect();
        Ok(ToolSet {
            offers,
            static_set,
            dynamic_set,
        })
    }
}

/// Outcome of resolving one model-issued [`ToolCall`] against a [`ToolSet`].
#[derive(Debug)]
pub enum Resolution {
    /// The host should authorize and execute the resolved target tool.
    Invoke(Invocation),
    /// The discovery facility answered the call directly (a search listing,
    /// discovery refusal, or direct-call refusal for a Dynamic Set tool).
    Reply(DiscoveryReply),
    /// The call named a tool outside this [`ToolSet`]'s Static and Dynamic sets.
    Unbound(ToolCall),
}

/// A resolved tool invocation ready for host approval and execution.
#[derive(Debug)]
pub struct Invocation {
    /// The resolved target tool's binding (canonical ID, wire name, descriptor).
    pub binding: BoundTool,
    /// The call to execute, naming the resolved target and inner arguments
    /// while preserving the outer model `call.id`.
    pub call: ToolCall,
}

/// An immediate answer produced by the discovery facility.
#[derive(Debug)]
pub struct DiscoveryReply {
    /// The outer call ID issued by the model.
    pub call_id: String,
    /// The binding that answered the call (`dynamic/search`, `dynamic/call`,
    /// or the directly called Dynamic Set tool).
    pub binding: BoundTool,
    /// Canonical discovery tool ID to charge for call accounting
    /// (`"dynamic/search"` or `"dynamic/call"`).
    pub counted_id: &'static str,
    /// Raw output text paired with its trust classification.
    pub output: ToolOutput,
    /// Whether this reply reports an error refusal to the model.
    pub is_error: bool,
}

impl DiscoveryReply {
    /// Converts this answer directly into a [`ToolReply`] without wrapping
    /// untrusted text.
    #[must_use]
    pub fn into_reply(self) -> ToolReply {
        ToolReply {
            call_id: self.call_id,
            content: vec![ToolReplyPart::Text {
                text: self.output.into_text(),
            }],
            is_error: self.is_error,
        }
    }
}

fn make_tool_sets_error(message: String) -> Error {
    make_failure_error(ErrorCode::ToolSetsInvalid, message)
}

fn tool_in_set(id: &ToolId, set: OfferMode) -> String {
    format!("{id} of the {} Pack in the {set}", id.pack())
}

fn refuse_clash(static_set: &[BoundTool], dynamic_set: &[BoundTool]) -> Result<(), Error> {
    let sited = static_set
        .iter()
        .map(|tool| (tool, OfferMode::Static))
        .chain(dynamic_set.iter().map(|tool| (tool, OfferMode::Dynamic)));
    let mut taken: BTreeMap<&str, (&ToolId, OfferMode)> = BTreeMap::new();
    for (tool, set) in sited {
        let wire_name = tool.wire_name();
        let id = tool.id();
        match taken.entry(wire_name) {
            Entry::Occupied(first) => {
                let &(first_id, first_set) = first.get();
                return Err(make_tool_sets_error(format!(
                    "the tools {} and {} share the wire name {wire_name:?}, and a wire name names \
                     one tool across a section's Static Set and Dynamic Set; offer only one of them",
                    tool_in_set(first_id, first_set),
                    tool_in_set(id, set)
                )));
            }
            Entry::Vacant(slot) => {
                slot.insert((id, set));
            }
        }
    }
    Ok(())
}

fn validate_binding_schema(bound: &BoundTool) -> Result<(), Error> {
    validate_tool_schema(bound.wire_name(), bound.schema())
        .map_err(|cause| make_bind_schema_error(bound.wire_name(), &cause))
}

fn make_bind_schema_error(alias: &str, cause: &Error) -> Error {
    let mut error = with_fact(
        make_failure_error(
            ErrorCode::ToolSchemaInvalid,
            format!("model-facing schema build failure for tool alias {alias:?}"),
        ),
        ErrorFact::Name,
        alias,
    );
    if let Some(reason) = cause.facts.get(&ErrorFact::Reason) {
        error.facts.insert(ErrorFact::Reason, reason.clone());
    }
    error.with_cause(cause)
}

#[cfg(test)]
mod tests;
