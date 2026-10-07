mod approval;
mod approval_ledger;
mod cli;
mod config;
mod conflict;
mod conflict_batch;
mod device;
mod doctor;
mod frontmatter;
mod git_command;
mod git_history;
mod index;
mod memory;
mod output;
mod policy;
mod review;
mod search;
mod semantic;
mod session;
mod transaction;
mod tui;
mod vector;
mod workspace;

use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    io::{self, IsTerminal, Read, Write},
    path::{Path, PathBuf},
    process::Command as ProcessCommand,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};

use cli::{
    ApprovalCommand, Cli, Command, ConfigCommand, ConfigKey, ConflictBatchCommand, ConflictCommand,
    ProfileCommand,
};
use color_eyre::eyre::{Result, WrapErr, eyre};
use config::{AppConfig, ConfigStore, ProfileConfig, StorageMode, normalize_root};
use memory::{CreateMemoryInput, MemoryFilter};
use output::Tone;
use transaction::{ExternalChangePolicy, TransactionOptions};
use workspace::Workspace;

fn main() {
    if let Err(err) = run() {
        output::error(err);
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    color_eyre::install()?;
    let cli = Cli::parse_grouped();
    output::configure(cli.color);
    let store = ConfigStore::new()?;

    match cli.command.unwrap_or(Command::Configure) {
        Command::Configure => tui::run(store),
        Command::Init(args) => run_init(store, args),
        Command::Profile { command } => run_profile_command(store, command),
        Command::Approval { command } => run_approval_command(&store, command),
        Command::Session { command } => match command {
            cli::SessionCommand::Upsert(args) => session::upsert(&store, args),
        },
        Command::Add(args) => {
            let workspace = active_workspace(&store)?;
            validate_mutation_workspace(&workspace)?;
            let body = args.body();
            let memory_type = args.resolved_type();
            let scope = args.scope;
            let kind = args.kind;
            let tags = args.tags;
            let source = args.source;
            let source_id = args.source_id;
            let agent = args.agent;
            let session = args.session;
            let critical_approval = args.tx.approve_critical.clone();
            let prepared_source_name = source.clone();
            let prepared_source_id = source_id.clone();
            let prepared_body = body.clone();
            let input = CreateMemoryInput::new(memory_type, scope, kind, body)
                .tags(tags)
                .source(Some(source))
                .source_id(source_id)
                .agent(agent)
                .session(session);
            let ((memory, created), _) = transaction::run_mutation_with_message_prepared(
                &workspace,
                transaction_options(
                    args.tx,
                    "add",
                    &workspace.root().display().to_string(),
                    false,
                )?,
                || {
                    authorize_prepared_non_target_mutation(
                        &workspace,
                        critical_approval.as_deref(),
                    )?;
                    let existing = match prepared_source_id.as_deref() {
                        Some(source_id) => {
                            let matches = memory::find_prepared_memories_by_source_identity(
                                &workspace,
                                &prepared_source_name,
                                source_id,
                            )?;
                            match matches.as_slice() {
                                [] => None,
                                [existing]
                                    if existing.metadata.status != memory::MemoryStatus::Active =>
                                {
                                    return Err(eyre!(
                                        "source identity {:?}/{} belongs to {} memory {}; use an explicit action instead of add",
                                        prepared_source_name,
                                        source_id,
                                        existing.metadata.status,
                                        existing.metadata.id
                                    ));
                                }
                                [existing]
                                    if memory::bodies_match(&existing.body, &prepared_body) =>
                                {
                                    Some(existing.clone())
                                }
                                [existing] => {
                                    return Err(eyre!(
                                        "source identity {:?}/{} already belongs to memory {}; run `rem update {}` to change it",
                                        prepared_source_name,
                                        source_id,
                                        existing.metadata.id,
                                        existing.metadata.id
                                    ));
                                }
                                matches => {
                                    return Err(eyre!(
                                        "source identity {:?}/{} matches {} memories; resolve duplicate source_id values before adding",
                                        prepared_source_name,
                                        source_id,
                                        matches.len()
                                    ));
                                }
                            }
                        }
                        None => None,
                    };
                    Ok(existing)
                },
                |existing| {
                    if let Some(existing) = existing {
                        return Ok(((existing, false), "rem: add source no-op".to_string()));
                    }
                    policy::write_default_policies(&workspace)?;
                    let memory = memory::create_memory(&workspace, input)?;
                    Ok((
                        (memory.clone(), true),
                        format!("rem: add {memory_type} memory {}", memory.metadata.id),
                    ))
                },
            )?;
            let memory_type = memory.metadata.memory_type.to_string();
            if created {
                output::line(output::action(
                    "added",
                    format!(
                        "{} {}",
                        output::paint(&memory_type, output::memory_type_tone(&memory_type)),
                        output::paint(&memory.metadata.id, Tone::Id)
                    ),
                    Tone::Success,
                ));
            } else {
                output::line(format!(
                    "{} {} {}",
                    output::paint("no-op", Tone::Warning),
                    output::paint(&memory.metadata.id, Tone::Id),
                    output::key_value("reason", "source-identity", Tone::Muted)
                ));
            }
            Ok(())
        }
        Command::List(args) => {
            let workspace = active_workspace(&store)?;
            let memories = memory::list_memories(
                &workspace,
                &MemoryFilter {
                    memory_type: args.resolved_type(),
                    scope: args.scope,
                    kind: args.kind,
                    tag: args.tag,
                    include_archived: args.all,
                },
            )?;
            let rows = memories
                .into_iter()
                .map(|memory| {
                    let memory_type = memory.metadata.memory_type.to_string();
                    let memory_type_tone = output::memory_type_tone(&memory_type);
                    let title = memory.title();
                    [
                        (memory.metadata.id, Tone::Id),
                        (memory_type, memory_type_tone),
                        (memory.metadata.scope.to_string(), Tone::Scope),
                        (memory.metadata.kind.to_string(), Tone::Kind),
                        (title, Tone::Title),
                    ]
                })
                .collect::<Vec<_>>();

            if output::stdout_is_terminal() {
                let headers = ["ID", "TYPE", "SCOPE", "KIND", "TITLE"];
                let widths = std::array::from_fn(|index| {
                    rows.iter()
                        .map(|row| row[index].0.chars().count())
                        .chain([headers[index].len()])
                        .max()
                        .unwrap_or_default()
                });
                output::line(output::table_row(
                    headers.map(|header| (header.to_string(), Tone::Key)),
                    widths,
                ));
                for row in rows {
                    output::line(output::table_row(row, widths));
                }
            } else {
                for row in rows {
                    output::line(output::row(row));
                }
            }
            Ok(())
        }
        Command::Show(args) => {
            let workspace = active_workspace(&store)?;
            let memory = memory::find_memory(&workspace, &args.id, true)?;
            output::markdown(&memory.to_markdown());
            Ok(())
        }
        Command::Edit(args) => {
            let workspace = active_workspace(&store)?;
            let config = store.load_or_default()?;
            let editor = config
                .editor
                .or_else(|| env::var("EDITOR").ok())
                .unwrap_or_else(|| "vi".to_string());
            let existing = memory::find_memory(&workspace, &args.id, true)?;
            memory::ensure_active_memory(&existing, "edited")?;
            let id = existing.metadata.id.clone();
            let critical_approval = args.tx.approve_critical.clone();
            let options = transaction_options(args.tx, "edit", &id, true)?;
            let (path, _) = transaction::run_mutation_with_message_prepared(
                &workspace,
                options,
                || {
                    let memory = memory::find_prepared_memory(&workspace, &id, true)?;
                    memory::ensure_active_memory(&memory, "edited")?;
                    authorize_prepared_memory_mutation(
                        &workspace,
                        &memory,
                        "edit",
                        &id,
                        critical_approval.as_deref(),
                        false,
                        None,
                    )?;
                    let path = memory
                        .path
                        .as_deref()
                        .ok_or_else(|| eyre!("memory has no filesystem path"))?;
                    let original = transaction::read_prepared_baseline_regular(path)?;
                    Ok((memory, original))
                },
                |(memory, original)| {
                    let path = memory
                        .path
                        .ok_or_else(|| eyre!("memory has no filesystem path"))?;
                    memory::ensure_mutable_memory_path(&path)?;
                    let edited =
                        run_editor_on_temporary_copy(&editor, &original, workspace.root())?;
                    transaction::write_owned_regular(&path, &edited)?;
                    Ok((path, format!("rem: update memory {id}")))
                },
            )?;
            output::line(output::action(
                "edited",
                output::paint(path.display(), Tone::Path),
                Tone::Success,
            ));
            Ok(())
        }
        Command::Update(args) => {
            let workspace = active_workspace(&store)?;
            validate_mutation_workspace(&workspace)?;
            let body = args.body();
            let id = args.id;
            let existing = memory::find_memory(&workspace, &id, false)?;
            memory::ensure_active_memory(&existing, "updated")?;
            let critical_approval = args.tx.approve_critical.clone();
            let options = transaction_options(args.tx, "update", &existing.metadata.id, true)?;
            let id = existing.metadata.id;
            let ((memory, changed), _) = transaction::run_mutation_with_message_prepared(
                &workspace,
                options,
                || {
                    let memory = memory::find_prepared_memory(&workspace, &id, false)?;
                    memory::ensure_active_memory(&memory, "updated")?;
                    authorize_prepared_memory_mutation(
                        &workspace,
                        &memory,
                        "update",
                        &id,
                        critical_approval.as_deref(),
                        false,
                        None,
                    )?;
                    Ok(memory)
                },
                |current| {
                    memory::ensure_active_memory(&current, "updated")?;
                    if memory::bodies_match(&current.body, &body) {
                        return Ok(((current, false), format!("rem: update memory {id}")));
                    }
                    let memory = memory::update_prepared_memory(&workspace, current, body, false)?;
                    Ok((
                        (memory.clone(), true),
                        format!("rem: update memory {}", memory.metadata.id),
                    ))
                },
            )?;
            if changed {
                output::line(output::action(
                    "updated",
                    output::paint(&memory.metadata.id, Tone::Id),
                    Tone::Success,
                ));
            } else {
                output::line(format!(
                    "{} {} {}",
                    output::paint("no-op", Tone::Warning),
                    output::paint(&memory.metadata.id, Tone::Id),
                    output::key_value("reason", "unchanged-body", Tone::Muted)
                ));
            }
            Ok(())
        }
        Command::Append(args) => run_append(&store, args),
        Command::Review(args) => run_review(&store, args),
        Command::Supersede(args) => run_supersede(&store, args),
        Command::Delete(args) => {
            let workspace = active_workspace(&store)?;
            let target = memory::find_memory(&workspace, &args.id, true)?;
            let id = target.metadata.id.clone();
            let hard = args.hard;
            let critical_approval = args.tx.approve_critical.clone();
            let hard_delete_approval = args.approve_hard_delete.clone();
            if hard {
                if args.approve_hard_delete.as_deref() != Some(id.as_str()) {
                    return Err(eyre!(
                        "hard delete requires --approve-hard-delete {id}; prefixes and reusable approvals are not accepted"
                    ));
                }
                if args.tx.restore_external {
                    return Err(eyre!(
                        "hard delete cannot be combined with --restore-external"
                    ));
                }
            }
            let options = transaction_options(args.tx, "delete", &id, true)?;
            let (memory, _) = transaction::run_mutation_with_message_prepared(
                &workspace,
                options,
                || {
                    let memory = memory::find_prepared_memory(&workspace, &id, true)?;
                    authorize_prepared_memory_mutation(
                        &workspace,
                        &memory,
                        "delete",
                        &id,
                        critical_approval.as_deref(),
                        hard,
                        hard_delete_approval.as_deref(),
                    )?;
                    if hard {
                        let prepared_head = transaction::prepared_head_before()?;
                        conflict_batch::ensure_not_protected_prepared(
                            &workspace,
                            prepared_head.as_deref(),
                            &id,
                        )?;
                    }
                    Ok(memory)
                },
                |memory| {
                    let memory = memory::delete_prepared_memory(&workspace, memory, hard)?;
                    let verb = if hard { "delete" } else { "archive" };
                    Ok((
                        memory.clone(),
                        format!("rem: {verb} memory {}", memory.metadata.id),
                    ))
                },
            )?;
            if hard {
                output::line(output::action(
                    "deleted",
                    output::paint(&memory.metadata.id, Tone::Id),
                    Tone::Error,
                ));
            } else {
                output::line(output::action(
                    "archived",
                    output::paint(&memory.metadata.id, Tone::Id),
                    Tone::Warning,
                ));
            }
            Ok(())
        }
        Command::Promote(args) => {
            let workspace = active_workspace(&store)?;
            let body_override = args.body_override();
            let existing = memory::find_memory(&workspace, &args.id, false)?;
            memory::ensure_active_memory(&existing, "promoted")?;
            let id = existing.metadata.id.clone();
            let critical_approval = args.tx.approve_critical.clone();
            let options = transaction_options(args.tx, "promote", &id, true)?;
            let (memory, _) = transaction::run_mutation_with_message_prepared(
                &workspace,
                options,
                || {
                    let memory = memory::find_prepared_memory(&workspace, &id, false)?;
                    memory::ensure_active_memory(&memory, "promoted")?;
                    authorize_prepared_memory_mutation(
                        &workspace,
                        &memory,
                        "promote",
                        &id,
                        critical_approval.as_deref(),
                        false,
                        None,
                    )?;
                    Ok(memory)
                },
                |source| {
                    let memory =
                        memory::promote_prepared_memory(&workspace, source, body_override)?;
                    let from = memory.metadata.promoted_from.clone().unwrap_or(id.clone());
                    Ok((
                        memory.clone(),
                        format!("rem: promote memory {from} to {}", memory.metadata.id),
                    ))
                },
            )?;
            output::line(output::action(
                "promoted",
                output::paint(&memory.metadata.id, Tone::Id),
                Tone::Success,
            ));
            Ok(())
        }
        Command::Commit(args) => run_commit(&store, args),
        Command::Search(args) => {
            let workspace = active_workspace(&store)?;
            let mode = if args.has_explicit_mode() {
                args.resolved_mode()
            } else {
                let config = store.load_or_default()?;
                search::SearchMode::parse_config_value(&config.default_search)?
            };
            let results = search::search(&workspace, &args.query(), mode)?;
            for result in results {
                output::line(output::row([
                    (result.id, Tone::Id),
                    (
                        result.memory_type.clone(),
                        output::memory_type_tone(&result.memory_type),
                    ),
                    (result.source, Tone::Source),
                    (result.title, Tone::Title),
                    (format_search_score(result.score), Tone::Number),
                    (result.path, Tone::Path),
                ]));
            }
            Ok(())
        }
        Command::Facts(args) => {
            let workspace = active_workspace(&store)?;
            let facts = search::facts(
                &workspace,
                semantic::FactQuery {
                    entity: args.entity,
                    relation: args.relation,
                    at: args.at,
                    include_expired: args.all,
                },
            )?;
            for fact in facts {
                if args.source {
                    output::line(output::row([
                        (fact.id, Tone::Id),
                        (fact.subject, Tone::Title),
                        (fact.relation, Tone::Kind),
                        (fact.object, Tone::Value),
                        (
                            fact.valid_from.as_deref().unwrap_or("").to_string(),
                            Tone::Muted,
                        ),
                        (
                            fact.valid_to.as_deref().unwrap_or("").to_string(),
                            Tone::Muted,
                        ),
                        (
                            fact.expired_at.as_deref().unwrap_or("").to_string(),
                            Tone::Muted,
                        ),
                        (fact.source_memory_id, Tone::Id),
                        (
                            fact.confidence
                                .map(|confidence| confidence.to_string())
                                .unwrap_or_default(),
                            Tone::Number,
                        ),
                        (fact.source_path, Tone::Path),
                        (fact.episode_id, Tone::Source),
                        (fact.excerpt, Tone::Muted),
                    ]));
                } else {
                    output::line(output::row([
                        (fact.id, Tone::Id),
                        (fact.subject, Tone::Title),
                        (fact.relation, Tone::Kind),
                        (fact.object, Tone::Value),
                        (
                            fact.valid_from.as_deref().unwrap_or("").to_string(),
                            Tone::Muted,
                        ),
                        (
                            fact.valid_to.as_deref().unwrap_or("").to_string(),
                            Tone::Muted,
                        ),
                        (
                            fact.expired_at.as_deref().unwrap_or("").to_string(),
                            Tone::Muted,
                        ),
                        (fact.learned_at, Tone::Muted),
                        (
                            fact.confidence
                                .map(|confidence| confidence.to_string())
                                .unwrap_or_default(),
                            Tone::Number,
                        ),
                        (fact.source_memory_id, Tone::Id),
                    ]));
                }
            }
            Ok(())
        }
        Command::Conflict { command } => run_conflict_command(&store, command),
        Command::Recover => {
            let workspace = active_workspace(&store)?;
            match transaction::recover(&workspace)? {
                Some(outcome) => output::line(output::action(
                    "recovered",
                    format!(
                        "{} {} {}",
                        outcome.transaction_id,
                        outcome.action,
                        output::key_value(
                            "commit",
                            outcome.commit_id.as_deref().unwrap_or("-"),
                            Tone::Id
                        )
                    ),
                    Tone::Success,
                )),
                None => output::line(output::paint(
                    "no interrupted transaction to recover",
                    Tone::Warning,
                )),
            }
            Ok(())
        }
        Command::Rebuild => {
            let workspace = active_workspace(&store)?;
            let report = transaction::rebuild_index(&workspace)?;
            output::line(output::action(
                "rebuilt",
                format!(
                    "{} {} {} {} {} {} {} {} {} {} {} {}",
                    output::paint(&report.index_path, Tone::Path),
                    output::key_value("indexed", report.indexed, Tone::Number),
                    output::key_value("diagnostics", report.diagnostics, Tone::Number),
                    output::key_value("semantic_entities", report.semantic_entities, Tone::Number),
                    output::key_value("semantic_episodes", report.semantic_episodes, Tone::Number),
                    output::key_value("semantic_facts", report.semantic_facts, Tone::Number),
                    output::key_value(
                        "semantic_conflicts",
                        report.semantic_conflicts,
                        Tone::Number
                    ),
                    output::key_value("vector_documents", report.vector_documents, Tone::Number),
                    output::key_value("vector_terms", report.vector_terms, Tone::Number),
                    output::key_value("commits", report.commits, Tone::Number),
                    output::key_value("devices", report.devices, Tone::Number),
                    output::key_value("undefined_commits", report.undefined_commits, Tone::Number)
                ),
                Tone::Success,
            ));
            Ok(())
        }
        Command::Doctor => {
            let config = store.load_or_default()?;
            output::line(output::colon_value(
                "config",
                store.path().display(),
                Tone::Path,
            ));
            if config.profiles.is_empty() {
                output::line(output::row([
                    ("warn".to_string(), Tone::Warning),
                    (
                        "no profiles configured; run `rem init --root <path>`".to_string(),
                        Tone::Value,
                    ),
                ]));
                return Ok(());
            }
            let profile = match config.active_profile() {
                Ok(profile) => profile.clone(),
                Err(err) => {
                    output::line(output::row([
                        ("warn".to_string(), Tone::Warning),
                        (err.to_string(), Tone::Value),
                    ]));
                    return Ok(());
                }
            };
            let workspace = Workspace::new(&profile);
            output::line(output::colon_value(
                "active_profile",
                config.active_profile,
                Tone::Id,
            ));
            output::line(output::colon_value(
                "root",
                profile.root.display(),
                Tone::Path,
            ));
            for finding in doctor::run(&workspace, profile.storage)? {
                let tone = match finding.level {
                    doctor::DoctorLevel::Ok => Tone::Success,
                    doctor::DoctorLevel::Warn => Tone::Warning,
                };
                output::line(output::row([
                    (finding.level.to_string(), tone),
                    (finding.message, Tone::Value),
                ]));
            }
            Ok(())
        }
        Command::Config { command } => run_config_command(store, command),
    }
}

fn format_search_score(score: f64) -> String {
    if score != 0.0 && score.abs() < 0.001 {
        format!("{score:.6}")
    } else {
        format!("{score:.3}")
    }
}

fn run_init(store: ConfigStore, args: cli::InitArgs) -> Result<()> {
    let mut config = store.load_or_default()?;
    let profile_name = args.profile.unwrap_or(config.active_profile.clone());
    let root = match args.root {
        Some(root) => normalize_root(root),
        None => match config.profile(&profile_name) {
            Ok(profile) => profile.root.clone(),
            Err(_) => env::current_dir()?.join("rem"),
        },
    };
    let storage = args
        .storage
        .or_else(|| {
            config
                .profile(&profile_name)
                .ok()
                .map(|profile| profile.storage)
        })
        .unwrap_or(StorageMode::Local);

    let profile = ProfileConfig {
        name: profile_name.clone(),
        root,
        storage,
    };
    let workspace = Workspace::new(&profile);
    let critical_approval = args.tx.approve_critical.clone();
    transaction::run_mutation_with_message_authorized(
        &workspace,
        transaction_options(
            args.tx,
            "init",
            &workspace.root().display().to_string(),
            false,
        )?,
        || authorize_prepared_non_target_mutation(&workspace, critical_approval.as_deref()),
        || {
            policy::write_default_policies(&workspace)?;
            Ok(((), "rem: initialize vault".to_string()))
        },
    )?;

    config.upsert_profile(profile.clone());
    config.active_profile = profile_name;
    store.save(&config)?;

    output::line(output::action(
        "initialized",
        output::paint(workspace.root().display(), Tone::Path),
        Tone::Success,
    ));
    Ok(())
}

fn run_review(store: &ConfigStore, args: cli::ReviewArgs) -> Result<()> {
    let workspace = active_workspace(store)?;
    let body = args.body();
    let plan = review::plan(&workspace, args.id.as_deref(), &body, args.scope)?;
    review::print_plan(&plan);

    let action = if args.non_interactive {
        plan.suggested_action
    } else {
        review::prompt_for_action(&plan)?
    };
    if action == review::ReviewAction::Abort {
        return Err(eyre!("memory review aborted"));
    }

    output::line(format!(
        "{} {} {} {}",
        output::paint("review", Tone::Info),
        output::key_value(
            "action",
            action.label(),
            output::action_tone(action.label())
        ),
        output::key_value("target", plan.target_id().unwrap_or("-"), Tone::Id),
        output::key_value("reason", plan.reason, Tone::Muted)
    ));
    Ok(())
}

fn run_conflict_command(store: &ConfigStore, command: ConflictCommand) -> Result<()> {
    let workspace = active_workspace(store)?;
    match command {
        ConflictCommand::List(args) => {
            let conn = conflict::open_index(&workspace.index_path())?;
            let conflicts = if args.all {
                conflict::query_all(&conn, args.kind.map(Into::into), args.scope)?
            } else {
                conflict::query(&conn, args.kind.map(Into::into), args.scope)?
            };
            let rows = conflicts
                .into_iter()
                .map(|conflict| {
                    let status_tone = match conflict.status {
                        conflict::ConflictStatus::Open => Tone::Info,
                        conflict::ConflictStatus::Accepted => Tone::Success,
                        conflict::ConflictStatus::Reopened => Tone::Warning,
                    };
                    [
                        (conflict.id, Tone::Id),
                        (conflict.status.to_string(), status_tone),
                        (conflict.kind.to_string(), Tone::Kind),
                        (conflict.scope.to_string(), Tone::Scope),
                        (
                            conflict.subject.unwrap_or_else(|| "-".to_string()),
                            Tone::Title,
                        ),
                        (
                            conflict.relation.unwrap_or_else(|| "-".to_string()),
                            Tone::Kind,
                        ),
                        (conflict.members.len().to_string(), Tone::Number),
                    ]
                })
                .collect::<Vec<_>>();
            if output::stdout_is_terminal() {
                let headers = [
                    "ID", "STATUS", "KIND", "SCOPE", "SUBJECT", "RELATION", "MEMBERS",
                ];
                let widths = std::array::from_fn(|index| {
                    rows.iter()
                        .map(|row| row[index].0.chars().count())
                        .chain([headers[index].len()])
                        .max()
                        .unwrap_or_default()
                });
                output::line(output::table_row(
                    headers.map(|header| (header.to_string(), Tone::Key)),
                    widths,
                ));
                for row in rows {
                    output::line(output::table_row(row, widths));
                }
            } else {
                for row in rows {
                    output::line(output::row(row));
                }
            }
            Ok(())
        }
        ConflictCommand::Show(args) => {
            let conn = conflict::open_index(&workspace.index_path())?;
            let conflict = conflict::find(&conn, &args.id)?;
            print_conflict(&conflict);
            Ok(())
        }
        ConflictCommand::Batch { command } => run_conflict_batch_command(&workspace, command),
        ConflictCommand::History(args) => {
            let entries = transaction::with_consistent_read(&workspace, || {
                approval_ledger::load_validated(&workspace)?;
                conflict_batch::history(&workspace, args.id.as_deref())
            })?;
            for entry in entries {
                output::line(output::row([
                    (entry.conflict_id, Tone::Id),
                    (entry.event, Tone::Kind),
                    (entry.batch_id.unwrap_or_else(|| "-".to_string()), Tone::Id),
                    (
                        entry.evidence_hash.unwrap_or_else(|| "-".to_string()),
                        Tone::Id,
                    ),
                    (
                        entry.decision.unwrap_or_else(|| "-".to_string()),
                        Tone::Value,
                    ),
                    (entry.keep.unwrap_or_else(|| "-".to_string()), Tone::Id),
                    (
                        entry.effective_at.unwrap_or_else(|| "-".to_string()),
                        Tone::Muted,
                    ),
                    (entry.actor.unwrap_or_else(|| "-".to_string()), Tone::Muted),
                    (entry.reason.unwrap_or_else(|| "-".to_string()), Tone::Muted),
                    (
                        entry
                            .human_revision
                            .map(|value| format!("human:{value}"))
                            .or_else(|| {
                                entry
                                    .recommendation_revision
                                    .map(|value| format!("recommendation:{value}"))
                            })
                            .unwrap_or_else(|| "-".to_string()),
                        Tone::Number,
                    ),
                    (
                        entry.occurred_at.unwrap_or_else(|| "-".to_string()),
                        Tone::Muted,
                    ),
                    (entry.approval_status.label().to_string(), Tone::Kind),
                    (
                        entry.approval_id.unwrap_or_else(|| "-".to_string()),
                        Tone::Id,
                    ),
                    (
                        entry.approval_action.unwrap_or_else(|| "-".to_string()),
                        Tone::Kind,
                    ),
                    (
                        entry
                            .approval_subject_digest
                            .unwrap_or_else(|| "-".to_string()),
                        Tone::Id,
                    ),
                    (
                        entry
                            .ledger_version
                            .map(|version| format!("v{version}"))
                            .unwrap_or_else(|| "-".to_string()),
                        Tone::Number,
                    ),
                    (entry.path, Tone::Path),
                ]));
            }
            Ok(())
        }
        ConflictCommand::Accept(args) => run_conflict_accept(&workspace, args),
        ConflictCommand::Resolve(args) => run_conflict_resolve(&workspace, args),
    }
}

fn run_conflict_batch_command(workspace: &Workspace, command: ConflictBatchCommand) -> Result<()> {
    match command {
        ConflictBatchCommand::Create(args) => {
            if !args.all_open {
                return Err(eyre!("batch creation requires --all-open"));
            }
            let ((batch, changed), outcome) = transaction::run_mutation_with_message(
                workspace,
                conflict_batch_transaction_options(),
                || {
                    let conflicts = refreshed_prepared_conflicts(workspace, false, "batch-create")?;
                    let (batch, changed) = conflict_batch::create_batch(workspace, &conflicts)?;
                    let message = format!("rem: create conflict batch {}", batch.id);
                    Ok(((batch, changed), message))
                },
            )?;
            output::line(format!(
                "{} {} {}",
                output::paint(if changed { "created" } else { "no-op" }, Tone::Success),
                output::paint(&batch.id, Tone::Id),
                output::key_value("items", batch.conflict_ids.len(), Tone::Number)
            ));
            print_commit(&outcome);
            Ok(())
        }
        ConflictBatchCommand::Recommend(args) => {
            let batch_id = args.batch_id;
            let manifest = args.file;
            let ((count, batch_id), outcome) = transaction::run_mutation_with_message(
                workspace,
                conflict_batch_transaction_options(),
                || {
                    let conflicts =
                        refreshed_prepared_conflicts(workspace, false, "batch-recommend")?;
                    reject_stale_batch(workspace, &batch_id, &conflicts)?;
                    let count =
                        conflict_batch::import_recommendations(workspace, &batch_id, &manifest)?;
                    Ok((
                        (count, batch_id.clone()),
                        format!("rem: recommend conflict batch {batch_id}"),
                    ))
                },
            )?;
            output::line(format!(
                "{} {} {}",
                output::paint("recommended", Tone::Success),
                output::paint(&batch_id, Tone::Id),
                output::key_value("items", count, Tone::Number)
            ));
            print_commit(&outcome);
            Ok(())
        }
        ConflictBatchCommand::Review(args) => run_conflict_batch_review(workspace, args),
        ConflictBatchCommand::Status(args) => {
            transaction::with_consistent_read(workspace, || {
                approval_ledger::load_validated(workspace).map(|_| ())
            })?;
            let conflicts = refreshed_conflicts(workspace, false, "batch-status")?;
            let status = conflict_batch::inspect_batch(workspace, &args.batch_id, &conflicts)?;
            print_batch_status(&status);
            Ok(())
        }
        ConflictBatchCommand::Plan(args) => {
            transaction::with_consistent_read(workspace, || {
                approval_ledger::load_validated(workspace).map(|_| ())
            })?;
            let conflicts = refreshed_conflicts(workspace, false, "batch-plan")?;
            let plan = conflict_batch::plan_batch(workspace, &args.batch_id, &conflicts)?;
            output::line(output::colon_value("batch_id", &plan.batch.id, Tone::Id));
            output::line(output::colon_value("review_digest", &plan.digest, Tone::Id));
            output::line(output::colon_value("items", plan.items.len(), Tone::Number));
            let mut display_items = plan.items.iter().collect::<Vec<_>>();
            display_items.sort_by(|left, right| {
                left.item
                    .review_risk()
                    .priority()
                    .cmp(&right.item.review_risk().priority())
                    .then_with(|| left.item.conflict_id.cmp(&right.item.conflict_id))
            });
            for planned in display_items {
                output::line(output::row([
                    (planned.item.conflict_id.clone(), Tone::Id),
                    (
                        planned.item.review_risk().label().to_string(),
                        Tone::Warning,
                    ),
                    (planned.item.decision.unwrap().to_string(), Tone::Value),
                    (
                        planned.item.keep.clone().unwrap_or_else(|| "-".to_string()),
                        Tone::Id,
                    ),
                    (
                        planned
                            .item
                            .effective_at
                            .clone()
                            .unwrap_or_else(|| "-".to_string()),
                        Tone::Muted,
                    ),
                    (
                        planned
                            .item
                            .human_decided_by
                            .clone()
                            .unwrap_or_else(|| "-".to_string()),
                        Tone::Muted,
                    ),
                    (planned.item.evidence_hash.clone(), Tone::Id),
                ]));
            }
            Ok(())
        }
        ConflictBatchCommand::Apply(args) => run_conflict_batch_apply(workspace, args),
    }
}

fn run_conflict_batch_review(
    workspace: &Workspace,
    args: cli::ConflictBatchReviewArgs,
) -> Result<()> {
    require_human_terminal("conflict batch review")?;
    transaction::with_consistent_read(workspace, || {
        approval_ledger::require_validated(workspace).map(|_| ())
    })?;
    let cli::ConflictBatchReviewArgs {
        batch_id,
        reviewer,
        revisit,
        signing,
    } = args;
    let conflicts = refreshed_conflicts(workspace, false, "batch-review-prompt")?;
    reject_stale_batch(workspace, &batch_id, &conflicts)?;
    let batch = conflict_batch::load_batch(workspace, &batch_id)?;
    let mut items = conflict_batch::load_batch_items(workspace, &batch)?;
    let subject_items = items.clone();
    let revisit_ids = resolve_batch_revisit_ids(&items, &revisit)?;
    items.sort_by(|left, right| {
        left.review_risk()
            .priority()
            .cmp(&right.review_risk().priority())
            .then_with(|| left.conflict_id.cmp(&right.conflict_id))
    });
    let current = conflicts
        .iter()
        .map(|conflict| (conflict.id.clone(), conflict))
        .collect::<BTreeMap<_, _>>();
    let mut decisions = Vec::new();
    for item in items {
        let revisiting = item.decision.is_some();
        if let Some(decision) = item.decision
            && item.approval_status() == conflict_batch::ApprovalAnchorStatus::Anchored
            && !revisit_ids.contains(&item.conflict_id)
        {
            output::line(format!(
                "{} {} {}",
                output::paint("already-human-decided", Tone::Success),
                output::paint(&item.conflict_id, Tone::Id),
                output::key_value("decision", decision, Tone::Value)
            ));
            continue;
        }
        if let Some(decision) = item.decision {
            output::line(format!(
                "{} {} {}",
                output::paint("revisiting-human-decision", Tone::Warning),
                output::paint(&item.conflict_id, Tone::Id),
                output::key_value("current", decision, Tone::Value)
            ));
        }
        let conflict = current.get(&item.conflict_id).ok_or_else(|| {
            eyre!(
                "conflict {} disappeared before review; batch is stale",
                item.conflict_id
            )
        })?;
        output::line("");
        print_conflict(conflict);
        output::line(output::colon_value(
            "intrinsic_risk",
            item.risk.label(),
            Tone::Warning,
        ));
        output::line(output::colon_value(
            "recommended_risk",
            item.recommended_risk
                .map(conflict_batch::Risk::label)
                .unwrap_or("-"),
            Tone::Warning,
        ));
        output::line(output::colon_value(
            "review_risk",
            item.review_risk().label(),
            Tone::Warning,
        ));
        if let Some(recommendation) = item.recommended_decision {
            output::line(output::colon_value(
                "recommendation",
                recommendation,
                Tone::Value,
            ));
            output::line(output::colon_value(
                "recommended_keep",
                item.recommended_keep.as_deref().unwrap_or("-"),
                Tone::Id,
            ));
            output::line(output::colon_value(
                "recommendation_reason",
                item.recommendation_reason.as_deref().unwrap_or("-"),
                Tone::Muted,
            ));
        } else {
            output::line(output::colon_value("recommendation", "none", Tone::Muted));
        }
        loop {
            output::prompt(
                "choose recommend / keep-both / keep <id> / historical <fact-id> [time] / defer: ",
            )?;
            io::stdout().flush()?;
            let mut input = String::new();
            if io::stdin().read_line(&mut input)? == 0 {
                return Err(eyre!(
                    "interactive review input ended before every item was decided"
                ));
            }
            match conflict_batch::parse_human_choice(&item, &input) {
                Ok(Some(decision)) => {
                    decisions.push(decision);
                    break;
                }
                Ok(None) => {
                    let message = if revisiting {
                        "revisit cancelled; the prior human decision remains"
                    } else {
                        "deferred; this batch will remain unready"
                    };
                    output::line(output::paint(message, Tone::Warning));
                    break;
                }
                Err(err) => output::line(output::paint(err.to_string(), Tone::Warning)),
            }
        }
    }

    if decisions.is_empty() {
        output::line(format!(
            "{} {} {}",
            output::paint("no-op", Tone::Warning),
            output::paint(&batch_id, Tone::Id),
            output::key_value("decisions", 0, Tone::Number)
        ));
        return Ok(());
    }

    let subject_digest = conflict_batch::review_approval_subject_digest(
        &batch,
        &subject_items,
        &decisions,
        "batch-review",
        &reviewer,
    )?;
    let trust = transaction::with_consistent_read(workspace, || {
        approval_ledger::require_validated(workspace)
    })?;
    let challenge =
        approval::ApprovalChallenge::review(&trust.binding()?, batch_id.clone(), subject_digest)?;
    let pending = acquire_operation_approval(
        workspace,
        &signing,
        &trust,
        challenge,
        approval::ProofKind::ConflictReview,
    )?;
    let decided_at = pending.challenge.issued_at;
    let proof_id = pending.proof_id.clone();
    let ((count, batch_id), outcome) = transaction::run_mutation_with_message_prepared(
        workspace,
        conflict_batch_transaction_options(),
        || {
            let conflicts = refreshed_prepared_conflicts(workspace, false, "batch-review-save")?;
            reject_stale_batch(workspace, &batch_id, &conflicts)?;
            let locked_batch = conflict_batch::load_batch(workspace, &batch_id)?;
            let locked_items = conflict_batch::load_batch_items(workspace, &locked_batch)?;
            let locked_digest = conflict_batch::review_approval_subject_digest(
                &locked_batch,
                &locked_items,
                &decisions,
                "batch-review",
                &reviewer,
            )?;
            validate_operation_approval_locked(
                workspace,
                &pending,
                approval::ProofKind::ConflictReview,
                &batch_id,
                locked_digest,
            )?;
            Ok(locked_digest)
        },
        |locked_digest| {
            let written_proof = approval::write_proof(workspace.root(), &pending.proof)?;
            if written_proof != proof_id {
                return Err(eyre!("persisted approval proof id changed unexpectedly"));
            }
            let count = conflict_batch::save_human_decisions_anchored(
                workspace,
                &batch_id,
                &reviewer,
                &decisions,
                &proof_id,
                "batch-review",
                locked_digest,
                decided_at,
            )?;
            Ok((
                (count, batch_id.clone()),
                format!("rem: review conflict batch {batch_id}"),
            ))
        },
    )?;
    output::line(format!(
        "{} {} {}",
        output::paint("human-reviewed", Tone::Success),
        output::paint(&batch_id, Tone::Id),
        output::key_value("decisions", count, Tone::Number)
    ));
    print_commit(&outcome);
    Ok(())
}

fn resolve_batch_revisit_ids(
    items: &[conflict_batch::ConflictBatchItem],
    selectors: &[String],
) -> Result<BTreeSet<String>> {
    let mut resolved = BTreeSet::new();
    for selector in selectors {
        let matches = items
            .iter()
            .filter(|item| item.conflict_id.starts_with(selector))
            .map(|item| item.conflict_id.clone())
            .collect::<Vec<_>>();
        match matches.as_slice() {
            [] => {
                return Err(eyre!(
                    "revisit selector {selector:?} does not match a conflict in this batch"
                ));
            }
            [conflict_id] => {
                if !resolved.insert(conflict_id.clone()) {
                    return Err(eyre!(
                        "revisit selector {selector:?} selects {conflict_id} more than once"
                    ));
                }
            }
            _ => {
                return Err(eyre!(
                    "revisit selector {selector:?} is ambiguous across {} batch conflicts",
                    matches.len()
                ));
            }
        }
    }
    Ok(resolved)
}

fn run_conflict_batch_apply(
    workspace: &Workspace,
    args: cli::ConflictBatchApplyArgs,
) -> Result<()> {
    let existing = conflict_batch::load_batch(workspace, &args.batch_id)?;
    if existing.state == conflict_batch::BatchState::Applied {
        let batch_id = args.batch_id.clone();
        let approved_digest = args.approve.clone();
        let applied_id = transaction::with_consistent_read(workspace, || {
            approval_ledger::load_validated(workspace)?;
            let existing = conflict_batch::load_batch(workspace, &batch_id)?;
            if existing.state != conflict_batch::BatchState::Applied {
                return Err(eyre!(
                    "conflict batch {batch_id} changed while acquiring the transaction lock; retry"
                ));
            }
            if existing.approved_digest.as_deref() != Some(approved_digest.as_str()) {
                return Err(eyre!(
                    "conflict batch {} was already applied with a different digest",
                    existing.id
                ));
            }
            let current = refreshed_conflicts(workspace, true, "batch-applied-retry")?;
            conflict_batch::validate_applied_outcome(workspace, &existing.id, &current)?;
            Ok(existing.id)
        })?;
        output::line(format!(
            "{} {} {}",
            output::paint("no-op", Tone::Warning),
            output::paint(applied_id, Tone::Id),
            output::key_value("review_digest", args.approve, Tone::Id)
        ));
        return Ok(());
    }

    let current = refreshed_conflicts(workspace, false, "batch-apply-preview")?;
    let preview = conflict_batch::plan_batch(workspace, &args.batch_id, &current)?;
    if preview.digest != args.approve {
        return Err(eyre!(
            "review digest mismatch for batch {}: expected {}, got {}; rerun `rem conflict batch plan {}`",
            preview.batch.id,
            preview.digest,
            args.approve,
            preview.batch.id
        ));
    }

    let batch_id = args.batch_id;
    let approved_digest = args.approve;
    let approver = args.approver;
    let trust = transaction::with_consistent_read(workspace, || {
        approval_ledger::require_validated(workspace)
    })?;
    let approval_subject_digest =
        conflict_batch::apply_approval_subject_digest(&preview, &approver)?;
    let challenge = approval::ApprovalChallenge::apply(
        &trust.binding()?,
        batch_id.clone(),
        approval_subject_digest,
    )?;
    let pending = acquire_operation_approval(
        workspace,
        &args.signing,
        &trust,
        challenge,
        approval::ProofKind::ConflictApply,
    )?;
    let proof_id = pending.proof_id.clone();
    let approved_at = pending.challenge.issued_at;
    let (((batch_id, digest), resolutions, kept_both), outcome) =
        transaction::run_mutation_with_message_prepared_checked(
            workspace,
            conflict_batch_transaction_options(),
            || {
                let current = refreshed_prepared_conflicts(workspace, false, "batch-apply-locked")?;
                let plan = conflict_batch::plan_batch(workspace, &batch_id, &current)?;
                if plan.digest != approved_digest {
                    return Err(eyre!(
                        "review digest changed while acquiring the transaction lock; batch {} must be reviewed again",
                        plan.batch.id
                    ));
                }
                let locked_subject_digest =
                    conflict_batch::apply_approval_subject_digest(&plan, &approver)?;
                validate_operation_approval_locked(
                    workspace,
                    &pending,
                    approval::ProofKind::ConflictApply,
                    &batch_id,
                    locked_subject_digest,
                )?;

                for planned in &plan.items {
                    if planned.item.decision != Some(conflict_batch::ConflictDecision::KeepBoth) {
                        conflict::validate_resolution_request(
                            workspace,
                            &planned.conflict,
                            planned.item.keep.as_deref().unwrap_or(""),
                            planned
                                .item
                                .effective_at
                                .as_deref()
                                .map(|value| value.parse::<i64>())
                                .transpose()?,
                        )?;
                    }
                }

                Ok(plan)
            },
            |plan| {
                let mut resolutions = Vec::new();
                let mut kept_both = Vec::new();
                for planned in &plan.items {
                    transaction::crash_at_failpoint("before-conflict-archive");
                    conflict_batch::archive_current_decision(workspace, &planned.item.conflict_id)?;
                    transaction::crash_at_failpoint("after-conflict-archive");
                    match planned.item.decision.unwrap() {
                        conflict_batch::ConflictDecision::KeepBoth => {
                            conflict::accept(
                                workspace,
                                &planned.conflict,
                                planned.item.human_reason.clone(),
                            )?;
                            kept_both.push(planned.item.conflict_id.clone());
                        }
                        conflict_batch::ConflictDecision::KeepMemory
                        | conflict_batch::ConflictDecision::KeepFact
                        | conflict_batch::ConflictDecision::MarkHistorical => {
                            let expiration = planned
                                .item
                                .effective_at
                                .as_deref()
                                .map(|value| value.parse::<i64>())
                                .transpose()?;
                            resolutions.push(conflict::apply_resolution(
                                workspace,
                                &planned.conflict,
                                planned.item.keep.as_deref().unwrap_or(""),
                                expiration,
                            )?);
                        }
                    }
                }
                transaction::crash_at_failpoint("before-ledger-write");
                let written_proof = approval::write_proof(workspace.root(), &pending.proof)?;
                if written_proof != proof_id {
                    return Err(eyre!("persisted approval proof id changed unexpectedly"));
                }
                conflict_batch::mark_batch_applied_anchored(
                    workspace,
                    &plan,
                    &approver,
                    &proof_id,
                    approval_subject_digest,
                    approved_at,
                )?;
                transaction::crash_at_failpoint("after-ledger-write");
                let message = format!("rem: apply conflict batch {}", plan.batch.id);
                Ok((
                    ((plan.batch.id, plan.digest), resolutions, kept_both),
                    message,
                ))
            },
            |_| {
                let conn = conflict::open_index(&workspace.index_path())?;
                let current = conflict::query_all(&conn, None, None)?;
                conflict_batch::validate_applied_outcome(workspace, &batch_id, &current)
            },
        )?;

    output::line(format!(
        "{} {} {} {} {}",
        output::paint("applied", Tone::Success),
        output::paint(&batch_id, Tone::Id),
        output::key_value("review_digest", digest, Tone::Id),
        output::key_value("resolved", resolutions.len(), Tone::Number),
        output::key_value("keep_both", kept_both.len(), Tone::Number)
    ));
    print_commit(&outcome);
    Ok(())
}

fn print_batch_status(status: &conflict_batch::BatchStatus) {
    output::line(output::colon_value("batch_id", &status.batch.id, Tone::Id));
    output::line(output::colon_value(
        "state",
        status.batch.state.label(),
        Tone::Kind,
    ));
    output::line(output::colon_value("ready", status.ready, Tone::Value));
    output::line(output::colon_value(
        "review_digest",
        status.digest.as_deref().unwrap_or("-"),
        Tone::Id,
    ));
    output::line(output::colon_value(
        "approval_status",
        status.approval_status.label(),
        Tone::Kind,
    ));
    output::line(output::colon_value(
        "approval_id",
        status.approval_id.as_deref().unwrap_or("-"),
        Tone::Id,
    ));
    output::line(output::colon_value(
        "approval_action",
        status.approval_action.as_deref().unwrap_or("-"),
        Tone::Kind,
    ));
    output::line(output::colon_value(
        "approval_subject_digest",
        status.approval_subject_digest.as_deref().unwrap_or("-"),
        Tone::Id,
    ));
    for item in &status.items {
        output::line(output::row([
            (item.conflict_id.clone(), Tone::Id),
            (item.state.label().to_string(), Tone::Kind),
            (item.risk.label().to_string(), Tone::Warning),
            (
                item.decision
                    .map(|decision| decision.to_string())
                    .unwrap_or_else(|| "-".to_string()),
                Tone::Value,
            ),
            (item.evidence_hash.clone(), Tone::Id),
            (item.approval_status.label().to_string(), Tone::Kind),
            (
                item.approval_id.clone().unwrap_or_else(|| "-".to_string()),
                Tone::Id,
            ),
            (
                item.approval_action
                    .clone()
                    .unwrap_or_else(|| "-".to_string()),
                Tone::Kind,
            ),
            (
                item.approval_subject_digest
                    .clone()
                    .unwrap_or_else(|| "-".to_string()),
                Tone::Id,
            ),
        ]));
    }
}

fn reject_stale_batch(
    workspace: &Workspace,
    batch_id: &str,
    conflicts: &[conflict::Conflict],
) -> Result<()> {
    let status = conflict_batch::inspect_batch(workspace, batch_id, conflicts)?;
    if let Some(item) = status
        .items
        .iter()
        .find(|item| item.state == conflict_batch::ItemState::Stale)
    {
        return Err(eyre!(
            "conflict {} changed or disappeared; batch {} is stale",
            item.conflict_id,
            batch_id
        ));
    }
    Ok(())
}

fn conflict_batch_transaction_options() -> TransactionOptions {
    TransactionOptions {
        external_policy: ExternalChangePolicy::Abort,
        non_interactive: true,
    }
}

fn print_commit(outcome: &transaction::TransactionOutcome) {
    if let Some(commit_id) = &outcome.commit_id {
        output::line(output::colon_value("commit", commit_id, Tone::Id));
    }
}

fn print_conflict(conflict: &conflict::Conflict) {
    output::line(output::colon_value("id", &conflict.id, Tone::Id));
    output::line(output::colon_value("kind", conflict.kind, Tone::Kind));
    output::line(output::colon_value("status", conflict.status, Tone::Info));
    output::line(output::colon_value(
        "evidence_hash",
        &conflict.evidence_hash,
        Tone::Id,
    ));
    output::line(output::colon_value("scope", conflict.scope, Tone::Scope));
    output::line(output::colon_value(
        "subject_id",
        conflict.subject_id.as_deref().unwrap_or("-"),
        Tone::Id,
    ));
    output::line(output::colon_value(
        "subject",
        conflict.subject.as_deref().unwrap_or("-"),
        Tone::Title,
    ));
    output::line(output::colon_value(
        "relation",
        conflict.relation.as_deref().unwrap_or("-"),
        Tone::Kind,
    ));
    output::line(output::colon_value(
        "members",
        conflict.members.len(),
        Tone::Number,
    ));
    if let Some(acceptance) = &conflict.acceptance {
        output::line(output::colon_value("decision", "keep-both", Tone::Success));
        output::line(output::colon_value(
            "accepted_evidence_hash",
            &acceptance.evidence_hash,
            Tone::Id,
        ));
        output::line(output::colon_value(
            "accepted_at",
            &acceptance.accepted_at,
            Tone::Muted,
        ));
        output::line(output::colon_value(
            "reason",
            acceptance.reason.as_deref().unwrap_or("-"),
            Tone::Muted,
        ));
    }
    for (index, member) in conflict.members.iter().enumerate() {
        output::line("");
        output::line(output::colon_value("member", index + 1, Tone::Number));
        output::line(output::colon_value(
            "memory_id",
            &member.memory_id,
            Tone::Id,
        ));
        output::line(output::colon_value(
            "memory_path",
            &member.memory_path,
            Tone::Path,
        ));
        output::line(output::colon_value(
            "memory_title",
            &member.memory_title,
            Tone::Title,
        ));
        output::line(output::colon_value(
            "memory_type",
            member.memory_type,
            Tone::Kind,
        ));
        output::line(output::colon_value(
            "memory_kind",
            member.memory_kind,
            Tone::Kind,
        ));
        output::line(output::colon_value(
            "memory_tags",
            if member.tags.is_empty() {
                "-".to_string()
            } else {
                member.tags.join(",")
            },
            Tone::Muted,
        ));
        output::line(output::colon_value(
            "memory_body_hash",
            &member.body_hash,
            Tone::Id,
        ));
        output::line(output::colon_value(
            "memory_source",
            member.source.as_deref().unwrap_or("-"),
            Tone::Muted,
        ));
        output::line(output::colon_value(
            "memory_source_id",
            member.source_id.as_deref().unwrap_or("-"),
            Tone::Muted,
        ));
        output::line(output::colon_value("excerpt", &member.excerpt, Tone::Muted));
        if let Some(fact) = &member.fact {
            output::line(output::colon_value("fact_id", &fact.id, Tone::Id));
            output::line(output::colon_value(
                "object_id",
                fact.object_id.as_deref().unwrap_or("-"),
                Tone::Id,
            ));
            output::line(output::colon_value(
                "object",
                &fact.object_value,
                Tone::Value,
            ));
            output::line(output::colon_value(
                "valid_from",
                fact.valid_from.as_deref().unwrap_or("-"),
                Tone::Muted,
            ));
            output::line(output::colon_value(
                "valid_to",
                fact.valid_to.as_deref().unwrap_or("-"),
                Tone::Muted,
            ));
            output::line(output::colon_value(
                "learned_at",
                &fact.learned_at,
                Tone::Muted,
            ));
            output::line(output::colon_value(
                "expired_at",
                fact.expired_at.as_deref().unwrap_or("-"),
                Tone::Muted,
            ));
            output::line(output::colon_value(
                "confidence",
                fact.confidence
                    .map(|confidence| confidence.to_string())
                    .unwrap_or_else(|| "-".to_string()),
                Tone::Number,
            ));
            output::line(output::colon_value("line", fact.line_number, Tone::Number));
        }
    }
}

fn run_conflict_accept(workspace: &Workspace, args: cli::ConflictAcceptArgs) -> Result<()> {
    require_human_terminal("conflict accept")?;
    reject_legacy_conflict_mutation_flags(args.tx)?;
    let requested_id = args.id;
    let reason = args.reason;
    let signing = args.signing;
    let current = refreshed_conflict(workspace, &requested_id, "conflict-accept-preview")?;
    let (batch, items, _) = single_conflict_batch_snapshot(workspace, &current)?;
    let item = batch_item_for_conflict(&batch, &items, &current.id)?;
    let decision = conflict_batch::HumanDecisionInput {
        conflict_id: current.id.clone(),
        expected_recommendation_revision: item.recommendation_revision,
        expected_human_revision: item.human_revision,
        decision: conflict_batch::ConflictDecision::KeepBoth,
        keep: None,
        effective_at: None,
        reason: reason.clone(),
    };
    let actor = "human";
    let subject_digest = conflict_batch::review_approval_subject_digest(
        &batch,
        &items,
        std::slice::from_ref(&decision),
        "accept",
        actor,
    )?;
    let trust = transaction::with_consistent_read(workspace, || {
        approval_ledger::require_validated(workspace)
    })?;
    let challenge =
        approval::ApprovalChallenge::accept(&trust.binding()?, batch.id.clone(), subject_digest)?;
    let pending = acquire_operation_approval(
        workspace,
        &signing,
        &trust,
        challenge,
        approval::ProofKind::ConflictAccept,
    )?;
    let proof_id = pending.proof_id.clone();
    let decided_at = pending.challenge.issued_at;
    let ((conflict_id, batch_id), outcome) = transaction::run_mutation_with_message_prepared(
        workspace,
        conflict_batch_transaction_options(),
        || {
            let current = refreshed_prepared_conflict(workspace, &requested_id)?;
            let (batch, items, existing) = single_conflict_batch_snapshot(workspace, &current)?;
            let item = batch_item_for_conflict(&batch, &items, &current.id)?;
            let decision = conflict_batch::HumanDecisionInput {
                conflict_id: current.id.clone(),
                expected_recommendation_revision: item.recommendation_revision,
                expected_human_revision: item.human_revision,
                decision: conflict_batch::ConflictDecision::KeepBoth,
                keep: None,
                effective_at: None,
                reason: reason.clone(),
            };
            let locked_digest = conflict_batch::review_approval_subject_digest(
                &batch,
                &items,
                std::slice::from_ref(&decision),
                "accept",
                actor,
            )?;
            validate_operation_approval_locked(
                workspace,
                &pending,
                approval::ProofKind::ConflictAccept,
                &batch.id,
                locked_digest,
            )?;
            Ok((current, batch, decision, existing, locked_digest))
        },
        |(current, preview_batch, decision, existing, locked_digest)| {
            let batch = if existing {
                preview_batch
            } else {
                let (created, _) =
                    conflict_batch::create_batch(workspace, std::slice::from_ref(&current))?;
                if created.id != preview_batch.id {
                    return Err(eyre!("conflict batch id changed during approved creation"));
                }
                created
            };
            let written_proof = approval::write_proof(workspace.root(), &pending.proof)?;
            if written_proof != proof_id {
                return Err(eyre!("persisted approval proof id changed unexpectedly"));
            }
            conflict_batch::save_human_decisions_anchored(
                workspace,
                &batch.id,
                actor,
                std::slice::from_ref(&decision),
                &proof_id,
                "accept",
                locked_digest,
                decided_at,
            )?;
            let message = format!("rem: stage keep-both conflict {}", current.id);
            Ok(((current.id, batch.id), message))
        },
    )?;

    output::line(format!(
        "{} {} {}",
        output::paint("staged", Tone::Success),
        output::paint(conflict_id, Tone::Id),
        output::key_value("batch", batch_id, Tone::Id)
    ));
    output::line("not applied; review the digest and run `rem conflict batch apply`");
    print_commit(&outcome);
    Ok(())
}

fn run_conflict_resolve(workspace: &Workspace, args: cli::ConflictResolveArgs) -> Result<()> {
    require_human_terminal("conflict resolve")?;
    reject_legacy_conflict_mutation_flags(args.tx)?;
    let requested_expiration = args
        .at
        .as_deref()
        .map(semantic::parse_time_to_unix_seconds)
        .transpose()?;
    let conflict_id = args.id;
    let keep = args.keep;
    let signing = args.signing;
    let current = refreshed_conflict(workspace, &conflict_id, "conflict-resolve-preview")?;
    let (decision_kind, effective_at) = resolution_choice(&current, requested_expiration)?;
    let (batch, items, _) = single_conflict_batch_snapshot(workspace, &current)?;
    let item = batch_item_for_conflict(&batch, &items, &current.id)?;
    let decision = conflict_batch::HumanDecisionInput {
        conflict_id: current.id.clone(),
        expected_recommendation_revision: item.recommendation_revision,
        expected_human_revision: item.human_revision,
        decision: decision_kind,
        keep: Some(keep.clone()),
        effective_at,
        reason: None,
    };
    let actor = "human";
    let subject_digest = conflict_batch::review_approval_subject_digest(
        &batch,
        &items,
        std::slice::from_ref(&decision),
        "resolve",
        actor,
    )?;
    let trust = transaction::with_consistent_read(workspace, || {
        approval_ledger::require_validated(workspace)
    })?;
    let challenge =
        approval::ApprovalChallenge::resolve(&trust.binding()?, batch.id.clone(), subject_digest)?;
    let pending = acquire_operation_approval(
        workspace,
        &signing,
        &trust,
        challenge,
        approval::ProofKind::ConflictResolve,
    )?;
    let proof_id = pending.proof_id.clone();
    let decided_at = pending.challenge.issued_at;
    let ((conflict_id, batch_id, decision), outcome) =
        transaction::run_mutation_with_message_prepared(
            workspace,
            conflict_batch_transaction_options(),
            || {
                let current = refreshed_prepared_conflict(workspace, &conflict_id)?;
                let locked_choice = resolution_choice(&current, effective_at)?;
                if locked_choice != (decision_kind, effective_at) {
                    return Err(eyre!(
                        "conflict resolution kind changed while waiting for approval; retry"
                    ));
                }
                let (batch, items, existing) = single_conflict_batch_snapshot(workspace, &current)?;
                let item = batch_item_for_conflict(&batch, &items, &current.id)?;
                let decision = conflict_batch::HumanDecisionInput {
                    conflict_id: current.id.clone(),
                    expected_recommendation_revision: item.recommendation_revision,
                    expected_human_revision: item.human_revision,
                    decision: decision_kind,
                    keep: Some(keep.clone()),
                    effective_at,
                    reason: None,
                };
                let locked_digest = conflict_batch::review_approval_subject_digest(
                    &batch,
                    &items,
                    std::slice::from_ref(&decision),
                    "resolve",
                    actor,
                )?;
                validate_operation_approval_locked(
                    workspace,
                    &pending,
                    approval::ProofKind::ConflictResolve,
                    &batch.id,
                    locked_digest,
                )?;
                Ok((current, batch, decision, existing, locked_digest))
            },
            |(current, preview_batch, decision_input, existing, locked_digest)| {
                let batch = if existing {
                    preview_batch
                } else {
                    let (created, _) =
                        conflict_batch::create_batch(workspace, std::slice::from_ref(&current))?;
                    if created.id != preview_batch.id {
                        return Err(eyre!("conflict batch id changed during approved creation"));
                    }
                    created
                };
                let written_proof = approval::write_proof(workspace.root(), &pending.proof)?;
                if written_proof != proof_id {
                    return Err(eyre!("persisted approval proof id changed unexpectedly"));
                }
                conflict_batch::save_human_decisions_anchored(
                    workspace,
                    &batch.id,
                    actor,
                    std::slice::from_ref(&decision_input),
                    &proof_id,
                    "resolve",
                    locked_digest,
                    decided_at,
                )?;
                let message = format!(
                    "rem: stage conflict {} decision {}",
                    current.id, decision_input.decision
                );
                Ok(((current.id, batch.id, decision_input.decision), message))
            },
        )?;

    output::line(format!(
        "{} {} {} {}",
        output::paint("staged", Tone::Success),
        output::paint(conflict_id, Tone::Id),
        output::key_value("decision", decision, Tone::Value),
        output::key_value("batch", batch_id, Tone::Id)
    ));
    output::line("not applied; review the digest and run `rem conflict batch apply`");
    print_commit(&outcome);
    Ok(())
}

fn refreshed_conflict(
    workspace: &Workspace,
    id_or_prefix: &str,
    label: &str,
) -> Result<conflict::Conflict> {
    select_conflict(refreshed_conflicts(workspace, false, label)?, id_or_prefix)
}

fn select_conflict(
    conflicts: Vec<conflict::Conflict>,
    id_or_prefix: &str,
) -> Result<conflict::Conflict> {
    let mut matches = conflicts
        .into_iter()
        .filter(|conflict| conflict.id == id_or_prefix || conflict.id.starts_with(id_or_prefix))
        .collect::<Vec<_>>();
    matches.sort_by(|left, right| left.id.cmp(&right.id));
    match matches.len() {
        0 => Err(eyre!("no open semantic conflict matches {id_or_prefix:?}")),
        1 => Ok(matches.remove(0)),
        count => Err(eyre!(
            "semantic conflict prefix {id_or_prefix:?} is ambiguous ({count} matches)"
        )),
    }
}

fn single_conflict_batch_snapshot(
    workspace: &Workspace,
    current: &conflict::Conflict,
) -> Result<(
    conflict_batch::ConflictBatch,
    Vec<conflict_batch::ConflictBatchItem>,
    bool,
)> {
    let conflicts = std::slice::from_ref(current);
    if let Some((batch, items)) =
        conflict_batch::load_existing_batch_for_conflicts(workspace, conflicts)?
    {
        Ok((batch, items, true))
    } else {
        let (batch, items) = conflict_batch::preview_batch(workspace, conflicts)?;
        Ok((batch, items, false))
    }
}

fn batch_item_for_conflict<'a>(
    batch: &conflict_batch::ConflictBatch,
    items: &'a [conflict_batch::ConflictBatchItem],
    conflict_id: &str,
) -> Result<&'a conflict_batch::ConflictBatchItem> {
    items
        .iter()
        .find(|item| item.conflict_id == conflict_id)
        .ok_or_else(|| eyre!("conflict {conflict_id} is missing from batch {}", batch.id))
}

