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
        commands: &["configure", "init", "profile", "config"],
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
    #[command(about = "Add a short-term or long-term memory.")]
    Add(MemoryWriteArgs),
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
    #[arg(long, default_value = "human", value_name = "IDENTITY")]
    pub reviewer: String,
    #[arg(
        long,
        action = ArgAction::Append,
        value_name = "CONFLICT_ID_OR_PREFIX",
        help = "Interactively replace an existing human decision; repeat for multiple items."
    )]
    pub revisit: Vec<String>,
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
    #[arg(long, default_value = "human", value_name = "IDENTITY")]
    pub approver: String,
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
    pub id: String,
    #[arg(long, value_name = "TEXT")]
    pub reason: Option<String>,
}

#[derive(Debug, Args)]
pub struct ConflictResolveArgs {
    #[command(flatten)]
    pub tx: MutationArgs,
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
    use super::*;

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
