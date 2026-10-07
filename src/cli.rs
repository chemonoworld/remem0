use std::{
    fmt::{self, Write as _},
    path::PathBuf,
};

use clap::{
    ArgAction, Args, Command as ClapCommand, CommandFactory, FromArgMatches, Parser, Subcommand,
    ValueEnum,
};

use crate::{
    config::StorageMode,
    conflict::ConflictKind,
    memory::{MemoryKind, MemoryScope, MemoryType},
    output::ColorChoice,
    search::SearchMode,
};

const ROOT_HELP_TEMPLATE: &str = "\
{about-with-newline}
{usage-heading} {usage}

{before-help}Options:
{options}";

struct CommandCategory {
    heading: &'static str,
    commands: &'static [&'static str],
}

const COMMAND_CATEGORIES: &[CommandCategory] = &[
    CommandCategory {
        heading: "Setup & Configuration",
        commands: &["configure", "init", "profile", "config", "approval"],
    },
    CommandCategory {
        heading: "Read & Search",
        commands: &["list", "show", "search", "facts"],
    },
    CommandCategory {
        heading: "Create & Change",
        commands: &[
            "add",
            "append",
            "update",
            "edit",
            "supersede",
            "promote",
            "delete",
            "session",
        ],
    },
    CommandCategory {
        heading: "Review & Maintenance",
        commands: &[
            "review", "conflict", "commit", "recover", "rebuild", "doctor",
        ],
    },
    CommandCategory {
        heading: "Help",
        commands: &["help"],
    },
];

#[derive(Debug, Parser)]
#[command(
    name = "rem",
    version,
    about = "Local-first Markdown memory CLI for humans and agents."
)]
pub struct Cli {
    #[arg(
        long,
        global = true,
        value_enum,
        default_value_t = ColorChoice::Auto,
        help = "Control when ANSI color is used."
    )]
    pub color: ColorChoice,
    #[command(subcommand)]
    pub command: Option<Command>,
}

impl Cli {
    pub fn parse_grouped() -> Self {
        let matches = Self::grouped_command().get_matches();
        Self::from_arg_matches(&matches).unwrap_or_else(|error| error.exit())
    }

    fn grouped_command() -> ClapCommand {
        let mut command = <Self as CommandFactory>::command();
        command.build();
        let grouped_help = render_grouped_commands(&command);

        command
            .before_help(grouped_help)
            .help_template(ROOT_HELP_TEMPLATE)
    }
}

fn render_grouped_commands(command: &ClapCommand) -> String {
    let visible_commands = command
        .get_subcommands()
        .filter(|subcommand| !subcommand.is_hide_set())
        .collect::<Vec<_>>();
    let name_width = visible_commands
        .iter()
        .map(|subcommand| subcommand.get_name().len())
        .max()
        .unwrap_or_default();
    let mut help = String::new();

    for category in COMMAND_CATEGORIES {
        let commands = category
            .commands
            .iter()
            .filter_map(|name| {
                visible_commands
                    .iter()
                    .find(|subcommand| subcommand.get_name() == *name)
            })
            .collect::<Vec<_>>();
        if commands.is_empty() {
            continue;
        }

        let _ = writeln!(help, "{}:", category.heading);
        for subcommand in commands {
            let about = subcommand
                .get_about()
                .map(ToString::to_string)
                .unwrap_or_default();
            let _ = writeln!(help, "  {:name_width$}  {about}", subcommand.get_name());
        }
        help.push('\n');
    }

    let uncategorized = visible_commands
        .iter()
        .filter(|subcommand| {
            !COMMAND_CATEGORIES
                .iter()
                .any(|category| category.commands.contains(&subcommand.get_name()))
        })
        .collect::<Vec<_>>();
    if !uncategorized.is_empty() {
        let _ = writeln!(help, "Other:");
        for subcommand in uncategorized {
            let about = subcommand
                .get_about()
                .map(ToString::to_string)
                .unwrap_or_default();
            let _ = writeln!(help, "  {:name_width$}  {about}", subcommand.get_name());
        }
        help.push('\n');
    }

    help.trim_end().to_owned()
}