fn resolution_choice(
    current: &conflict::Conflict,
    requested_expiration: Option<i64>,
) -> Result<(conflict_batch::ConflictDecision, Option<i64>)> {
    match current.kind {
        conflict::ConflictKind::ExactActiveDuplicate => {
            if requested_expiration.is_some() {
                return Err(eyre!("--at only applies to exclusive-current conflicts"));
            }
            Ok((conflict_batch::ConflictDecision::KeepMemory, None))
        }
        conflict::ConflictKind::ExclusiveCurrent => Ok((
            conflict_batch::ConflictDecision::KeepFact,
            Some(requested_expiration.unwrap_or_else(semantic::now_unix_seconds)),
        )),
    }
}

fn reject_legacy_conflict_mutation_flags(args: cli::MutationArgs) -> Result<()> {
    if args.accept_external
        || args.restore_external
        || args.non_interactive
        || args.approve_critical.is_some()
        || args.approve_restore_external.is_some()
    {
        return Err(eyre!(
            "conflict decision staging does not accept mutation-policy or non-interactive flags"
        ));
    }
    Ok(())
}

fn require_human_terminal(action: &str) -> Result<()> {
    if !io::stdin().is_terminal() || !output::stdout_is_terminal() {
        return Err(eyre!(
            "{action} requires an interactive terminal; automated or piped callers cannot create human decisions"
        ));
    }
    Ok(())
}

