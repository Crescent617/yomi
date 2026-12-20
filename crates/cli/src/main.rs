use anyhow::Result;
use clap::{Parser, Subcommand};

mod args;
mod commands;
mod daemon;
mod output;
mod session;
mod storage;
mod utils;

use args::GlobalArgs;
use commands::tui;

#[derive(Parser)]
#[command(name = "yomi")]
#[command(
    about = "Yomi agent kernel CLI — manage sessions, cron, skills, config, channels and the daemon",
    long_about = "Yomi is an agent kernel: a daemon hosts sessions (TUI, headless runs, channel sessions, cron-triggered runs). This CLI is its control surface, used by humans and by the agent itself for self-management.\n\nCommand map:\n  do work now       run (headless) | tui | session send (running session)\n  inspect sessions  session list | cat | search | mailbox | wait\n  schedule work     cron create | list | trigger\n  track work        task create | list | show | comment | update | status | assign | set-owner\n  configure         config show | get | set | schema\n  apply config      daemon reload | daemon config\n  extend            extension install | list | remove\n  mcp servers       mcp add | list | test | reconnect | reload\n  built-in manual   doc (e.g. `yomi doc skills`)",
    version
)]
struct Args {
    #[command(flatten)]
    tui: tui::TuiArgs,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Start TUI session (default when no subcommand provided)
    Tui(tui::TuiArgs),
    /// Run a single prompt headlessly and print the result
    Run(commands::run::RunArgs),
    /// Manage sessions
    Session(SessionArgs),
    /// Garbage collect expired session data (dry-run by default)
    Gc(commands::gc::GcArgs),
    /// List available skills (install = create <name>/SKILL.md under ~/.agents/skills — see `yomi doc skills`)
    Skill(SkillArgs),
    /// Manage configuration
    Config(ConfigArgs),
    /// Show token usage
    Usage(UsageArgs),
    /// Stream session events from the daemon as NDJSON
    Events(EventsArgs),
    /// Ask an ephemeral side question against a session's context (no trace left)
    Btw(BtwArgs),
    /// Send a raw wire-protocol request to the daemon (debug/tooling)
    Rpc(RpcArgs),
    /// Manage cron jobs
    Cron(CronArgs),
    /// Manage tasks (see `yomi doc tasks`)
    Task(TaskArgs),
    /// Install, list and remove extension packages (see `yomi doc ext-pkg`)
    Extension(ExtensionArgs),
    /// Manage MCP servers from extension mcp.toml files (add, list, test, reconnect, reload)
    Mcp(commands::mcp::McpArgs),
    /// Drive platform channels (open a thread with a fresh session)
    Channel(commands::channel::ChannelArgs),
    /// Health-check the daemon, channels, cron, storage and config
    Doctor(GlobalArgs),
    /// Print the built-in manual (no topic: list all)
    Doc(DocArgs),
    /// Show version
    Version,
    /// Manage the running daemon (status, reload config, restart)
    #[command(subcommand)]
    Daemon(commands::daemon::DaemonCommands),
}

#[derive(Parser)]
struct SessionArgs {
    #[command(flatten)]
    global: GlobalArgs,

    #[command(subcommand)]
    command: SessionsCommands,
}

