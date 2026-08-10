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
mod transaction;
mod tui;
mod vector;
mod workspace;

use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    io::{self, IsTerminal, Write},
    path::Path,
    process::Command as ProcessCommand,
};

use cli::{
    Cli, Command, ConfigCommand, ConfigKey, ConflictBatchCommand, ConflictCommand, ProfileCommand,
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
            if let Some(source_id) = &source_id {
                let matches =
                    memory::find_memories_by_source_identity(&workspace, &source, source_id)?;
                match matches.len() {
                    0 => {}
                    1 => {
                        let existing = &matches[0];
                        if existing.metadata.status != memory::MemoryStatus::Active {
                            return Err(eyre!(
                                "source identity {:?}/{} belongs to {} memory {}; use an explicit action instead of add",
                                source,
                                source_id,
                                existing.metadata.status,
                                existing.metadata.id
                            ));
                        }
                        if memory::bodies_match(&existing.body, &body) {
                            output::line(format!(
                                "{} {} {}",
                                output::paint("no-op", Tone::Warning),
                                output::paint(&existing.metadata.id, Tone::Id),
                                output::key_value("reason", "source-identity", Tone::Muted)
                            ));
                            return Ok(());
                        }
                        return Err(eyre!(
                            "source identity {:?}/{} already belongs to memory {}; run `rem update {}` to change it",
                            source,
                            source_id,
                            existing.metadata.id,
                            existing.metadata.id
                        ));
                    }
                    count => {
                        return Err(eyre!(
                            "source identity {:?}/{} matches {count} memories; resolve duplicate source_id values before adding",
                            source,
                            source_id
                        ));
                    }
                }
            }
            let input = CreateMemoryInput::new(memory_type, scope, kind, body)
                .tags(tags)
                .source(Some(source))
                .source_id(source_id)
                .agent(agent)
                .session(session);
            let (memory, _) = transaction::run_mutation_with_message(
                &workspace,
                transaction_options(
                    args.tx,
                    "add",
                    &workspace.root().display().to_string(),
                    None,
                )?,
                || {
                    workspace.init()?;
                    let memory = memory::create_memory(&workspace, input)?;
                    Ok((
                        memory.clone(),
                        format!("rem: add {memory_type} memory {}", memory.metadata.id),
                    ))
                },
            )?;
            let memory_type = memory.metadata.memory_type.to_string();
            output::line(output::action(
                "added",
                format!(
                    "{} {}",
                    output::paint(&memory_type, output::memory_type_tone(&memory_type)),
                    output::paint(&memory.metadata.id, Tone::Id)
                ),
                Tone::Success,
            ));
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
            let options = transaction_options(args.tx, "edit", &id, Some(&existing))?;
            let (path, _) = transaction::run_mutation_with_message(&workspace, options, || {
                let memory = memory::find_memory(&workspace, &id, true)?;
                memory::ensure_active_memory(&memory, "edited")?;
                let path = memory
                    .path
                    .ok_or_else(|| eyre!("memory has no filesystem path"))?;
                memory::ensure_mutable_memory_path(&path)?;
                let status = run_editor(&editor, &path)?;
                if !status.success() {
                    return Err(eyre!("editor exited with status {status}"));
                }
                Ok((path, format!("rem: update memory {id}")))
            })?;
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
            if memory::bodies_match(&existing.body, &body) {
                output::line(format!(
                    "{} {} {}",
                    output::paint("no-op", Tone::Warning),
                    output::paint(&existing.metadata.id, Tone::Id),
                    output::key_value("reason", "unchanged-body", Tone::Muted)
                ));
                return Ok(());
            }
            let options =
                transaction_options(args.tx, "update", &existing.metadata.id, Some(&existing))?;
            let id = existing.metadata.id;
            let (memory, _) = transaction::run_mutation_with_message(&workspace, options, || {
                let memory = memory::update_memory(&workspace, &id, body, false)?;
                Ok((
                    memory.clone(),
                    format!("rem: update memory {}", memory.metadata.id),
                ))
            })?;
            output::line(output::action(
                "updated",
                output::paint(&memory.metadata.id, Tone::Id),
                Tone::Success,
            ));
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
                conflict_batch::ensure_not_protected(&workspace, &id)?;
            }
            let options = transaction_options(args.tx, "delete", &id, Some(&target))?;
            let (memory, _) = transaction::run_mutation_with_message(&workspace, options, || {
                let memory = memory::delete_memory(&workspace, &id, hard)?;
                let verb = if hard { "delete" } else { "archive" };
                Ok((
                    memory.clone(),
                    format!("rem: {verb} memory {}", memory.metadata.id),
                ))
            })?;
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
            let options = transaction_options(args.tx, "promote", &id, Some(&existing))?;
            let (memory, _) = transaction::run_mutation_with_message(&workspace, options, || {
                let memory = memory::promote_memory(&workspace, &id, body_override)?;
                let from = memory.metadata.promoted_from.clone().unwrap_or(id.clone());
                Ok((
                    memory.clone(),
                    format!("rem: promote memory {from} to {}", memory.metadata.id),
                ))
            })?;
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
    transaction::run_mutation(
        &workspace,
        "rem: initialize vault",
        transaction_options(
            args.tx,
            "init",
            &workspace.root().display().to_string(),
            None,
        )?,
        || workspace.init(),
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
            let entries = conflict_batch::history(&workspace, args.id.as_deref())?;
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
                    let conflicts = refreshed_conflicts(workspace, false, "batch-create")?;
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
                    let conflicts = refreshed_conflicts(workspace, false, "batch-recommend")?;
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
            let conflicts = refreshed_conflicts(workspace, false, "batch-status")?;
            let status = conflict_batch::inspect_batch(workspace, &args.batch_id, &conflicts)?;
            print_batch_status(&status);
            Ok(())
        }
        ConflictBatchCommand::Plan(args) => {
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
    let conflicts = refreshed_conflicts(workspace, false, "batch-review-prompt")?;
    reject_stale_batch(workspace, &args.batch_id, &conflicts)?;
    let batch = conflict_batch::load_batch(workspace, &args.batch_id)?;
    let mut items = conflict_batch::load_batch_items(workspace, &batch)?;
    let revisit_ids = resolve_batch_revisit_ids(&items, &args.revisit)?;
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

    let reviewer = args.reviewer;
    let batch_id = args.batch_id;
    let ((count, batch_id), outcome) = transaction::run_mutation_with_message(
        workspace,
        conflict_batch_transaction_options(),
        || {
            let conflicts = refreshed_conflicts(workspace, false, "batch-review-save")?;
            reject_stale_batch(workspace, &batch_id, &conflicts)?;
            let count =
                conflict_batch::save_human_decisions(workspace, &batch_id, &reviewer, &decisions)?;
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
    let (((batch_id, digest), resolutions, kept_both), outcome) =
        transaction::run_mutation_with_message_checked(
            workspace,
            conflict_batch_transaction_options(),
            || {
                let current = refreshed_conflicts(workspace, false, "batch-apply-locked")?;
                let plan = conflict_batch::plan_batch(workspace, &batch_id, &current)?;
                if plan.digest != approved_digest {
                    return Err(eyre!(
                        "review digest changed while acquiring the transaction lock; batch {} must be reviewed again",
                        plan.batch.id
                    ));
                }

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
                conflict_batch::mark_batch_applied(workspace, &plan, &approver)?;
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
    let ((conflict_id, batch_id), outcome) = transaction::run_mutation_with_message(
        workspace,
        conflict_batch_transaction_options(),
        || {
            let current = refreshed_conflict(workspace, &requested_id)?;
            let (batch, _) =
                conflict_batch::create_batch(workspace, std::slice::from_ref(&current))?;
            let item = conflict_batch::load_batch_items(workspace, &batch)?
                .into_iter()
                .find(|item| item.conflict_id == current.id)
                .ok_or_else(|| {
                    eyre!("conflict {} is missing from batch {}", current.id, batch.id)
                })?;
            conflict_batch::save_human_decisions(
                workspace,
                &batch.id,
                "human",
                &[conflict_batch::HumanDecisionInput {
                    conflict_id: current.id.clone(),
                    expected_recommendation_revision: item.recommendation_revision,
                    expected_human_revision: item.human_revision,
                    decision: conflict_batch::ConflictDecision::KeepBoth,
                    keep: None,
                    effective_at: None,
                    reason: reason.clone(),
                }],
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
    let ((conflict_id, batch_id, decision), outcome) = transaction::run_mutation_with_message(
        workspace,
        conflict_batch_transaction_options(),
        || {
            let current = refreshed_conflict(workspace, &conflict_id)?;
            let (decision, effective_at) = match current.kind {
                conflict::ConflictKind::ExactActiveDuplicate => {
                    if requested_expiration.is_some() {
                        return Err(eyre!("--at only applies to exclusive-current conflicts"));
                    }
                    (conflict_batch::ConflictDecision::KeepMemory, None)
                }
                conflict::ConflictKind::ExclusiveCurrent => (
                    conflict_batch::ConflictDecision::KeepFact,
                    Some(requested_expiration.unwrap_or_else(semantic::now_unix_seconds)),
                ),
            };
            let (batch, _) =
                conflict_batch::create_batch(workspace, std::slice::from_ref(&current))?;
            let item = conflict_batch::load_batch_items(workspace, &batch)?
                .into_iter()
                .find(|item| item.conflict_id == current.id)
                .ok_or_else(|| {
                    eyre!("conflict {} is missing from batch {}", current.id, batch.id)
                })?;
            conflict_batch::save_human_decisions(
                workspace,
                &batch.id,
                "human",
                &[conflict_batch::HumanDecisionInput {
                    conflict_id: current.id.clone(),
                    expected_recommendation_revision: item.recommendation_revision,
                    expected_human_revision: item.human_revision,
                    decision,
                    keep: Some(keep.clone()),
                    effective_at,
                    reason: None,
                }],
            )?;
            let message = format!("rem: stage conflict {} decision {}", current.id, decision);
            Ok(((current.id, batch.id, decision), message))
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

fn refreshed_conflict(workspace: &Workspace, id_or_prefix: &str) -> Result<conflict::Conflict> {
    let temp_path = index::temp_index_path(workspace, "conflict-resolve");
    let result = (|| {
        let report = index::rebuild_to_path(workspace, &temp_path)?;
        if report.diagnostics > 0 {
            let details = index::diagnostic_messages(&temp_path)?.join("\n");
            return Err(eyre!(
                "reindex produced {} diagnostics; fix malformed or duplicate memory files before resolving conflicts:\n{}",
                report.diagnostics,
                details
            ));
        }
        let conn = conflict::open_index(&temp_path)?;
        let conflict = conflict::find(&conn, id_or_prefix)?;
        if conflict.status == conflict::ConflictStatus::Accepted {
            return Err(eyre!(
                "semantic conflict {} is already accepted; it must reopen with new evidence before review",
                conflict.id
            ));
        }
        Ok(conflict)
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

fn refreshed_conflicts(
    workspace: &Workspace,
    include_accepted: bool,
    label: &str,
) -> Result<Vec<conflict::Conflict>> {
    let temp_path = index::temp_index_path(workspace, label);
    let result = (|| {
        let report = index::rebuild_to_path(workspace, &temp_path)?;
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
    let options = transaction_options(args.tx, "append", &existing.metadata.id, Some(&existing))?;
    let id = existing.metadata.id;
    let (memory, _) = transaction::run_mutation_with_message(&workspace, options, || {
        let memory = memory::update_memory(&workspace, &id, body, true)?;
        Ok((
            memory.clone(),
            format!("rem: append memory {}", memory.metadata.id),
        ))
    })?;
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
    if memory::bodies_match(&source.body, &body) && !args.has_metadata_overrides() {
        output::line(format!(
            "{} {} {}",
            output::paint("no-op", Tone::Warning),
            output::paint(&source.metadata.id, Tone::Id),
            output::key_value("reason", "unchanged-body", Tone::Muted)
        ));
        return Ok(());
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
    if let Some(source_id) = &args.source_id {
        let matches = memory::find_memories_by_source_identity(&workspace, &new_source, source_id)?;
        if let Some(existing) = matches.first() {
            return Err(eyre!(
                "source identity {:?}/{} already belongs to memory {}; use an explicit update or a new source_id",
                new_source,
                source_id,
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
    let options = transaction_options(args.tx, "supersede", &source.metadata.id, Some(&source))?;
    let source_id = source.metadata.id;
    let ((_, replacement), _) =
        transaction::run_mutation_with_message(&workspace, options, || {
            workspace.init()?;
            let (superseded, replacement) =
                memory::supersede_memory(&workspace, &source_id, input)?;
            Ok((
                (superseded, replacement.clone()),
                format!(
                    "rem: supersede memory {} with {}",
                    source_id, replacement.metadata.id
                ),
            ))
        })?;
    output::line(format!(
        "{} {} {} {}",
        output::paint("superseded", Tone::Success),
        output::paint(&source_id, Tone::Id),
        output::paint("with", Tone::Muted),
        output::paint(&replacement.metadata.id, Tone::Id)
    ));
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
    validate_external_critical_approvals(&workspace, &args.approve_critical)?;

    let message = args
        .message
        .unwrap_or_else(|| "rem: commit vault changes".to_string());
    let (_, outcome) = transaction::run_mutation(
        &workspace,
        &message,
        transaction_options_from_parts(
            args.accept_external,
            args.restore_external,
            args.review,
            args.non_interactive,
        )?,
        || Ok(()),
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

fn transaction_options(
    args: cli::MutationArgs,
    command: &str,
    target: &str,
    critical_memory: Option<&memory::Memory>,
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

    let critical_approval = critical_memory
        .filter(|memory| memory.metadata.tags.iter().any(|tag| tag == "critical"))
        .map(|memory| format!("{command}:{}", memory.metadata.id));
    match (
        critical_approval.as_deref(),
        args.approve_critical.as_deref(),
    ) {
        (Some(expected), Some(approval)) if approval == expected => {}
        (Some(expected), _) => {
            return Err(eyre!(
                "direct mutation of a critical memory requires --approve-critical {expected}"
            ));
        }
        (None, Some(_)) => {
            return Err(eyre!(
                "--approve-critical is only valid for the exact critical memory being mutated"
            ));
        }
        (None, None) => {}
    }

    transaction_options_from_parts(
        args.accept_external,
        args.restore_external,
        false,
        args.non_interactive,
    )
}

fn validate_external_critical_approvals(workspace: &Workspace, approvals: &[String]) -> Result<()> {
    let mut critical_ids = BTreeSet::new();
    for entry in transaction::git_status(workspace.root())? {
        let mut paths = vec![entry.path];
        if let Some(original) = entry.original_path {
            paths.push(original);
        }
        for relative in paths {
            if !is_memory_relative_path(&relative) {
                continue;
            }
            let working_path = workspace.root().join(&relative);
            if let Ok(metadata) = fs::symlink_metadata(&working_path)
                && metadata.is_file()
                && !metadata.file_type().is_symlink()
            {
                let raw = fs::read_to_string(&working_path).map_err(|err| {
                    eyre!(
                        "failed to inspect externally changed memory {}: {err}",
                        working_path.display()
                    )
                })?;
                if let Some(id) = critical_memory_id_from_document(&raw, &relative)? {
                    critical_ids.insert(id);
                }
            }

            let shown = git_command::in_repository(workspace.root())
                .args(["show", &format!("HEAD:{relative}")])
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