fn refreshed_prepared_conflict(
    workspace: &Workspace,
    id_or_prefix: &str,
) -> Result<conflict::Conflict> {
    let conflicts = refreshed_conflicts_from(
        workspace,
        workspace,
        false,
        "prepared-conflict-refresh",
        true,
    )?;
    let mut matches = conflicts
        .into_iter()
        .filter(|conflict| conflict.id == id_or_prefix || conflict.id.starts_with(id_or_prefix))
        .collect::<Vec<_>>();
    matches.sort_by(|left, right| left.id.cmp(&right.id));
    match matches.len() {
        0 => Err(eyre!("no open semantic conflict matches {id_or_prefix:?}")),
        1 => Ok(matches.remove(0)),
        count => Err(eyre!(
            "semantic conflict prefix {id_or_prefix:?} is ambiguous ({count} matches)"
        )),
    }
}

fn refreshed_conflicts(
    workspace: &Workspace,
    include_accepted: bool,
    label: &str,
) -> Result<Vec<conflict::Conflict>> {
    refreshed_conflicts_from(workspace, workspace, include_accepted, label, false)
}

fn refreshed_prepared_conflicts(
    workspace: &Workspace,
    include_accepted: bool,
    label: &str,
) -> Result<Vec<conflict::Conflict>> {
    refreshed_conflicts_from(workspace, workspace, include_accepted, label, true)
}

