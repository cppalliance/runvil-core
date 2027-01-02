//! Declare shared options together so a change reaches every operation using them.

use super::{Operation, OperationOption, OptionKind};

#[derive(Clone, Copy)]
enum Effects {
    Read,
    Discover,
    Open,
    Release,
    Execute,
    Export,
}

fn entry(
    name: &'static str,
    title: &'static str,
    description: &'static str,
    effects: Effects,
    options: Vec<OperationOption>,
) -> Operation {
    let read_only = matches!(effects, Effects::Read | Effects::Discover);
    Operation {
        name,
        title,
        description,
        options,
        read_only,
        destructive: matches!(
            effects,
            Effects::Release | Effects::Execute | Effects::Export
        ),
        idempotent: read_only || matches!(effects, Effects::Release),
        open_world: matches!(effects, Effects::Discover | Effects::Execute),
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "single declarative table of all shared Host operations in alphabetical order"
)]
pub(super) fn catalog() -> Vec<Operation> {
    vec![
        entry(
            "cancel",
            "Cancel a job",
            "Request cancellation by job_id, including while queued. Check get-job to confirm the outcome.",
            Effects::Release,
            vec![JOB_ID.required()],
        ),
        entry(
            "check",
            "Check a prompt",
            "Validate syntax, includes, Plugins, Lua and input without running the prompt. Supply prompt or source.",
            Effects::Read,
            prompt_options(text("workdir", "Base directory for relative paths.")),
        ),
        entry(
            "close",
            "Close a workspace",
            "Release a workspace_id. Admitted jobs keep their snapshot and continue running.",
            Effects::Release,
            vec![WORKSPACE_ID.required()],
        ),
        entry(
            "describe",
            "Describe a prompt signature",
            "Inspect a prompt graph's static signature (entry metadata, args schema, merged model roles, required Packs and linked prompts) without credentials, Plugins or execution.",
            Effects::Read,
            describe_options(),
        ),
        entry(
            "doc",
            "Read Runvil help",
            "Omit topics for the index. Ask for a command, a tool name, manual for syntax or workspaces for collections.",
            Effects::Read,
            vec![TOPICS],
        ),
        entry(
            "export",
            "Export recorded files",
            "Write unredacted store and VFS files to a trusted directory. A failure can leave a partial export.",
            Effects::Export,
            vec![JOURNAL.required(), RUN_ID, DESTINATION, AT, BASE],
        ),
        entry(
            "get-job",
            "Look up a job",
            "Read a job by job_id or recover a lost reply by retry_key. This never starts work. A miss after eviction or restart is inconclusive.",
            Effects::Read,
            vec![JOB_ID, RETRY_KEY, wait(0)],
        ),
        entry(
            "get-workspace",
            "Read a workspace",
            "Read an open snapshot and its prompt names, configuration and permissions.",
            Effects::Read,
            vec![WORKSPACE_ID.required()],
        ),
        entry(
            "inspect",
            "Inspect a recording",
            "Read a run summary and combine views, e.g. manifest and rounds with tail set to 3. Use runs to find run_id or get-job for a live job.",
            Effects::Read,
            inspect_options(),
        ),
        entry(
            "models",
            "List models and default",
            "Read the default model binding and available models. Set discover to false to skip live provider queries.",
            Effects::Discover,
            vec![
                text("provider", "Limit discovery to this provider."),
                DISCOVER,
            ],
        ),
        entry(
            "open",
            "Open a workspace",
            "Snapshot a directory of prompts and optional runvil.toml. Use the returned workspace_id and a listed prompt name with check or run.",
            Effects::Open,
            vec![text("directory", "Directory containing Markdown prompts.").required()],
        ),
        entry(
            "replay",
            "Continue or step a recording",
            "Reuse saved answers to the pause, end or chosen cutoff, then run live in a child. New calls may send prior conversation to the current provider. Use the child run_id to step again.",
            Effects::Execute,
            replay_options(),
        ),
        entry(
            "run",
            "Run a prompt",
            "Execute a file, workspace prompt or inline source. Set journal to record. If the wait expires, follow the returned job_id with get-job.",
            Effects::Execute,
            run_options(),
        ),
        entry(
            "runs",
            "List recordings",
            "List recorded runs in a journal. Use a run_id with inspect, replay or export.",
            Effects::Read,
            vec![JOURNAL.required(), BASE],
        ),
    ]
}