#[derive(Subcommand)]
enum SessionsCommands {
    /// List sessions (all by default; -d/--dir filters to a directory)
    List {
        /// Deprecated no-op: listing now defaults to all sessions
        #[arg(short, long)]
        all: bool,
    },
    /// Cancel an active session (stops the agent loop)
    Cancel {
        /// Session ID to cancel (defaults to current directory's last session)
        #[arg(short, long)]
        session: Option<String>,
    },
    /// Wait until a session is quiescent (idle, no running subagents, no background shells)
    Wait {
        /// Session ID (defaults to current directory's last session)
        #[arg(short, long)]
        session: Option<String>,
        /// Polling interval in seconds
        #[arg(long, default_value = "10", value_parser = clap::value_parser!(u64).range(1..))]
        interval: u64,
        /// Give up after this many seconds (default: wait forever; exit 3 on timeout)
        #[arg(long)]
        timeout: Option<u64>,
    },
    /// Send a message to a session (requires the daemon; queues if the agent is busy)
    Send {
        /// Message text (reads from stdin when omitted)
        message: Vec<String>,
        /// Session ID (defaults to current directory's last session)
        #[arg(short, long)]
        session: Option<String>,
        /// Inject into the current run (takes effect between turns) instead of queueing
        #[arg(long)]
        steer: bool,
    },
    /// Read a session's message log (friendly transcript by default)
    Cat {
        /// Session ID (defaults to current directory's last session)
        #[arg(short, long)]
        session: Option<String>,
        /// Dump the raw JSONL file (large inline base64 payloads elided)
        #[arg(long)]
        raw: bool,
        /// Include tool calls (name/args/result) in the transcript
        #[arg(long)]
        tools: bool,
        /// Include thinking blocks (excluded by default; --raw always shows everything)
        #[arg(long)]
        verbose: bool,
        /// Show the message at this JSONL line number (from `session search`)
        #[arg(long, conflicts_with = "raw")]
        line: Option<usize>,
        /// Also show this many lines before/after --line
        #[arg(long, requires = "line", default_value = "2")]
        context: usize,
    },
    /// List pending mailbox items (steer + queued messages)
    Mailbox {
        /// Session ID (defaults to current directory's last session)
        #[arg(short, long)]
        session: Option<String>,
    },
    /// Full-text search across session histories
    Search(commands::session::search::SearchArgs),
    /// Show, set, or reset the session's context-window override
    Ctx {
        /// Session ID (defaults to current directory's last session)
        #[arg(short, long)]
        session: Option<String>,
        /// New value (`512k`, `1m`, plain tokens) or `reset`; omit to query
        value: Option<String>,
    },
    /// Retract one pending mailbox item (already-consumed ids fail safely)
    MailboxRemove {
        /// Mailbox item id (mbx_...)
        item_id: String,
        /// Session ID (defaults to current directory's last session)
        #[arg(short, long)]
        session: Option<String>,
    },
    /// Clear pending mailbox items without cancelling the run
    MailboxClear {
        /// Session ID (defaults to current directory's last session)
        #[arg(short, long)]
        session: Option<String>,
        /// Clear only the steer queue
        #[arg(long, conflicts_with = "queue")]
        steer: bool,
        /// Clear only the normal queue
        #[arg(long, conflicts_with = "steer")]
        queue: bool,
    },
}

#[derive(Parser)]
struct SkillArgs {
    #[command(flatten)]
    global: GlobalArgs,

    #[command(subcommand)]
    command: SkillsCommands,
}

#[derive(Subcommand)]
enum SkillsCommands {
    /// List all available skills
    List,
}

#[derive(Parser)]
struct ExtensionArgs {
    #[command(flatten)]
    global: GlobalArgs,

    #[command(subcommand)]
    command: ExtensionCommands,
}

#[derive(Subcommand)]
enum ExtensionCommands {
    /// Install an extension package from a GitHub URL (owner/repo[/subdir][@ref])
    /// or a local directory (re-run = update)
    Install {
        /// Source: owner/repo[/subdir][@ref], https URL, or local dir
        source: String,
    },
    /// List installed extensions
    List,
    /// Remove an extension (cron by prefix, mounts by ownership)
    Remove {
        /// Extension name
        name: String,
    },
}

#[derive(Parser)]
struct ConfigArgs {
    #[command(flatten)]
    global: GlobalArgs,

    #[command(subcommand)]
    command: ConfigCommands,
}

#[derive(Subcommand)]
enum ConfigCommands {
    /// Show current configuration
    Show,
    /// Get a configuration value
    Get {
        /// The configuration key to get (e.g., `agent.default_model`, `models.0.max_tokens`)
        key: String,
    },
    /// Set a configuration value in place (preserves comments and formatting)
    Set {
        /// The configuration key to set (dot path; arrays by numeric index, e.g., `env.SEARXNG_URL`, `models.0.max_tokens`)
        key: String,
        /// The value to set
        value: String,
    },
    /// Print the JSON Schema of the config file (generated from code)
    Schema,
}