fn refreshed_conflicts_from(
    source: &Workspace,
    temporary_owner: &Workspace,
    include_accepted: bool,
    label: &str,
    prepared: bool,
) -> Result<Vec<conflict::Conflict>> {
    let temp_path = index::temp_index_path(temporary_owner, label);
    let result = (|| {
        let report = if prepared {
            index::rebuild_conflicts_to_path(source, &temp_path)?
        } else {
            index::rebuild_to_path(source, &temp_path)?
        };
        if report.diagnostics > 0 {
            let details = index::diagnostic_messages(&temp_path)?.join("\n");
            return Err(eyre!(
                "reindex produced {} diagnostics; fix the vault before processing conflict batches:\n{}",
                report.diagnostics,
                details
            ));
        }
        let conn = conflict::open_index(&temp_path)?;
        if include_accepted {
            conflict::query_all(&conn, None, None)
        } else {
            conflict::query(&conn, None, None)
        }
    })();
    match fs::remove_file(&temp_path) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) if result.is_ok() => {
            return Err(eyre!(
                "failed to remove temporary conflict index {}: {err}",
                temp_path.display()
            ));
        }
        Err(_) => {}
    }
    result
}

fn run_append(store: &ConfigStore, args: cli::AppendArgs) -> Result<()> {
    let workspace = active_workspace(store)?;
    validate_mutation_workspace(&workspace)?;
    let body = args.body();
    let existing = memory::find_memory(&workspace, &args.id, false)?;
    memory::ensure_active_memory(&existing, "appended")?;
    let critical_approval = args.tx.approve_critical.clone();
    let options = transaction_options(args.tx, "append", &existing.metadata.id, true)?;
    let id = existing.metadata.id;
    let (memory, _) = transaction::run_mutation_with_message_prepared(
        &workspace,
        options,
        || {
            let memory = memory::find_prepared_memory(&workspace, &id, false)?;
            memory::ensure_active_memory(&memory, "appended")?;
            authorize_prepared_memory_mutation(
                &workspace,
                &memory,
                "append",
                &id,
                critical_approval.as_deref(),
                false,
                None,
            )?;
            Ok(memory)
        },
        |memory| {
            let memory = memory::update_prepared_memory(&workspace, memory, body, true)?;
            Ok((
                memory.clone(),
                format!("rem: append memory {}", memory.metadata.id),
            ))
        },
    )?;
    output::line(output::action(
        "appended",
        output::paint(&memory.metadata.id, Tone::Id),
        Tone::Success,
    ));
    Ok(())
}