#[derive(Debug, Subcommand)]
pub enum Command {
    #[command(about = "Open the interactive configuration TUI.")]
    Configure,
    #[command(about = "Initialize the active or provided memory vault.")]
    Init(InitArgs),
    #[command(about = "Manage global profiles.")]
    Profile {
        #[command(subcommand)]
        command: ProfileCommand,
    },
    #[command(about = "Manage the human-approval trust anchor.")]
    Approval {
        #[command(subcommand)]
        command: ApprovalCommand,
    },
    #[command(about = "Add a short-term or long-term memory.")]
    Add(MemoryWriteArgs),
    #[command(about = "Maintain automatic coding-session progress memories.")]
    Session {
        #[command(subcommand)]
        command: SessionCommand,
    },
    #[command(about = "List memories.")]
    List(ListArgs),
    #[command(about = "Show one memory by id or unique prefix.")]
    Show(IdArgs),
    #[command(about = "Open a memory in $EDITOR.")]
    Edit(EditArgs),
    #[command(about = "Update a memory body.")]
    Update(UpdateArgs),
    #[command(about = "Append a follow-up to an existing memory body.")]
    Append(AppendArgs),
    #[command(about = "Review a proposed memory action without writing.")]
    Review(ReviewArgs),
    #[command(about = "Create a replacement memory and mark an active memory as superseded.")]
    Supersede(SupersedeArgs),
    #[command(about = "Archive or delete a memory.")]
    Delete(DeleteArgs),
    #[command(about = "Promote a short-term memory to long-term memory.")]
    Promote(PromoteArgs),
    #[command(about = "Validate, reindex, and Git commit vault changes.")]
    Commit(CommitArgs),
    #[command(about = "Search memories.")]
    Search(SearchArgs),
    #[command(about = "List derived temporal semantic facts.")]
    Facts(FactsArgs),
    #[command(
        visible_alias = "conflicts",
        about = "Inspect and resolve derived semantic conflicts."
    )]
    Conflict {
        #[command(subcommand)]
        command: ConflictCommand,
    },
    #[command(about = "Recover or finish an interrupted rem transaction.")]
    Recover,
    #[command(about = "Rebuild the vault-local SQLite search index.")]
    Rebuild,
    #[command(about = "Inspect configuration, vault, policy, and index state.")]
    Doctor,
    #[command(about = "Read or update low-level global configuration.")]
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },
}

#[derive(Debug, Subcommand)]
pub enum SessionCommand {
    #[command(about = "Create or update one session snapshot after a completed turn.")]
    Upsert(SessionUpsertArgs),
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum SessionClient {
    Codex,
    ClaudeCode,
}

impl SessionClient {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::ClaudeCode => "claude-code",
        }
    }
}

#[derive(Debug, Args)]
pub struct SessionUpsertArgs {
    #[arg(long, value_enum)]
    pub client: SessionClient,
    #[arg(long)]
    pub session_id: String,
    #[arg(long)]
    pub turn_id: String,
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..=i64::MAX as u64))]
    pub observed_at: u64,
    #[arg(long)]
    pub cwd: PathBuf,
    #[arg(long, help = "UTF-8 Markdown progress file, or - to read stdin.")]
    pub progress_file: PathBuf,
    #[arg(long, help = "Use this profile without changing the active profile.")]
    pub profile: Option<String>,
    #[arg(
        long,
        value_parser = parse_absolute_path,
        help = "Expected canonical vault root; refuse a profile redirected since capture."
    )]
    pub expected_root: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct InitArgs {
    #[command(flatten)]
    pub tx: MutationArgs,
    #[arg(long)]
    pub root: Option<PathBuf>,
    #[arg(long, value_enum)]
    pub storage: Option<StorageMode>,
    #[arg(long)]
    pub profile: Option<String>,
}

#[derive(Debug, Subcommand)]
pub enum ProfileCommand {
    #[command(about = "List configured profiles.")]
    List,
    #[command(about = "Show the active or named profile.")]
    Show { name: Option<String> },
    #[command(about = "Add or replace a profile.")]
    Add {
        name: String,
        root: PathBuf,
        #[arg(long, value_enum, default_value_t = StorageMode::Local)]
        storage: StorageMode,
    },
    #[command(about = "Set the active profile.")]
    Use { name: String },
}

#[derive(Debug, Subcommand)]
pub enum ApprovalCommand {
    #[command(about = "Enroll the initial human-approval public key.")]
    Enroll(ApprovalEnrollArgs),
    #[command(about = "Rotate the enrolled human-approval public key.")]
    Rotate(ApprovalRotateArgs),
    #[command(about = "Show human-approval trust-anchor status.")]
    Status,
}

#[derive(Clone, Debug, Args)]
pub struct ApprovalProviderArgs {
    #[arg(
        long,
        value_name = "ABSOLUTE_PATH",
        value_parser = parse_absolute_path,
        help = "Absolute path to the approval signer, supplied explicitly on the command line."
    )]
    pub approval_signer: Option<PathBuf>,
    #[arg(
        long,
        value_name = "ABSOLUTE_PATH",
        value_parser = parse_absolute_path,
        help = "Absolute path to the signer security-key provider, supplied explicitly on the command line."
    )]
    pub approval_sk_provider: Option<PathBuf>,
    #[arg(
        long,
        default_value_t = 120,
        value_parser = clap::value_parser!(u64).range(1..=120),
        help = "Maximum seconds to wait for the explicit approval signer."
    )]
    pub approval_timeout_seconds: u64,
}

impl Default for ApprovalProviderArgs {
    fn default() -> Self {
        Self {
            approval_signer: None,
            approval_sk_provider: None,
            approval_timeout_seconds: 120,
        }
    }
}