#[derive(Parser)]
struct DocArgs {
    /// Topic name (omit to list all topics)
    topic: Option<String>,
    /// Only this section of the topic (substring of a heading, e.g. `退出码`)
    section: Option<String>,
}

#[derive(Parser)]
struct UsageArgs {
    #[command(flatten)]
    global: GlobalArgs,

    /// Number of days to look back
    #[arg(short = 'n', long, default_value = "7")]
    days: i64,

    /// Filter by model name (e.g. claude-3-5-sonnet, gpt-4o)
    #[arg(long)]
    model: Option<String>,

    /// Filter by provider name (e.g. anthropic, openai)
    #[arg(long)]
    provider: Option<String>,
}

#[derive(Parser)]
struct BtwArgs {
    #[command(flatten)]
    global: GlobalArgs,

    /// Question text (reads from stdin when omitted)
    question: Vec<String>,

    /// Session ID (defaults to current directory's last session)
    #[arg(short, long)]
    session: Option<String>,
}

#[derive(Parser)]
pub struct EventsArgs {
    #[command(flatten)]
    pub global: GlobalArgs,

    /// Session ID to subscribe to (defaults to current directory's last session)
    #[arg(short, long, conflicts_with_all = ["all", "channels"])]
    session: Option<String>,

    /// Subscribe to events from all sessions (real-time only, no replay)
    #[arg(long, conflicts_with = "channels")]
    all: bool,

    /// Resume after this event ID (single-session mode only)
    #[arg(long)]
    after_event_id: Option<String>,

    /// Subscribe to inbound channel events across all platforms (real-time only)
    #[arg(long)]
    channels: bool,

    /// Restrict --channels to one [[channels]].name
    #[arg(long, requires = "channels")]
    channel: Option<String>,

    /// Include unparsed platform events (type = "raw") with --channels
    #[arg(long, requires = "channels")]
    raw: bool,
}

/// Send a raw wire-protocol request to the daemon (debug/tooling)
#[derive(Parser)]
#[command(disable_help_flag = true)]
pub struct RpcArgs {
    #[command(flatten)]
    global: GlobalArgs,

    /// Wire method name in `snake_case` (`--help` lists all methods,
    /// `<METHOD> --help` shows one method's parameters), or a full method
    /// JSON object, e.g. `{"get_session": {"session_id": "sess_…"}}`
    method: Option<String>,

    /// Method parameters as a JSON object (reads from stdin when omitted and piped)
    params: Option<String>,

    /// Print compact single-line JSON instead of pretty-printed
    #[arg(long)]
    compact: bool,

    /// Print help: alone lists all wire methods; after METHOD shows its parameters
    #[arg(short, long)]
    help: bool,
}

#[derive(Parser)]
struct TaskArgs {
    #[command(flatten)]
    global: GlobalArgs,
    #[command(subcommand)]
    command: TaskCommands,
}