fn run_supersede(store: &ConfigStore, args: cli::SupersedeArgs) -> Result<()> {
    let workspace = active_workspace(store)?;
    validate_mutation_workspace(&workspace)?;
    let source = memory::find_memory(&workspace, &args.id, true)?;
    memory::ensure_active_memory(&source, "superseded")?;

    let body = args.body();
    let has_metadata_overrides = args.has_metadata_overrides();
    let critical_approval = args.tx.approve_critical.clone();
    let options = transaction_options(args.tx.clone(), "supersede", &source.metadata.id, true)?;
    let source_id = source.metadata.id;
    let ((_, replacement), _) = transaction::run_mutation_with_message_prepared(
        &workspace,
        options,
        || {
            let memory = memory::find_prepared_memory(&workspace, &source_id, true)?;
            memory::ensure_active_memory(&memory, "superseded")?;
            authorize_prepared_memory_mutation(
                &workspace,
                &memory,
                "supersede",
                &source_id,
                critical_approval.as_deref(),
                false,
                None,
            )?;
            Ok(memory)
        },
        |source| {
            memory::ensure_active_memory(&source, "superseded")?;
            if memory::bodies_match(&source.body, &body) && !has_metadata_overrides {
                return Ok(((source, None), format!("rem: supersede memory {source_id}")));
            }
            let memory_type = args.resolved_type(source.metadata.memory_type);
            let scope = args.scope.unwrap_or(source.metadata.scope);
            let kind = args.kind.unwrap_or(source.metadata.kind);
            let tags = if args.tags.is_empty() {
                source.metadata.tags.clone()
            } else {
                args.tags
            };
            let new_source = args.source.unwrap_or_else(|| "supersede".to_string());
            if let Some(requested_source_id) = &args.source_id {
                let matches = memory::find_prepared_memories_by_source_identity(
                    &workspace,
                    &new_source,
                    requested_source_id,
                )?;
                if let Some(existing) = matches.first() {
                    return Err(eyre!(
                        "source identity {:?}/{} already belongs to memory {}; use an explicit update or a new source_id",
                        new_source,
                        requested_source_id,
                        existing.metadata.id
                    ));
                }
            }
            let input = CreateMemoryInput::new(memory_type, scope, kind, body)
                .tags(tags)
                .source(Some(new_source))
                .source_id(args.source_id)
                .agent(args.agent.or(source.metadata.agent.clone()))
                .session(args.session.or(source.metadata.session.clone()));
            policy::write_default_policies(&workspace)?;
            let (superseded, replacement) =
                memory::supersede_prepared_memory(&workspace, source, input)?;
            Ok((
                (superseded, Some(replacement.clone())),
                format!(
                    "rem: supersede memory {} with {}",
                    source_id, replacement.metadata.id
                ),
            ))
        },
    )?;
    if let Some(replacement) = replacement {
        output::line(format!(
            "{} {} {} {}",
            output::paint("superseded", Tone::Success),
            output::paint(&source_id, Tone::Id),
            output::paint("with", Tone::Muted),
            output::paint(&replacement.metadata.id, Tone::Id)
        ));
    } else {
        output::line(format!(
            "{} {} {}",
            output::paint("no-op", Tone::Warning),
            output::paint(&source_id, Tone::Id),
            output::key_value("reason", "unchanged-body", Tone::Muted)
        ));
    }
    Ok(())
}

