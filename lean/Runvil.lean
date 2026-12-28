import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.effects.Model
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.Ending
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.effects.Arrive
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.effects.Awaited
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.effects.Issue
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.effects.Orphan
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.effects.Report
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.effects.Teardown
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.Admission
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.Dispatch
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.Resume
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.Drain
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.effects.Withdrawal
import Runvil.«crates-engine».«runvil-markdown».src.Selector
import Runvil.crates.«runvil-vfs».src.Traits
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.Tasks
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.effects.History
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.inbox.Inbox
import Runvil.«crates-engine».«runvil-engine-types».src.Emitter
import Runvil.crates.«runvil-vfs».src.handle.Claims
import Runvil.«crates-engine».«runvil-runtime».src.execute.run.ReceiptReply
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.RequestFile
import Runvil.crates.«runvil-vfs».src.Handle
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.admission.Slots
import Runvil.«crates-engine».«runvil-lua».src.Compactors
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.ApplyAnswer
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.Finished
import Runvil.«crates-engine».«runvil-prompt».src.Frontmatter
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.tasks.Delivery
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.tasks.Visibility
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.chain.Anchor
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.ToolCall
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.tasks.Join
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.chain.Walk
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.Start
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.inbox.Messages
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.inbox.Deliver
import Runvil.«crates-engine».«runvil-engine-types».src.emitter.Limit
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.Step
import Runvil.crates.«runvil-plugin».src.Registry
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.Teardown
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.Shutdown
import Runvil.crates.«runvil-vfs».src.handle.claims.Transactions
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.inbox.Staged
import Runvil.crates.«runvil-vfs».src.Memory
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.Ready
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.inbox.QueueMessage
import Runvil.«crates-engine».«runvil-runtime».src.execute.Run
import Runvil.«crates-engine».«runvil-markdown».src.Pick
import Runvil.crates.«runvil-plugin».src.PackId
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.tasks.Settlement
import Runvil.«crates-engine».«runvil-prompt».src.Location
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.admission.Parents
import Runvil.«crates-engine».«runvil-engine-types».src.cancel.Propagation
import Runvil.«crates-engine».«runvil-lua».src.WalkBudget
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.admission.Wake
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.chain.Answers
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.chain.Reader
import Runvil.«crates-engine».«runvil-engine-types».src.ids.TaskPaths
import Runvil.«crates-engine».«runvil-prompt».src.fence.Violation
import Runvil.«crates-engine».«runvil-runtime».src.execute.context.Requirements
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.inbox.Round
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.inbox.Routing
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.tasks.Idle
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.tasks.Reply
import Runvil.«crates-engine».«runvil-prompt».src.Links
import Runvil.«crates-engine».«runvil-prompt».src.args.Defaults
import Runvil.crates.«runvil-vfs».src.real.NoFollow
import Runvil.crates.«runvil-vfs».src.real.Remove
import Runvil.«crates-engine».«runvil-prompt».src.args.Schema
import Runvil.«crates-engine».«runvil-engine-types».src.cancel.Waiters
import Runvil.«crates-engine».«runvil-engine-types».src.emitter.LibraryLoad
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.admission.SpawnQueue
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.tasks.DispatchReply
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.tasks.IdleCap
import Runvil.«crates-engine».«runvil-engine-types».src.tools.Catalog
import Runvil.crates.«runvil-types».src.tool.execution.Origin
import Runvil.crates.«runvil-plugin».src.Context
import Runvil.«crates-engine».«runvil-engine-types».src.emitter.Thinking
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.chat.ModelTurn
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.StepChain
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.admission.Counters
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.admission.Sparse
import Runvil.«crates-engine».«runvil-lua».src.UsageAnchor
import Runvil.«crates-engine».«runvil-engine-types».src.emitter.ToolCalls
import Runvil.crates.«runvil-types».src.inference.Exchange
import Runvil.«crates-engine».«runvil-lua».src.protocol.answer.Blocked
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.Parked
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.Requests
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.StoreDispatch
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.StoreAnswer
import Runvil.«crates-engine».«runvil-runtime».src.execute.section_context.SetupVm
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.tasks.Status
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.chain.Arena
import Runvil.«crates-engine».«runvil-lua».src.vm.Coroutine
import Runvil.crates.«runvil-vfs».src.handle.scope.EndAccess
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.Children
import Runvil.«crates-engine».«runvil-prompt».src.args.Accept
import Runvil.crates.«runvil-vfs».src.handle.StoreView
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.effects.Capacity
import Runvil.«crates-engine».«runvil-runtime».src.execute.Construct
import Runvil.crates.«runvil-vfs».src.Path
import Runvil.«crates-engine».«runvil-engine-types».src.emitter.Record
import Runvil.«crates-engine».«runvil-prompt».src.args.Traversal
import Runvil.«crates-engine».«runvil-runtime».src.execute.context.Roster
import Runvil.«crates-engine».«runvil-engine-types».src.packs.Prelude
import Runvil.«crates-engine».«runvil-engine-types».src.cancel.Wake
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.Interrupted
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.chat.ModelDispatch
import Runvil.«crates-engine».«runvil-runtime».src.section_path.Neighbor
import Runvil.crates.«runvil-vfs».src.Router
import Runvil.«crates-engine».«runvil-prompt».src.sections.Lines
import Runvil.crates.«runvil-vfs».src.router.MountCache
import Runvil.«crates-engine».«runvil-prompt».src.sections.Siblings
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.effects.Rounds
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.admission.Release
import Runvil.crates.«runvil-vfs».src.router.Close
import Runvil.«crates-engine».«runvil-prompt».src.args.Scalars
import Runvil.«crates-engine».«runvil-lua».src.messages.Replay
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.chat.ReplayInput
import Runvil.«crates-engine».«runvil-lua».src.vm.Offers
import Runvil.«crates-engine».«runvil-lua».src.bindings.Frozen
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.tool_call.ToolRoute
import Runvil.«crates-engine».«runvil-prompt».src.frontmatter.Uses
import Runvil.crates.«runvil-vfs».src.handle.claims.Conflicts
import Runvil.«crates-engine».«runvil-markdown».src.parse.BodyLines
import Runvil.crates.«runvil-vfs».src.router.RootGlob
import Runvil.«crates-engine».«runvil-runtime».src.execute.scope.Grouping
import Runvil.crates.«runvil-vfs».src.handle.RelativeGlob
import Runvil.«crates-engine».«runvil-markdown».src.parse.frontmatter.Budget
import Runvil.«crates-engine».«runvil-markdown».src.parse.cut.Sources
import Runvil.«crates-engine».«runvil-lua».src.collection.Append
import Runvil.«crates-engine».«runvil-runtime».src.subst.Replacement
import Runvil.«crates-engine».«runvil-markdown».src.parse.Assembly
import Runvil.crates.«runvil-vfs».src.Observe
import Runvil.«crates-engine».«runvil-runtime».src.schema.AdditionalKeys
import Runvil.«crates-engine».«runvil-markdown».src.path.EscapeTitle
import Runvil.«crates-engine».«runvil-runtime».src.subst.Scanner
import Runvil.crates.«runvil-vfs».src.Glob
import Runvil.«crates-engine».«runvil-runtime».src.schema.Validation
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.tool_call.AdhocGate
import Runvil.«crates-engine».«runvil-runtime».src.subst.Lookup
import Runvil.«crates-engine».«runvil-markdown».src.path.FinishTitle
import Runvil.«crates-engine».«runvil-runtime».src.schema.ExtraField
import Runvil.crates.«runvil-vfs».src.glob.Matcher
import Runvil.crates.«runvil-vfs».src.glob.MemoryGlob
import Runvil.«crates-engine».«runvil-runtime».src.schema.Numbers
import Runvil.«crates-engine».«runvil-runtime».src.schema.Branches
import Runvil.crates.«runvil-plugin».src.Descriptor
import Runvil.crates.«runvil-plugin».src.IdScan
import Runvil.«crates-engine».«runvil-runtime».src.schema.Depth
import Runvil.crates.«runvil-vfs».src.real.Reachable
import Runvil.«crates-engine».«runvil-lua».src.Dispatch
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.Handoff
import Runvil.«crates-engine».«runvil-engine-types».src.event.Coordinates
import Runvil.crates.«runvil-vfs».src.handle.claims.Overlap
import Runvil.«crates-engine».«runvil-runtime».src.schema.Equality
import Runvil.«crates-engine».«runvil-prompt».src.args.Choices
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.EventBuilders
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.admission.Admit
import Runvil.«crates-engine».«runvil-runtime».src.execute.Registration
import Runvil.«crates-engine».«runvil-engine-types».src.seed.Wire
import Runvil.«crates-engine».«runvil-runtime».src.execute.DriverCalls
import Runvil.«crates-engine».«runvil-engine-types».src.model_checks.Decision
import Runvil.«crates-engine».«runvil-lua».src.protocol.parse.ScalarReturn
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.RootWalk
import Runvil.«crates-engine».«runvil-runtime».src.execute.DriverLinks
import Runvil.«crates-engine».«runvil-markdown».src.Render
import Runvil.«crates-engine».«runvil-lua».src.protocol.parse.YieldRouting
import Runvil.«crates-engine».«runvil-markdown».src.render.Shifted
import Runvil.«crates-engine».«runvil-engine-types».src.names.GlobalName
import Runvil.«crates-engine».«runvil-lua».src.protocol.parse.ToolInputs
import Runvil.«crates-engine».«runvil-lua».src.protocol.parse.CallArgs
import Runvil.«crates-engine».«runvil-lua».src.protocol.parse.SpawnIndex
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.tasks.Backing
import Runvil.crates.«runvil-vfs».src.handle.claims.Retention
import Runvil.«crates-engine».«runvil-lua».src.protocol.parse.RequestText
import Runvil.«crates-engine».«runvil-engine-types».src.event.Wire
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.Workers
import Runvil.crates.«runvil-vfs».src.handle.claims.PatternReaders
import Runvil.«crates-engine».«runvil-runtime».src.schema.ArrayPaths
import Runvil.«crates-engine».«runvil-engine-types».src.metrics.ToolEvent
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.Progress
import Runvil.«crates-engine».«runvil-runtime».src.schema.SchemaWalk
import Runvil.«crates-engine».«runvil-runtime».src.schema.TypeList
import Runvil.crates.«runvil-vfs».src.real.Contain
import Runvil.«crates-engine».«runvil-prompt».src.error.BodySpan
import Runvil.crates.«runvil-vfs».src.real.JoinVirtual
import Runvil.«crates-engine».«runvil-lua».src.json.EncodeLines
import Runvil.crates.«runvil-vfs».src.real.RealRange
import Runvil.«crates-engine».«runvil-prompt».src.error.PromptContext
import Runvil.«crates-engine».«runvil-lua».src.json.TableShape
import Runvil.«crates-engine».«runvil-lua».src.bindings.Counts
import Runvil.«crates-engine».«runvil-markdown».src.Block
import Runvil.«crates-engine».«runvil-markdown».src.parse.Events
import Runvil.«crates-engine».«runvil-markdown».src.parse.Roundtrip
import Runvil.«crates-engine».«runvil-lua».src.json.JsonDecode
import Runvil.«crates-engine».«runvil-lua».src.program.AbsoluteLine
import Runvil.«crates-engine».«runvil-lua».src.tools.Stats
import Runvil.«crates-engine».«runvil-lua».src.program.MarkerName
import Runvil.«crates-engine».«runvil-lua».src.program.CompilePolicy
import Runvil.crates.«runvil-vfs».src.real.Staging
import Runvil.«crates-engine».«runvil-lua».src.markdown.Sections
import Runvil.«crates-engine».«runvil-lua».src.compactors.Clip
import Runvil.«crates-engine».«runvil-lua».src.prelude.native.NativeDispatch
import Runvil.crates.«runvil-vfs».src.real.RealWrite
import Runvil.«crates-engine».«runvil-runtime».src.section_path.Absolute
import Runvil.«crates-engine».«runvil-runtime».src.section_path.StartName
import Runvil.«crates-engine».«runvil-lua».src.compactors.Elision
import Runvil.«crates-engine».«runvil-lua».src.prelude.native.FieldKeys
import Runvil.crates.«runvil-vfs».src.real.Publication
import Runvil.«crates-engine».«runvil-lua».src.markdown.SearchList
import Runvil.«crates-engine».«runvil-lua».src.compactors.ClientBlocks
import Runvil.crates.«runvil-vfs».src.real.Parents
import Runvil.«crates-engine».«runvil-lua».src.compactors.Shrink
import Runvil.«crates-engine».«runvil-lua».src.prelude.native.ArenaTokens
import Runvil.«crates-engine».«runvil-lua».src.projection.Pairing
import Runvil.«crates-engine».«runvil-lua».src.compactors.Sanitize
import Runvil.«crates-engine».«runvil-lua».src.prelude.native.IteratorSnapshot
import Runvil.«crates-engine».«runvil-lua».src.projection.Conversation
import Runvil.crates.«runvil-vfs».src.real.EntryRemoval
import Runvil.crates.«runvil-vfs».src.real.RealAppend
import Runvil.«crates-engine».«runvil-lua».src.compactors.Encoding
import Runvil.«crates-engine».«runvil-lua».src.compactors.TrimBatches
import Runvil.«crates-engine».«runvil-lua».src.compactors.Handover
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.admission.ResumeDelay
import Runvil.crates.«runvil-vfs».src.real.RealRename
import Runvil.crates.«runvil-vfs».src.handle.scope.ClockView
import Runvil.«crates-engine».«runvil-lua».src.var.WriteGuard
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.admission.SpawnOrder
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.tasks.ReplyClock
import Runvil.«crates-engine».«runvil-lua».src.var.Rebuild
import Runvil.«crates-engine».«runvil-lua».src.models.Selection
import Runvil.«crates-engine».«runvil-lua».src.projection.Fragments
import Runvil.«crates-engine».«runvil-lua».src.json.Keys
import Runvil.crates.«runvil-vfs».src.error.ErrorMapping
import Runvil.«crates-engine».«runvil-lua».src.json.TableWalk
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.chain.ChainProgress
import Runvil.crates.«runvil-vfs».src.handle.RelativeError
import Runvil.crates.«runvil-vfs».src.router.MountedError
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.AllChains
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.HostProgress
import Runvil.«crates-engine».«runvil-lua».src.protocol.record.Validation
import Runvil.«crates-engine».«runvil-lua».src.compactors.Discard
import Runvil.«crates-engine».«runvil-lua».src.error.Rendering
import Runvil.crates.«runvil-vfs».src.handle.PlainLines
import Runvil.crates.«runvil-vfs».src.stat.Metadata
import Runvil.«crates-engine».«runvil-lua».src.coro.Failure
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.effects.EffectSources
import Runvil.«crates-engine».«runvil-lua».src.require.Load
import Runvil.crates.«runvil-vfs».src.vfs_op.Perform
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.effects.RoundGuard
import Runvil.«crates-engine».«runvil-lua».src.iteration.Next
import Runvil.«crates-engine».«runvil-lua».src.prelude.Install
import Runvil.«crates-engine».«runvil-lua».src.hardening.Cancellation
import Runvil.«crates-engine».«runvil-runtime».src.section_path.LibraryKey
import Runvil.«crates-engine».«runvil-lua».src.prose.Memo
import Runvil.«crates-engine».«runvil-runtime».src.section_path.Miss
import Runvil.«crates-engine».«runvil-lua».src.prose.Restore
import Runvil.«crates-engine».«runvil-lua».src.proxy.Views
import Runvil.«crates-engine».«runvil-lua».src.packs.Objects
import Runvil.«crates-engine».«runvil-runtime».src.section_path.Canonical
import Runvil.«crates-engine».«runvil-engine-types».src.event.Decode
import Runvil.crates.«runvil-vfs».src.router.MountPaths
import Runvil.«crates-engine».«runvil-markdown».src.path.Index
import Runvil.«crates-engine».«runvil-engine-types».src.metrics.ToolDecode
import Runvil.«crates-engine».«runvil-lua».src.compactors.Estimate
import Runvil.«crates-engine».«runvil-lua».src.projection.Turns
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.admission.SpawnAdmission
import Runvil.«crates-engine».«runvil-lua».src.section.BlockReturn
import Runvil.«crates-engine».«runvil-runtime».src.schema.NumericBounds
import Runvil.crates.«runvil-types».src.inference.Metrics
import Runvil.crates.«runvil-vfs».src.handle.scope.References
import Runvil.«crates-engine».«runvil-runtime».src.schema.JsonKind
import Runvil.«crates-engine».«runvil-runtime».src.schema.StringChecks
import Runvil.«crates-engine».«runvil-markdown».src.path.Grammar
import Runvil.«crates-engine».«runvil-lua».src.packs.LiveIds
import Runvil.crates.«runvil-vfs».src.handle.scope.ExplicitClose
import Runvil.«crates-engine».«runvil-lua».src.prelude.native.NativeJson
import Runvil.«crates-engine».«runvil-lua».src.protocol.ToolEnvelope
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.effects.Provenance
import Runvil.crates.«runvil-vfs».src.lib.ModePolicy
import Runvil.«crates-engine».«runvil-lua».src.protocol.DeliveryEnvelope
import Runvil.«crates-engine».«runvil-lua».src.protocol.TaskStatus
import Runvil.«crates-engine».«runvil-lua».src.protocol.NonEmpty
import Runvil.crates.«runvil-types».src.tool.definition.ids.Membership
import Runvil.«crates-engine».«runvil-lua».src.vm.CatalogPacks
import Runvil.crates.«runvil-vfs».src.memory.AtomicIO
import Runvil.«crates-engine».«runvil-engine-types».src.ids.ReplayKey
import Runvil.«crates-engine».«runvil-prompt».src.Help
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.tasks.Timers
import Runvil.«crates-engine».«runvil-lua».src.tools.StatVisibility
import Runvil.crates.«runvil-vfs».src.real.StageGate
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.tool_call.BatchCompletion
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.tool_call.BatchOrder
import Runvil.«crates-engine».«runvil-lua».src.tools.OfferKeys
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.tool_call.CountSeeds
import Runvil.«crates-engine».«runvil-engine-types».src.cancel.Release
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.chat.BatchReport
import Runvil.«crates-engine».«runvil-prompt».src.placeholder.Syntax
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.tool_call.Permission
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.tasks.CancelTimer
import Runvil.«crates-engine».«runvil-lua».src.order.Arrange
import Runvil.«crates-engine».«runvil-lua».src.order.KeySort
import Runvil.«crates-engine».«runvil-lua».src.iteration.Pairs
import Runvil.«crates-engine».«runvil-lua».src.tools.Targets
import Runvil.crates.«runvil-vfs».src.handle.DescendantPath
import Runvil.«crates-engine».«runvil-lua».src.protocol.parse.WaitRequests
import Runvil.«crates-engine».«runvil-lua».src.__impl_tasks.JoinKeys
import Runvil.«crates-engine».«runvil-lua».src.coro.WaitList
import Runvil.«crates-engine».«runvil-lua».src.__impl_tasks.TimedWait
import Runvil.crates.«runvil-vfs».src.handle.DescendantWalk
import Runvil.«crates-engine».«runvil-lua».src.__impl_tasks.JoinSlots
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.inbox.Send
import Runvil.crates.«runvil-vfs».src.real.RealName
import Runvil.«crates-engine».«runvil-engine-types».src.metrics.NestedDecode
import Runvil.«crates-engine».«runvil-lua».src.data.PlainCopy
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.inbox.ParkInbox
import Runvil.crates.«runvil-vfs».src.handle.ClaimKeys
import Runvil.«crates-engine».«runvil-prompt».src.prompt.LinkFailure
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.TeardownJoins
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.TeardownClocks
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.tasks.Abandon
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.tasks.IdleCapacity
import Runvil.«crates-engine».«runvil-lua».src.json.ErrorPath
import Runvil.«crates-engine».«runvil-lua».src.json.Object
import Runvil.«crates-engine».«runvil-lua».src.json.PathStack
import Runvil.«crates-engine».«runvil-lua».src.json.Scalar
import Runvil.«crates-engine».«runvil-lua».src.json.Wire
import Runvil.crates.«runvil-vfs».src.router.Interleaving
import Runvil.crates.«runvil-vfs».src.router.MountChildren
import Runvil.«crates-engine».«runvil-prompt».src.error.YamlInput
import Runvil.«crates-engine».«runvil-runtime».src.error.TaskFacts
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.chain.InboxWaiters
import Runvil.crates.«runvil-vfs».src.memory.AtomicReplace
import Runvil.crates.«runvil-types».src.tool.execution.OriginCodec
import Runvil.«crates-engine».«runvil-lua».src.json.StringWriter
import Runvil.«crates-engine».«runvil-lua».src.collection.FanoutKey
import Runvil.«crates-engine».«runvil-lua».src.order.FirstRefusal
import Runvil.«crates-engine».«runvil-lua».src.json.CompactWriter
import Runvil.«crates-engine».«runvil-lua».src.json.NumberWriter
import Runvil.«crates-engine».«runvil-lua».src.order.KeyDiagnostics
import Runvil.«crates-engine».«runvil-lua».src.proxy.KeyText
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.chain.WaitForChain
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.chain.Leaf
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.effects.GrowingArena
import Runvil.«crates-engine».«runvil-runtime».src.execute.context.ChainArgs
import Runvil.«crates-engine».«runvil-engine-types».src.emitter.ForTask
import Runvil.«crates-engine».«runvil-runtime».src.execute.context.ForkContext
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.chain.ClearEnded
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.tasks.ReleaseTree
import Runvil.«crates-engine».«runvil-engine-types».src.event.TaskExit
import Runvil.«crates-engine».«runvil-markdown».src.selector.AtLines
import Runvil.«crates-engine».«runvil-lua».src.json.JsonPublication
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.admission.Growth
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.chain.Reservations
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.chain.FreshPaths
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.tasks.TimerRegistration
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.tasks.Registration
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.tasks.Spawn
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.chain.ChildLinks
import Runvil.«crates-engine».«runvil-runtime».src.execute.section_context.SectionJson
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.chain.FrameEntry
import Runvil.«crates-engine».«runvil-lua».src.vm.CallbackLabels
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.tasks.Seeds
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.tasks.SeedDelivery
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.admission.Redispatch
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.admission.Deferred
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.admission.Waiting
import Runvil.«crates-engine».«runvil-runtime».src.execute.scheduler.admission.Focus
import Lean.Elab.Command
import Lean.Util.CollectAxioms

