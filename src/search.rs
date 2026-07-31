use std::{
    collections::{BTreeMap, BTreeSet},
    fmt, fs,
    path::{Path, PathBuf},
};

use clap::ValueEnum;
use color_eyre::eyre::{Result, WrapErr, eyre};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::{memory, output, semantic, vector, workspace::Workspace};

const SEARCH_SCHEMA_VERSION: i64 = 1;
const SEARCH_LIMIT: usize = 50;
const RRF_K: f64 = 60.0;
const SOURCE_ORDER: [&str; 3] = ["grep", "bm25", "vector"];

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum SearchMode {
    Auto,
    Grep,
    Bm25,
    Vector,
    All,
}

impl SearchMode {
    pub fn parse_config_value(value: &str) -> Result<Self> {
        match value.trim() {
            "auto" => Ok(Self::Auto),
            "grep" => Ok(Self::Grep),
            "bm25" => Ok(Self::Bm25),
            "vector" => Ok(Self::Vector),
            "all" => Ok(Self::All),
            other => Err(eyre!(
                "invalid search mode {other:?}; expected auto, grep, bm25, vector, or all"
            )),
        }
    }
}

impl fmt::Display for SearchMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Auto => f.write_str("auto"),
            Self::Grep => f.write_str("grep"),
            Self::Bm25 => f.write_str("bm25"),
            Self::Vector => f.write_str("vector"),
            Self::All => f.write_str("all"),
        }
    }
}

#[derive(Clone, Debug)]
pub struct SearchResult {
    pub id: String,
    pub memory_type: String,
    pub title: String,
    pub path: String,
    pub source: String,
    pub score: f64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SearchIndexInfo {
    pub active_documents: usize,
}

pub fn create_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(&format!(
        r#"
CREATE TABLE search_meta (
  id INTEGER PRIMARY KEY CHECK (id = 1),
  schema_version INTEGER NOT NULL
);

INSERT INTO search_meta (id, schema_version) VALUES (1, {SEARCH_SCHEMA_VERSION});

CREATE VIRTUAL TABLE memories_fts USING fts5(
  id UNINDEXED,
  title,
  body,
  tags,
  scope,
  kind
);
"#
    ))?;
    Ok(())
}

pub fn insert_fts(conn: &Connection, memory: &memory::Memory) -> Result<()> {
    if memory.metadata.status != memory::MemoryStatus::Active {
        return Ok(());
    }
    conn.execute(
        "INSERT INTO memories_fts (id, title, body, tags, scope, kind)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            &memory.metadata.id,
            memory.title(),
            &memory.body,
            memory.metadata.tags.join(" "),
            memory.metadata.scope.to_string(),
            memory.metadata.kind.to_string(),
        ],
    )?;
    Ok(())
}

pub fn index_has_search_schema(conn: &Connection) -> Result<bool> {
    if !table_exists(conn, "search_meta")?
        || !table_exists(conn, "memories")?
        || !table_exists(conn, "memories_fts")?
    {
        return Ok(false);
    }

    let version = conn
        .query_row(
            "SELECT schema_version FROM search_meta WHERE id = 1",
            [],
            |row| row.get::<_, i64>(0),
        )
        .optional()?;
    Ok(version == Some(SEARCH_SCHEMA_VERSION))
}

/// Performs the full BM25 cache integrity scan used by maintenance commands.
/// Search queries intentionally use the bounded schema check above so each
/// query does not have to scan the complete active-memory and FTS ID sets.
pub fn inspect(conn: &Connection) -> Result<Option<SearchIndexInfo>> {
    let has_schema = index_has_search_schema(conn).map_err(search_inspection_error)?;
    if !has_schema {
        return Ok(None);
    }

    let active_ids = load_active_memory_ids(conn).map_err(search_inspection_error)?;
    let (fts_counts, null_fts_ids) = load_fts_id_counts(conn).map_err(search_inspection_error)?;
    let missing = active_ids
        .iter()
        .filter(|id| !fts_counts.contains_key(*id))
        .cloned()
        .collect::<Vec<_>>();
    let unexpected = fts_counts
        .keys()
        .filter(|id| !active_ids.contains(*id))
        .cloned()
        .collect::<Vec<_>>();
    let duplicates = fts_counts
        .iter()
        .filter(|(_, count)| **count != 1)
        .map(|(id, count)| format!("{id:?} x{count}"))
        .collect::<Vec<_>>();

    if !missing.is_empty() || !unexpected.is_empty() || !duplicates.is_empty() || null_fts_ids != 0
    {
        let mut problems = Vec::new();
        if !missing.is_empty() {
            problems.push(format!(
                "missing={} [{}]",
                missing.len(),
                summarize_values(&missing)
            ));
        }
        if !unexpected.is_empty() {
            problems.push(format!(
                "unexpected={} [{}]",
                unexpected.len(),
                summarize_values(&unexpected)
            ));
        }
        if !duplicates.is_empty() {
            problems.push(format!(
                "duplicate={} [{}]",
                duplicates.len(),
                summarize_preformatted_values(&duplicates)
            ));
        }
        if null_fts_ids != 0 {
            problems.push(format!("null_id_rows={null_fts_ids}"));
        }
        return Err(eyre!(
            "BM25 cache ID integrity mismatch: {}; run `rem rebuild`",
            problems.join("; ")
        ));
    }

    Ok(Some(SearchIndexInfo {
        active_documents: active_ids.len(),
    }))
}