fn run_commit(store: &ConfigStore, args: cli::CommitArgs) -> Result<()> {
    let workspace = active_workspace(store)?;

    if args.dry_run {
        let report = transaction::dry_run(&workspace)?;
        output::line(format!(
            "{} {}",
            output::paint("dry-run", Tone::Info),
            output::key_value("changes", report.changed_paths.len(), Tone::Number)
        ));
        for path in &report.changed_paths {
            output::line(output::row([
                ("would commit".to_string(), Tone::Info),
                (path.to_string(), Tone::Path),
            ]));
        }
        output::line(format!(
            "{} {} {} {}",
            output::paint("dry-run", Tone::Info),
            output::paint("reindex", Tone::Muted),
            output::key_value("indexed", report.indexed, Tone::Number),
            output::key_value("diagnostics", report.diagnostics, Tone::Number)
        ));
        if report.diagnostics > 0 {
            return Err(eyre!(
                "reindex produced {} diagnostics; commit would fail",
                report.diagnostics
            ));
        }
        return Ok(());
    }

    let restore_approval = format!("commit:{}", workspace.root().display());
    match (
        args.restore_external,
        args.approve_restore_external.as_deref(),
    ) {
        (true, Some(approval)) if approval == restore_approval => {}
        (true, _) => {
            return Err(eyre!(
                "--restore-external requires --approve-restore-external {restore_approval}"
            ));
        }
        (false, Some(_)) => {
            return Err(eyre!(
                "--approve-restore-external requires --restore-external"
            ));
        }
        (false, None) => {}
    }
    let message = args
        .message
        .unwrap_or_else(|| "rem: commit vault changes".to_string());
    let critical_approvals = args.approve_critical;
    let (_, outcome) = transaction::run_mutation_with_message_authorized(
        &workspace,
        transaction_options_from_parts(
            args.accept_external,
            args.restore_external,
            args.review,
            args.non_interactive,
        )?,
        || validate_prepared_external_critical_approvals(&workspace, &critical_approvals),
        || Ok(((), message)),
    )?;

    if let Some(commit_id) = outcome.commit_id {
        output::line(output::action(
            "committed",
            format!(
                "{} {} {}",
                output::paint(commit_id, Tone::Id),
                output::key_value("changes", outcome.changed_paths.len(), Tone::Number),
                output::key_value("indexed", outcome.indexed, Tone::Number)
            ),
            Tone::Success,
        ));
    } else {
        output::line(format!(
            "{} {} {}",
            output::paint("nothing", Tone::Warning),
            output::paint("to commit", Tone::Muted),
            output::key_value("indexed", outcome.indexed, Tone::Number)
        ));
    }

    Ok(())
}

fn run_approval_command(store: &ConfigStore, command: ApprovalCommand) -> Result<()> {
    let workspace = active_workspace(store)?;
    match command {
        ApprovalCommand::Enroll(args) => run_approval_enroll(&workspace, args),
        ApprovalCommand::Rotate(args) => run_approval_rotate(&workspace, args),
        ApprovalCommand::Status => run_approval_status(&workspace),
    }
}

fn run_approval_enroll(workspace: &Workspace, args: cli::ApprovalEnrollArgs) -> Result<()> {
    validate_mutation_workspace(workspace)?;
    let public_key_path = absolute_cli_path(&args.public_key)?;
    let public_key = approval::read_pinned_public_key(&public_key_path)?;
    let fingerprint = approval::public_key_fingerprint(&public_key)?;
    require_confirmed_fingerprint(&fingerprint, &args.confirm_fingerprint)?;

    let legacy_applied = transaction::with_consistent_read(workspace, || {
        if approval_ledger::load_validated(workspace)?.is_some() {
            return Err(eyre!("human-approval trust is already enrolled"));
        }
        conflict_batch::applied_v2_batch_ids(workspace)
    })?;
    let core =
        approval::AnchorCore::genesis(approval::generate_vault_id()?, &public_key, legacy_applied)?;
    let challenge = approval::ApprovalChallenge::enrollment(&core)?;
    print_approval_request(&challenge, &fingerprint);
    let signing_key = required_approval_key(&args.signing)?;
    let signer = approval_signer(&args.signing.provider, &signing_key)?;
    let (signature, _) = signer.sign_and_verify(workspace.root(), &challenge, &public_key)?;
    let anchor_id = core.anchor_id()?;
    let proof = approval::ProofRecord::new(
        approval::ProofKind::EnrollmentPossession,
        &challenge,
        anchor_id.clone(),
        &public_key,
        &signature,
    )?;
    let proof_id = proof.id()?;
    let anchor = approval::AnchorRecord::enrollment(core.clone(), proof_id)?;
    let vault = approval::VaultRecord::new(&core)?;

    let expected_anchor = anchor_id.clone();
    let expected_public_key = public_key.clone();
    let ((anchor_id, epoch), outcome) = transaction::run_mutation_with_message_prepared(
        workspace,
        approval_transaction_options(),
        || {
            if approval_ledger::load_validated(workspace)?.is_some() {
                return Err(eyre!(
                    "human-approval trust changed while waiting for enrollment approval; retry"
                ));
            }
            let current_v2 = conflict_batch::applied_v2_batch_ids(workspace)?;
            if current_v2 != core.legacy_applied_batch_ids {
                return Err(eyre!(
                    "the applied legacy-v2 batch set changed while waiting for enrollment approval; retry"
                ));
            }
            validate_ceremony_proof(
                &proof,
                approval::ProofKind::EnrollmentPossession,
                &core,
                &expected_anchor,
                &expected_public_key,
            )?;
            Ok(())
        },
        |_| {
            let trust = approval::write_enrollment(
                workspace.root(),
                &vault,
                &anchor,
                std::slice::from_ref(&proof),
            )?;
            Ok((
                (trust.tip().anchor_id.clone(), trust.tip().core.epoch),
                format!("rem: enroll human approval anchor {expected_anchor}"),
            ))
        },
    )?;

    output::line(format!(
        "{} {} {} {}",
        output::paint("approval-anchor-enrolled", Tone::Success),
        output::key_value("anchor", anchor_id, Tone::Id),
        output::key_value("epoch", epoch, Tone::Number),
        output::key_value("fingerprint", fingerprint, Tone::Id)
    ));
    print_commit(&outcome);
    Ok(())
}

