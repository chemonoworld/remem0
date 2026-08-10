use std::{collections::BTreeMap, path::Path};

use color_eyre::eyre::{Result, WrapErr, eyre};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};

use crate::{device, git_command, workspace::Workspace};

pub const DEVICE_TRAILER: &str = "Rem-Device";

const SCHEMA_VERSION: i64 = 1;
const TRAILER_VALUE_SEPARATOR: u8 = 0x1f;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DeviceHistoryInfo {
    pub commits: usize,
    pub devices: usize,
    pub undefined_commits: usize,
}

pub fn create_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(&format!(
        r#"
CREATE TABLE commit_device_meta (
  id INTEGER PRIMARY KEY CHECK (id = 1),
  schema_version INTEGER NOT NULL
);
INSERT INTO commit_device_meta (id, schema_version) VALUES (1, {SCHEMA_VERSION});

CREATE TABLE commit_devices (
  commit_id TEXT PRIMARY KEY,
  device_label TEXT NOT NULL
);
CREATE INDEX commit_devices_label_idx ON commit_devices(device_label);
"#,
    ))?;
    Ok(())
}

pub fn rebuild(conn: &Connection, workspace: &Workspace) -> Result<DeviceHistoryInfo> {
    let commits = read_reachable_commits(workspace.root())?;
    let mut statement =
        conn.prepare("INSERT INTO commit_devices (commit_id, device_label) VALUES (?1, ?2)")?;
    for commit in commits {
        statement.execute(params![commit.id, commit.device_label])?;
    }
    inspect(conn)?.ok_or_else(|| eyre!("commit device cache schema was not created"))
}

pub fn record_commit(index_path: &Path, commit_id: &str, device_label: &str) -> Result<()> {
    validate_commit_id(commit_id)?;
    if !device::is_valid_label(device_label) {
        return Err(eyre!("refusing to record invalid device label"));
    }
    let conn = Connection::open(index_path)
        .wrap_err_with(|| format!("failed to open {}", index_path.display()))?;
    if !index_has_schema(&conn)? {
        return Err(eyre!(
            "commit device cache schema is missing; run `rem rebuild`"
        ));
    }
    conn.execute(
        "INSERT OR REPLACE INTO commit_devices (commit_id, device_label) VALUES (?1, ?2)",
        params![commit_id, device_label],
    )?;
    Ok(())
}