#[derive(Clone, Debug, Default, Args)]
pub struct ApprovalSigningArgs {
    #[command(flatten)]
    pub provider: ApprovalProviderArgs,
    #[arg(
        long,
        value_name = "PATH",
        help = "Approval signing-key path, supplied explicitly on the command line."
    )]
    pub approval_key: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct ApprovalEnrollArgs {
    #[arg(long, value_name = "PATH")]
    pub public_key: PathBuf,
    #[arg(long, value_name = "SHA256:...")]
    pub confirm_fingerprint: String,
    #[command(flatten)]
    pub signing: ApprovalSigningArgs,
}

#[derive(Debug, Args)]
pub struct ApprovalRotateArgs {
    #[arg(long, value_name = "PATH")]
    pub public_key: PathBuf,
    #[arg(long, value_name = "SHA256:...")]
    pub confirm_fingerprint: String,
    #[arg(long, value_name = "PATH")]
    pub current_key: PathBuf,
    #[arg(long, value_name = "PATH")]
    pub new_key: PathBuf,
    #[command(flatten)]
    pub provider: ApprovalProviderArgs,
}

fn parse_absolute_path(value: &str) -> Result<PathBuf, String> {
    let path = PathBuf::from(value);
    if path.is_absolute() {
        Ok(path)
    } else {
        Err("path must be absolute".to_string())
    }
}

#[derive(Debug, Args)]
pub struct MemoryWriteArgs {
    #[command(flatten)]
    pub tx: MutationArgs,
    #[arg(long, conflicts_with = "long")]
    pub short: bool,
    #[arg(long, conflicts_with = "short")]
    pub long: bool,
    #[arg(long = "type", value_enum)]
    pub memory_type: Option<MemoryType>,
    #[arg(long, value_enum, default_value_t = MemoryScope::User)]
    pub scope: MemoryScope,
    #[arg(long, value_enum, default_value_t = MemoryKind::Note)]
    pub kind: MemoryKind,
    #[arg(long = "tag")]
    pub tags: Vec<String>,
    #[arg(long, default_value = "cli")]
    pub source: String,
    #[arg(long)]
    pub source_id: Option<String>,
    #[arg(long)]
    pub agent: Option<String>,
    #[arg(long)]
    pub session: Option<String>,
    #[arg(value_name = "TEXT")]
    pub text: Vec<String>,
}

impl MemoryWriteArgs {
    pub fn resolved_type(&self) -> MemoryType {
        if self.long {
            MemoryType::Long
        } else if self.short {
            MemoryType::Short
        } else {
            self.memory_type.unwrap_or(MemoryType::Short)
        }
    }

    pub fn body(&self) -> String {
        self.text.join(" ").trim().to_string()
    }
}

#[derive(Debug, Args)]
pub struct ListArgs {
    #[arg(long, conflicts_with = "long")]
    pub short: bool,
    #[arg(long, conflicts_with = "short")]
    pub long: bool,
    #[arg(long = "type", value_enum)]
    pub memory_type: Option<MemoryType>,
    #[arg(long, value_enum)]
    pub scope: Option<MemoryScope>,
    #[arg(long, value_enum)]
    pub kind: Option<MemoryKind>,
    #[arg(long)]
    pub tag: Option<String>,
    #[arg(long)]
    pub all: bool,
}

impl ListArgs {
    pub fn resolved_type(&self) -> Option<MemoryType> {
        if self.long {
            Some(MemoryType::Long)
        } else if self.short {
            Some(MemoryType::Short)
        } else {
            self.memory_type
        }
    }
}

#[derive(Debug, Args)]
pub struct IdArgs {
    pub id: String,
}

#[derive(Debug, Args)]
pub struct EditArgs {
    #[command(flatten)]
    pub tx: MutationArgs,
    pub id: String,
}

#[derive(Debug, Args)]
pub struct UpdateArgs {
    #[command(flatten)]
    pub tx: MutationArgs,
    pub id: String,
    #[arg(value_name = "TEXT")]
    pub text: Vec<String>,
}

impl UpdateArgs {
    pub fn body(&self) -> String {
        self.text.join(" ").trim().to_string()
    }
}

#[derive(Debug, Args)]
pub struct AppendArgs {
    #[command(flatten)]
    pub tx: MutationArgs,
    pub id: String,
    #[arg(value_name = "TEXT")]
    pub text: Vec<String>,
}

impl AppendArgs {
    pub fn body(&self) -> String {
        self.text.join(" ").trim().to_string()
    }
}

#[derive(Debug, Args)]
pub struct ReviewArgs {
    #[arg(long)]
    pub id: Option<String>,
    #[arg(long, value_enum, default_value_t = MemoryScope::User)]
    pub scope: MemoryScope,
    #[arg(long)]
    pub non_interactive: bool,
    #[arg(value_name = "TEXT")]
    pub text: Vec<String>,
}

impl ReviewArgs {
    pub fn body(&self) -> String {
        self.text.join(" ").trim().to_string()
    }
}