fn run_approval_rotate(workspace: &Workspace, args: cli::ApprovalRotateArgs) -> Result<()> {
    validate_mutation_workspace(workspace)?;
    let public_key_path = absolute_cli_path(&args.public_key)?;
    let new_public_key = approval::read_pinned_public_key(&public_key_path)?;
    let new_fingerprint = approval::public_key_fingerprint(&new_public_key)?;
    require_confirmed_fingerprint(&new_fingerprint, &args.confirm_fingerprint)?;

    let current = transaction::with_consistent_read(workspace, || {
        approval_ledger::require_validated(workspace)
    })?;
    let prior_anchor_id = current.tip().anchor_id.clone();
    let prior_public_key = current.tip().core.public_key.clone();
    let core = approval::AnchorCore::rotation(&current, &new_public_key)?;
    let new_anchor_id = core.anchor_id()?;
    let authorization_challenge = approval::ApprovalChallenge::rotation_authorization(&core)?;
    let possession_challenge = approval::ApprovalChallenge::rotation_possession(&core)?;

    let current_key = absolute_cli_path(&args.current_key)?;
    let current_signer = approval_signer(&args.provider, &current_key)?;
    let current_fingerprint = approval::public_key_fingerprint(&prior_public_key)?;
    print_approval_request(&authorization_challenge, &current_fingerprint);
    let (authorization_signature, _) = current_signer.sign_and_verify(
        workspace.root(),
        &authorization_challenge,
        &prior_public_key,
    )?;
    let authorization_proof = approval::ProofRecord::new(
        approval::ProofKind::RotationAuthorization,
        &authorization_challenge,
        prior_anchor_id.clone(),
        &prior_public_key,
        &authorization_signature,
    )?;

    let new_key = absolute_cli_path(&args.new_key)?;
    let new_signer = approval_signer(&args.provider, &new_key)?;
    print_approval_request(&possession_challenge, &new_fingerprint);
    let (possession_signature, _) =
        new_signer.sign_and_verify(workspace.root(), &possession_challenge, &new_public_key)?;
    let possession_proof = approval::ProofRecord::new(
        approval::ProofKind::RotationPossession,
        &possession_challenge,
        new_anchor_id.clone(),
        &new_public_key,
        &possession_signature,
    )?;
    let anchor = approval::AnchorRecord::rotation(
        core.clone(),
        authorization_proof.id()?,
        possession_proof.id()?,
    )?;

    let expected_prior = prior_anchor_id.clone();
    let expected_new = new_anchor_id.clone();
    let ((anchor_id, epoch), outcome) = transaction::run_mutation_with_message_prepared(
        workspace,
        approval_transaction_options(),
        || {
            let locked = approval_ledger::require_validated(workspace)?;
            if locked.tip().anchor_id != expected_prior {
                return Err(eyre!(
                    "approval trust changed while waiting for rotation approval; retry"
                ));
            }
            let locked_core = approval::AnchorCore::rotation(&locked, &new_public_key)?;
            if locked_core != core {
                return Err(eyre!(
                    "approval rotation target changed while waiting for approval; retry"
                ));
            }
            validate_ceremony_proof(
                &authorization_proof,
                approval::ProofKind::RotationAuthorization,
                &core,
                &prior_anchor_id,
                &prior_public_key,
            )?;
            validate_ceremony_proof(
                &possession_proof,
                approval::ProofKind::RotationPossession,
                &core,
                &new_anchor_id,
                &new_public_key,
            )?;
            Ok(())
        },
        |_| {
            let trust = approval::write_rotation(
                workspace.root(),
                &anchor,
                &[authorization_proof.clone(), possession_proof.clone()],
            )?;
            Ok((
                (trust.tip().anchor_id.clone(), trust.tip().core.epoch),
                format!("rem: rotate human approval anchor {expected_new}"),
            ))
        },
    )?;

    output::line(format!(
        "{} {} {} {}",
        output::paint("approval-anchor-rotated", Tone::Success),
        output::key_value("anchor", anchor_id, Tone::Id),
        output::key_value("epoch", epoch, Tone::Number),
        output::key_value("fingerprint", new_fingerprint, Tone::Id)
    ));
    print_commit(&outcome);
    Ok(())
}

fn run_approval_status(workspace: &Workspace) -> Result<()> {
    transaction::with_consistent_read(workspace, || {
        let Some(trust) = approval_ledger::load_validated(workspace)? else {
            output::line(output::colon_value(
                "approval_trust",
                "not-enrolled",
                Tone::Warning,
            ));
            return Ok(());
        };
        let tip = trust.tip();
        output::line(output::colon_value(
            "approval_trust",
            "enrolled",
            Tone::Success,
        ));
        output::line(output::colon_value(
            "vault_id",
            &trust.vault.vault_id,
            Tone::Id,
        ));
        output::line(output::colon_value("anchor_id", &tip.anchor_id, Tone::Id));
        output::line(output::colon_value(
            "trust_epoch",
            tip.core.epoch,
            Tone::Number,
        ));
        output::line(output::colon_value(
            "fingerprint",
            approval::public_key_fingerprint(&tip.core.public_key)?,
            Tone::Id,
        ));
        output::line(output::colon_value(
            "anchors",
            trust.anchors().len(),
            Tone::Number,
        ));
        output::line(output::colon_value(
            "proofs",
            trust.proofs().len(),
            Tone::Number,
        ));
        output::line(output::colon_value(
            "legacy_applied_v2",
            trust.legacy_applied_batch_ids().len(),
            Tone::Number,
        ));
        Ok(())
    })
}

fn required_approval_key(args: &cli::ApprovalSigningArgs) -> Result<PathBuf> {
    let path = args.approval_key.as_ref().ok_or_else(|| {
        eyre!("this operation requires --approval-key PATH for the enrolled hardware key")
    })?;
    absolute_cli_path(path)
}

#[derive(Clone)]
struct PendingOperationApproval {
    proof: approval::ProofRecord,
    proof_id: String,
    challenge: approval::ApprovalChallenge,
}

fn acquire_operation_approval(
    workspace: &Workspace,
    signing: &cli::ApprovalSigningArgs,
    trust: &approval::ValidatedTrust,
    challenge: approval::ApprovalChallenge,
    kind: approval::ProofKind,
) -> Result<PendingOperationApproval> {
    let key_path = required_approval_key(signing)?;
    let signer = approval_signer(&signing.provider, &key_path)?;
    let tip = trust.tip();
    let fingerprint = approval::public_key_fingerprint(&tip.core.public_key)?;
    print_approval_request(&challenge, &fingerprint);
    let (signature, _) =
        signer.sign_and_verify(workspace.root(), &challenge, &tip.core.public_key)?;
    let proof = approval::ProofRecord::new(
        kind,
        &challenge,
        tip.anchor_id.clone(),
        &tip.core.public_key,
        &signature,
    )?;
    let proof_id = proof.id()?;
    Ok(PendingOperationApproval {
        proof,
        proof_id,
        challenge,
    })
}

fn validate_operation_approval_locked(
    workspace: &Workspace,
    pending: &PendingOperationApproval,
    expected_kind: approval::ProofKind,
    expected_subject_id: &str,
    expected_subject_digest: [u8; 32],
) -> Result<()> {
    let trust = approval_ledger::require_validated(workspace)?;
    let binding = trust.binding()?;
    let challenge = pending.proof.challenge()?;
    if pending.proof.id()? != pending.proof_id
        || pending.proof.kind != expected_kind
        || challenge != pending.challenge
        || challenge.vault_id != binding.vault_id
        || challenge.anchor_id != binding.anchor_id
        || challenge.trust_epoch != binding.trust_epoch
        || challenge.legacy_applied_batch_ids != binding.legacy_applied_batch_ids
        || challenge.subject_id != expected_subject_id
        || challenge.subject_digest != expected_subject_digest
        || pending.proof.signer_anchor_id != trust.tip().anchor_id
        || pending.proof.signer_public_key != trust.tip().core.public_key
    {
        return Err(eyre!(
            "human approval does not match the exact locked trust epoch and operation subject; retry"
        ));
    }
    pending.proof.validate_self()?;
    Ok(())
}

fn approval_signer(
    provider: &cli::ApprovalProviderArgs,
    key_path: &Path,
) -> Result<approval::ExternalSigner> {
    let binary = provider.approval_signer.as_ref().ok_or_else(|| {
        eyre!("this operation requires --approval-signer ABSOLUTE_PATH; signer discovery through PATH is not trusted")
    })?;
    let mut signer = approval::ExternalSigner::new(
        binary,
        key_path,
        Duration::from_secs(provider.approval_timeout_seconds),
    )?;
    if let Some(sk_provider) = &provider.approval_sk_provider {
        signer = signer.with_sk_provider(sk_provider)?;
    }
    Ok(signer)
}

fn absolute_cli_path(path: &Path) -> Result<PathBuf> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(env::current_dir()
            .wrap_err("failed to resolve the current directory")?
            .join(path))
    }
}

fn require_confirmed_fingerprint(actual: &str, confirmed: &str) -> Result<()> {
    if actual != confirmed {
        return Err(eyre!(
            "approval key fingerprint confirmation mismatch: exact fingerprint is {actual}; inspect it through a trusted channel before retrying"
        ));
    }
    Ok(())
}

fn print_approval_request(challenge: &approval::ApprovalChallenge, fingerprint: &str) {
    output::line(format!(
        "{} {} {} {} {}",
        output::paint("human-approval-required", Tone::Warning),
        output::key_value("action", format!("{:?}", challenge.action), Tone::Kind),
        output::key_value("subject", &challenge.subject_id, Tone::Id),
        output::key_value("digest", hex_sha256(&challenge.subject_digest), Tone::Id),
        output::key_value("key", fingerprint, Tone::Id),
    ));
}

fn validate_ceremony_proof(
    proof: &approval::ProofRecord,
    expected_kind: approval::ProofKind,
    target: &approval::AnchorCore,
    signer_anchor_id: &str,
    signer_public_key: &str,
) -> Result<()> {
    let challenge = proof.challenge()?;
    if proof.kind != expected_kind
        || proof.signer_anchor_id != signer_anchor_id
        || proof.signer_public_key != signer_public_key
        || challenge.anchor_id != target.anchor_id()?
        || challenge.trust_epoch != target.epoch
        || challenge.subject_id != target.anchor_id()?
        || challenge.subject_digest != target.subject_digest()?
        || challenge.legacy_applied_batch_ids != target.legacy_applied_batch_ids
    {
        return Err(eyre!(
            "approval ceremony proof does not match the exact locked anchor target"
        ));
    }
    proof.validate_self()?;
    Ok(())
}

fn approval_transaction_options() -> TransactionOptions {
    TransactionOptions {
        external_policy: ExternalChangePolicy::Abort,
        non_interactive: true,
    }
}