pub fn search(workspace: &Workspace, query: &str, mode: SearchMode) -> Result<Vec<SearchResult>> {
    if query.trim().is_empty() {
        return Err(eyre!("search query cannot be empty"));
    }

    match mode {
        SearchMode::Grep => grep(workspace, query),
        SearchMode::Bm25 => bm25(workspace, query),
        SearchMode::Vector => vector_search(workspace, query),
        SearchMode::Auto => Ok(fuse_ranked(vec![
            grep(workspace, query)?,
            bm25_if_indexed(workspace, query),
        ])),
        SearchMode::All => {
            let grep = grep(workspace, query)?;
            if !workspace.index_path().is_file() {
                output::warning(format!(
                    "search index is missing at {}; run `rem rebuild`",
                    workspace.index_path().display()
                ));
                Ok(fuse_ranked(vec![grep]))
            } else {
                Ok(fuse_ranked(vec![
                    grep,
                    bm25_if_indexed(workspace, query),
                    vector_if_indexed(workspace, query),
                ]))
            }
        }
    }
}

pub fn facts(workspace: &Workspace, query: semantic::FactQuery) -> Result<Vec<semantic::FactRow>> {
    if !workspace.index_path().is_file() {
        return Err(eyre!(
            "semantic index does not exist; run `rem rebuild` before `rem facts`"
        ));
    }
    let conn = open_index_readonly(&workspace.index_path())?;
    if !semantic::index_has_semantic_schema(&conn)? {
        return Err(eyre!(
            "semantic index schema is missing; run `rem rebuild` to refresh the cache"
        ));
    }
    semantic::query_facts(&conn, &query)
}

fn grep(workspace: &Workspace, query: &str) -> Result<Vec<SearchResult>> {
    let needle = query.to_lowercase();
    let mut winners = BTreeMap::<String, memory::Memory>::new();
    for path in grep_memory_paths(workspace)? {
        let candidate = match memory::read_memory(&path) {
            Ok(memory) => memory,
            Err(err) => {
                output::warning(format!("{}: {err}", path.display()));
                continue;
            }
        };
        let id = candidate.metadata.id.clone();
        if let Some(existing) = winners.get(&id) {
            if memory::effective_priority(&candidate) < memory::effective_priority(existing) {
                winners.insert(id, candidate);
            }
        } else {
            winners.insert(id, candidate);
        }
    }

    let mut results = Vec::new();
    for memory in winners.into_values() {
        if memory.metadata.status != memory::MemoryStatus::Active {
            continue;
        }
        let path = memory
            .path
            .as_ref()
            .ok_or_else(|| eyre!("indexed memory {} has no path", memory.metadata.id))?;
        let haystack = format!(
            "{}\n{}\n{}",
            memory.title(),
            memory.body,
            memory.metadata.tags.join(" ")
        )
        .to_lowercase();
        let score = haystack.matches(&needle).count() as f64;
        let score = if score > 0.0 {
            score
        } else if fs::read_to_string(path)
            .unwrap_or_default()
            .to_lowercase()
            .contains(&needle)
        {
            1.0
        } else {
            continue;
        };
        results.push(SearchResult {
            id: memory.metadata.id.clone(),
            memory_type: memory.metadata.memory_type.to_string(),
            title: memory.title(),
            path: path.display().to_string(),
            source: "grep".to_string(),
            score,
        });
    }
    sort_and_limit(&mut results);
    Ok(results)
}