#[derive(Subcommand)]
enum TaskCommands {
    /// Create a task
    ///
    /// The task's session runs in `-d/--dir` (omitted = default working directory).
    /// Without `--start` nothing is delivered yet (a comment from a human or
    /// non-assignee owner/creator triggers delivery).
    ///
    /// Body holds goal, acceptance and constraints; put long material in files
    /// and reference paths. See `yomi doc tasks`.
    Create {
        /// Task title (one line)
        title: String,
        /// Body (markdown): goal, acceptance, constraints, paths to files with the details
        #[arg(long)]
        body: Option<String>,
        /// Parent task id (subtask; depth limit 2)
        #[arg(long)]
        parent: Option<String>,
        /// Project id
        #[arg(long)]
        project: Option<String>,
        /// Assign to this existing session (alias: --session)
        #[arg(long, alias = "session")]
        assignee: Option<String>,
        /// Follow-up/review owner session, top-level session only (default: follows the
        /// creator session). Receives review/blocked/done/cancelled notices, plus an owner-handoff notice on create
        #[arg(long)]
        owner: Option<String>,
        /// Source tag (default: cli)
        #[arg(long)]
        source: Option<String>,
        /// Deliver the task to the agent now, without waiting for a comment
        #[arg(long)]
        start: bool,
        /// Print the created task as JSON (includes id, session_id and owner_session_id)
        #[arg(long)]
        json: bool,
    },
    /// List tasks (most recent activity first)
    List {
        /// Filter by status: open / blocked / review / done / cancelled
        #[arg(long)]
        status: Option<String>,
        /// Only tasks that are not closed yet (open + blocked + review)
        #[arg(long, conflicts_with = "status")]
        active: bool,
        /// Only one session: `--session <id>`, or `--session` alone for this
        /// shell's session ($YOMI_SESSION_ID, else this directory's last session)
        #[arg(long, num_args = 0..=1, default_missing_value = "")]
        session: Option<String>,
        /// Max tasks to show
        #[arg(long, default_value = "50")]
        limit: usize,
    },
    /// Show one task: status, sub-tasks, recent log
    Show {
        /// Task id
        id: String,
    },
    /// Write a comment on a task
    ///
    /// Human and non-assignee owner/creator comments steer the bound assignee (reopening
    /// blocked/review to open); assignee, third-party and closed-task comments only log
    /// and never wake the owner.
    ///
    /// Omitting `<id>` uses $YOMI_SESSION_ID for the running task turn (else its single
    /// bound open/blocked/review task); only the bound task session may omit it
    /// (non-assignee owners/creators, humans and other sessions must pass `<id>`). See `yomi doc tasks`.
    Comment {
        /// [<id>] "text", or [<id>] with --file (omit <id> only for bound task session)
        #[arg(num_args = 0..=2)]
        args: Vec<String>,
        /// Read the comment from a file instead of the positional text
        #[arg(long)]
        file: Option<String>,
    },
    /// Reassign a task's executor session (or a fresh one)
    ///
    /// Keeps status and owner; best-effort retracts queued envelopes on the previous session without
    /// stopping its running turns. Delivers via Steer when the task is `open` and target is
    /// not your current session; otherwise updates binding only. Same target is a no-op.
    Assign {
        /// Task id
        id: String,
        /// Bind to this existing session; without a value = $YOMI_SESSION_ID (agent shell only)
        #[arg(long, num_args = 0..=1, default_missing_value = "")]
        session: Option<String>,
        /// Bind to a new session created for this task
        #[arg(long)]
        new: bool,
    },
    /// Set who receives updates and can mark Done (owner, not executor)
    ///
    /// Allowed for current owner, creator or human on non-closed tasks; does not deliver
    /// to the assignee; notifies new effective owner (same value is a no-op).
    SetOwner {
        /// Task id
        id: String,
        /// Owner session (top-level session); without a value = $YOMI_SESSION_ID (agent shell only)
        #[arg(long, num_args = 0..=1, default_missing_value = "")]
        session: Option<String>,
        /// Clear the explicit owner so it follows the creator again
        #[arg(long, conflicts_with = "session")]
        clear: bool,
    },
    /// Update a task's title or body (does not change its status)
    Update {
        /// Task id
        id: String,
        /// New title
        #[arg(long)]
        title: Option<String>,
        /// New body (markdown): goal, acceptance, constraints, paths to files with the details
        #[arg(long)]
        body: Option<String>,
    },
    /// Change a task's status
    ///
    /// `review` submits deliverables for sign-off (non-terminal); `done` is limited to
    /// owner/creator/human; `cancelled` is irreversible; `open` reopens `blocked`/`review`
    /// (owner/creator/assignee/human; errors if already `open`) and delivers via Steer
    /// unless the caller session is already running this task. A human can reopen `done`
    /// with `open --note "reason"`. See `yomi doc tasks`.
    ///
    /// `blocked` takes `--reason` (not `--note`), `--on` defaults to `human`; other
    /// statuses take `--note` and reject `--on`/`--reason`. Omitting `<id>` uses
    /// $YOMI_SESSION_ID for the running task turn (else single bound open/blocked/review
    /// task); only the bound task session may omit it, others must pass `<id>`.
    Status {
        /// open / blocked / review / done / cancelled (`blocked` uses `--reason`; others `--note`)
        status: String,
        /// Task id (omit only when bound to this task; otherwise required)
        id: Option<String>,
        /// Conclusion note (for review/done/cancelled/open; rejected by blocked)
        #[arg(long)]
        note: Option<String>,
        /// For `blocked`: human / dependency / environment (default: human)
        #[arg(long)]
        on: Option<String>,
        /// For `blocked`: why (use instead of --note)
        #[arg(long)]
        reason: Option<String>,
    },
}

