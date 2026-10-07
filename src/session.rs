//! Session snapshots use the ordinary memory and transaction formats. Their
//! versioned state lives in the memory itself, so replay protection follows Git
//! sync and does not depend on a device-local index or sidecar.

use std::{
    collections::BTreeSet,
    fs::File,
    io::{self, Read},
    path::Path,
};

use color_eyre::eyre::{Result, WrapErr, eyre};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    cli::SessionUpsertArgs,
    config::ConfigStore,
    device,
    memory::{self, CreateMemoryInput, Memory, MemoryKind, MemoryScope, MemoryType},
    output, policy,
    transaction::{self, ExternalChangePolicy, TransactionOptions},
    workspace::Workspace,
};

const SOURCE: &str = "rem-session";
const TAG: &str = "session-progress";
const STATE_PREFIX: &str = "# Session progress\n\n```toml\n";
const STATE_END: &str = "\n```\n\n";
const MAX_PROGRESS_BYTES: u64 = 262_144;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SessionState {
    schema: String,
    client: String,
    session_id: String,
    turn_id: String,
    observed_at: u64,
    device: String,
    cwd: String,
    /// Fixed-size completion hashes keep replay protection portable and compact.
    #[serde(default)]
    processed_turn_hashes: BTreeSet<String>,
}

pub fn upsert(store: &ConfigStore, args: SessionUpsertArgs) -> Result<()> {
    validate_scalar("session-id", &args.session_id, 256)?;
    validate_scalar("turn-id", &args.turn_id, 256)?;
    let cwd = args
        .cwd
        .to_str()
        .ok_or_else(|| eyre!("cwd must be UTF-8"))?;
    validate_scalar("cwd", cwd, 4096)?;
    if !args.cwd.is_absolute() {
        return Err(eyre!("cwd must be an absolute path"));
    }
    let progress = read_progress(&args.progress_file)?;
    let config = store.load_or_default()?;
    let mut profile = config
        .profile(args.profile.as_deref().unwrap_or(&config.active_profile))?
        .clone();
    profile.root = profile
        .root
        .canonicalize()
        .wrap_err("failed to resolve session vault root")?;
    if args
        .expected_root
        .as_ref()
        .is_some_and(|expected| expected != &profile.root)
    {
        return Err(eyre!(
            "session profile root no longer matches the expected canonical vault root; refusing redirected checkpoint"
        ));
    }
    // Pin the resolved path once: later config changes cannot redirect this write.
    let workspace = Workspace::new(&profile);
    transaction::validate_git_vault(workspace.root())?;
    let client = args.client.as_str();
    let source_id = format!("{client}:{}", args.session_id);
    let state = SessionState {
        schema: "rem-session-v1".to_string(),
        client: client.to_string(),
        session_id: args.session_id.clone(),
        turn_id: args.turn_id.clone(),
        observed_at: args.observed_at,
        device: device::current_label(),
        cwd: cwd.to_string(),
        processed_turn_hashes: BTreeSet::from([turn_hash(&args.turn_id)]),
    };
    let ((memory, action), _) = transaction::run_mutation_with_message_prepared(
        &workspace,
        TransactionOptions {
            external_policy: ExternalChangePolicy::Abort,
            non_interactive: true,
        },
        || {
            let matches = memory::prepared_memories_strict(&workspace)?
                .into_iter()
                .filter(|memory| {
                    (memory.metadata.source.as_deref() == Some(SOURCE)
                        && memory.metadata.source_id.as_deref() == Some(source_id.as_str()))
                        || ((memory.metadata.source.as_deref() == Some(SOURCE)
                            || memory.metadata.tags.iter().any(|tag| tag == TAG))
                            && memory.metadata.agent.as_deref() == Some(client)
                            && memory.metadata.session.as_deref() == Some(args.session_id.as_str()))
                })
                .collect::<Vec<_>>();
            match matches.as_slice() {
                [] => {
                    crate::authorize_prepared_non_target_mutation(&workspace, None)?;
                    Ok(None)
                }
                [memory] => {
                    validate_target(&workspace, memory, &state, &source_id)?;
                    crate::authorize_prepared_memory_mutation(
                        &workspace,
                        memory,
                        "session",
                        &memory.metadata.id,
                        None,
                        false,
                        None,
                    )?;
                    let previous = parse_state(&memory.body)?;
                    if previous.client != client || previous.session_id != args.session_id {
                        return Err(eyre!(
                            "session snapshot state disagrees with its source identity"
                        ));
                    }
                    // Retain every accepted completion, including across devices:
                    // retries may carry a later receipt timestamp than newer work.
                    // Timestamp ties use turn IDs as a deterministic total order.
                    let stale = previous
                        .processed_turn_hashes
                        .contains(&turn_hash(&state.turn_id))
                        || (state.observed_at, state.turn_id.as_str())
                            <= (previous.observed_at, previous.turn_id.as_str());
                    Ok(Some((
                        memory.clone(),
                        stale,
                        previous.processed_turn_hashes,
                    )))
                }
                _ => Err(eyre!(
                    "ambiguous session identity {source_id:?}: {} memories; resolve duplicates explicitly",
                    matches.len()
                )),
            }
        },
        |existing| {
            let (memory, action) = match existing {
                Some((memory, true, _)) => (memory, "unchanged"),
                Some((memory, false, mut history)) => {
                    history.extend(state.processed_turn_hashes.iter().cloned());
                    let mut next = state.clone();
                    next.processed_turn_hashes = history;
                    (
                        memory::update_prepared_memory(
                            &workspace,
                            memory,
                            render_body(&next, &progress)?,
                            false,
                        )?,
                        "updated",
                    )
                }
                None => {
                    policy::write_default_policies(&workspace)?;
                    let memory = memory::create_memory(
                        &workspace,
                        CreateMemoryInput::new(
                            MemoryType::Short,
                            MemoryScope::Session,
                            MemoryKind::Task,
                            render_body(&state, &progress)?,
                        )
                        .tags(vec![TAG.to_string()])
                        .source(Some(SOURCE.to_string()))
                        .source_id(Some(source_id.clone()))
                        .agent(Some(client.to_string()))
                        .session(Some(args.session_id.clone())),
                    )?;
                    (memory, "created")
                }
            };
            let message = format!("rem: session {action} {}", memory.metadata.id);
            Ok(((memory, action), message))
        },
    )?;
    output::line(format!("session {action} {}", memory.metadata.id));
    Ok(())
}