fn grep_memory_paths(workspace: &Workspace) -> Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for dir in [workspace.short_dir(), workspace.long_dir()] {
        let metadata = match fs::symlink_metadata(&dir) {
            Ok(metadata) => metadata,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => {
                return Err(err).wrap_err_with(|| format!("failed to inspect {}", dir.display()));
            }
        };
        if metadata.file_type().is_symlink() {
            return Err(eyre!(
                "refusing to search symlinked memory directory {}",
                dir.display()
            ));
        }
        if !metadata.is_dir() {
            return Err(eyre!("memory path {} must be a directory", dir.display()));
        }

        let mut directory_paths = Vec::new();
        for entry in
            fs::read_dir(&dir).wrap_err_with(|| format!("failed to read {}", dir.display()))?
        {
            let path = entry?.path();
            if path.extension().is_none_or(|extension| extension != "md") {
                continue;
            }
            let metadata = match fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(err) => {
                    output::warning(format!("{}: {err}", path.display()));
                    continue;
                }
            };
            if metadata.file_type().is_symlink() {
                output::warning(format!(
                    "{}: refusing to search a symlinked memory file",
                    path.display()
                ));
                continue;
            }
            if !metadata.is_file() {
                output::warning(format!(
                    "{}: memory path is not a regular file",
                    path.display()
                ));
                continue;
            }
            directory_paths.push(path);
        }
        directory_paths.sort();
        paths.extend(directory_paths);
    }
    Ok(paths)
}

fn bm25_if_indexed(workspace: &Workspace, query: &str) -> Vec<SearchResult> {
    optional_indexed_search(workspace, "BM25", || bm25(workspace, query))
}

fn vector_if_indexed(workspace: &Workspace, query: &str) -> Vec<SearchResult> {
    optional_indexed_search(workspace, "vector", || vector_search(workspace, query))
}

fn optional_indexed_search(
    workspace: &Workspace,
    source: &str,
    search: impl FnOnce() -> Result<Vec<SearchResult>>,
) -> Vec<SearchResult> {
    if !workspace.index_path().is_file() {
        return Vec::new();
    }
    match search() {
        Ok(results) => results,
        Err(err) => {
            let advice = if err.to_string().contains("rem rebuild") {
                ""
            } else {
                "; run `rem rebuild`"
            };
            output::warning(format!(
                "{}: {source} search unavailable: {err}{advice}",
                workspace.index_path().display(),
            ));
            Vec::new()
        }
    }
}

fn bm25(workspace: &Workspace, query: &str) -> Result<Vec<SearchResult>> {
    if !workspace.index_path().is_file() {
        return Err(eyre!(
            "search index does not exist; run `rem rebuild` before BM25 search"
        ));
    }
    let conn = open_index_readonly(&workspace.index_path())?;
    if !index_has_search_schema(&conn)? {
        return Err(eyre!(
            "BM25 search cache schema is missing or stale; run `rem rebuild`"
        ));
    }
    let Some(fts_query) = sanitize_fts_query(query) else {
        return Ok(Vec::new());
    };
    let mut stmt = conn.prepare(
        "SELECT m.id, m.memory_type, m.title, m.path,
                bm25(memories_fts, 0.0, 5.0, 1.0, 3.0, 0.5, 0.5) AS score
         FROM memories_fts
         JOIN memories m ON m.id = memories_fts.id
         WHERE memories_fts MATCH ?1 AND m.status = 'active'
         ORDER BY score ASC, m.id ASC
         LIMIT 50",
    )?;
    let rows = stmt.query_map(params![fts_query], |row| {
        let raw_score = row.get::<_, f64>(4)?;
        Ok(SearchResult {
            id: row.get(0)?,
            memory_type: row.get(1)?,
            title: row.get(2)?,
            path: row.get(3)?,
            source: "bm25".to_string(),
            score: if raw_score.is_finite() {
                (-raw_score).max(0.0)
            } else {
                0.0
            },
        })
    })?;

    let mut results = rows.collect::<rusqlite::Result<Vec<_>>>()?;
    normalize_bm25_scores(&mut results);
    Ok(results)
}