#[derive(Parser)]
struct CronArgs {
    #[command(flatten)]
    global: GlobalArgs,

    #[command(subcommand)]
    command: CronCommands,
}

#[derive(Subcommand)]
enum CronCommands {
    /// List cron jobs
    List {
        /// Filter by status: active, paused, completed, failed
        #[arg(long)]
        status: Option<String>,
        /// Max jobs to show
        #[arg(long, default_value = "50")]
        limit: usize,
    },
    /// Show one cron job as JSON
    Get {
        /// Cron job ID
        job_id: String,
    },
    /// Create a cron job
    Create {
        /// Job name
        #[arg(long)]
        name: String,
        /// Cron expression: 5 fields, 6 with leading seconds, or 7 with year (local time)
        #[arg(long)]
        schedule: String,
        /// Action: send a message to a session (the agent responds)
        #[arg(long, conflicts_with = "command", required_unless_present = "command")]
        message: Option<String>,
        /// Action: run a shell command (exit 42 on scheduled runs marks completed)
        #[arg(long)]
        command: Option<String>,
        /// Target session for --message (default: a fresh session per run)
        #[arg(long, requires = "message")]
        session: Option<String>,
        /// Working directory: --command runs there; with --message and no --session, per-run sessions start there
        #[arg(long)]
        work_dir: Option<String>,
        /// Stop after N runs (default: unlimited; 1 = one-shot, see `yomi doc cron` for rules)
        #[arg(long)]
        max_runs: Option<u32>,
        /// Expire at this time, RFC 3339 (default: never)
        #[arg(long)]
        expires_at: Option<String>,
        /// Sensor gate before scheduled runs (60s timeout): exit 0 proceeds
        /// (message jobs append stdout); non-zero/timeout/error skips without running
        /// (records last skip time and reason; `max_runs=1` job then completes)
        #[arg(long)]
        precheck: Option<String>,
    },
    /// Update a cron job (only given fields change)
    Update {
        /// Cron job ID
        job_id: String,
        /// New name
        #[arg(long)]
        name: Option<String>,
        /// New cron expression
        #[arg(long)]
        schedule: Option<String>,
        /// Replace the action with a session message
        #[arg(long, conflicts_with = "command")]
        message: Option<String>,
        /// Replace the action with a shell command (exit 42 on scheduled runs marks completed)
        #[arg(long)]
        command: Option<String>,
        /// Target session for --message (omit for a fresh session per run)
        #[arg(long, requires = "message")]
        session: Option<String>,
        /// Working directory: --command runs there; with --message and no --session, per-run sessions start there
        #[arg(long)]
        work_dir: Option<String>,
        /// Stop after N runs (0 = back to unlimited)
        #[arg(long)]
        max_runs: Option<u32>,
        /// Expire at this time, RFC 3339 ("never" = back to no expiry)
        #[arg(long)]
        expires_at: Option<String>,
        /// Sensor gate shell command (empty string clears the gate)
        #[arg(long)]
        precheck: Option<String>,
    },
    /// Pause a cron job
    Pause {
        /// Cron job ID
        job_id: String,
    },
    /// Resume a paused cron job
    Resume {
        /// Cron job ID
        job_id: String,
    },
    /// Delete a cron job
    Delete {
        /// Cron job ID
        job_id: String,
    },
    /// Run a cron job once, immediately
    Trigger {
        /// Cron job ID
        job_id: String,
    },
}