pub fn inspect_workspace(workspace: &Workspace) -> Result<Option<DeviceHistoryInfo>> {
    let index_path = workspace.index_path();
    let conn = Connection::open_with_flags(&index_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .wrap_err_with(|| format!("failed to open {}", index_path.display()))?;
    if !index_has_schema(&conn)? {
        return Ok(None);
    }
    let cached = cached_commits(&conn)?;
    let info = summarize(&cached);
    let reachable = read_reachable_commits(workspace.root())?
        .into_iter()
        .map(|commit| (commit.id, commit.device_label))
        .collect::<BTreeMap<_, _>>();
    if cached != reachable {
        return Err(eyre!(
            "commit device cache does not match reachable Git history; run `rem rebuild`"
        ));
    }
    Ok(Some(info))
}

pub fn inspect(conn: &Connection) -> Result<Option<DeviceHistoryInfo>> {
    if !index_has_schema(conn)? {
        return Ok(None);
    }
    let commits = cached_commits(conn)?;
    Ok(Some(summarize(&commits)))
}

fn summarize(commits: &BTreeMap<String, String>) -> DeviceHistoryInfo {
    let devices = commits
        .values()
        .filter(|label| label.as_str() != device::UNDEFINED_LABEL)
        .collect::<std::collections::BTreeSet<_>>()
        .len();
    let undefined_commits = commits
        .values()
        .filter(|label| label.as_str() == device::UNDEFINED_LABEL)
        .count();
    DeviceHistoryInfo {
        commits: commits.len(),
        devices,
        undefined_commits,
    }
}

pub fn commit_has_exact_device_trailer(
    root: &Path,
    commit_id: &str,
    expected: &str,
) -> Result<bool> {
    validate_commit_id(commit_id)?;
    if !device::is_valid_label(expected) {
        return Err(eyre!("expected device label is invalid"));
    }
    let commits = read_commits(root, &["-1", commit_id])?;
    Ok(matches!(
        commits.as_slice(),
        [commit]
            if commit.id.eq_ignore_ascii_case(commit_id)
                && commit.has_canonical_trailer
                && commit.device_label == expected
    ))
}

fn index_has_schema(conn: &Connection) -> Result<bool> {
    let meta_exists = table_exists(conn, "commit_device_meta")?;
    let commits_exist = table_exists(conn, "commit_devices")?;
    if !meta_exists || !commits_exist {
        return Ok(false);
    }
    let version = conn
        .query_row(
            "SELECT schema_version FROM commit_device_meta WHERE id = 1",
            [],
            |row| row.get::<_, i64>(0),
        )
        .optional()?;
    Ok(version == Some(SCHEMA_VERSION))
}

fn table_exists(conn: &Connection, name: &str) -> Result<bool> {
    let count = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
        [name],
        |row| row.get::<_, usize>(0),
    )?;
    Ok(count == 1)
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct CommitDevice {
    id: String,
    device_label: String,
    has_canonical_trailer: bool,
}

fn read_reachable_commits(root: &Path) -> Result<Vec<CommitDevice>> {
    read_commits(root, &["--exclude=refs/replace/*", "--all"])
}

fn read_commits(root: &Path, revisions: &[&str]) -> Result<Vec<CommitDevice>> {
    // Ask Git to parse trailers and emit only hashes plus matching values. This
    // keeps rebuild output bounded even when historical commit bodies are large.
    let mut command = git_command::in_repository(root);
    command.args([
        "-c",
        "trailer.separators=:",
        "-c",
        "trailer.Rem-Device.key=Rem-Device",
        "log",
        "-z",
        "--format=%H%x00%(trailers:key=Rem-Device,only,unfold,separator=%x1f)",
    ]);
    command.args(revisions);
    let output = command
        .output()
        .wrap_err("failed to execute git log for commit device indexing")?;
    if !output.status.success() {
        return Err(eyre!(
            "git log for commit device indexing failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    parse_git_log(&output.stdout)
}

fn parse_git_log(output: &[u8]) -> Result<Vec<CommitDevice>> {
    let mut fields = output.split(|byte| *byte == 0).collect::<Vec<_>>();
    if fields.last().is_some_and(|field| field.is_empty()) {
        fields.pop();
    }
    if fields.len() % 2 != 0 {
        return Err(eyre!("git log returned a malformed commit device stream"));
    }
    fields
        .chunks_exact(2)
        .map(|fields| {
            let id = std::str::from_utf8(fields[0])
                .wrap_err("git log returned a non-UTF-8 commit id")?
                .to_string();
            validate_commit_id(&id)?;
            let trailers = fields[1]
                .split(|byte| *byte == TRAILER_VALUE_SEPARATOR)
                .collect::<Vec<_>>();
            let canonical_label = match trailers.as_slice() {
                [trailer] => parse_device_trailer(trailer),
                _ => None,
            };
            let (device_label, has_canonical_trailer) = match canonical_label {
                Some(label) => (label.to_string(), true),
                _ => (device::UNDEFINED_LABEL.to_string(), false),
            };
            Ok(CommitDevice {
                id,
                device_label,
                has_canonical_trailer,
            })
        })
        .collect()
}

fn parse_device_trailer(trailer: &[u8]) -> Option<&str> {
    let trailer = std::str::from_utf8(trailer).ok()?;
    let (key, value) = trailer.split_once(':')?;
    let value = value.trim();
    (key.eq_ignore_ascii_case(DEVICE_TRAILER) && device::is_valid_label(value)).then_some(value)
}

fn cached_commits(conn: &Connection) -> Result<BTreeMap<String, String>> {
    let mut statement =
        conn.prepare("SELECT commit_id, device_label FROM commit_devices ORDER BY commit_id")?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut commits = BTreeMap::new();
    for row in rows {
        let (commit_id, device_label) = row?;
        validate_commit_id(&commit_id).wrap_err("commit device cache contains an invalid id")?;
        if !device::is_valid_label(&device_label) {
            return Err(eyre!(
                "commit device cache contains an invalid label; run `rem rebuild`"
            ));
        }
        commits.insert(commit_id, device_label);
    }
    Ok(commits)
}

fn validate_commit_id(commit_id: &str) -> Result<()> {
    if !matches!(commit_id.len(), 40 | 64)
        || !commit_id.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(eyre!("git log returned an invalid commit id"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const LABEL: &str = "linux-00112233445566778899aabbccddeeff";

    #[test]
    fn parser_classifies_legacy_invalid_and_ambiguous_commits_as_undefined() {
        let log = format!(
            "{id1}\0\0{id2}\0Rem-Device: {LABEL}\0{id3}\0Rem-Device: raw hardware id\0{id4}\0Rem-Device: {LABEL}\u{1f}Rem-Device: {LABEL}\0",
            id1 = "1".repeat(40),
            id2 = "2".repeat(40),
            id3 = "3".repeat(40),
            id4 = "4".repeat(40),
        );
        let commits = parse_git_log(log.as_bytes()).unwrap();
        assert_eq!(commits.len(), 4);
        assert_eq!(commits[0].device_label, device::UNDEFINED_LABEL);
        assert!(!commits[0].has_canonical_trailer);
        assert_eq!(commits[1].device_label, LABEL);
        assert!(commits[1].has_canonical_trailer);
        assert_eq!(commits[2].device_label, device::UNDEFINED_LABEL);
        assert!(!commits[2].has_canonical_trailer);
        assert_eq!(commits[3].device_label, device::UNDEFINED_LABEL);
        assert!(!commits[3].has_canonical_trailer);
    }

    #[test]
    fn explicit_undefined_is_distinct_from_missing_or_ambiguous_attribution() {
        let log = format!(
            "{id1}\0Rem-Device: UNDEFINED\0{id2}\0\0{id3}\0Rem-Device: UNDEFINED\u{1f}Rem-Device: UNDEFINED\0",
            id1 = "1".repeat(40),
            id2 = "2".repeat(40),
            id3 = "3".repeat(40),
        );
        let commits = parse_git_log(log.as_bytes()).unwrap();
        assert!(commits[0].has_canonical_trailer);
        assert_eq!(commits[0].device_label, device::UNDEFINED_LABEL);
        assert!(!commits[1].has_canonical_trailer);
        assert!(!commits[2].has_canonical_trailer);
    }

    #[test]
    fn empty_duplicate_values_cannot_collapse_into_one_canonical_trailer() {
        let log = format!(
            "{id1}\0Rem-Device: {LABEL}\u{1f}Rem-Device: \0{id2}\0Rem-Device: \u{1f}Rem-Device: {LABEL}\0",
            id1 = "1".repeat(40),
            id2 = "2".repeat(40),
        );
        let commits = parse_git_log(log.as_bytes()).unwrap();
        assert_eq!(commits.len(), 2);
        for commit in commits {
            assert_eq!(commit.device_label, device::UNDEFINED_LABEL);
            assert!(!commit.has_canonical_trailer);
        }
    }

    #[test]
    fn parser_rejects_malformed_streams_and_ids_without_panicking() {
        assert!(parse_git_log(b"not-a-paired-stream").is_err());
        assert!(parse_git_log(format!("{}\0{LABEL}\0", "1".repeat(39)).as_bytes()).is_err());
        assert!(parse_git_log(format!("{}g\0{LABEL}\0", "1".repeat(39)).as_bytes()).is_err());
        assert!(
            parse_git_log(format!("{}\0{LABEL}\0dangling\0", "1".repeat(40)).as_bytes()).is_err()
        );
        assert!(parse_git_log(b"").unwrap().is_empty());

        let mut invalid_utf8_label = format!("{}\0Rem-Device: ", "1".repeat(64)).into_bytes();
        invalid_utf8_label.extend_from_slice(&[0xff, 0xfe, 0]);
        let parsed = parse_git_log(&invalid_utf8_label).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].device_label, device::UNDEFINED_LABEL);
        assert!(!parsed[0].has_canonical_trailer);
    }

    #[test]
    fn inspection_rejects_corrupt_ids_labels_and_column_types() {
        let conn = Connection::open_in_memory().unwrap();
        create_schema(&conn).unwrap();
        conn.execute(
            "INSERT INTO commit_devices (commit_id, device_label) VALUES (?1, ?2)",
            params!["not-an-object-id", LABEL],
        )
        .unwrap();
        assert!(
            inspect(&conn)
                .unwrap_err()
                .to_string()
                .contains("invalid id")
        );

        conn.execute("DELETE FROM commit_devices", []).unwrap();
        conn.execute(
            "INSERT INTO commit_devices (commit_id, device_label) VALUES (?1, ?2)",
            params!["1".repeat(40), "linux-not-valid"],
        )
        .unwrap();
        assert!(
            inspect(&conn)
                .unwrap_err()
                .to_string()
                .contains("invalid label")
        );

        conn.execute("DELETE FROM commit_devices", []).unwrap();
        conn.execute(
            "INSERT INTO commit_devices (commit_id, device_label) VALUES (?1, 7)",
            ["1".repeat(40)],
        )
        .unwrap();
        assert!(inspect(&conn).is_err());
    }

    #[test]
    fn schema_inspection_counts_known_and_undefined_devices() {
        let conn = Connection::open_in_memory().unwrap();
        create_schema(&conn).unwrap();
        conn.execute(
            "INSERT INTO commit_devices (commit_id, device_label) VALUES (?1, ?2), (?3, ?4), (?5, ?6)",
            params!["1".repeat(40), LABEL, "2".repeat(40), LABEL, "3".repeat(40), device::UNDEFINED_LABEL],
        )
        .unwrap();
        assert_eq!(
            inspect(&conn).unwrap(),
            Some(DeviceHistoryInfo {
                commits: 3,
                devices: 1,
                undefined_commits: 1,
            })
        );
    }
}