open Runvil Runvil.Table Runvil.Extracted

-- Check the transitive dependencies of each guarantee, including imported proofs.
run_cmd do
  let claims : List Lean.Name := [
      ``SeedSlots.worker, ``SeedSlots.refused, ``SeedSlots.child,
      ``SeedSlots.delivered,
      ``StartName.present, ``StartName.fallback_iff, ``StartName.addressed, ``StartName.missing, ``StartName.probes,
      ``CallbackLabels.bound, ``FrameEntry.last_label, ``FrameEntry.shared_label, ``FrameEntry.label_cost,
      ``FrameEntry.stopped, ``FrameEntry.spend, ``FrameEntry.installed,
      ``SysRead.selected, ``SysRead.absent, ``SysRead.firstModel,
      ``SectionJson.published, ``SectionJson.identity, ``SectionJson.luaIdentity, ``SectionJson.luaIndex,
      ``FirstModel.first, ``FirstModel.switch, ``CountSeeds.first_model,
      ``Registration.ChildLinks.dispatch, ``Registration.ChildLinks.section_id,
      ``Registration.Spawn.full, ``Registration.Spawn.push, ``Registration.Spawn.timer_step,
      ``Registration.Spawn.installed_worker, ``Registration.Spawn.capacity,
      ``Registration.Spawn.success, ``Registration.Spawn.start,
      ``Registration.path_fits, ``Registration.reserve, ``Registration.root,
      ``Registration.extend, ``Registration.put, ``Registration.timer,
      ``TimerRegistration.insert, ``TimerRegistration.worker,
      ``TimerRegistration.exhausted, ``TimerRegistration.prepare,
      ``TimerRegistration.registered, ``TimerRegistration.refused,
      ``Reservations.FreshPaths.invariant, ``Reservations.FreshPaths.unique,
      ``Reservations.FreshPaths.spawn, ``Reservations.FreshPaths.initial,
      ``Reservations.FreshPaths.installed,
      ``Reservations.child_full, ``Reservations.entry_full, ``Reservations.child,
      ``Reservations.entry,
      ``Admission.Growth.invariant, ``Admission.Growth.members,
      ``Admission.Growth.complete, ``Admission.Growth.cancellation,
      ``Admission.Growth.counter_access,
      ``ClearEnded.no_retained_labels, ``Leaf.visible_label,
      ``JsonPublication.copies, ``JsonPublication.refused,
      ``JsonPublication.writer_failure, ``JsonPublication.attempted,
      ``JsonPublication.stack_refusal, ``JsonPublication.published,
      ``JsonPublication.single, ``JsonPublication.streamed,
      ``Selector.AtLines.known, ``Selector.AtLines.unknown, ``Selector.AtLines.displays,
      ``Selector.AtLines.bytes, ``Selector.AtLines.selected,
      ``TaskExit.slots, ``TaskExit.reason_iff, ``TaskExit.phrases,
      ``TaskExit.outcome_recovered, ``TaskExit.round_trip, ``TaskExit.no_collision,
      ``TaskExit.trace, ``TaskExit.read_iff, ``TaskExit.bad_reason, ``TaskExit.path_words,
      ``TaskExit.reencode, ``TaskExit.saved_tags,
      ``Registration.Backing.ReleaseTree.finished,
      ``Registration.Backing.ReleaseTree.cancelled,
      ``Registration.Backing.ReleaseTree.effect_only,
      ``Admission.Release.visits_once, ``Admission.Release.visits_iff,
      ``Admission.Release.child_indices, ``Admission.Release.bounded,
      ``Teardown.payloads,
      ``ClearEnded.cleared, ``ClearEnded.idempotent,
      ``ForkContext.reporting, ``ForkContext.stopped, ``ForkContext.spawn_text,
      ``ForkContext.release_counts, ``ForkContext.spawn_references,
      ``ForTask.lineage, ``ForTask.inherits_closure,
      ``ChainArgs.text, ``ChainArgs.unchanged, ``ChainArgs.once,
      ``GrowingArena.snapshot, ``GrowingArena.closed_after_growth, ``GrowingArena.room,
      ``GrowingArena.unique, ``GrowingArena.poll_keys, ``GrowingArena.copy_budget,
      ``Suspended.Round.stream_bound, ``Suspended.Round.selected_iff,
      ``Leaf.visits, ``Leaf.latest, ``Leaf.main_message, ``Leaf.send_event,
      ``ReplayKey.decode_space, ``ReplayKey.padded_path,
      ``DispatchReply.skip_notify, ``DispatchReply.no_wait_cost, ``DispatchReply.owner_waits_cost,
      ``WaitForChain.inaccessible,
      ``KeyText.specification, ``KeyText.exact, ``KeyText.bound, ``KeyText.valid,
      ``KeyDiagnostics.interrupted, ``KeyDiagnostics.complete, ``KeyDiagnostics.selected,
      ``KeyDiagnostics.exact_cost,
      ``NumberWriter.fits, ``NumberWriter.no_breaks, ``NumberWriter.write_exact,
      ``CompactWriter.layout, ``CompactWriter.strict_value, ``CompactWriter.strict_lines,
      ``FirstRefusal.reports_least, ``FirstRefusal.first_tie,
      ``FirstRefusal.order_independent, ``FirstRefusal.exact_work, ``FirstRefusal.extend,
      ``FirstRefusal.comparison_bytes,
      ``FanoutKey.accepted, ``FanoutKey.priority, ``FanoutKey.index_iff, ``FanoutKey.cost,
      ``FanoutKey.batch,
      ``StringWriter.byte, ``StringWriter.flush, ``StringWriter.quoted,
      ``StringWriter.records, ``StringWriter.charged, ``StringWriter.converted,
      ``OriginCodec.caller_iff, ``OriginCodec.read_iff, ``OriginCodec.round_trip,
      ``OriginCodec.order, ``OriginCodec.attribution, ``OriginCodec.script_refused,
      ``OriginCodec.distinct, ``OriginCodec.sent_once,
      ``Memory.AtomicReplace.rejected, ``Memory.AtomicReplace.wrong_count,
      ``Memory.AtomicReplace.unique_match, ``Memory.AtomicReplace.splice,
      ``Memory.AtomicReplace.distinct_anchors, ``Memory.AtomicReplace.stale,
      ``Memory.AtomicReplace.invalid_utf8,
      ``Suspended.waiter_iff, ``Suspended.waiter_reader, ``Suspended.waiter_order,
      ``Suspended.waiter_capacity, ``Suspended.stall_report,
      ``TaskFacts.exact, ``TaskFacts.capacity_safe,
      ``Emitter.Limit.path_copies, ``Emitter.Limit.copied_words,
      ``Emitter.sequence_cost, ``Emitter.grant_work,
      ``EventBuilders.abandonment_path, ``EventBuilders.terminal_paths,
      ``EventBuilders.skipped_paths, ``EventBuilders.shutdown_moves,
      ``EventBuilders.leak_copies,
      ``Registration.Backing.shutdown_copies,
      ``YamlInput.count_exact, ``YamlInput.header_extent, ``YamlInput.last_line,
      ``YamlInput.normalized_input, ``YamlInput.normalize_bound,
      ``YamlInput.rejected_body, ``YamlInput.accepted_bound, ``YamlInput.line_extent,
      ``YamlInput.progress,
      ``YamlInput.exact_input, ``YamlInput.file_mark, ``YamlInput.mark_in_slice,
      ``YamlInput.message_intact, ``YamlInput.span_exact, ``YamlInput.no_wrap,
      ``YamlInput.line_only,
      ``Vfs.MountChildren.ancestor, ``Vfs.MountChildren.visible_iff,
      ``Vfs.MountChildren.segment, ``Vfs.MountChildren.first_match,
      ``Vfs.MountChildren.no_match, ``Vfs.MountChildren.copied,
      ``Vfs.MountChildren.preserves, ``Vfs.MountChildren.ordered,
      ``Vfs.MountChildren.virtual_directory, ``Vfs.MountChildren.absent,
      ``Vfs.MountChildren.error_priority,
      ``Vfs.Interleaving.projection, ``Vfs.Interleaving.copies,
      ``Vfs.Interleaving.released,
      ``LinkFailure.queue_partition, ``LinkFailure.queue_cost,
      ``LinkFailure.waiting_bound,
      ``JsonWire.payload,
      ``JsonWire.lossy_width, ``JsonWire.quoted, ``JsonWire.lines_size,
      ``JsonScalar.no_node, ``JsonScalar.text_budget, ``JsonScalar.integral,
      ``JsonScalar.special, ``JsonScalar.expansion, ``JsonScalar.retained,
      ``JsonStack.restored, ``JsonStack.recovered,
      ``JsonObject.admitted, ``JsonObject.key_refused, ``JsonObject.strict_bytes,
      ``JsonObject.failed_value, ``JsonObject.complete,
      ``JsonTable.formatting,
      ``JsonPath.single_pass, ``JsonPath.repeated_key,
      ``IdleCapacity.room, ``IdleCapacity.increment, ``IdleCapacity.dispatch_empty,
      ``Abandon.accounting, ``Abandon.copy_bound,
      ``Registration.Backing.surviving_task, ``Registration.Backing.settled,
      ``Abandon.snapshot, ``Abandon.all_stopped,
      ``Abandon.exact_cleanup, ``Abandon.repeated, ``Abandon.diagnostics,
      ``Teardown.Clocks.monotone, ``Teardown.Clocks.retained,
      ``ClockView.skipped, ``ClockView.live_join,
      ``Teardown.Joins.exact_calls, ``Teardown.Joins.linear_joins,
      ``Teardown.Joins.scan_bound, ``Teardown.Joins.multiplicity,
      ``Teardown.Joins.after_teardown,
      ``LinkFailure.root_error, ``LinkFailure.finder_location, ``LinkFailure.last_line,
      ``LinkFailure.traversal, ``LinkFailure.halted, ``LinkFailure.lookup_failure,
      ``LinkFailure.parse_failure, ``LinkFailure.agrees, ``LinkFailure.complete,
      ``Vfs.ClaimKeys.longest, ``Vfs.ClaimKeys.suffix, ``Vfs.ClaimKeys.same_decision,
      ``Vfs.ClaimKeys.unused, ``Vfs.ClaimKeys.checked_pair, ``Vfs.ClaimKeys.suffix_saved,
      ``Tasks.IdleCap.within, ``Tasks.IdleCap.costs,
      ``Suspended.ParkInbox.releases, ``Suspended.ParkInbox.no_owner,
      ``Suspended.ParkInbox.selected, ``Suspended.ParkInbox.readmission,
      ``PlainCopy.replay, ``PlainCopy.nested, ``PlainCopy.unread, ``PlainCopy.budget,
      ``PlainCopy.passes, ``PlainCopy.bounded,
      ``NestedDecode.key_error, ``NestedDecode.first_error, ``NestedDecode.duplicate,
      ``NestedDecode.exhausted, ``NestedDecode.round_trip, ``NestedDecode.read_bound,
      ``Vfs.RealName.preserves_offset, ``Vfs.RealName.rejects_backslash,
      ``Vfs.RealName.borrowed, ``Vfs.RealName.list_glob, ``Vfs.RealName.round_trip,
      ``Inbox.Send.refusal, ``Inbox.Send.unavailable, ``Inbox.Send.stopped,
      ``Inbox.Send.queued_fifo, ``Inbox.Send.admitted, ``Inbox.Send.quiet_fifo,
      ``CancelTimer.author_refused, ``CancelTimer.author_live,
      ``CancelTimer.author_terminal,
      ``JoinSlots.slot, ``JoinSlots.aliases, ``JoinSlots.balance, ``JoinSlots.full,
      ``JoinSlots.timeout,
      ``Cancel.Waiters.finished, ``Cancel.Waiters.ready_cleanup,
      ``Cancel.Waiters.stays_ready,
      ``Vfs.DescendantPath.reuse,
      ``Vfs.DescendantWalk.coverage, ``Vfs.DescendantWalk.policy_order,
      ``Vfs.DescendantWalk.bounds, ``Vfs.DescendantWalk.sibling_savings,
      ``Vfs.DescendantWalk.first_invalid, ``Vfs.DescendantWalk.last_directory_first,
      ``TimedWait.routes, ``TimedWait.one_less, ``TimedWait.rejected,
      ``TimedWait.refused_start, ``TimedWait.started, ``TimedWait.completed,
      ``TimedWait.fired, ``TimedWait.refused, ``TimedWait.suspended, ``TimedWait.first,
      ``TimedWait.first_timeout, ``TimedWait.first_refused,
      ``WaitList.matches_filter, ``WaitList.cost, ``WaitList.survivors, ``WaitList.work,
      ``JoinKeys.same_identity, ``JoinKeys.matches_delivery, ``JoinKeys.no_wrong_member,
      ``JoinKeys.once, ``JoinKeys.removed, ``JoinKeys.no_substitution,
      ``JoinKeys.at_most_two,
      ``WaitRequests.joined, ``WaitRequests.empty, ``WaitRequests.first_error,
      ``WaitRequests.timer_error, ``WaitRequests.member_fields,
      ``WaitRequests.timer_fields, ``WaitRequests.cancel_timer,
      ``EffectSources.frozen_grants, ``EffectSources.drain_from_failure,
      ``Vfs.DescendantPath.accepted, ``Vfs.DescendantPath.literal_backslash,
      ``Vfs.DescendantPath.canonical_child, ``Vfs.DescendantPath.no_rebuild,
      ``OfferTargets.held_prefix, ``OfferTargets.budget, ``OfferTargets.exact_snapshot,
      ``OfferTargets.nested, ``OfferTargets.hole, ``OfferTargets.indexed,
      ``OfferTargets.first_failure,
      ``Pairs.ordered, ``Pairs.complete, ``Pairs.independent, ``Pairs.exhausted,
      ``Pairs.yielded,
      ``KeySort.permutation, ``KeySort.sorted, ``KeySort.stable, ``KeySort.accepted,
      ``KeySort.materialized,
      ``Arrange.rearranged, ``Arrange.permutation,
      ``ErrorRendering.windows_identifier,
      ``Timers.stop_live, ``Timers.stop_terminal,
      ``CancelTimer.refused, ``CancelTimer.live, ``CancelTimer.terminal,
      ``Vfs.ModePolicy.no_late_inspection, ``Vfs.ModePolicy.inspection_refusal,
      ``Vfs.ModePolicy.ended_refusal, ``Vfs.ModePolicy.plan_tree,
      ``Vfs.ModePolicy.blocked_descendant,
      ``Public.tool_file_denied,
      ``FileRequest.classification, ``FileRequest.denied,
      ``ToolPermission.policy,
      ``Lookup.no_whitespace_lookup,
      ``ProseScan.same_step, ``ProseScan.parse_runtime_agreement,
      ``Placeholder.accepts_iff, ``Placeholder.whitespace_first,
      ``Placeholder.placeholder_line,
      ``BatchReport.reporting, ``BatchReport.closed,
      ``Cancel.Release.exact_release, ``Cancel.Release.termination,
      ``Cancel.Release.depth,
      ``CountSeeds.selection, ``CountSeeds.borrowed, ``CountSeeds.through_freeze,
      ``CountSeeds.preserve,
      ``OfferKeys.existing, ``OfferKeys.new_key, ``OfferKeys.growth,
      ``BatchOrder.any_order,
      ``ToolCall.decrement, ``ToolCall.empty_barrier,
      ``BatchCompletion.dispatch_invariant, ``BatchCompletion.equivalent,
      ``BatchCompletion.partial_batch, ``BatchCompletion.full_batch,
      ``BatchCompletion.ordered, ``BatchCompletion.first_error,
      ``BatchCompletion.last_slot, ``BatchCompletion.repeated,
      ``BatchCompletion.conversion, ``BatchCompletion.dispatch_error,
      ``BatchCompletion.readiness_cost, ``BatchCompletion.previous_cost,
      ``StageGate.overlap, ``StageGate.no_interference, ``StageGate.isolated_publication,
      ``StageGate.separate_gate_collision,
      ``EventDecode.item_handoff, ``EventDecode.item_round_trip, ``EventDecode.item_error,
      ``EventDecode.item_distinct,
      ``StatVisibility.matches_lookup, ``StatVisibility.invalid, ``StatVisibility.catalog_first,
      ``StatVisibility.registry_failure,
      ``Timers.canceled_run, ``Timers.live_timer, ``Timers.terminal,
      ``Timers.between_rounds, ``Timers.drop_waiting, ``Timers.fire_waiting,
      ``Timers.protected_wait, ``Timers.deferred,
      ``Timers.not_resuming, ``Timers.next_round, ``Timers.unrelated_join,
      ``Help.complete, ``Help.ordered, ``Help.lookup,
      ``ReplayKey.digits_spec, ``ReplayKey.component_spec, ``ReplayKey.path_size,
      ``ReplayKey.path_roundtrip, ``ReplayKey.roundtrip, ``ReplayKey.malformed,
      ``ReplayKey.invalid_task, ``ReplayKey.parsed_depth, ``ReplayKey.reversed,
      ``ReplayKey.no_collision, ``ReplayKey.required_once, ``ReplayKey.reencode,
      ``ReplayKey.handoff,
      ``Memory.AtomicIO.serialized, ``Memory.AtomicIO.new_log,
      ``Memory.AtomicIO.last_write, ``Memory.AtomicIO.range_snapshot,
      ``Memory.AtomicIO.rejected, ``Memory.AtomicIO.created,
      ``Memory.AtomicIO.unrelated_file,
      ``Catalog.successful_moves, ``Catalog.first_refusal,
      ``Grouping.findPack_exact, ``Grouping.eliminated, ``Grouping.first_slot,
      ``Grouping.drain_once, ``Grouping.lookup_no_copies, ``Grouping.group_ownership,
      ``CatalogPacks.exact_members, ``CatalogPacks.first_offers,
      ``Membership.borrowed, ``Membership.owned, ``Membership.equivalent,
      ``Membership.acceptance, ``Membership.accepted, ``Membership.parsed_membership,
      ``Vfs.Path.idempotent,
      ``NonEmpty.ownership, ``NonEmpty.extended, ``NonEmpty.element, ``NonEmpty.empty,
      ``NonEmpty.accepted, ``NonEmpty.first_failure, ``NonEmpty.copies,
      ``NonEmpty.message,
      ``TaskStatus.ordered, ``TaskStatus.sequence_identity, ``TaskStatus.common,
      ``TaskStatus.lifecycle, ``TaskStatus.faithful,
      ``Vfs.Path.unchanged, ``Vfs.Path.direct,
      ``DeliveryEnvelope.success, ``DeliveryEnvelope.failed_member,
      ``DeliveryEnvelope.single_vector, ``DeliveryEnvelope.identity,
      ``DeliveryEnvelope.reraised, ``DeliveryEnvelope.fatal_priority,
      ``Vfs.ModePolicy.classify, ``Vfs.ModePolicy.read_allowed,
      ``Vfs.ModePolicy.mutations, ``Vfs.ModePolicy.last_write, ``Vfs.ModePolicy.changing,
      ``Vfs.ModePolicy.stable, ``Vfs.ModePolicy.last_minute_refusal,
      ``EffectSources.partition, ``EffectSources.boundary, ``EffectSources.exact_writers,
      ``EffectSources.serial_history, ``EffectSources.accounted,
      ``EffectSources.after_limit, ``EffectSources.both_ids,
      ``ToolEnvelope.no_clone, ``ToolEnvelope.script, ``ToolEnvelope.adhoc,
      ``ToolEnvelope.model, ``ToolEnvelope.malformed, ``ToolEnvelope.missing_handler,
      ``ToolEnvelope.conversion_failed, ``ToolEnvelope.structured_yield,
      ``NumericBounds.deferred,
      ``NativeJson.admission, ``NativeJson.published, ``NativeJson.failures,
      ``NativeJson.lifetime, ``NativeJson.copy_bound,
      ``Vfs.ExplicitClose.closed_acquisition, ``Vfs.ExplicitClose.overlapping_spawn,
      ``Vfs.ExplicitClose.spawn_failure, ``Vfs.ExplicitClose.closed_operations,
      ``Vfs.ExplicitClose.closed_foreign_claim, ``Vfs.ExplicitClose.end_idempotent,
      ``Lua.LiveIds.overwrite, ``Lua.LiveIds.same_order, ``Lua.LiveIds.read,
      ``Lua.LiveIds.storage,
      ``PathGrammar.sound, ``PathGrammar.scan_bound, ``PathGrammar.permitted,
      ``PathGrammar.first_error, ``PathGrammar.unknown, ``PathGrammar.dangling,
      ``PathGrammar.triple_slash, ``PathGrammar.zero_first, ``PathGrammar.usable,
      ``PathGrammar.escaped, ``PathGrammar.trailing,
      ``Validation.render_budget, ``StringChecks.report, ``StringChecks.verdict,
      ``StringChecks.accepted, ``StringChecks.work_bound,
      ``JsonKind.single, ``JsonKind.integer_iff, ``JsonKind.union_iff,
      ``JsonKind.unsupported, ``JsonKind.refusal_kind, ``JsonKind.cost,
      ``Vfs.References.attach_balance, ``Vfs.References.release_balance,
      ``Vfs.References.acquire_balance, ``Vfs.References.last_reference_race,
      ``Vfs.References.forwarded_refusal, ``Vfs.References.fresh_refusal,
      ``InferenceMetrics.aligned, ``InferenceMetrics.slot, ``InferenceMetrics.round_trip,
      ``InferenceMetrics.refusal, ``InferenceMetrics.required_keys,
      ``InferenceMetrics.legacy, ``InferenceMetrics.sections,
      ``NumericBounds.side_exact, ``NumericBounds.message, ``NumericBounds.accepts_iff,
      ``NumericBounds.cost, ``NumericBounds.four_failures, ``NumericBounds.diagnostics,
      ``BlockReturn.first_only, ``BlockReturn.renderer_bound, ``BlockReturn.classify,
      ``BlockReturn.resume_chain,
      ``Admission.SpawnAdmission.no_scratch, ``Admission.SpawnAdmission.ranking_size,
      ``Admission.SpawnAdmission.agrees, ``Admission.SpawnAdmission.admission,
      ``Admission.SpawnAdmission.guaranteed, ``Admission.SpawnAdmission.blocked,
      ``Admission.SpawnAdmission.service,
      ``Runvil.TurnGroups.boundary, ``Runvil.TurnGroups.barrier,
      ``Runvil.TurnGroups.partition,
      ``Runvil.Estimate.authored, ``Runvil.Estimate.equal_totals,
      ``Runvil.Estimate.same_budget,
      ``Runvil.ToolDecode.order, ``Runvil.ToolDecode.round_trip,
      ``Runvil.ToolDecode.accepts, ``Runvil.ToolDecode.duplicate,
      ``Runvil.ToolDecode.missing_arguments,
      ``Runvil.PathIndex.literal_iff, ``Runvil.PathIndex.reject_iff,
      ``Runvil.PathIndex.exact_pick,
      ``Runvil.Vfs.MountPaths.path_contract, ``Runvil.Vfs.MountPaths.single_iff,
      ``Runvil.Vfs.MountPaths.pair_iff, ``Runvil.Vfs.MountPaths.dispatched,
      ``Runvil.Vfs.MountPaths.cross_mount, ``Runvil.Vfs.MountPaths.invokes_iff,
      ``Runvil.Vfs.MountPaths.no_cross_mount_session,
      ``Runvil.EventDecode.rejected, ``Runvil.EventDecode.round_trip,
      ``Runvil.EventDecode.replay_key,
      ``Runvil.CanonicalPath.recover, ``Runvil.CanonicalPath.distinct,
      ``Runvil.CanonicalPath.address, ``Runvil.CanonicalPath.resolves,
      ``Runvil.CanonicalPath.path_output,
      ``Runvil.Requirements.conflict_refused, ``Runvil.Requirements.unavailable_hidden,
      ``Runvil.Lua.PackObjects.eligible, ``Runvil.Lua.PackObjects.registered,
      ``Runvil.Lua.PackObjects.shared, ``Runvil.Lua.PackObjects.outside,
      ``Runvil.Lua.PackObjects.extras_filter, ``Runvil.Lua.PackObjects.extras_names,
      ``Runvil.Lua.PackObjects.fresh_extras, ``Runvil.Lua.PackObjects.extras_once,
      ``Runvil.Lua.PackObjects.catalog_kind, ``Runvil.Lua.PackObjects.catalog_tools,
      ``Runvil.Lua.PackObjects.live_tools, ``Runvil.Lua.PackObjects.unavailable,
      ``Runvil.Lua.PackObjects.conflict,
      ``Runvil.ProxyViews.initial_flat, ``Runvil.ProxyViews.resolution,
      ``Runvil.ProxyViews.unregistered, ``Runvil.ProxyViews.wrap,
      ``Runvil.ProxyViews.register_flat, ``Runvil.ProxyViews.surviving_view,
      ``Runvil.ProxyViews.walk_target, ``Runvil.ProxyViews.idempotent,
      ``Runvil.ProxyViews.unreadable, ``Runvil.ProxyViews.repeated_walks,
      ``Runvil.ProxyViews.one_length_callback,
      ``Runvil.ProseRestore.block_order, ``Runvil.ProseRestore.raised,
      ``Runvil.ProseRestore.restored, ``Runvil.ProseRestore.retry,
      ``Runvil.ProseRestore.caller_hit,
      ``Runvil.SectionMiss.ordered, ``Runvil.SectionMiss.actionable,
      ``Runvil.SectionMiss.agrees, ``Runvil.SectionMiss.first_missing,
      ``Runvil.ModelSelection.live_update,
      ``Runvil.ProseMemo.callback_unlocked, ``Runvil.ProseMemo.retry,
      ``Runvil.ProseMemo.recursive, ``Runvil.ProseMemo.published, ``Runvil.ProseMemo.hit,
      ``Runvil.ProseMemo.stable,
      ``Runvil.LibraryIdentity.round_trip, ``Runvil.LibraryIdentity.no_alias,
      ``Runvil.LibraryIdentity.bounded, ``Runvil.LibraryIdentity.invalid_origin,
      ``Runvil.LibraryIdentity.relative_origin, ``Runvil.LibraryIdentity.library_child,
      ``Runvil.LibraryIdentity.library_sibling,
      ``Runvil.LuaCancellation.first_wins, ``Runvil.LuaCancellation.no_handle,
      ``Runvil.LuaCancellation.shared_polls,
      ``Runvil.Lua.PreludeInstall.activation, ``Runvil.Lua.PreludeInstall.native_failure,
      ``Runvil.Lua.PreludeInstall.activated, ``Runvil.Lua.PreludeInstall.declared,
      ``Runvil.Lua.PreludeInstall.allowed, ``Runvil.Lua.PreludeInstall.earlier,
      ``Runvil.Lua.PreludeInstall.blocked, ``Runvil.Lua.PreludeInstall.success,
      ``Runvil.Lua.PreludeInstall.ordered, ``Runvil.Lua.PreludeInstall.whitelist,
      ``Runvil.Lua.PreludeInstall.lookup_boundary,
      ``Runvil.Lua.PreludeInstall.protected_names, ``Runvil.Lua.PreludeInstall.disjoint,
      ``Runvil.LiveNext.least_live_successor, ``Runvil.LiveNext.stops_iff,
      ``Runvil.LiveNext.order_independent, ``Runvil.LiveNext.complete_walk,
      ``Runvil.LiveNext.no_position_buffers, ``Runvil.LiveNext.owned_cost,
      ``Markdown.Block.payload_entry, ``Admission.Ordered.append, ``StoreDispatch.refused,
      ``RoundGuard.at_most_one, ``RoundGuard.interrupted, ``RoundGuard.accounting,
      ``RoundGuard.room,
      ``Vfs.Perform.roundtrip, ``Vfs.Perform.injective, ``Vfs.Perform.answer,
      ``Vfs.Perform.refused, ``Vfs.Perform.deleted, ``Vfs.Perform.remove_missing,
      ``Vfs.Perform.stat_observed,
      ``LibraryLoad.refused, ``LibraryLoad.schedule, ``LibraryLoad.balanced,
      ``LibraryLoad.active,
      ``EffectSources.closed, ``EffectSources.ordinary, ``EffectSources.writer_bound,
      ``EffectSources.ceiling, ``EffectSources.allocate, ``EffectSources.next_ids,
      ``EffectSources.poll_count,
      ``CoroFailure.no_trace, ``CoroFailure.consume_once, ``CoroFailure.read_table,
      ``CoroFailure.borrowed_iff, ``CoroFailure.author_frames, ``CoroFailure.keep_tail,
      ``CoroFailure.fatal_wins, ``CoroFailure.table_priority,
      ``CoroFailure.retrieval_failure, ``CoroFailure.same_location,
      ``Vfs.Metadata.observed, ``Vfs.Metadata.missing_modified, ``Vfs.Metadata.listing,
      ``Vfs.Metadata.bare,
      ``Vfs.PlainLines.full, ``Vfs.PlainLines.partial_range, ``Vfs.PlainLines.selection,
      ``Vfs.PlainLines.crlf,
      ``ErrorRendering.windows, ``ErrorRendering.unix, ``ErrorRendering.hidden,
      ``ErrorRendering.unchanged, ``ErrorRendering.exact_size,
      ``Discard.pinned, ``Discard.equivalent, ``Discard.changed_iff, ``Discard.rewrite,
      ``Discard.plan,
      ``RecordValidation.accepted_iff, ``RecordValidation.plain_record,
      ``RecordValidation.budget_order,
      ``HostProgress.answered, ``HostProgress.monotone, ``HostProgress.calls,
      ``HostProgress.available, ``HostProgress.decreases, ``HostProgress.bound,
      ``HostProgress.eventual, ``HostProgress.fresh, ``HostProgress.published_bound,
      ``AllChains.Others.cost_le, ``AllChains.Served.spent, ``AllChains.spent,
      ``AllChains.decreases, ``AllChains.cost_bound, ``AllChains.drain, ``AllChains.poll,
      ``Vfs.RelativeError.fields_identity, ``Vfs.RelativeError.rebuild_path,
      ``Vfs.RelativeError.rebuild_tag, ``Vfs.RelativeError.rebuild_fields,
      ``Vfs.MountedError.keeps_tag, ``Vfs.MountedError.root_identity,
      ``Vfs.MountedError.no_path, ``Vfs.MountedError.location,
      ``Vfs.MountedError.canonical_error, ``Vfs.MountedError.nested,
      ``Vfs.MountedError.session_error,
      ``Vfs.RelativeError.update_spec, ``Vfs.RelativeError.preserves,
      ``Vfs.RelativeError.already_relative, ``Vfs.RelativeError.rooted,
      ``ChainProgress.classify, ``ChainProgress.progress, ``ChainProgress.Prefix.cost,
      ``ChainProgress.initial_cursor, ``ChainProgress.bounded, ``ChainProgress.straight,
      ``JsonTable.cycle, ``JsonTable.depth, ``JsonTable.too_many, ``JsonTable.balanced,
      ``JsonTable.invariant,
      ``ErrorMapping.stable, ``ErrorMapping.separate, ``ErrorMapping.stable_reason,
      ``ErrorMapping.mapping, ``ErrorMapping.permission, ``ErrorMapping.rename_error,
      ``JsonKeys.owned_text, ``JsonKeys.borrowed, ``JsonKeys.exact,
      ``JsonKeys.no_duplicates,
      ``Fragments.projection,
      ``ModelSelection.publication, ``ModelSelection.failure,
      ``ModelSelection.get_preserves_current, ``ModelSelection.current_iff,
      ``ModelSelection.use_current, ``ModelSelection.catalog,
      ``VarRebuild.install_iff, ``VarRebuild.paired,
      ``Join.deliver_captured,
      ``Tasks.ReplyClock.handoff,
      ``Admission.SpawnOrder.dispatch_exact, ``Admission.SpawnOrder.invariant,
      ``Admission.SpawnOrder.membership,
      ``VarGuard.root_iff, ``VarGuard.field_iff, ``VarGuard.object, ``VarGuard.index_iff,
      ``VarGuard.no_gap, ``VarGuard.path_cost, ``VarGuard.denied,
      ``VarGuard.invalid_value, ``VarGuard.mirror, ``VarGuard.erase,
      ``ClockView.scope_absent, ``ClockView.snapshot, ``ClockView.owner_unchanged,
      ``ClockView.joined, ``ClockView.reply_boundary, ``ClockView.sharing,
      ``RealRename.once, ``RealRename.stages, ``RealRename.prepared_once,
      ``RealRename.rooted, ``RealRename.ready_iff, ``RealRename.replacement_iff,
      ``RealRename.self, ``RealRename.below_iff, ``RealRename.cycle, ``RealRename.failure,
      ``Admission.ResumeDelay.ordered_commit, ``Admission.ResumeDelay.scratch_only_selected,
      ``Admission.ResumeDelay.stalled, ``Admission.ResumeDelay.scratch_bound,
      ``Admission.ResumeDelay.plan_prefix, ``Admission.ResumeDelay.eligible,
      ``Admission.ResumeDelay.missed, ``Admission.ResumeDelay.delay,
      ``Admission.ResumeDelay.enough_room, ``Admission.ResumeDelay.must_resume,
      ``Admission.ResumeDelay.service,
      ``Handover.progressive, ``Handover.no_room, ``Handover.fits, ``Handover.arithmetic,
      ``Handover.handover,
      ``TrimBatches.visits, ``TrimBatches.all_changes, ``TrimBatches.protected_members,
      ``TrimBatches.work,
      ``Encoding.append, ``Encoding.retained, ``Encoding.equivalent, ``Encoding.bounded,
      ``Encoding.reduced, ``Encoding.omit_batch,
      ``RealAppend.steps, ``RealAppend.rooted_open,
      ``EntryRemoval.route, ``EntryRemoval.contained, ``EntryRemoval.leaf,
      ``EntryRemoval.dangling,
      ``Pairing.Conversation.retained, ``Pairing.Conversation.valid_iff,
      ``IteratorSnapshot.first_live, ``IteratorSnapshot.lookup_failure,
      ``IteratorSnapshot.drained, ``IteratorSnapshot.stays_done,
      ``Sanitize.exact_slices, ``Sanitize.hidden, ``Sanitize.strip_block,
      ``Sanitize.tagless, ``Sanitize.tagged,
      ``Pairing.valid_declaration, ``Pairing.index_keys, ``Pairing.missing_order,
      ``Pairing.probe_bound, ``Pairing.exactly_once,
      ``ArenaTokens.ordered, ``ArenaTokens.exhaustion, ``ArenaTokens.token_range,
      ``ArenaTokens.untagged, ``ArenaTokens.wrong_prefix, ``ArenaTokens.separate,
      ``ArenaTokens.stale, ``ArenaTokens.restore,
      ``Shrink.exact_size, ``Shrink.replace_cost, ``Shrink.linear, ``Shrink.output,
      ``Parents.identity_count, ``Parents.race, ``Parents.owns, ``Parents.top_down,
      ``Parents.rooted, ``Parents.shortened, ``Parents.prepared, ``Parents.rolled_back,
      ``Parents.boundary,
      ``ClientBlocks.same_order, ``ClientBlocks.across_messages, ``ClientBlocks.copies,
      ``ClientBlocks.synchronized,
      ``Markdown.SearchList.root_iff, ``Markdown.SearchList.next_iff,
      ``Markdown.SearchList.patch_slot, ``Markdown.SearchList.preorder,
      ``Markdown.SearchList.present, ``Markdown.SearchList.distinct,
      ``Markdown.SearchList.stable, ``Markdown.SearchList.first_occurrence,
      ``Markdown.SearchList.one_step,
      ``Publication.order, ``Publication.success, ``Publication.failure,
      ``Publication.published, ``Publication.rollback_after_failure,
      ``FieldKeys.only_results, ``FieldKeys.cached_bytes,
      ``Elision.exact_scan, ``Elision.reuse_iff, ``Elision.publish_iff, ``Elision.stable,
      ``Elision.no_second_build, ``Elision.preserved_key,
      ``Absolute.require_iff, ``Absolute.ancestor_cost, ``Absolute.six_titles,
      ``RealWrite.write_steps, ``RealWrite.copy_steps, ``RealWrite.rooted_write,
      ``RealWrite.rooted_copy,
      ``NativeDispatch.field_receiver, ``NativeDispatch.callable_iff,
      ``NativeDispatch.refuse_oversize, ``NativeDispatch.handoff,
      ``NativeDispatch.bad_argument, ``NativeDispatch.results,
      ``NativeDispatch.handle_count,
      ``Clip.preserves, ``Clip.clone_cost, ``Clip.within_limit, ``Clip.clip,
      ``Markdown.Sections.start_sets, ``Markdown.Sections.terminal,
      ``Markdown.Sections.forward, ``Markdown.Sections.miss,
      ``Markdown.Sections.safe_index, ``Markdown.Sections.indexed,
      ``Markdown.Sections.eligible,
      ``Staging.distinct, ``Staging.disjoint, ``Staging.exclusive, ``Staging.stop,
      ``CompilePolicy.refused_body, ``CompilePolicy.publish_iff,
      ``CompilePolicy.source_work, ``CompilePolicy.embedded_debug,
      ``CompilePolicy.stock_required,
      ``MarkerName.disjoint_matches, ``MarkerName.fresh, ``MarkerName.length_bound,
      ``Stats.pack_lookup, ``Stats.pack_step, ``Stats.tool_lookup, ``Stats.tool_step,
      ``Stats.pack_copies_once, ``Stats.tool_copies_once,
      ``AbsoluteLine.exact_or_overflow, ``AbsoluteLine.previous_line,
      ``AbsoluteLine.last_line,
      ``JsonDecode.admission, ``JsonDecode.rejected, ``JsonDecode.publish_iff,
      ``JsonDecode.complete, ``JsonDecode.first_error, ``JsonDecode.literal_key,
      ``JsonDecode.key_copies,
      ``Markdown.Roundtrip.boundaries, ``Markdown.Roundtrip.maximal,
      ``Markdown.Roundtrip.roundtrip, ``Markdown.Roundtrip.blank_body,
      ``Markdown.Roundtrip.with_header,
      ``Markdown.Events.valid, ``Markdown.Events.nonempty,
      ``Markdown.Events.body_partition, ``Markdown.Events.nested,
      ``Markdown.Events.top_level, ``Markdown.Events.inline_exact,
      ``Markdown.Events.parse_body,
      ``Markdown.Block.access, ``Markdown.Block.partition,
      ``Counts.poison, ``Counts.seeded, ``Counts.first_use, ``Counts.independent,
      ``TableShape.dense, ``TableShape.first_missing, ``TableShape.counter_fits,
      ``TableShape.empty, ``TableShape.integer_keys, ``TableShape.list_iff,
      ``TableShape.named_object, ``TableShape.invalid_key, ``TableShape.mixed,
      ``PromptContext.internal, ``PromptContext.frontmatter, ``PromptContext.body_failure,
      ``PromptContext.located, ``PromptContext.first_file, ``PromptContext.no_location,
      ``RealRange.stages, ``RealRange.opened, ``RealRange.agreement,
      ``RealRange.partial_failure,
      ``EncodeLines.ordered_result, ``EncodeLines.conversion_first,
      ``EncodeLines.writer_first, ``EncodeLines.live_rows,
      ``JoinVirtual.split_slash, ``JoinVirtual.one_plain, ``JoinVirtual.identity,
      ``JoinVirtual.rejected, ``JoinVirtual.join_iff, ``JoinVirtual.accepted_route,
      ``JoinVirtual.contained, ``JoinVirtual.routes, ``JoinVirtual.joined,
      ``JoinVirtual.dangling_final,
      ``BodySpan.inside_scalar, ``BodySpan.coordinates, ``BodySpan.exact_range,
      ``BodySpan.duplicate_heading, ``BodySpan.beyond_end,
      ``Contain.contained, ``Contain.cost, ``Contain.dangling, ``Contain.nearest,
      ``Contain.ordinary, ``Contain.parent_dangling,
      ``TypeList.accepts, ``TypeList.probes, ``TypeList.first_match, ``TypeList.bounded,
      ``TypeList.refusal, ``TypeList.short_refusal,
      ``SchemaWalk.recursive_report, ``SchemaWalk.node_errors, ``SchemaWalk.object_order,
      ``SchemaWalk.array_order, ``SchemaWalk.child_order, ``SchemaWalk.guards,
      ``SchemaWalk.probe_verdict, ``SchemaWalk.first_errors, ``SchemaWalk.valid_iff,
      ``SchemaWalk.same_decision,
      ``Progress.empty_progress, ``Progress.Prefix.cost, ``Progress.bounded,
      ``Progress.canceled, ``Progress.StopsBy.drained, ``Progress.StopsBy.result,
      ``Progress.resumed, ``Progress.cycle, ``Progress.poll_returns,
      ``ToolEvent.bound, ``ToolEvent.rebind, ``ToolEvent.wire, ``ToolEvent.arguments_once,
      ``ArrayPaths.preserved, ``ArrayPaths.fits,
      ``Claims.Retention.pattern_subset,
      ``Claims.PatternReaders.representative, ``Claims.PatternReaders.slots,
      ``Claims.PatternReaders.diagnostic,
      ``Registration.Worker.internal, ``Registration.Worker.continued,
      ``Registration.Worker.workers, ``Registration.Worker.admission,
      ``Registration.Worker.service_bound, ``Registration.Worker.at_front,
      ``Registration.Worker.no_live_stop,
      ``EventWire.agrees, ``EventWire.header, ``EventWire.distinct,
      ``EventWire.recover_variant, ``EventWire.once,
      ``RequestText.validation, ``RequestText.retained_text, ``RequestText.task_id,
      ``RequestText.store_operation, ``RequestText.unknown_store,
      ``RequestText.invalid_names,
      ``Claims.Retention.per_scope, ``Claims.Retention.no_invented,
      ``Claims.Retention.retained, ``Claims.Retention.local_order,
      ``Claims.Retention.collapse_iff, ``Claims.Retention.admission_preserved,
      ``Claims.Retention.view_iff, ``Claims.Retention.ordered_iff,
      ``Claims.Retention.pattern_retention, ``Claims.Retention.region_bound,
      ``Claims.Retention.ledger_bound,
      ``Registration.Backing.ended, ``Registration.Backing.Preserves.unpaid,
      ``Registration.Backing.late_reply, ``Registration.Backing.stop_rule,
      ``CallArgs.target_first, ``CallArgs.refusal, ``CallArgs.accepted,
      ``CallArgs.later_failure, ``CallArgs.text_bytes,
      ``SpawnIndex.accepted, ``SpawnIndex.missing, ``SpawnIndex.position,
      ``ToolInputs.model_iff, ``ToolInputs.script_iff, ``ToolInputs.incomplete_metadata,
      ``ToolInputs.decoder_failure, ``ToolInputs.element_iff, ``ToolInputs.success,
      ``ToolInputs.copied_once, ``ToolInputs.first_failure, ``ToolInputs.invalid_header,
      ``ToolInputs.batch_iff,
      ``Registry.valid_iff,
      ``Names.first_error, ``Names.global_roundtrip, ``Names.pack_iff, ``Names.owned_only,
      ``Shifted.extraction, ``Shifted.short_borrowed, ``Shifted.emitted,
      ``Shifted.shifted_cost,
      ``YieldRouting.comparisons, ``YieldRouting.exact_route, ``YieldRouting.invalid,
      ``YieldRouting.field_outcome, ``YieldRouting.tool_completion,
      ``YieldRouting.payload_free,
      ``Render.ordered, ``Render.reserved, ``Render.copy_bound, ``Render.cut_lines,
      ``Render.section_exact, ``Render.body_roundtrip, ``Render.header_roundtrip,
      ``Render.no_blocks, ``Render.prose_gap,
      ``Registration.drained_internal, ``Registration.settled_internal,
      ``Registration.route_frame, ``Registration.routed_internal,
      ``Registration.deliveries_internal, ``Registration.main_route,
      ``Registration.callbacks,
      ``Registration.RootWalk.start_exact, ``Registration.RootWalk.root_internal,
      ``ScalarReturn.single_value, ``ScalarReturn.block_result,
      ``Decision.fresh_only, ``Decision.unrecorded, ``Decision.submitted,
      ``Decision.no_recopy, ``Decision.corrupt_iff, ``Decision.replay,
      ``Registration.install,
      ``Registration.Internal.trans, ``Registration.cleanup,
      ``Registration.finish_internal, ``Registration.advancement,
      ``Registration.stall_check, ``Registration.cycle_internal,
      ``SeedWire.first_bad, ``SeedWire.admits, ``SeedWire.roundtrip,
      ``Registration.startup, ``Registration.Registered.internal, ``Registration.ordered,
      ``Registration.unique, ``Registration.fresh, ``Registration.register,
      ``Registration.request_file, ``Registration.answer, ``Registration.pending_keys,
      ``Registration.done_complete,
      ``Admit.exact_prefix, ``Admit.success, ``Admit.untouched, ``Admit.deferred, ``Admit.drain_continues,
      ``EventBuilders.builder_coordinates, ``EventBuilders.all_keys,
      ``EventBuilders.disjoint_stamps, ``EventBuilders.publication_bound,
      ``EventBuilders.reports_unique,
      ``Choices.work_bound,
      ``Choices.no_clones, ``Choices.consume, ``Choices.first_failure,
      ``Choices.acceptance,
      ``Equality.run_iff, ``Equality.equality_iff, ``Equality.exhausted,
      ``Claims.Overlap.dominates, ``Claims.Overlap.no_miss, ``Claims.Overlap.fallback,
      ``Claims.Overlap.row_space, ``Claims.Overlap.glob_candidates,
      ``Claims.Overlap.subtree_candidates, ``Claims.Overlap.both_orders,
      ``Claims.Overlap.glob_admission, ``Claims.Overlap.subtree_admission,
      ``Coordinates.read_back, ``Coordinates.preserves_payload, ``Coordinates.lifecycle,
      ``Coordinates.unique_replay_keys,
      ``Handoff.pending_handoff, ``Handoff.empty_pending, ``Handoff.done_no_loss,
      ``Schema.moves,
      ``Dispatch.original_buffer, ``Dispatch.invalid_script, ``Dispatch.script_result,
      ``Dispatch.model_result,
      ``Scalars.choice_writes,
      ``Vfs.Glob.Reachable.live_iff, ``Vfs.Glob.Reachable.matches_iff,
      ``Vfs.Glob.Reachable.trailing_iff, ``Vfs.Glob.Reachable.recursive_root,
      ``Vfs.Glob.Reachable.backend_agreement,
      ``Depth.guard, ``Depth.nested_bound, ``Depth.combined_bound,
      ``Depth.no_depth_overflow,
      ``IdScan.visit_bound, ``IdScan.accepted_visits_all, ``IdScan.successful_batch,
      ``Descriptor.convert_once, ``Descriptor.duplicate_shares,
      ``Descriptor.readers_share, ``Descriptor.declaration_cost,
      ``Descriptor.prepared_cost,
      ``Validation.probe_summary, ``Validation.probe_full, ``Validation.probe_equivalent,
      ``Validation.report_ok,
      ``Branches.reporting_equivalent,
      ``Numbers.cast_safe, ``Numbers.mixed_exact, ``Numbers.compare_exact,
      ``Numbers.whole_iff,
      ``Vfs.Glob.MemoryGlob.refused_iff, ``Vfs.Glob.MemoryGlob.stored_iff,
      ``Vfs.Glob.MemoryGlob.ordered, ``Vfs.Glob.MemoryGlob.multiplicity,
      ``Vfs.Glob.MemoryGlob.cost_iff,
      ``Vfs.Glob.Matcher.matches_iff, ``Vfs.Glob.Matcher.run_iff,
      ``Vfs.Glob.Matcher.step_iff, ``Vfs.Glob.Matcher.scan_roundtrip,
      ``Vfs.Glob.Matcher.scan_longest, ``Vfs.Glob.Matcher.token_bound,
      ``Vfs.Glob.Matcher.work_bound,
      ``ExtraField.segment_bound, ``ExtraField.safe_path, ``ExtraField.no_suffix_leak,
      ``FinishTitle.finish_spec, ``FinishTitle.retention_and_work,
      ``Lookup.exact_leaf, ``Lookup.invalid_first, ``Lookup.isolated, ``Lookup.bare_item,
      ``Lookup.global_once, ``Lookup.missing_iff, ``Lookup.local_path,
      ``AdhocGate.dispatch, ``AdhocGate.errors_block_call,
      ``Validation.first_sixteen, ``Validation.full_iff, ``Validation.success_iff,
      ``Validation.diagnostic,
      ``Vfs.Glob.wildcard_iff, ``Vfs.Glob.valid_iff, ``Vfs.Glob.accepted_iff,
      ``Vfs.Glob.overlong, ``Vfs.Glob.error_priority, ``Vfs.Glob.forwarded,
      ``Vfs.Glob.diagnostic, ``Vfs.Glob.backend_limit,
      ``ProseScan.escapes, ``ProseScan.first_close, ``ProseScan.partition_step,
      ``ProseScan.unclosed, ``ProseScan.single_pass, ``ProseScan.output,
      ``EscapeTitle.round_trip, ``EscapeTitle.output_cost,
      ``AdditionalKeys.sorts_iff, ``AdditionalKeys.no_extra_work,
      ``AdditionalKeys.checked_keys, ``AdditionalKeys.exact_membership,
      ``AdditionalKeys.work_bound,
      ``Vfs.Observe.getters, ``Vfs.Observe.single, ``Vfs.Observe.pair,
      ``Assembly.file_order, ``Assembly.deeper_children, ``Assembly.parent_stack,
      ``Assembly.body_preserved,
      ``Substitution.write_once, ``Substitution.null_policy, ``Substitution.verbatim,
      ``Substitution.stop_on_error,
      ``ItemText.inline_text, ``ItemText.matches_owned,
      ``Sources.body_exact, ``Sources.with_header, ``Sources.without_header,
      ``YamlBudget.admitted_iff, ``YamlBudget.refuse_prefix, ``YamlBudget.copy_bound,
      ``Vfs.RelativeGlob.same_text, ``Vfs.RelativeGlob.utf8, ``Vfs.RelativeGlob.relative,
      ``Vfs.RelativeGlob.absolute, ``Vfs.RelativeGlob.refusal,
      ``Grouping.same_groups, ``Grouping.validation_no_copies, ``Grouping.request_copies,
      ``Vfs.Router.RootGlob.same_paths, ``Vfs.Router.RootGlob.root_reuses,
      ``Vfs.Router.RootGlob.nested_payload, ``Vfs.Router.RootGlob.root_result,
      ``BodyLines.ordered_positions, ``BodyLines.saturation,
      ``Claims.Conflicts.seen_iff, ``Claims.Conflicts.fork_boundary,
      ``Claims.Conflicts.compatible_iff, ``Claims.Conflicts.admission,
      ``Claims.Conflicts.reported,
      ``Uses.accepted_iff, ``Uses.duplicate_first, ``Uses.reserved_first,
      ``Uses.invalid_prompt,
      ``ToolRoute.model, ``ToolRoute.unavailable, ``ToolRoute.dynamic_only,
      ``ToolRoute.model_requires_offer, ``ToolRoute.script, ``ToolRoute.model_only,
      ``ToolRoute.restricted_catalog,
      ``Offers.static_hit, ``Offers.dynamic_hit, ``Offers.miss_iff,
      ``Offers.selected_only,
      ``Offers.stable_static, ``Offers.stable_dynamic, ``Offers.membership,
      ``Offers.precedence, ``Offers.failure_preserved,
      ``Replay.records_first, ``Replay.inputs,
      ``Replay.same_sequence, ``Replay.replay_records, ``Replay.backlog,
      ``Scalars.whole_iff, ``Scalars.accepted_iff, ``Scalars.integer_write,
      ``Scalars.type_first, ``Scalars.string_enum, ``Scalars.integer_enum,
      ``Scalars.supplied_enum,
      ``Vfs.Close.first_error, ``Vfs.Close.all_attempted, ``Vfs.Close.exactly_once,
      ``Vfs.Close.access_release, ``Vfs.Close.public_result,
      ``Admission.Release.exact_release, ``Admission.Release.release_once,
      ``Admission.Release.wake_preserves, ``Admission.Release.borrowers_visited,
      ``Admission.Release.no_reclaim,
      ``Rounds.account, ``Rounds.capacity, ``Rounds.accepted, ``Rounds.refused_direct,
      ``Rounds.refused_render,
      ``History.live_source, ``History.render_not_created, ``History.receipt,
      ``Traversal.null_policy,
      ``Siblings.accepted_iff, ``Siblings.one_per_title, ``Siblings.duplicate,
      ``Vfs.MountCache.hit, ``Vfs.MountCache.refused, ``Vfs.MountCache.opened,
      ``Vfs.MountCache.balance, ``Vfs.MountCache.copied_bytes,
      ``Lines.same_line, ``Lines.prose_and_opening, ``Lines.invalid_offset,
      ``Lines.single_pass,
      ``Vfs.Router.component_boundary, ``Vfs.Router.route, ``Vfs.Router.unique_route,
      ``Vfs.Router.round_trip,
      ``Neighbor.position_iff, ``Neighbor.child_jump, ``Neighbor.sibling_jump,
      ``Neighbor.refusal_iff,
      ``ModelDispatch.attempts_issue, ``ModelDispatch.issued, ``ModelDispatch.refused,
      ``ModelDispatch.render_issued, ``ModelDispatch.render_refused,
      ``Interrupted.poll_limit, ``Interrupted.stop_before_chain,
      ``Cancel.Wake.unlocked, ``Cancel.Wake.local_poll, ``Cancel.Wake.exact_callbacks,
      ``Cancel.Wake.ready_or_woken,
      ``EngineTypes.Prelude.owned_input, ``EngineTypes.Prelude.clone_shares,
      ``EngineTypes.Prelude.install_order, ``EngineTypes.Prelude.installed_iff,
      ``EngineTypes.Prelude.prompt_budget,
      ``Roster.shared, ``Roster.absent,
      ``Capacity.handoff,
      ``Traversal.first_issue, ``Traversal.all_valid, ``Traversal.stop_at_first,
      ``Traversal.array_order, ``Traversal.object_order, ``Traversal.supplied,
      ``Traversal.default_copies, ``Traversal.no_default, ``Traversal.nested_required,
      ``Emitter.Record.issued, ``Emitter.Record.unlock_before_cancel,
      ``Emitter.Record.stopped, ``Emitter.Record.stamp_iff, ``Emitter.Record.effect_cost,
      ``Emitter.Record.stamp_result,
      ``Vfs.Path.identical_segments, ``Vfs.Path.equivalent, ``Vfs.Path.cancel_parent,
      ``Vfs.Path.names_preserved, ``Vfs.Path.no_escape, ``Vfs.Path.outcome_and_copies,
      ``Vfs.Path.absolute_boundary,
      ``Construct.fresh, ``Construct.refused, ``Construct.premature_answer,
      ``History.counters,
      ``Capacity.grant_trace, ``Capacity.effect_bound, ``Capacity.round_accounting,
      ``Capacity.round_bound, ``Capacity.next_ids,
      ``Vfs.StoreView.scope_refusal, ``Vfs.StoreView.backend_refusal,
      ``Vfs.StoreView.accepted,
      ``Accept.invalid_json, ``Accept.callers_agree, ``Accept.object_required,
      ``Accept.normalized_iff, ``Accept.field_refusal, ``Accept.object_cost,
      ``Children.setup_order, ``Children.path_copies, ``Children.dispatch_exact, ``Children.depth_first,
      ``Children.unlisted, ``Children.child_ready, ``Children.recover,
      ``Children.inline_spec, ``Children.inline_rejected, ``Children.recovery_rejected,
      ``Admission.Focus.owner, ``Admission.Focus.exclusive, ``Admission.Focus.enter,
      ``Admission.Focus.back, ``Admission.Focus.separate,
      ``Vfs.EndAccess.end_trace, ``Vfs.EndAccess.seen_budget,
      ``Vfs.EndAccess.retained_refused,
      ``Coroutine.envelope_failure, ``Coroutine.suspended, ``Coroutine.jump_over_error,
      ``Coroutine.map_failure, ``Coroutine.jump_slot_failure,
      ``Coroutine.jump_over_return, ``Coroutine.terminal_result,
      ``Coroutine.suspension_iff,
      ``ChainCapacity.push_exact, ``ChainCapacity.bounded, ``ChainCapacity.fresh,
      ``ChainCapacity.grants_bound,
      ``Status.Query.access, ``Status.Query.reads, ``Status.Query.running_position,
      ``Status.Query.idle_position, ``Status.Query.idle_fallback,
      ``SetupVm.handoff, ``SetupVm.ready_iff, ``SetupVm.success_trace, ``SetupVm.first_error,
      ``SetupVm.args_iff, ``SetupVm.bad_args, ``SetupVm.non_object,
      ``StoreAnswer.lifecycle, ``StoreAnswer.success, ``StoreAnswer.code_matches,
      ``StoreAnswer.classification, ``StoreAnswer.conflict_escapes,
      ``StoreAnswer.ordinary_delivered,
      ``StoreDispatch.no_store, ``StoreDispatch.no_access, ``StoreDispatch.denied,
      ``StoreDispatch.opened,
      ``Requests.routing, ``Requests.deferred, ``Requests.forward,
      ``Requests.deferred_iff, ``Requests.admission_status, ``Requests.retry_admitted,
      ``Requests.consumes, ``Admit.resume_head,
      ``Admit.Waiting.survives, ``Admit.Waiting.service, ``Admit.Waiting.unopened,
      ``Admit.Waiting.Slots.protected_slot, ``Admit.Waiting.dispatched,
      ``Receipts.compact, ``Receipts.range, ``Receipts.paid, ``Receipts.round_trip,
      ``Receipts.range_reply, ``Deferred.file_reply,
      ``Suspended.Routing.message, ``Deferred.duplicate, ``Deferred.preserved,
      ``Deferred.parent, ``Deferred.return_once, ``Deferred.parent_plan, ``Deferred.dispatch_next,
      ``Status.status_at_dispatch, ``Status.initially_unarmed, ``Status.answered,
      ``Status.after_wake,
      ``Status.distinct_tags,
      ``Exchange.map_exact,
      ``Exchange.projection_exact, ``Exchange.client_iff, ``Exchange.first_and_empty,
      ``Exchange.stops_at_first, ``Exchange.no_client,
      ``Emitter.ToolCalls.refused, ``Emitter.ToolCalls.transfer,
      ``Emitter.ToolCalls.issued, ``Emitter.ToolCalls.arguments_exact,
      ``UsageAnchor.measured_exact, ``UsageAnchor.replay_precheck,
      ``UsageAnchor.replay_admission, ``UsageAnchor.changed_history,
      ``Admission.Counters.addresses, ``Admission.Counters.initial_exact,
      ``Admission.Counters.agrees,
      ``Admission.Sparse.update, ``Admission.Sparse.storage, ``Admission.Sparse.bound,
      ``Admission.Sparse.lookup, ``Admission.Sparse.total, ``Admission.Sparse.selection,
      ``Admission.Sparse.pass,
      ``StepChain.safety, ``StepChain.deferred, ``StepChain.advance_entry,
      ``StepChain.missing_answer, ``StepChain.invalid_resume, ``StepChain.prose,
      ``StepChain.end_section, ``StepChain.install_failure, ``StepChain.vm_failure,
      ``StepChain.yield_protocol, ``StepChain.completion,
      ``ModelTurn.report_exact, ``ModelTurn.order, ``ModelTurn.ordinary_success,
      ``ModelTurn.debug_success, ``ModelTurn.signed_empty, ``ModelTurn.tool_only,
      ``ModelTurn.refused_all,
      ``Emitter.Thinking.issued, ``Emitter.Thinking.refused,
      ``Context.independent, ``Context.starts_empty, ``Context.attach_iff, ``Context.refused_iff,
      ``Context.decoded_call_iff,
      ``Origin.named_origin, ``Origin.decoded_iff,
      ``Catalog.catalog_iff, ``Catalog.tools_in_order, ``Catalog.lookup_iff,
      ``Tasks.IdleCap.parent_iff, ``Tasks.IdleCap.no_close_iff, ``Tasks.IdleCap.selection,
      ``Tasks.IdleCap.close_selected,
      ``DispatchReply.main_refused, ``DispatchReply.invalid_task, ``DispatchReply.no_wait,
      ``DispatchReply.owner_waits, ``DispatchReply.notify_failed,
      ``DispatchReply.notify_succeeded, ``DispatchReply.unclaimed_idle,
      ``Admission.SpawnQueue.indices, ``Admission.SpawnQueue.survivors,
      ``Admission.SpawnQueue.apply_starts, ``Admission.SpawnQueue.waiting_moves,
      ``Admission.SpawnQueue.sorted_prune, ``Admission.SpawnQueue.move_bound,
      ``Admission.queued_iff, ``Admission.enqueue_exact,
      ``Emitter.LibraryLoad.issued, ``Emitter.LibraryLoad.exhausted,
      ``Emitter.LibraryLoad.closed,
      ``Cancel.Waiters.created, ``Cancel.Waiters.counter_period,
      ``Cancel.Waiters.registered, ``Cancel.Waiters.replace_and_drop,
      ``Cancel.Waiters.poll_cost, ``Cancel.Waiters.no_lost_wake,
      ``Cancel.Waiters.key_reuse,
      ``Join.deliver_waiting,
      ``Tasks.Idle.idle_running, ``Tasks.Idle.not_idle, ``Tasks.Idle.wake_idle,
      ``Tasks.Idle.idle_unchanged, ``Tasks.Idle.close_idle,
      ``Schema.keywords_iff, ``Schema.first_keyword, ``Schema.object_iff,
      ``RealRemove.read_only, ``RealRemove.root_protected, ``RealRemove.resolution_error,
      ``RealRemove.metadata_error, ``RealRemove.delete_exact, ``RealRemove.rooted_delete,
      ``NoFollow.root_result, ``NoFollow.no_parent, ``NoFollow.parent_only,
      ``NoFollow.contained,
      ``Defaults.default_stored_iff, ``Defaults.missing_uses_checked_default,
      ``Defaults.null_default, ``Defaults.explicit_null, ``Defaults.supplied_wins,
      ``Links.parsed_file, ``Links.lookup_once, ``Links.linked_exactly,
      ``Tasks.Reply.publish, ``Tasks.Reply.rejected, ``Tasks.Reply.publish_to_wait,
      ``Tasks.Idle.wake_iff, ``Tasks.Idle.idle_cycle, ``Tasks.Idle.idle_newest,
      ``Tasks.Idle.close_waiting, ``Tasks.Idle.wait_after_wake,
      ``Suspended.Routing.fallback, ``Suspended.Routing.reader_first,
      ``Suspended.Routing.interrupt_once, ``Suspended.Routing.chat_delivery,
      ``Suspended.Routing.chat_rejected,
      ``Suspended.Round.first_live,
      ``Requirements.minimum_iff,
      ``Requirements.accepts_iff, ``Requirements.startup_iff,
      ``Fence.lua_like_iff, ``Fence.violation_iff, ``Fence.violation_in_bounds,
      ``TaskPaths.root_task, ``TaskPaths.child_exact, ``TaskPaths.same_key_iff,
      ``TaskPaths.ancestor_first, ``TaskPaths.sibling_order, ``TaskPaths.nested_cost,
      ``Teardown.unread_refines,
      ``Suspended.inspect_exact, ``Suspended.no_reader, ``Suspended.first_reader,
      ``Suspended.selected_reader,
      ``Suspended.waiting_for_input,
      ``Suspended.wait_exact, ``Suspended.end_wait_once, ``Suspended.accepts_once,
      ``Suspended.reject_preserves, ``Suspended.take_exact,
      ``Suspended.wake_refused, ``Suspended.wake_exact,
      ``Admission.wake_free, ``Admission.wake_queued,
      ``Walk.initial, ``Walk.nodes_exact, ``Walk.bytes_exact, ``Walk.record_exact,
      ``Walk.text_exact, ``Walk.walk_exact, ``Walk.vm_acceptance,
      ``Cancel.poll_exact, ``Cancel.poll_cost, ``Cancel.observed_iff,
      ``Cancel.propagation, ``Cancel.unrelated, ``Cancel.child_inherits,
      ``Cancel.permanent,
      ``Admission.path_strict, ``Admission.counted_once, ``Admission.call_slot,
      ``Admission.task_wake, ``Admission.call_waits,
      ``Location.prose_no_work, ``Location.lua_location, ``Location.distinct_titles_cost,
      ``Settlement.finish_exact, ``Settlement.abandon_no_push,
      ``Settlement.shutdown_no_push, ``Settlement.failure_no_push,
      ``Settlement.success_report,
      ``Registry.pack_id_iff, ``Registry.registration_iff,
      ``Selector.pick_found_iff, ``Selector.ambiguous_iff, ``Selector.diagnostic_cost,
      ``Public.replay, ``Public.cancellation, ``Public.tool_file, ``Public.late_input,
      ``Inbox.QueueMessage.done, ``Inbox.QueueMessage.ending_late,
      ``Inbox.QueueMessage.ordinary, ``Inbox.QueueMessage.granted,
      ``Inbox.QueueMessage.refused,
      ``Router.Ready.drain_quiet, ``Router.Ready.cancel_before_work,
      ``Router.Ready.canceled_on_failure, ``Router.Ready.admit_if_empty,
      ``Router.Ready.wait_or_stall,
      ``Memory.source_error, ``Memory.rejected_destination, ``Memory.self_copy,
      ``Memory.distinct_copy, ``Memory.cloned_iff,
      ``Inbox.Staged.transfer_cost, ``Inbox.Staged.keep_fifo,
      ``Inbox.Staged.unread_after_teardown,
      ``Transactions.copy_transaction, ``Transactions.rename_transaction,
      ``Transactions.accepted_iff,
      ``Router.step_decides, ``Router.shutdown_limit,
      ``Teardown.teardown_loop_spec, ``Teardown.teardown_spec,
      ``Teardown.teardown_effects,
      ``Registry.registration_contract, ``Registry.first_pack_keeps_id,
      ``Extracted.has_awaited_iff, ``Extracted.no_awaited_iff, ``Extracted.teardown_waits,
      ``Router.already_decided, ``Router.stable_finish, ``Router.before_start,
      ``Router.after_report,
      ``Router.publish_ending, ``Router.step_ending, ``Router.done_iff,
      ``Router.cancellation_trace, ``Router.live_pending, ``Router.repeat_error,
      ``Router.progress_possible, ``Router.stalled, ``Router.refused_start,
      ``Router.start_exhausted,
      ``FileRequest.stamp_limit, ``FileRequest.issue_accepted,
      ``FileRequest.issue_refused,
      ``Inbox.Deliver.stamp_limit,
      ``Finished.stamp_limit_wins,
      ``Emitter.Limit.closed, ``Emitter.Limit.implements_limit,
      ``Emitter.Limit.no_duplicate_stamps,
      ``Emitter.Limit.accepts_iff, ``Emitter.Limit.unique_keys,
      ``Emitter.Limit.failure_is_final,
      ``Inbox.Deliver.event_and_queue, ``Inbox.Deliver.batch_cost,
      ``Inbox.Messages.batch_exact, ``Inbox.Messages.receive_oldest,
      ``Inbox.Messages.receive_empty,
      ``Admission.retain_exact, ``Admission.drop_aborted_exact,
      ``Admission.planned_queued, ``Admission.aborted_not_planned, ``Admission.clear_resets,
      ``Start.accepts_iff, ``Start.first_invalid, ``Start.refusal_preserved,
      ``Navigation.nesting_limit, ``Navigation.return_to_parent,
      ``Navigation.root_exhaustion,
      ``Join.invalid_wait, ``Join.canceled_timer, ``Join.waiting_reply, ``Join.pending,
      ``Join.task_priority, ``Join.bad_timer, ``Join.waiting_timer, ``Join.park_timer,
      ``ToolCall.preserves_answer,
      ``ToolCall.open_slot, ``ToolCall.duplicate, ``ToolCall.out_of_range,
      ``ToolCall.no_batch,
      ``Anchor.failed_round, ``Anchor.reuse_iff, ``Anchor.switched_model,
      ``Visibility.owned_spec, ``Visibility.owned_timer_spec, ``Visibility.visible_spec, ``Visibility.wait_selection,
      ``Visibility.wait_owned,
      ``Tasks.Delivery.complete_live, ``Tasks.Delivery.complete_terminal,
      ``Tasks.Delivery.take_waiting, ``Tasks.Delivery.take_rejected,
      ``Tasks.Delivery.missing, ``Tasks.Delivery.final_once, ``Tasks.Delivery.after_take,
      ``History.outstanding_exact, ``History.completion_iff, ``History.withdrawal_report,
      ``Frontmatter.listed_prompts_iff, ``Frontmatter.first_invalid_prompt,
      ``Finished.success_unchanged, ``Finished.error_exact, ``Finished.details_preserved,
      ``Finished.no_caller,
      ``Apply.wrong_kind, ``Apply.dropped, ``Apply.tool_destination,
      ``Apply.store_failure, ``Apply.render_binding, ``Apply.chat_result,
      ``Apply.infer_result, ``Apply.receipt_only, ``Apply.determinism_ends,
      ``Apply.timer_once,
      ``History.paid_stays_absent,
      ``Compactors.threshold_exact, ``Compactors.near_limit_iff,
      ``Compactors.precheck_exact, ``Compactors.admission_iff,
      ``Handle.both_permissions,
      ``Admission.matches_chain_exact, ``Admission.park_wake,
      ``Admission.timer_keeps_slot, ``Admission.timeout_preserves_others,
      ``Admission.wake_requires_room,
      ``Handle.source_refusal, ``Handle.destination_verdict,
      ``FileRequest.open_call, ``FileRequest.invalid_call, ``FileRequest.closed_call,
      ``FileRequest.finished,
      ``Claims.accepted_iff, ``Claims.reported_conflict, ``Claims.order_independent,
      ``History.access_after_issue,
      ``Emitter.allocation, ``Emitter.stamp_exact, ``Emitter.interleaving,
      ``Emitter.keys_repeat_iff,
      ``Inbox.conserved,
      ``Inbox.push_fifo, ``Inbox.put_back_loop_spec, ``Inbox.put_back_fifo,
      ``Inbox.pop_fifo, ``Inbox.take_all_fifo, ``Inbox.discard_isolated,
      ``Inbox.unread_at_done,
      ``History.issue_conservation, ``History.ordered_ids, ``History.reply_after_issue,
      ``next_monotone, ``fresh, ``outstanding_iff, ``issue_until_answer, ``duplicate_unknown,
      ``withdrawn_never_awaited, ``teardown_withdrawals, ``done_iff_all_answered,
      ``done_requires_answer, ``hashMap_removes, ``arrive_refines, ``issue_exact,
      ``issue_refines, ``round_exact, ``counter_boundary, ``asking_exact, ``orphan_open,
      ``orphan_missing, ``orphan_repeated, ``orphan_isolated, ``orphan_loop_spec,
      ``queries_read_only, ``awaited_by_spec, ``awaited_chats_spec,
      ``orphaned_lookup, ``orphan_all_spec, ``keep_exact, ``take_step_exact,
      ``reported_iff, ``report_sorted, ``all_answered_iff, ``poll_refines,
      ``withdrawal_iff, ``step_clears_report, ``withdrawals_increasing, ``reported_orphan,
      ``Dispatch.done_ignores_reply, ``Dispatch.applies_iff, ``Dispatch.orphaned_discarded,
      ``Dispatch.unknown_ends_running, ``Dispatch.extracted_routing,
      ``Dispatch.duplicate_ends_running, ``Dispatch.failed_application_tears_down,
      ``Dispatch.first_result_wins, ``Dispatch.completion_iff,
      ``Router.done_unchanged, ``Router.discard, ``Router.unknown, ``Router.awaited,
      ``Router.completion_after_teardown,
      ``Admission.plan_order, ``Admission.plan_bound, ``Admission.skipped_blocked,
      ``Tasks.live_iff, ``Tasks.internal_iff, ``Tasks.idle_iff, ``Tasks.ready_iff,
      ``Tasks.phase_spec, ``Tasks.delivery, ``Selector.arithmetic_safe, ``Selector.position_iff,
      ``Traits.copy_range_exact, ``Traits.copy_range_length]
  -- Explicit names catch removals. The environment catches additions,
  -- including declarations with attributes. Exclude structure projections
  -- and compiler-generated equations without a source declaration.
  let listed := Lean.NameSet.ofList claims
  let env ← Lean.getEnv
  for (name, info) in env.constants.toList do
    if name.getRoot == `Runvil && info.isTheorem && !name.isInternal &&
        !listed.contains name && !(← Lean.isProjectionFn name) &&
        (← Lean.findDeclarationRanges? name).isSome then
      throwError "Add {name} to the axiom audit"
  for claim in claims do
    for dep in ← Lean.collectAxioms claim do
      unless [``propext, ``Classical.choice, ``Quot.sound].contains dep do
        throwError "{claim} depends on unexpected axiom {dep}"