fn hex_sha256(digest: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(64);
    for byte in digest {
        encoded.push(char::from(HEX[usize::from(byte >> 4)]));
        encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    encoded
}

fn run_profile_command(store: ConfigStore, command: ProfileCommand) -> Result<()> {
    let mut config = store.load_or_default()?;
    match command {
        ProfileCommand::List => {
            if config.profiles.is_empty() {
                output::line(output::paint(
                    "no profiles configured; run `rem init --root <path>`",
                    Tone::Warning,
                ));
            }
            for profile in &config.profiles {
                let active = if profile.name == config.active_profile {
                    "*"
                } else {
                    " "
                };
                let marker_tone = if active == "*" {
                    Tone::Success
                } else {
                    Tone::Muted
                };
                output::line(format!(
                    "{} {}\t{}\t{}",
                    output::paint(active, marker_tone),
                    output::paint(&profile.name, Tone::Id),
                    output::paint(profile.storage, Tone::Source),
                    output::paint(profile.root.display(), Tone::Path)
                ));
            }
        }
        ProfileCommand::Show { name } => {
            let name = name.unwrap_or_else(|| config.active_profile.clone());
            let profile = config.profile(&name)?;
            output::line(format!(
                "{} = {}",
                output::paint("name", Tone::Key),
                output::paint(&profile.name, Tone::Id)
            ));
            output::line(format!(
                "{} = {}",
                output::paint("storage", Tone::Key),
                output::paint(profile.storage, Tone::Source)
            ));
            output::line(format!(
                "{} = {}",
                output::paint("root", Tone::Key),
                output::paint(profile.root.display(), Tone::Path)
            ));
        }
        ProfileCommand::Add {
            name,
            root,
            storage,
        } => {
            let root = normalize_root(root);
            transaction::validate_git_vault(&root)?;
            config.upsert_profile(ProfileConfig {
                name: name.clone(),
                root,
                storage,
            });
            if config.profiles.len() == 1 {
                config.active_profile = name.clone();
            }
            store.save(&config)?;
            output::line(output::action(
                "added profile",
                output::paint(name, Tone::Id),
                Tone::Success,
            ));
        }
        ProfileCommand::Use { name } => {
            config.profile(&name)?;
            config.active_profile = name.clone();
            store.save(&config)?;
            output::line(output::action(
                "active profile",
                output::paint(name, Tone::Id),
                Tone::Success,
            ));
        }
    }
    Ok(())
}

fn authorize_prepared_memory_mutation(
    workspace: &Workspace,
    memory: &memory::Memory,
    command: &str,
    expected_id: &str,
    approve_critical: Option<&str>,
    hard_delete: bool,
    approve_hard_delete: Option<&str>,
) -> Result<()> {
    let baseline_id = &memory.metadata.id;
    if baseline_id != expected_id {
        return Err(eyre!(
            "mutation target changed while resolving external changes: requested {expected_id}, resolved {baseline_id}; retry with the exact resolved memory id"
        ));
    }

    let is_critical = memory.metadata.tags.iter().any(|tag| tag == "critical");
    let external_critical = prepared_external_critical_ids(workspace)?;
    let unrelated = external_critical
        .iter()
        .filter(|id| id.as_str() != baseline_id.as_str())
        .cloned()
        .collect::<Vec<_>>();
    if !unrelated.is_empty() {
        return Err(external_critical_commit_first_error(&unrelated));
    }
    let requires_critical = is_critical || external_critical.contains(baseline_id.as_str());
    let expected_critical = format!("{command}:{baseline_id}");
    match (requires_critical, approve_critical) {
        (true, Some(approval)) if approval == expected_critical => {}
        (true, _) => {
            return Err(eyre!(
                "direct mutation of a critical memory requires --approve-critical {expected_critical}"
            ));
        }
        (false, Some(_)) => {
            return Err(eyre!(
                "--approve-critical is only valid for the exact critical memory being mutated"
            ));
        }
        (false, None) => {}
    }

    if hard_delete && approve_hard_delete != Some(baseline_id.as_str()) {
        return Err(eyre!(
            "hard delete requires --approve-hard-delete {baseline_id}; prefixes and reusable approvals are not accepted"
        ));
    }
    Ok(())
}

fn authorize_prepared_non_target_mutation(
    workspace: &Workspace,
    approve_critical: Option<&str>,
) -> Result<()> {
    let critical = prepared_external_critical_ids(workspace)?;
    if !critical.is_empty() {
        return Err(external_critical_commit_first_error(
            &critical.into_iter().collect::<Vec<_>>(),
        ));
    }
    if approve_critical.is_some() {
        return Err(eyre!(
            "--approve-critical is only valid for the exact critical memory being mutated"
        ));
    }
    Ok(())
}

fn external_critical_commit_first_error(ids: &[String]) -> color_eyre::Report {
    let commands = ids
        .iter()
        .map(|id| format!("rem commit --accept-external --approve-critical commit:{id}"))
        .collect::<Vec<_>>()
        .join("; ");
    eyre!(
        "accepted external critical memory changes must be committed separately before an automatic mutation; run {commands}"
    )
}

fn prepared_external_critical_ids(workspace: &Workspace) -> Result<BTreeSet<String>> {
    let mut critical_ids = BTreeSet::new();
    let head = transaction::prepared_head_before()?;
    for entry in transaction::prepared_external_changes()? {
        let mut paths = vec![entry.path];
        if let Some(original) = entry.original_path {
            paths.push(original);
        }
        for relative in paths {
            if !is_memory_relative_path(&relative) {
                continue;
            }
            let working_path = workspace.root().join(&relative);
            if let Some(raw) = transaction::read_prepared_baseline_regular_optional(&working_path)?
            {
                let raw = std::str::from_utf8(&raw).map_err(|_| {
                    eyre!("resolved Prepared baseline memory {relative} is not valid UTF-8")
                })?;
                if let Some(id) = critical_memory_id_from_document(raw, &relative)? {
                    critical_ids.insert(id);
                }
            }
            if let Some(head) = head.as_deref() {
                let shown = git_command::in_repository(workspace.root())
                    .args(["show", &format!("{head}:{relative}")])
                    .output()?;
                if shown.status.success() {
                    let raw = String::from_utf8(shown.stdout)
                        .map_err(|_| eyre!("tracked memory {relative} is not valid UTF-8"))?;
                    if let Some(id) = critical_memory_id_from_document(&raw, &relative)? {
                        critical_ids.insert(id);
                    }
                }
            }
        }
    }
    Ok(critical_ids)
}

fn transaction_options(
    args: cli::MutationArgs,
    command: &str,
    target: &str,
    _direct_memory_target: bool,
) -> Result<TransactionOptions> {
    let restore_approval = format!("{command}:{target}");
    match (
        args.restore_external,
        args.approve_restore_external.as_deref(),
    ) {
        (true, Some(approval)) if approval == restore_approval => {}
        (true, _) => {
            return Err(eyre!(
                "--restore-external requires --approve-restore-external {restore_approval}"
            ));
        }
        (false, Some(_)) => {
            return Err(eyre!(
                "--approve-restore-external requires --restore-external"
            ));
        }
        (false, None) => {}
    }

    transaction_options_from_parts(
        args.accept_external,
        args.restore_external,
        false,
        args.non_interactive,
    )
}

fn validate_prepared_external_critical_approvals(
    workspace: &Workspace,
    approvals: &[String],
) -> Result<()> {
    let critical_ids = prepared_external_critical_ids(workspace)?;
    let expected = critical_ids
        .into_iter()
        .map(|id| format!("commit:{id}"))
        .collect::<BTreeSet<_>>();
    let provided = approvals.iter().cloned().collect::<BTreeSet<_>>();
    if provided.len() != approvals.len() {
        return Err(eyre!(
            "duplicate --approve-critical values are not accepted"
        ));
    }
    if provided != expected {
        let required = if expected.is_empty() {
            "none".to_string()
        } else {
            expected.iter().cloned().collect::<Vec<_>>().join(", ")
        };
        return Err(eyre!(
            "external critical memory changes require exactly these --approve-critical values: {required}"
        ));
    }
    Ok(())
}

fn is_memory_relative_path(relative: &str) -> bool {
    relative.ends_with(".md")
        && (relative.starts_with("memories/short/")
            || relative.starts_with("memories/long/")
            || relative.starts_with("archive/"))
}

fn critical_memory_id_from_document(raw: &str, relative: &str) -> Result<Option<String>> {
    let (fields, _) = frontmatter::split_document(raw)
        .wrap_err_with(|| format!("failed to parse externally changed memory {relative}"))?;
    if !frontmatter::get_list(&fields, "tags")
        .iter()
        .any(|tag| tag == "critical")
    {
        return Ok(None);
    }
    let id = frontmatter::get_optional_scalar(&fields, "id")?
        .filter(|id| !id.trim().is_empty())
        .ok_or_else(|| eyre!("critical memory {relative} is missing its exact id"))?;
    Ok(Some(id))
}

fn transaction_options_from_parts(
    accept_external: bool,
    restore_external: bool,
    review: bool,
    non_interactive: bool,
) -> Result<TransactionOptions> {
    let selected = [accept_external, restore_external, review]
        .into_iter()
        .filter(|selected| *selected)
        .count();
    if selected > 1 {
        return Err(eyre!("choose only one external-change policy"));
    }
    if review && non_interactive {
        return Err(eyre!("--review requires interactive input"));
    }

    let external_policy = match (accept_external, restore_external, review) {
        (true, false, false) => ExternalChangePolicy::Accept,
        (false, true, false) => ExternalChangePolicy::Restore,
        (false, false, true) => ExternalChangePolicy::Review,
        (false, false, false) => ExternalChangePolicy::Prompt,
        _ => return Err(eyre!("choose only one external-change policy")),
    };

    Ok(TransactionOptions {
        external_policy,
        non_interactive,
    })
}

fn run_config_command(store: ConfigStore, command: ConfigCommand) -> Result<()> {
    match command {
        ConfigCommand::Init => {
            let config = store.ensure_exists()?;
            output::line(output::action(
                "created",
                output::paint(store.path().display(), Tone::Path),
                Tone::Success,
            ));
            print_config(&config)?;
        }
        ConfigCommand::Path => {
            output::line(output::paint(store.path().display(), Tone::Path));
        }
        ConfigCommand::Show => {
            let config = store.load_or_default()?;
            print_config(&config)?;
        }
        ConfigCommand::Set { key, value } => {
            let mut config = store.load_or_default()?;
            set_config_value(&mut config, key, value)?;
            store.save(&config)?;
            output::line(format!(
                "{} {} {} {}",
                output::paint("updated", Tone::Success),
                output::paint(key, Tone::Key),
                output::paint("in", Tone::Muted),
                output::paint(store.path().display(), Tone::Path)
            ));
        }
        ConfigCommand::Reset => {
            let config = store.reset()?;
            output::line(output::action(
                "reset",
                output::paint(store.path().display(), Tone::Path),
                Tone::Warning,
            ));
            print_config(&config)?;
        }
    }

    Ok(())
}

fn set_config_value(config: &mut AppConfig, key: ConfigKey, value: String) -> Result<()> {
    match key {
        ConfigKey::ActiveProfile => {
            config.profile(&value)?;
            config.active_profile = value;
        }
        ConfigKey::DefaultSearch => {
            config.default_search = search::SearchMode::parse_config_value(&value)?.to_string()
        }
        ConfigKey::Editor => {
            let value = value.trim();
            config.editor = (!value.is_empty()).then(|| value.to_string());
        }
    }

    Ok(())
}

fn active_profile(store: &ConfigStore) -> Result<(AppConfig, ProfileConfig)> {
    let config = store.load_or_default()?;
    let profile = config.active_profile()?.clone();
    Ok((config, profile))
}

fn active_workspace(store: &ConfigStore) -> Result<Workspace> {
    let (_, profile) = active_profile(store)?;
    Ok(Workspace::new(&profile))
}

fn validate_mutation_workspace(workspace: &Workspace) -> Result<()> {
    transaction::validate_git_vault(workspace.root()).map(|_| ())
}

fn run_editor(editor: &str, path: &Path) -> Result<std::process::ExitStatus> {
    let mut parts = editor.split_whitespace();
    let program = parts
        .next()
        .ok_or_else(|| eyre!("editor command cannot be empty"))?;

    ProcessCommand::new(program)
        .args(parts)
        .arg(path)
        .status()
        .map_err(Into::into)
}

fn run_editor_on_temporary_copy(
    editor: &str,
    original: &[u8],
    vault_root: &Path,
) -> Result<Vec<u8>> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let temporary_root = env::temp_dir();
    let resolved_temporary_root = temporary_root.canonicalize().wrap_err_with(|| {
        format!(
            "failed to resolve system temporary directory {}",
            temporary_root.display()
        )
    })?;
    let resolved_vault_root = vault_root
        .canonicalize()
        .wrap_err_with(|| format!("failed to resolve vault root {}", vault_root.display()))?;
    if resolved_temporary_root.starts_with(&resolved_vault_root) {
        return Err(eyre!(
            "system temporary directory is inside the vault; refusing to expose an editor scratch file there"
        ));
    }
    let temporary_dir =
        resolved_temporary_root.join(format!("rem-editor-{}-{nanos}", std::process::id()));
    fs::create_dir(&temporary_dir).wrap_err_with(|| {
        format!(
            "failed to create private editor directory {}",
            temporary_dir.display()
        )
    })?;
    #[cfg(unix)]
    fs::set_permissions(&temporary_dir, fs::Permissions::from_mode(0o700)).wrap_err_with(|| {
        format!(
            "failed to restrict private editor directory {}",
            temporary_dir.display()
        )
    })?;
    let directory_identity = fs::symlink_metadata(&temporary_dir)
        .wrap_err_with(|| format!("failed to inspect {}", temporary_dir.display()))?;
    let temporary = temporary_dir.join("memory.md");
    let mut create_options = fs::OpenOptions::new();
    create_options.create_new(true).write(true);
    #[cfg(unix)]
    create_options.mode(0o600);
    let mut file = create_options
        .open(&temporary)
        .wrap_err_with(|| format!("failed to create editor copy {}", temporary.display()))?;
    file.write_all(original)
        .and_then(|_| file.sync_all())
        .wrap_err_with(|| format!("failed to persist editor copy {}", temporary.display()))?;
    let initial_identity = file
        .metadata()
        .wrap_err_with(|| format!("failed to inspect editor copy {}", temporary.display()))?;
    drop(file);

    let status = run_editor(editor, &temporary)?;
    if !status.success() {
        return Err(eyre!(
            "editor exited with status {status}; private editor data was preserved at {}",
            temporary_dir.display()
        ));
    }
    let mut read_options = fs::OpenOptions::new();
    read_options.read(true);
    #[cfg(unix)]
    read_options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    let mut edited_file = read_options.open(&temporary).wrap_err_with(|| {
        format!(
            "editor copy {} is not a safe regular file; it was preserved in {}",
            temporary.display(),
            temporary_dir.display()
        )
    })?;
    let edited_identity = edited_file
        .metadata()
        .wrap_err_with(|| format!("failed to inspect editor copy {}", temporary.display()))?;
    if !edited_identity.is_file() {
        return Err(eyre!(
            "editor replaced its temporary copy {} with a non-regular file; it was preserved in {}",
            temporary.display(),
            temporary_dir.display()
        ));
    }
    if !same_file_identity(&initial_identity, &edited_identity) {
        return Err(eyre!(
            "editor replaced its temporary copy {}; replacement was preserved at {}",
            temporary.display(),
            temporary.display()
        ));
    }
    let mut edited = Vec::new();
    edited_file
        .read_to_end(&mut edited)
        .wrap_err_with(|| format!("failed to read editor copy {}", temporary.display()))?;
    transaction::run_test_transaction_hook("before-editor-temp-cleanup")?;
    let current_identity = fs::symlink_metadata(&temporary).wrap_err_with(|| {
        format!(
            "editor copy changed before cleanup; preserved private directory {}",
            temporary_dir.display()
        )
    })?;
    if !same_file_identity(&edited_identity, &current_identity) {
        return Err(eyre!(
            "editor copy changed before cleanup; replacement was preserved at {}",
            temporary.display()
        ));
    }
    fs::remove_file(&temporary)
        .wrap_err_with(|| format!("failed to remove editor copy {}", temporary.display()))?;
    let current_directory_identity = fs::symlink_metadata(&temporary_dir)
        .wrap_err_with(|| format!("failed to inspect {}", temporary_dir.display()))?;
    if !same_file_identity(&directory_identity, &current_directory_identity) {
        return Err(eyre!(
            "private editor directory changed before cleanup; replacement was preserved at {}",
            temporary_dir.display()
        ));
    }
    fs::remove_dir(&temporary_dir).wrap_err_with(|| {
        format!(
            "failed to remove private editor directory {}",
            temporary_dir.display()
        )
    })?;
    Ok(edited)
}

#[cfg(unix)]
fn same_file_identity(left: &fs::Metadata, right: &fs::Metadata) -> bool {
    left.dev() == right.dev() && left.ino() == right.ino()
}

#[cfg(not(unix))]
fn same_file_identity(_left: &fs::Metadata, _right: &fs::Metadata) -> bool {
    false
}

fn print_config(config: &AppConfig) -> Result<()> {
    output::toml(&toml::to_string_pretty(config)?);
    output::line("");
    Ok(())
}

#[cfg(test)]
mod main_tests {
    use super::format_search_score;

    #[test]
    fn search_scores_keep_small_nonzero_values_visible() {
        assert_eq!(format_search_score(1.0), "1.000");
        assert_eq!(format_search_score(0.000_415), "0.000415");
        assert_eq!(format_search_score(0.0), "0.000");
    }
}