fn vector_search(workspace: &Workspace, query: &str) -> Result<Vec<SearchResult>> {
    if !workspace.index_path().is_file() {
        return Err(eyre!(
            "search index does not exist; run `rem rebuild` before vector search"
        ));
    }
    let conn = open_index_readonly(&workspace.index_path())?;
    let mut results = vector::search(&conn, query)?
        .into_iter()
        .filter(|hit| hit.score.is_finite() && hit.score > 0.0)
        .map(|hit| SearchResult {
            id: hit.id,
            memory_type: hit.memory_type,
            title: hit.title,
            path: hit.path,
            source: "vector".to_string(),
            score: hit.score,
        })
        .collect::<Vec<_>>();
    sort_and_limit(&mut results);
    Ok(results)
}

fn open_index_readonly(path: &Path) -> Result<Connection> {
    Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .wrap_err_with(|| format!("failed to open search index {} read-only", path.display()))
}

fn normalize_bm25_scores(results: &mut [SearchResult]) {
    let maximum = results
        .iter()
        .map(|result| result.score)
        .filter(|score| score.is_finite())
        .fold(0.0_f64, f64::max);
    if maximum > 0.0 {
        for result in results {
            result.score = (result.score / maximum).clamp(0.0, 1.0);
        }
    } else {
        for (index, result) in results.iter_mut().enumerate() {
            result.score = 1.0 / (index + 1) as f64;
        }
    }
}

fn fuse_ranked(result_sets: Vec<Vec<SearchResult>>) -> Vec<SearchResult> {
    let mut by_id = BTreeMap::<String, (SearchResult, BTreeSet<String>)>::new();
    for results in result_sets {
        let mut seen = BTreeSet::new();
        for (index, result) in results.into_iter().take(SEARCH_LIMIT).enumerate() {
            if !seen.insert(result.id.clone()) {
                continue;
            }
            let source = result.source.clone();
            let contribution = (RRF_K + 1.0) / (RRF_K + index as f64 + 1.0);
            if let Some((existing, sources)) = by_id.get_mut(&result.id) {
                existing.score += contribution;
                sources.insert(source);
            } else {
                let mut sources = BTreeSet::new();
                sources.insert(source);
                let mut result = result;
                result.score = contribution;
                by_id.insert(result.id.clone(), (result, sources));
            }
        }
    }

    let mut results = by_id
        .into_values()
        .map(|(mut result, sources)| {
            result.source = SOURCE_ORDER
                .into_iter()
                .filter(|source| sources.contains(*source))
                .collect::<Vec<_>>()
                .join(",");
            result
        })
        .collect::<Vec<_>>();
    sort_and_limit(&mut results);
    results
}

fn sort_and_limit(results: &mut Vec<SearchResult>) {
    results.sort_by(|left, right| {
        right
            .score
            .total_cmp(&left.score)
            .then(left.id.cmp(&right.id))
    });
    results.truncate(SEARCH_LIMIT);
}

fn load_active_memory_ids(conn: &Connection) -> rusqlite::Result<BTreeSet<String>> {
    let mut statement =
        conn.prepare("SELECT id FROM memories WHERE status = 'active' ORDER BY id ASC")?;
    statement
        .query_map([], |row| row.get::<_, String>(0))?
        .collect()
}

fn load_fts_id_counts(conn: &Connection) -> rusqlite::Result<(BTreeMap<String, i64>, i64)> {
    let mut statement =
        conn.prepare("SELECT id, COUNT(*) FROM memories_fts GROUP BY id ORDER BY id ASC")?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, Option<String>>(0)?, row.get::<_, i64>(1)?))
    })?;
    let mut counts = BTreeMap::new();
    let mut null_ids = 0_i64;
    for row in rows {
        let (id, count) = row?;
        if let Some(id) = id {
            counts.insert(id, count);
        } else {
            null_ids += count;
        }
    }
    Ok((counts, null_ids))
}

fn search_inspection_error(error: impl fmt::Display) -> color_eyre::Report {
    eyre!("BM25 cache inspection failed: {error}; run `rem rebuild`")
}

fn summarize_values(values: &[String]) -> String {
    const DISPLAY_LIMIT: usize = 5;
    let mut summary = values
        .iter()
        .take(DISPLAY_LIMIT)
        .map(|value| format!("{value:?}"))
        .collect::<Vec<_>>()
        .join(", ");
    if values.len() > DISPLAY_LIMIT {
        summary.push_str(&format!(", ... +{}", values.len() - DISPLAY_LIMIT));
    }
    summary
}

fn summarize_preformatted_values(values: &[String]) -> String {
    const DISPLAY_LIMIT: usize = 5;
    let mut summary = values
        .iter()
        .take(DISPLAY_LIMIT)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    if values.len() > DISPLAY_LIMIT {
        summary.push_str(&format!(", ... +{}", values.len() - DISPLAY_LIMIT));
    }
    summary
}