#[derive(Debug, Args)]
pub struct SupersedeArgs {
    #[command(flatten)]
    pub tx: MutationArgs,
    pub id: String,
    #[arg(long, conflicts_with = "long")]
    pub short: bool,
    #[arg(long, conflicts_with = "short")]
    pub long: bool,
    #[arg(long = "type", value_enum)]
    pub memory_type: Option<MemoryType>,
    #[arg(long, value_enum)]
    pub scope: Option<MemoryScope>,
    #[arg(long, value_enum)]
    pub kind: Option<MemoryKind>,
    #[arg(long = "tag")]
    pub tags: Vec<String>,
    #[arg(long)]
    pub source: Option<String>,
    #[arg(long)]
    pub source_id: Option<String>,
    #[arg(long)]
    pub agent: Option<String>,
    #[arg(long)]
    pub session: Option<String>,
    #[arg(value_name = "TEXT")]
    pub text: Vec<String>,
}

impl SupersedeArgs {
    pub fn resolved_type(&self, source: MemoryType) -> MemoryType {
        if self.long {
            MemoryType::Long
        } else if self.short {
            MemoryType::Short
        } else {
            self.memory_type.unwrap_or(source)
        }
    }

    pub fn body(&self) -> String {
        self.text.join(" ").trim().to_string()
    }

    pub fn has_metadata_overrides(&self) -> bool {
        self.short
            || self.long
            || self.memory_type.is_some()
            || self.scope.is_some()
            || self.kind.is_some()
            || !self.tags.is_empty()
            || self.source.is_some()
            || self.source_id.is_some()
            || self.agent.is_some()
            || self.session.is_some()
    }
}

#[derive(Debug, Args)]
pub struct DeleteArgs {
    #[command(flatten)]
    pub tx: MutationArgs,
    pub id: String,
    #[arg(long)]
    pub hard: bool,
    #[arg(
        long,
        value_name = "EXACT_MEMORY_ID",
        requires = "hard",
        help = "Approve irreversible deletion of exactly this memory id."
    )]
    pub approve_hard_delete: Option<String>,
}

#[derive(Debug, Args)]
pub struct PromoteArgs {
    #[command(flatten)]
    pub tx: MutationArgs,
    pub id: String,
    #[arg(value_name = "TEXT")]
    pub text: Vec<String>,
}

impl PromoteArgs {
    pub fn body_override(&self) -> Option<String> {
        let body = self.text.join(" ").trim().to_string();
        (!body.is_empty()).then_some(body)
    }
}

#[derive(Clone, Debug, Default, Args)]
pub struct MutationArgs {
    #[arg(long, conflicts_with = "restore_external")]
    pub accept_external: bool,
    #[arg(long, conflicts_with = "accept_external")]
    pub restore_external: bool,
    #[arg(long)]
    pub non_interactive: bool,
    #[arg(
        long,
        value_name = "COMMAND:EXACT_MEMORY_ID",
        help = "Approve direct mutation of exactly one critical-tagged memory."
    )]
    pub approve_critical: Option<String>,
    #[arg(
        long,
        value_name = "COMMAND:EXACT_TARGET",
        requires = "restore_external",
        help = "Approve restore-external preprocessing for this exact command and target."
    )]
    pub approve_restore_external: Option<String>,
}

#[derive(Debug, Args)]
pub struct CommitArgs {
    #[arg(long, short = 'm')]
    pub message: Option<String>,
    #[arg(long, conflicts_with = "restore_external")]
    pub accept_external: bool,
    #[arg(long, conflicts_with = "accept_external")]
    pub restore_external: bool,
    #[arg(
        long,
        conflicts_with_all = ["accept_external", "restore_external", "non_interactive"]
    )]
    pub review: bool,
    #[arg(long)]
    pub dry_run: bool,
    #[arg(long)]
    pub non_interactive: bool,
    #[arg(
        long = "approve-critical",
        value_name = "commit:EXACT_MEMORY_ID",
        help = "Approve each externally changed critical memory by exact id."
    )]
    pub approve_critical: Vec<String>,
    #[arg(
        long,
        value_name = "commit:EXACT_VAULT_ROOT",
        requires = "restore_external",
        help = "Approve restore-external preprocessing for this exact vault."
    )]
    pub approve_restore_external: Option<String>,
}

#[derive(Debug, Args)]
pub struct SearchArgs {
    #[arg(
        long,
        conflicts_with_all = ["bm25", "vector", "all", "mode"]
    )]
    pub grep: bool,
    #[arg(
        long,
        conflicts_with_all = ["grep", "vector", "all", "mode"]
    )]
    pub bm25: bool,
    #[arg(
        long,
        conflicts_with_all = ["grep", "bm25", "all", "mode"]
    )]
    pub vector: bool,
    #[arg(
        long,
        conflicts_with_all = ["grep", "bm25", "vector", "mode"]
    )]
    pub all: bool,
    #[arg(
        long,
        value_enum,
        conflicts_with_all = ["grep", "bm25", "vector", "all"]
    )]
    pub mode: Option<SearchMode>,
    #[arg(value_name = "QUERY")]
    pub query: Vec<String>,
}