/// Exit quietly when the reader of our stdout goes away (`yomi task show 12 | head`).
/// Without this the process panics on the first failed write to stdout.
#[cfg(unix)]
fn restore_sigpipe() {
    extern "C" {
        fn signal(signum: i32, handler: usize) -> usize;
    }
    const SIGPIPE: i32 = 13;
    const SIG_DFL: usize = 0;
    // SAFETY: restoring a signal disposition to the OS default has no other effect.
    unsafe {
        signal(SIGPIPE, SIG_DFL);
    }
}

#[cfg(not(unix))]
fn restore_sigpipe() {}

#[tokio::main]
async fn main() -> Result<()> {
    restore_sigpipe();

    // Install rustls crypto provider before any TLS operations.
    // This is required by rustls 0.23+ when multiple crypto providers
    // are available in the dependency tree.
    let _ = rustls::crypto::ring::default_provider().install_default();

    let args = Args::parse();

    match args.command {
        Some(Commands::Tui(tui_args)) => tui::run(tui_args).await,
        Some(Commands::Run(args)) => commands::run::run(args).await,
        Some(Commands::Session(args)) => run_session(args).await,
        Some(Commands::Gc(args)) => commands::gc::run(args).await,
        Some(Commands::Skill(args)) => run_skill(args).await,
        Some(Commands::Config(args)) => run_config(args).await,
        Some(Commands::Usage(args)) => run_usage(args).await,
        Some(Commands::Events(args)) => commands::events::run(args).await,
        Some(Commands::Btw(args)) => {
            commands::btw::run(&args.global, args.question, args.session).await
        }
        Some(Commands::Rpc(args)) => commands::rpc::run(args).await,
        Some(Commands::Cron(args)) => run_cron(args).await,
        Some(Commands::Task(args)) => run_task(args).await,
        Some(Commands::Extension(args)) => run_extension(args).await,
        Some(Commands::Mcp(args)) => commands::mcp::run(args).await,
        Some(Commands::Channel(args)) => commands::channel::run(args).await,
        Some(Commands::Doctor(global)) => commands::doctor::run(&global).await,
        Some(Commands::Doc(args)) => {
            commands::doc::run(args.topic.as_deref(), args.section.as_deref())
        }
        Some(Commands::Version) => {
            println!("v{}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Some(Commands::Daemon(cmd)) => commands::daemon::run(cmd, &args.tui.global).await,
        None => tui::run(args.tui).await,
    }
}

async fn run_session(args: SessionArgs) -> Result<()> {
    match args.command {
        SessionsCommands::List { all } => commands::session::list(&args.global, all).await,
        SessionsCommands::Cancel { session } => {
            commands::session::cancel::run(&args.global, session).await
        }
        SessionsCommands::Wait {
            session,
            interval,
            timeout,
        } => commands::session::wait::run(&args.global, session, interval, timeout).await,
        SessionsCommands::Send {
            message,
            session,
            steer,
        } => commands::session::send::run(&args.global, message, session, steer).await,
        SessionsCommands::Cat {
            session,
            raw,
            tools,
            verbose,
            line,
            context,
        } => {
            commands::session::cat::run(&args.global, session, raw, tools, verbose, line, context)
                .await
        }
        SessionsCommands::Mailbox { session } => {
            commands::session::mailbox::list(&args.global, session).await
        }
        SessionsCommands::Search(search_args) => {
            commands::session::search::run_cli(&search_args).await
        }
        SessionsCommands::Ctx { session, value } => {
            commands::session::ctx::run(&args.global, session, value).await
        }
        SessionsCommands::MailboxRemove { item_id, session } => {
            commands::session::mailbox::remove(&args.global, session, item_id).await
        }
        SessionsCommands::MailboxClear {
            session,
            steer,
            queue,
        } => commands::session::mailbox::clear(&args.global, session, steer, queue).await,
    }
}

async fn run_skill(args: SkillArgs) -> Result<()> {
    match args.command {
        SkillsCommands::List => commands::skill::list(&args.global).await,
    }
}

async fn run_config(args: ConfigArgs) -> Result<()> {
    match args.command {
        ConfigCommands::Show => commands::config::show(&args.global),
        ConfigCommands::Get { key } => commands::config::get(&args.global, &key),
        ConfigCommands::Set { key, value } => commands::config::set(&args.global, &key, value),
        ConfigCommands::Schema => {
            commands::config::schema();
            Ok(())
        }
    }
}

async fn run_usage(args: UsageArgs) -> Result<()> {
    let filter = if args.model.is_none() && args.provider.is_none() {
        None
    } else {
        Some(kernel::storage::usage::UsageFilter {
            model: args.model,
            provider: args.provider,
            usage_type: None,
        })
    };
    commands::usage::show(args.global, args.days, filter).await
}

async fn run_extension(args: ExtensionArgs) -> Result<()> {
    match args.command {
        ExtensionCommands::Install { source } => {
            commands::extension::install(&args.global, source).await
        }
        ExtensionCommands::List => commands::extension::list(&args.global).await,
        ExtensionCommands::Remove { name } => commands::extension::remove(&args.global, name).await,
    }
}

async fn run_task(args: TaskArgs) -> Result<()> {
    match args.command {
        TaskCommands::Create {
            title,
            body,
            parent,
            project,
            assignee,
            owner,
            source,
            start,
            json,
        } => {
            commands::task::create(
                &args.global,
                commands::task::CreateArgs {
                    title,
                    body,
                    parent,
                    project,
                    assignee,
                    owner,
                    source,
                    start,
                    json,
                },
            )
            .await
        }
        TaskCommands::List {
            status,
            active,
            session,
            limit,
        } => commands::task::list(&args.global, status, active, session, limit).await,
        TaskCommands::Show { id } => commands::task::show(&args.global, id).await,
        TaskCommands::Comment { args: rest, file } => {
            commands::task::comment(&args.global, rest, file).await
        }
        TaskCommands::Update { id, title, body } => {
            commands::task::update(&args.global, id, title, body).await
        }
        TaskCommands::Assign { id, session, new } => {
            commands::task::assign(&args.global, id, session, new).await
        }
        TaskCommands::SetOwner { id, session, clear } => {
            commands::task::set_owner(&args.global, id, session, clear).await
        }
        TaskCommands::Status {
            status,
            id,
            note,
            on,
            reason,
        } => commands::task::status(&args.global, status, id, note, on, reason).await,
    }
}

async fn run_cron(args: CronArgs) -> Result<()> {
    use kernel::cron::CronJobStatus;

    match args.command {
        CronCommands::List { status, limit } => {
            commands::cron::list(&args.global, status, limit).await
        }
        CronCommands::Get { job_id } => commands::cron::get(&args.global, job_id).await,
        CronCommands::Create {
            name,
            schedule,
            message,
            command,
            session,
            work_dir,
            max_runs,
            expires_at,
            precheck,
        } => {
            commands::cron::create(
                &args.global,
                name,
                schedule,
                message,
                command,
                session,
                work_dir,
                max_runs,
                expires_at,
                precheck,
            )
            .await
        }
        CronCommands::Update {
            job_id,
            name,
            schedule,
            message,
            command,
            session,
            work_dir,
            max_runs,
            expires_at,
            precheck,
        } => {
            commands::cron::update(
                &args.global,
                job_id,
                name,
                schedule,
                message,
                command,
                session,
                work_dir,
                max_runs,
                expires_at,
                precheck,
            )
            .await
        }
        CronCommands::Pause { job_id } => {
            commands::cron::set_status(&args.global, job_id, CronJobStatus::Paused).await
        }
        CronCommands::Resume { job_id } => {
            commands::cron::set_status(&args.global, job_id, CronJobStatus::Active).await
        }
        CronCommands::Delete { job_id } => commands::cron::delete(&args.global, job_id).await,
        CronCommands::Trigger { job_id } => commands::cron::trigger(&args.global, job_id).await,
    }
}