fn table_exists(conn: &Connection, table: &str) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
            [table],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

fn sanitize_fts_query(query: &str) -> Option<String> {
    let mut terms = Vec::new();
    let mut current = String::new();
    for ch in query.chars() {
        if ch.is_alphanumeric() || ch == '_' {
            current.push(ch);
        } else if !current.is_empty() {
            terms.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        terms.push(current);
    }

    if terms.is_empty() {
        None
    } else {
        Some(
            terms
                .into_iter()
                .map(|term| format!("\"{term}\""))
                .collect::<Vec<_>>()
                .join(" AND "),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(id: &str, source: &str, score: f64) -> SearchResult {
        SearchResult {
            id: id.to_string(),
            memory_type: "long".to_string(),
            title: id.to_string(),
            path: format!("/{id}.md"),
            source: source.to_string(),
            score,
        }
    }

    fn inspection_fixture(memories: &[(&str, &str)], fts_ids: &[Option<&str>]) -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE memories (
               id TEXT PRIMARY KEY,
               status TEXT NOT NULL
             );",
        )
        .unwrap();
        create_schema(&conn).unwrap();
        for (id, status) in memories {
            conn.execute(
                "INSERT INTO memories (id, status) VALUES (?1, ?2)",
                params![id, status],
            )
            .unwrap();
        }
        for id in fts_ids {
            conn.execute(
                "INSERT INTO memories_fts (id, title, body, tags, scope, kind)
                 VALUES (?1, 'title', 'body', '', 'project', 'note')",
                params![id],
            )
            .unwrap();
        }
        conn
    }

    #[test]
    fn bm25_normalization_preserves_tiny_score_differences() {
        let mut results = vec![result("a", "bm25", 2.0e-6), result("b", "bm25", 1.0e-6)];
        normalize_bm25_scores(&mut results);
        assert_eq!(results[0].score, 1.0);
        assert_eq!(results[1].score, 0.5);
    }

    #[test]
    fn rrf_uses_canonical_sources_and_deduplicates_each_backend() {
        let results = fuse_ranked(vec![
            vec![result("a", "grep", 99.0), result("a", "grep", 1.0)],
            vec![result("a", "bm25", 0.1)],
            vec![result("a", "vector", 0.9)],
        ]);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].source, "grep,bm25,vector");
        assert_eq!(results[0].score, 3.0);
    }

    #[test]
    fn fts_sanitization_uses_literal_all_term_queries() {
        assert_eq!(
            sanitize_fts_query("foo-bar OR baz"),
            Some("\"foo\" AND \"bar\" AND \"OR\" AND \"baz\"".to_string())
        );
        assert_eq!(sanitize_fts_query("!!!"), None);
    }

    #[test]
    fn search_inspection_accepts_exact_active_id_multiset_only() {
        let conn = inspection_fixture(
            &[
                ("active-a", "active"),
                ("active-b", "active"),
                ("old", "archived"),
            ],
            &[Some("active-a"), Some("active-b")],
        );

        assert_eq!(
            inspect(&conn).unwrap(),
            Some(SearchIndexInfo {
                active_documents: 2
            })
        );
    }

    #[test]
    fn search_inspection_detects_equal_count_missing_and_unexpected_ids() {
        let conn = inspection_fixture(
            &[("active-a", "active"), ("active-b", "active")],
            &[Some("active-b"), Some("unexpected")],
        );

        let error = inspect(&conn).unwrap_err().to_string();
        assert!(error.contains("missing=1 [\"active-a\"]"), "{error}");
        assert!(error.contains("unexpected=1 [\"unexpected\"]"), "{error}");
        assert!(error.contains("rem rebuild"), "{error}");
    }

    #[test]
    fn search_inspection_detects_duplicate_and_null_fts_ids() {
        let duplicate =
            inspection_fixture(&[("active", "active")], &[Some("active"), Some("active")]);
        let error = inspect(&duplicate).unwrap_err().to_string();
        assert!(error.contains("duplicate=1 [\"active\" x2]"), "{error}");
        assert!(error.contains("rem rebuild"), "{error}");

        let null = inspection_fixture(&[], &[None]);
        let error = inspect(&null).unwrap_err().to_string();
        assert!(error.contains("null_id_rows=1"), "{error}");
        assert!(error.contains("rem rebuild"), "{error}");
    }
}