#[derive(Debug, Args)]
pub struct FactsArgs {
    #[arg(long)]
    pub entity: Option<String>,
    #[arg(long)]
    pub relation: Option<String>,
    #[arg(long, conflicts_with = "all", allow_hyphen_values = true)]
    pub at: Option<String>,
    #[arg(long, conflicts_with = "at")]
    pub all: bool,
    #[arg(long)]
    pub source: bool,
}

#[derive(Debug, Subcommand)]
pub enum ConflictCommand {
    #[command(about = "List semantic conflicts from the local index.")]
    List(ConflictListArgs),
    #[command(about = "Show conflict evidence by id or unique prefix.")]
    Show(IdArgs),
    #[command(about = "Prepare, review, and apply conflict batches.")]
    Batch {
        #[command(subcommand)]
        command: ConflictBatchCommand,
    },
    #[command(about = "Show durable conflict decision history.")]
    History(ConflictHistoryArgs),
    #[command(about = "Interactively stage a keep-both decision in a one-item batch.")]
    Accept(ConflictAcceptArgs),
    #[command(about = "Interactively stage a selected resolution in a one-item batch.")]
    Resolve(ConflictResolveArgs),
}

#[derive(Debug, Subcommand)]
pub enum ConflictBatchCommand {
    #[command(about = "Create a batch from the current open conflict queue.")]
    Create(ConflictBatchCreateArgs),
    #[command(about = "Import advisory recommendations for a conflict batch.")]
    Recommend(ConflictBatchRecommendArgs),
    #[command(about = "Interactively record a human decision for every batch item.")]
    Review(ConflictBatchReviewArgs),
    #[command(about = "Show conflict batch review status.")]
    Status(ConflictBatchIdArgs),
    #[command(about = "Validate a reviewed batch and print its approval digest.")]
    Plan(ConflictBatchIdArgs),
    #[command(about = "Apply a fully reviewed batch after exact digest approval.")]
    Apply(ConflictBatchApplyArgs),
}

#[derive(Debug, Args)]
pub struct ConflictBatchCreateArgs {
    #[arg(
        long,
        required = true,
        help = "Include every currently open or reopened conflict."
    )]
    pub all_open: bool,
}

#[derive(Debug, Args)]
pub struct ConflictBatchRecommendArgs {
    pub batch_id: String,
    #[arg(long, value_name = "TOML")]
    pub file: PathBuf,
}

#[derive(Debug, Args)]
pub struct ConflictBatchReviewArgs {
    pub batch_id: String,
    #[arg(
        long,
        default_value = "human",
        value_name = "DISPLAY_LABEL",
        help = "Unauthenticated display label recorded as metadata; never used for authentication."
    )]
    pub reviewer: String,
    #[arg(
        long,
        action = ArgAction::Append,
        value_name = "CONFLICT_ID_OR_PREFIX",
        help = "Interactively replace an existing human decision; repeat for multiple items."
    )]
    pub revisit: Vec<String>,
    #[command(flatten)]
    pub signing: ApprovalSigningArgs,
}

#[derive(Debug, Args)]
pub struct ConflictBatchIdArgs {
    pub batch_id: String,
}

#[derive(Debug, Args)]
pub struct ConflictBatchApplyArgs {
    pub batch_id: String,
    #[arg(long, value_name = "REVIEW_DIGEST")]
    pub approve: String,
    #[arg(
        long,
        default_value = "human",
        value_name = "DISPLAY_LABEL",
        help = "Unauthenticated display label recorded as metadata; never used for authentication."
    )]
    pub approver: String,
    #[command(flatten)]
    pub signing: ApprovalSigningArgs,
}

#[derive(Debug, Args)]
pub struct ConflictHistoryArgs {
    pub id: Option<String>,
}

#[derive(Debug, Args)]
pub struct ConflictListArgs {
    #[arg(long, value_enum)]
    pub kind: Option<ConflictKindArg>,
    #[arg(long, value_enum)]
    pub scope: Option<MemoryScope>,
    #[arg(long, help = "Include accepted conflicts.")]
    pub all: bool,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum ConflictKindArg {
    #[value(name = "exact-active-duplicate", alias = "duplicate")]
    ExactActiveDuplicate,
    #[value(name = "exclusive-current-conflict", alias = "exclusive-current")]
    ExclusiveCurrent,
}

impl From<ConflictKindArg> for ConflictKind {
    fn from(value: ConflictKindArg) -> Self {
        match value {
            ConflictKindArg::ExactActiveDuplicate => Self::ExactActiveDuplicate,
            ConflictKindArg::ExclusiveCurrent => Self::ExclusiveCurrent,
        }
    }
}

#[derive(Debug, Args)]
pub struct ConflictAcceptArgs {
    #[command(flatten)]
    pub tx: MutationArgs,
    #[command(flatten)]
    pub signing: ApprovalSigningArgs,
    pub id: String,
    #[arg(long, value_name = "TEXT")]
    pub reason: Option<String>,
}

#[derive(Debug, Args)]
pub struct ConflictResolveArgs {
    #[command(flatten)]
    pub tx: MutationArgs,
    #[command(flatten)]
    pub signing: ApprovalSigningArgs,
    pub id: String,
    #[arg(
        long,
        value_name = "MEMORY_OR_FACT_ID",
        help = "Memory id for a duplicate conflict, or fact id for an exclusive-current conflict."
    )]
    pub keep: String,
    #[arg(
        long,
        allow_hyphen_values = true,
        value_name = "TIME",
        help = "Expiration instant for competing facts (unix seconds or ISO UTC; defaults to now)."
    )]
    pub at: Option<String>,
}