const fn arg(name: &'static str, help: &'static str, kind: OptionKind) -> OperationOption {
    OperationOption {
        name,
        help,
        required: false,
        kind,
    }
}

impl OperationOption {
    const fn required(mut self) -> Self {
        self.required = true;
        self
    }
}

const fn text(name: &'static str, help: &'static str) -> OperationOption {
    arg(name, help, OptionKind::Text)
}

const fn flag(name: &'static str, help: &'static str) -> OperationOption {
    arg(name, help, OptionKind::Boolean { default: false })
}

const fn number(
    name: &'static str,
    help: &'static str,
    min: u64,
    max: u64,
    default: Option<u64>,
) -> OperationOption {
    arg(name, help, OptionKind::Integer { min, max, default })
}

const fn wait(default: u64) -> OperationOption {
    number(
        "wait_seconds",
        "Seconds to wait for a result. Zero returns immediately; the job keeps running.",
        0,
        120,
        Some(default),
    )
}

const COUNT_MAX: u64 = usize::MAX as u64;
const ID_MAX: u64 = i64::MAX.cast_unsigned();
const TOPICS: OperationOption = arg(
    "topics",
    "Combine help topics, e.g. cli and replay.",
    OptionKind::Strings,
);
const DISCOVER: OperationOption = arg(
    "discover",
    "Query configured providers for models.",
    OptionKind::Boolean { default: true },
);
const DESTINATION: OperationOption =
    text("directory", "Destination for exact file bytes.").required();
const JOB_ID: OperationOption = text("job_id", "Private job handle from run or replay.");
const RETRY_KEY: OperationOption = arg(
    "retry_key",
    "Save a private random UUID before submission. Recover a lost reply with get-job using that key.",
    OptionKind::Uuid,
);
const WORKSPACE_ID: OperationOption = text(
    "workspace_id",
    "Snapshot handle from open, distinct from a workspace directory.",
);
const JOURNAL: OperationOption = text("journal", "SQLite journal path for recordings.");
const RUN_ID: OperationOption = number(
    "run_id",
    "Recorded run ID from this journal.",
    1,
    ID_MAX,
    None,
)
.required();
const AT: OperationOption = number(
    "at",
    "Exclusive record cutoff. For a pause pass pause_seq unchanged.",
    0,
    COUNT_MAX,
    None,
);
const BASE: OperationOption = text("workdir", "Base directory for a relative journal path.");

fn describe_options() -> Vec<OperationOption> {
    vec![
        text(
            "prompt",
            "File path or exact workspace .md filename (from open). Omit with source.",
        ),
        text(
            "source",
            "Standalone Markdown instead of prompt. Omit workspace, workspace_id and include_dirs.",
        ),
        text("workdir", "Base directory for relative paths."),
        WORKSPACE,
        WORKSPACE_ID,
        INCLUDES,
    ]
}

fn prompt_options(workdir: OperationOption) -> Vec<OperationOption> {
    let mut options = describe_options();
    options[2] = workdir;
    options.push(INPUT);
    options
}

const WORKSPACE: OperationOption = text(
    "workspace",
    "Directory to open for this call instead of a workspace_id.",
);
const WORKDIR: OperationOption = text(
    "workdir",
    "Resolve paths here and mount at / for tools. Repeat on replay to grant disk access.",
);
const INCLUDES: OperationOption = arg(
    "include_dirs",
    "Extra include directories for a standalone prompt file.",
    OptionKind::Strings,
);
const INPUT: OperationOption = arg(
    "input",
    "Text or an object matching the prompt's args.",
    OptionKind::Input,
);

fn run_options() -> Vec<OperationOption> {
    let mut options = prompt_options(WORKDIR);
    options.push(text(
        "journal",
        "SQLite path for later inspection and replay. Stops and dumps enable recording automatically.",
    ));
    options.extend(EXECUTION);
    options
}