fn validate_target(
    workspace: &Workspace,
    memory: &Memory,
    state: &SessionState,
    source_id: &str,
) -> Result<()> {
    memory::ensure_active_memory(memory, "automatically updated")?;
    if memory.metadata.tags.iter().any(|tag| tag == "critical") {
        return Err(eyre!(
            "automatic session updates cannot mutate a critical memory"
        ));
    }
    if memory.metadata.memory_type != MemoryType::Short
        || memory.metadata.scope != MemoryScope::Session
        || memory.metadata.kind != MemoryKind::Task
        || !memory.metadata.tags.iter().any(|tag| tag == TAG)
        || memory.metadata.source.as_deref() != Some(SOURCE)
        || memory.metadata.source_id.as_deref() != Some(source_id)
        || memory.metadata.agent.as_deref() != Some(state.client.as_str())
        || memory.metadata.session.as_deref() != Some(state.session_id.as_str())
        || memory.path.as_ref()
            != Some(
                &workspace
                    .short_dir()
                    .join(format!("{}.md", memory.metadata.id)),
            )
    {
        return Err(eyre!(
            "session source identity belongs to a memory with incompatible metadata or path; resolve it explicitly"
        ));
    }
    Ok(())
}

fn parse_state(body: &str) -> Result<SessionState> {
    let raw = body
        .strip_prefix(STATE_PREFIX)
        .and_then(|body| body.split_once(STATE_END))
        .ok_or_else(|| eyre!("session memory has no valid managed state block"))?
        .0;
    let mut state: SessionState = toml::from_str(raw).wrap_err("invalid session managed state")?;
    if state.schema != "rem-session-v1"
        || state.observed_at == 0
        || !device::is_valid_label(&state.device)
    {
        return Err(eyre!("session memory has invalid managed state"));
    }
    validate_scalar("stored session-id", &state.session_id, 256)?;
    validate_scalar("stored turn-id", &state.turn_id, 256)?;
    validate_scalar("stored cwd", &state.cwd, 4096)?;
    if !Path::new(&state.cwd).is_absolute() {
        return Err(eyre!("stored session cwd must be absolute"));
    }
    if state.processed_turn_hashes.iter().any(|hash| {
        hash.len() != 64
            || !hash
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    }) {
        return Err(eyre!("session memory has invalid processed turn hashes"));
    }
    // Older snapshots lack the history field. Always seed their current event.
    state
        .processed_turn_hashes
        .insert(turn_hash(&state.turn_id));
    Ok(state)
}

fn render_body(state: &SessionState, progress: &str) -> Result<String> {
    Ok(format!(
        "{STATE_PREFIX}{}{STATE_END}{}",
        toml::to_string(state)?.trim_end(),
        progress.trim()
    ))
}

fn turn_hash(turn_id: &str) -> String {
    format!("{:x}", Sha256::digest(turn_id.as_bytes()))
}

fn validate_scalar(field: &str, value: &str, max: usize) -> Result<()> {
    if value.is_empty()
        || value.trim() != value
        || value.len() > max
        || value.chars().any(char::is_control)
    {
        return Err(eyre!(
            "{field} must be nonempty, at most {max} bytes, and contain no surrounding whitespace or control characters"
        ));
    }
    Ok(())
}

fn read_progress(path: &Path) -> Result<String> {
    let input: Box<dyn Read> = if path == Path::new("-") {
        Box::new(io::stdin())
    } else {
        Box::new(
            File::open(path)
                .wrap_err_with(|| format!("failed to open progress file {}", path.display()))?,
        )
    };
    let mut body = String::new();
    input
        .take(MAX_PROGRESS_BYTES + 1)
        .read_to_string(&mut body)
        .wrap_err("progress must be UTF-8 Markdown")?;
    if body.len() as u64 > MAX_PROGRESS_BYTES || body.trim().is_empty() || body.contains('\0') {
        return Err(eyre!(
            "progress must be nonempty Markdown, at most {MAX_PROGRESS_BYTES} bytes, without NUL characters"
        ));
    }
    Ok(body)
}