impl SearchArgs {
    pub fn has_explicit_mode(&self) -> bool {
        self.all || self.vector || self.bm25 || self.grep || self.mode.is_some()
    }

    pub fn resolved_mode(&self) -> SearchMode {
        if self.all {
            SearchMode::All
        } else if self.vector {
            SearchMode::Vector
        } else if self.bm25 {
            SearchMode::Bm25
        } else if self.grep {
            SearchMode::Grep
        } else {
            self.mode.unwrap_or(SearchMode::Auto)
        }
    }

    pub fn query(&self) -> String {
        self.query.join(" ").trim().to_string()
    }
}

#[derive(Debug, Subcommand)]
pub enum ConfigCommand {
    #[command(about = "Create the global config file if it does not exist.")]
    Init,
    #[command(about = "Print the global config file path.")]
    Path,
    #[command(about = "Print the current config as TOML.")]
    Show,
    #[command(about = "Update a single config value.")]
    Set {
        #[arg(value_enum)]
        key: ConfigKey,
        value: String,
    },
    #[command(about = "Reset global config values to defaults.")]
    Reset,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum ConfigKey {
    #[value(name = "active-profile")]
    ActiveProfile,
    #[value(name = "default-search")]
    DefaultSearch,
    Editor,
}

impl fmt::Display for ConfigKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Self::ActiveProfile => "active-profile",
            Self::DefaultSearch => "default-search",
            Self::Editor => "editor",
        };

        f.write_str(name)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    fn assert_default_approval_signing(args: &ApprovalSigningArgs) {
        assert_eq!(args.approval_key, None);
        assert_eq!(args.provider.approval_signer, None);
        assert_eq!(args.provider.approval_sk_provider, None);
        assert_eq!(args.provider.approval_timeout_seconds, 120);
    }

    fn collect_long_options(command: &ClapCommand, options: &mut BTreeSet<String>) {
        options.extend(
            command
                .get_arguments()
                .filter_map(|argument| argument.get_long().map(str::to_owned)),
        );
        for subcommand in command.get_subcommands() {
            collect_long_options(subcommand, options);
        }
    }

    fn supersede_args() -> SupersedeArgs {
        SupersedeArgs {
            tx: MutationArgs::default(),
            id: "m1".to_string(),
            short: false,
            long: false,
            memory_type: None,
            scope: None,
            kind: None,
            tags: Vec::new(),
            source: None,
            source_id: None,
            agent: None,
            session: None,
            text: vec!["same body".to_string()],
        }
    }

    #[test]
    fn supersede_metadata_override_detection_is_explicit() {
        let mut args = supersede_args();
        assert!(!args.has_metadata_overrides());

        args.kind = Some(MemoryKind::Decision);
        assert!(args.has_metadata_overrides());
        args.kind = None;
        args.source_id = Some("event-2".to_string());
        assert!(args.has_metadata_overrides());
        args.source_id = None;
        args.tags.push("durable".to_string());
        assert!(args.has_metadata_overrides());
    }

    #[test]
    fn approval_cli_supports_enroll_rotate_and_read_only_status() {
        assert!(Cli::try_parse_from(["rem", "approval", "enroll"]).is_err());
        let enrolled = Cli::try_parse_from([
            "rem",
            "approval",
            "enroll",
            "--public-key",
            "owner.pub",
            "--confirm-fingerprint",
            "SHA256:enrollment",
        ])
        .unwrap();
        match enrolled.command {
            Some(Command::Approval {
                command: ApprovalCommand::Enroll(args),
            }) => {
                assert_eq!(args.public_key, PathBuf::from("owner.pub"));
                assert_eq!(args.confirm_fingerprint, "SHA256:enrollment");
                assert_default_approval_signing(&args.signing);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let rotated = Cli::try_parse_from([
            "rem",
            "approval",
            "rotate",
            "--public-key",
            "next-owner.pub",
            "--confirm-fingerprint",
            "SHA256:rotation",
            "--current-key",
            "current-key",
            "--new-key",
            "new-key",
        ])
        .unwrap();
        match rotated.command {
            Some(Command::Approval {
                command: ApprovalCommand::Rotate(args),
            }) => {
                assert_eq!(args.public_key, PathBuf::from("next-owner.pub"));
                assert_eq!(args.confirm_fingerprint, "SHA256:rotation");
                assert_eq!(args.current_key, PathBuf::from("current-key"));
                assert_eq!(args.new_key, PathBuf::from("new-key"));
                assert_eq!(args.provider.approval_timeout_seconds, 120);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        assert!(matches!(
            Cli::try_parse_from(["rem", "approval", "status"])
                .unwrap()
                .command,
            Some(Command::Approval {
                command: ApprovalCommand::Status
            })
        ));
        assert!(
            Cli::try_parse_from(["rem", "approval", "status", "--approval-key", "key"]).is_err(),
            "approval status must not expose mutation or signing inputs"
        );
    }

    #[test]
    fn approval_provider_options_are_explicit_bounded_and_optional() {
        let enrolled = Cli::try_parse_from([
            "rem",
            "approval",
            "enroll",
            "--public-key",
            "owner.pub",
            "--confirm-fingerprint",
            "SHA256:enrollment",
            "--approval-key",
            "owner-key",
            "--approval-signer",
            "/opt/rem/approval-signer",
            "--approval-sk-provider",
            "/opt/rem/libsk-provider.so",
            "--approval-timeout-seconds",
            "45",
        ])
        .unwrap();
        match enrolled.command {
            Some(Command::Approval {
                command: ApprovalCommand::Enroll(args),
            }) => {
                assert_eq!(args.signing.approval_key, Some(PathBuf::from("owner-key")));
                assert_eq!(
                    args.signing.provider.approval_signer,
                    Some(PathBuf::from("/opt/rem/approval-signer"))
                );
                assert_eq!(
                    args.signing.provider.approval_sk_provider,
                    Some(PathBuf::from("/opt/rem/libsk-provider.so"))
                );
                assert_eq!(args.signing.provider.approval_timeout_seconds, 45);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        for invalid in ["0", "3601"] {
            assert!(
                Cli::try_parse_from([
                    "rem",
                    "approval",
                    "enroll",
                    "--public-key",
                    "owner.pub",
                    "--confirm-fingerprint",
                    "SHA256:enrollment",
                    "--approval-timeout-seconds",
                    invalid,
                ])
                .is_err(),
                "timeout {invalid} must be rejected"
            );
        }
        assert!(
            Cli::try_parse_from([
                "rem",
                "approval",
                "enroll",
                "--public-key",
                "owner.pub",
                "--confirm-fingerprint",
                "SHA256:enrollment",
                "--approval-signer",
                "relative/signer",
            ])
            .is_err(),
            "signer locations must be absolute"
        );
    }

    #[test]
    fn conflict_approval_signing_options_remain_optional_at_parse_time() {
        let reviewed =
            Cli::try_parse_from(["rem", "conflict", "batch", "review", "batch-1"]).unwrap();
        match reviewed.command {
            Some(Command::Conflict {
                command:
                    ConflictCommand::Batch {
                        command: ConflictBatchCommand::Review(args),
                    },
            }) => assert_default_approval_signing(&args.signing),
            other => panic!("unexpected command: {other:?}"),
        }

        let applied = Cli::try_parse_from([
            "rem",
            "conflict",
            "batch",
            "apply",
            "batch-1",
            "--approve",
            "review-1234",
        ])
        .unwrap();
        match applied.command {
            Some(Command::Conflict {
                command:
                    ConflictCommand::Batch {
                        command: ConflictBatchCommand::Apply(args),
                    },
            }) => assert_default_approval_signing(&args.signing),
            other => panic!("unexpected command: {other:?}"),
        }

        for arguments in [
            vec!["rem", "conflict", "accept", "conflict-1"],
            vec![
                "rem",
                "conflict",
                "resolve",
                "conflict-1",
                "--keep",
                "memory-1",
            ],
        ] {
            assert!(
                Cli::try_parse_from(arguments).is_ok(),
                "compatibility conflict commands must defer proof requirements to runtime"
            );
        }
    }

    #[test]
    fn approval_cli_has_no_bypass_disable_proof_import_or_verifier_flag() {
        let mut command = <Cli as CommandFactory>::command();
        command.build();
        let mut options = BTreeSet::new();
        collect_long_options(&command, &mut options);

        let approval_options = options
            .iter()
            .filter(|option| option.contains("approval"))
            .map(String::as_str)
            .collect::<BTreeSet<_>>();
        assert_eq!(
            approval_options,
            BTreeSet::from([
                "approval-key",
                "approval-signer",
                "approval-sk-provider",
                "approval-timeout-seconds",
            ])
        );
        for forbidden in ["bypass", "disable", "proof", "verifier"] {
            assert!(
                options.iter().all(|option| !option.contains(forbidden)),
                "CLI must not expose an approval {forbidden} flag: {options:?}"
            );
        }
    }

    #[test]
    fn conflict_actor_help_marks_labels_as_unauthenticated_metadata() {
        let mut command = <Cli as CommandFactory>::command();
        command.build();
        let conflict = command
            .find_subcommand_mut("conflict")
            .expect("conflict command");
        let batch = conflict
            .find_subcommand_mut("batch")
            .expect("conflict batch command");
        for subcommand in ["review", "apply"] {
            let help = batch
                .find_subcommand_mut(subcommand)
                .expect("batch subcommand")
                .render_long_help()
                .to_string();
            assert!(help.contains("Unauthenticated display label"));
            assert!(help.contains("never used for authentication"));
        }
    }

    #[test]
    fn conflict_batch_cli_requires_explicit_snapshot_and_approval_inputs() {
        assert!(
            Cli::try_parse_from(["rem", "conflict", "batch", "create"]).is_err(),
            "batch creation must require --all-open"
        );
        let created =
            Cli::try_parse_from(["rem", "conflict", "batch", "create", "--all-open"]).unwrap();
        assert!(matches!(
            created.command,
            Some(Command::Conflict {
                command: ConflictCommand::Batch {
                    command: ConflictBatchCommand::Create(ConflictBatchCreateArgs {
                        all_open: true
                    })
                }
            })
        ));

        assert!(
            Cli::try_parse_from(["rem", "conflict", "batch", "apply", "batch-1"]).is_err(),
            "batch application must require --approve"
        );
        let applied = Cli::try_parse_from([
            "rem",
            "conflict",
            "batch",
            "apply",
            "batch-1",
            "--approve",
            "review-1234",
        ])
        .unwrap();
        match applied.command {
            Some(Command::Conflict {
                command:
                    ConflictCommand::Batch {
                        command: ConflictBatchCommand::Apply(args),
                    },
            }) => {
                assert_eq!(args.batch_id, "batch-1");
                assert_eq!(args.approve, "review-1234");
                assert_eq!(args.approver, "human");
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn conflict_batch_cli_keeps_recommendations_and_human_identity_separate() {
        let recommended = Cli::try_parse_from([
            "rem",
            "conflict",
            "batch",
            "recommend",
            "batch-1",
            "--file",
            "recommendations.toml",
        ])
        .unwrap();
        match recommended.command {
            Some(Command::Conflict {
                command:
                    ConflictCommand::Batch {
                        command: ConflictBatchCommand::Recommend(args),
                    },
            }) => {
                assert_eq!(args.batch_id, "batch-1");
                assert_eq!(args.file, PathBuf::from("recommendations.toml"));
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let reviewed = Cli::try_parse_from([
            "rem",
            "conflict",
            "batch",
            "review",
            "batch-1",
            "--reviewer",
            "alice",
        ])
        .unwrap();
        match reviewed.command {
            Some(Command::Conflict {
                command:
                    ConflictCommand::Batch {
                        command: ConflictBatchCommand::Review(args),
                    },
            }) => {
                assert_eq!(args.batch_id, "batch-1");
                assert_eq!(args.reviewer, "alice");
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let default_reviewer =
            Cli::try_parse_from(["rem", "conflict", "batch", "review", "batch-2"]).unwrap();
        match default_reviewer.command {
            Some(Command::Conflict {
                command:
                    ConflictCommand::Batch {
                        command: ConflictBatchCommand::Review(args),
                    },
            }) => assert_eq!(args.reviewer, "human"),
            other => panic!("unexpected command: {other:?}"),
        }

        for command in ["status", "plan"] {
            assert!(
                Cli::try_parse_from(["rem", "conflict", "batch", command, "batch-1"]).is_ok(),
                "batch {command} route must accept one batch id"
            );
        }

        assert!(
            Cli::try_parse_from([
                "rem",
                "conflict",
                "batch",
                "review",
                "batch-1",
                "--non-interactive",
            ])
            .is_err(),
            "batch review must not expose MutationArgs"
        );
        assert!(
            Cli::try_parse_from([
                "rem",
                "conflict",
                "batch",
                "apply",
                "batch-1",
                "--approve",
                "review-1234",
                "--restore-external",
            ])
            .is_err(),
            "batch apply must not expose MutationArgs"
        );
    }

    #[test]
    fn conflict_history_accepts_an_optional_conflict_id() {
        for (arguments, expected) in [
            (vec!["rem", "conflict", "history"], None),
            (
                vec!["rem", "conflict", "history", "conflict-1"],
                Some("conflict-1"),
            ),
        ] {
            let parsed = Cli::try_parse_from(arguments).unwrap();
            match parsed.command {
                Some(Command::Conflict {
                    command: ConflictCommand::History(args),
                }) => assert_eq!(args.id.as_deref(), expected),
                other => panic!("unexpected command: {other:?}"),
            }
        }
    }

    #[test]
    fn command_categories_cover_every_visible_subcommand_once() {
        let mut command = <Cli as CommandFactory>::command();
        command.build();

        for subcommand in command
            .get_subcommands()
            .filter(|subcommand| !subcommand.is_hide_set())
        {
            let category_count = COMMAND_CATEGORIES
                .iter()
                .filter(|category| category.commands.contains(&subcommand.get_name()))
                .count();
            assert_eq!(
                category_count,
                1,
                "top-level command {:?} must belong to exactly one help category",
                subcommand.get_name()
            );
        }

        for category in COMMAND_CATEGORIES {
            for name in category.commands {
                assert!(
                    command
                        .get_subcommands()
                        .any(|subcommand| !subcommand.is_hide_set()
                            && subcommand.get_name() == *name),
                    "help category {:?} references missing command {name:?}",
                    category.heading
                );
            }
        }
    }
}