fn replay_options() -> Vec<OperationOption> {
    let mut options = vec![
        JOURNAL.required(),
        RUN_ID,
        text(
            "prompt",
            "Replacement file path or workspace prompt name. Omit to reuse archived sources.",
        ),
        WORKDIR,
        WORKSPACE,
        WORKSPACE_ID,
        INCLUDES,
        INPUT,
        text(
            "until_before",
            "Switch to live work just before this section.",
        ),
        text(
            "until_after",
            "Switch to live work just after this section.",
        ),
        number(
            "until_record",
            "Reuse the first N records. Zero repeats all work, including writes.",
            0,
            COUNT_MAX,
            None,
        ),
        text(
            "until_task",
            "Restrict until_before or until_after to this task.",
        ),
        number(
            "occurrence",
            "One-based match for until_before or until_after.",
            1,
            COUNT_MAX,
            Some(1),
        ),
    ];
    options.extend(EXECUTION);
    options
}

const EXECUTION: &[OperationOption] = &[
    flag(
        "offline",
        "Block live inference, Brave search and outbound MCP calls. File writes can still occur.",
    ),
    text("model", "Default endpoint/model for new calls."),
    arg(
        "roles",
        "Bind a role to endpoint/model or a model settings object. For multiple roles use an ordered array of either, even for one member. The default role takes one binding.",
        OptionKind::Roles,
    ),
    number(
        "timeout_seconds",
        "Execution time limit in seconds, independent of the wait.",
        1,
        u64::MAX,
        None,
    ),
    wait(25),
    RETRY_KEY,
    text(
        "stop_before",
        "Pause before this live section instead of stop_after or step.",
    ),
    text(
        "stop_after",
        "Pause after this live section instead of stop_before or step.",
    ),
    arg(
        "step",
        "Pause after one live section or effect answer instead of a named stop.",
        OptionKind::Choice(&["section", "effect"]),
    ),
    text("task", "Restrict a stop or step to one task, e.g. 0.1."),
    text(
        "output",
        "Write the final Markdown atomically to this file.",
    ),
    text("trace", "Write a redacted JSONL trace to this file."),
    text(
        "dump_store",
        "Export unredacted store and VFS files to a trusted directory.",
    ),
];

fn inspect_options() -> Vec<OperationOption> {
    vec![
        JOURNAL.required(),
        RUN_ID,
        BASE,
        AT,
        text(
            "task",
            "Filter the timeline, usage and records to one task, e.g. 0.1.",
        ),
        flag("usage", "Include per-section token and latency details."),
        number(
            "top",
            "Rank N model calls by uncached input plus output tokens.",
            1,
            COUNT_MAX,
            None,
        ),
        number(
            "diff",
            "Compare usage with this baseline run ID in the same journal.",
            1,
            ID_MAX,
            None,
        ),
        flag("events", "Include recorded events."),
        flag("effects", "Include recorded effects and answers."),
        flag(
            "manifest",
            "Show archived setup, permissions and source sizes.",
        ),
        flag("sources", "Show all archived prompt sources (sensitive)."),
        text(
            "source",
            "Read one exact archived finder name instead of all sources.",
        ),
        flag(
            "rounds",
            "Show model requests, available tools and who answered.",
        ),
        flag("details", "Show saved record payloads (sensitive)."),
        flag("store", "Show all prompt store files."),
        flag("vfs", "Show all tool VFS files."),
        text("read_store", "Read one store file by path or chain:path."),
        text("read_vfs", "Read one VFS file by path."),
        number(
            "from_seq",
            "Inclusive start record for events, effects, rounds or details.",
            0,
            COUNT_MAX,
            None,
        ),
        number(
            "limit",
            "Maximum matching records per windowed view.",
            1,
            200,
            Some(50),
        ),
        number(
            "tail",
            "Last N matching records per view instead of from_seq and limit.",
            1,
            200,
            None,
        ),
        number(
            "max_bytes",
            "Preview bytes per file, source, manifest or round field, or record payload.",
            1,
            COUNT_MAX,
            Some(32_768),
        ),
    ]
}
