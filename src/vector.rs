use std::collections::BTreeMap;

use caseless::Caseless;
use color_eyre::eyre::{Result, WrapErr, eyre};
use rusqlite::{Connection, OptionalExtension, params};
use unicode_normalization::UnicodeNormalization;

use crate::memory::{self, MemoryStatus};

pub const VECTOR_SCHEMA_VERSION: i64 = 1;
pub const VECTOR_TOKENIZER_VERSION: &str = "nfkc-casefold-word-bigram-char-v2";
pub const VECTOR_RESULT_LIMIT: usize = 50;
pub const MAX_VECTOR_QUERY_BYTES: usize = 16 * 1024;

const WORD_WEIGHT: f64 = 1.0;
const BIGRAM_WEIGHT: f64 = 1.25;
const CHARACTER_NGRAM_WEIGHT: f64 = 0.35;
const TITLE_WEIGHT: f64 = 3.0;
const TAG_WEIGHT: f64 = 2.0;
const BODY_WEIGHT: f64 = 1.0;

// These bounds keep generated or minified content from turning a rebuild into
// an unbounded allocation. They are deliberately far above ordinary notes.
const MAX_TOKEN_SCALARS: usize = 128;
const MAX_QUERY_TOKENS: usize = 8_192;
const MAX_QUERY_UNIQUE_FEATURES: usize = 65_536;
const MAX_DOCUMENT_TOKENS: usize = 100_000;
const MAX_DOCUMENT_UNIQUE_FEATURES: usize = 250_000;

const REQUIRED_TABLES: [&str; 4] = [
    "vector_meta",
    "vector_terms",
    "vector_documents",
    "vector_postings",
];

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VectorBuildReport {
    pub active_documents: usize,
    pub terms: usize,
    pub postings: usize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VectorIndexInfo {
    pub schema_version: i64,
    pub tokenizer_version: String,
    pub active_documents: usize,
    pub terms: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct VectorHit {
    pub id: String,
    pub memory_type: String,
    pub title: String,
    pub path: String,
    pub score: f64,
}

#[derive(Clone, Copy)]
struct FeatureLimits {
    max_tokens: usize,
    max_unique_features: usize,
}

struct FeatureAccumulator {
    features: BTreeMap<String, f64>,
    token_count: usize,
    limits: FeatureLimits,
    context: String,
}

struct PreparedDocument {
    id: String,
    memory_type: String,
    title: String,
    path: String,
    features: BTreeMap<String, f64>,
}

pub fn create_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        r#"
CREATE TABLE IF NOT EXISTS vector_meta (
  singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
  schema_version INTEGER NOT NULL,
  tokenizer_version TEXT NOT NULL,
  active_documents INTEGER NOT NULL CHECK (active_documents >= 0),
  terms INTEGER NOT NULL CHECK (terms >= 0)
);

CREATE TABLE IF NOT EXISTS vector_terms (
  feature TEXT PRIMARY KEY,
  document_frequency INTEGER NOT NULL CHECK (document_frequency > 0),
  inverse_document_frequency REAL NOT NULL CHECK (inverse_document_frequency > 0.0)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS vector_documents (
  memory_id TEXT PRIMARY KEY,
  memory_type TEXT NOT NULL,
  title TEXT NOT NULL,
  path TEXT NOT NULL,
  norm REAL NOT NULL CHECK (norm >= 0.0)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS vector_postings (
  feature TEXT NOT NULL,
  memory_id TEXT NOT NULL,
  weight REAL NOT NULL CHECK (weight > 0.0),
  PRIMARY KEY (feature, memory_id)
) WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS vector_postings_memory_id
ON vector_postings(memory_id);
"#,
    )
    .wrap_err("failed to create vector index schema")?;
    Ok(())
}

pub fn rebuild(conn: &Connection, memories: &[memory::Memory]) -> Result<VectorBuildReport> {
    require_schema_tables(conn)?;

    let mut active = memories
        .iter()
        .filter(|memory| memory.metadata.status == MemoryStatus::Active)
        .collect::<Vec<_>>();
    active.sort_by(|left, right| left.metadata.id.cmp(&right.metadata.id));

    for pair in active.windows(2) {
        if pair[0].metadata.id == pair[1].metadata.id {
            return Err(eyre!(
                "duplicate active memory id {:?} while rebuilding vector index",
                pair[0].metadata.id
            ));
        }
    }

    let mut documents = Vec::with_capacity(active.len());
    let mut document_frequencies = BTreeMap::<String, usize>::new();
    for memory in active {
        let document = prepare_document(memory)?;
        for feature in document.features.keys() {
            *document_frequencies.entry(feature.clone()).or_default() += 1;
        }
        documents.push(document);
    }

    let active_documents = documents.len();
    let active_documents_f64 = active_documents as f64;
    let mut inverse_document_frequencies = BTreeMap::<String, f64>::new();
    for (feature, document_frequency) in &document_frequencies {
        let idf = ((active_documents_f64 + 1.0) / (*document_frequency as f64 + 1.0)).ln() + 1.0;
        if !idf.is_finite() || idf <= 0.0 {
            return Err(eyre!(
                "vector index produced an invalid inverse document frequency for {feature:?}"
            ));
        }
        inverse_document_frequencies.insert(feature.clone(), idf);
    }

    let transaction = conn
        .unchecked_transaction()
        .wrap_err("failed to start vector index rebuild")?;
    transaction.execute_batch(
        "DELETE FROM vector_postings;
         DELETE FROM vector_documents;
         DELETE FROM vector_terms;
         DELETE FROM vector_meta;",
    )?;

    {
        let mut insert_term = transaction.prepare(
            "INSERT INTO vector_terms
             (feature, document_frequency, inverse_document_frequency)
             VALUES (?1, ?2, ?3)",
        )?;
        for (feature, document_frequency) in &document_frequencies {
            let idf = inverse_document_frequencies
                .get(feature)
                .copied()
                .ok_or_else(|| eyre!("missing vector IDF for {feature:?}"))?;
            insert_term.execute(params![feature, usize_to_i64(*document_frequency)?, idf])?;
        }
    }

    let mut postings = 0usize;
    {
        let mut insert_document = transaction.prepare(
            "INSERT INTO vector_documents
             (memory_id, memory_type, title, path, norm)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )?;
        let mut insert_posting = transaction.prepare(
            "INSERT INTO vector_postings (feature, memory_id, weight)
             VALUES (?1, ?2, ?3)",
        )?;

        for document in documents {
            let mut weighted_features = Vec::with_capacity(document.features.len());
            let mut squared_norm = 0.0;
            for (feature, raw_frequency) in document.features {
                let idf = inverse_document_frequencies
                    .get(&feature)
                    .copied()
                    .ok_or_else(|| eyre!("missing vector IDF for {feature:?}"))?;
                let weight = raw_frequency.ln_1p() * idf;
                if !weight.is_finite() || weight <= 0.0 {
                    return Err(eyre!(
                        "vector index produced an invalid weight for {feature:?}"
                    ));
                }
                squared_norm += weight * weight;
                weighted_features.push((feature, weight));
            }

            let norm = squared_norm.sqrt();
            if !norm.is_finite() || norm < 0.0 {
                return Err(eyre!(
                    "vector index produced an invalid norm for memory {:?}",
                    document.id
                ));
            }
            insert_document.execute(params![
                &document.id,
                &document.memory_type,
                &document.title,
                &document.path,
                norm,
            ])?;
            for (feature, weight) in weighted_features {
                insert_posting.execute(params![feature, &document.id, weight])?;
                postings += 1;
            }
        }
    }

    transaction.execute(
        "INSERT INTO vector_meta
         (singleton, schema_version, tokenizer_version, active_documents, terms)
         VALUES (1, ?1, ?2, ?3, ?4)",
        params![
            VECTOR_SCHEMA_VERSION,
            VECTOR_TOKENIZER_VERSION,
            usize_to_i64(active_documents)?,
            usize_to_i64(document_frequencies.len())?,
        ],
    )?;
    transaction
        .commit()
        .wrap_err("failed to commit vector index rebuild")?;

    Ok(VectorBuildReport {
        active_documents,
        terms: document_frequencies.len(),
        postings,
    })
}

pub fn search(conn: &Connection, query: &str) -> Result<Vec<VectorHit>> {
    if query.trim().is_empty() {
        return Err(eyre!("vector search query cannot be empty"));
    }
    if query.len() > MAX_VECTOR_QUERY_BYTES {
        return Err(eyre!(
            "vector search query is too large: {} bytes; maximum is {} bytes",
            query.len(),
            MAX_VECTOR_QUERY_BYTES
        ));
    }

    if read_index_info(conn)?.is_none() {
        return Err(missing_index_error());
    }

    let mut accumulator = FeatureAccumulator::new(
        FeatureLimits {
            max_tokens: MAX_QUERY_TOKENS,
            max_unique_features: MAX_QUERY_UNIQUE_FEATURES,
        },
        "vector search query",
    );
    accumulator.add_text(query, 1.0)?;
    if accumulator.features.is_empty() {
        return Ok(Vec::new());
    }

    let mut query_weights = Vec::<(String, f64)>::new();
    {
        let mut lookup = conn
            .prepare(
                "SELECT inverse_document_frequency
                 FROM vector_terms WHERE feature = ?1",
            )
            .map_err(index_query_error)?;
        for (feature, raw_frequency) in accumulator.features {
            let idf = lookup
                .query_row(params![&feature], |row| row.get::<_, f64>(0))
                .optional()
                .map_err(index_query_error)?;
            let Some(idf) = idf else {
                continue;
            };
            if !idf.is_finite() || idf <= 0.0 {
                return Err(corrupt_index_error(format!(
                    "invalid inverse document frequency for {feature:?}"
                )));
            }
            let weight = raw_frequency.ln_1p() * idf;
            if !weight.is_finite() || weight <= 0.0 {
                return Err(eyre!(
                    "vector search produced an invalid query weight for {feature:?}"
                ));
            }
            query_weights.push((feature, weight));
        }
    }
    if query_weights.is_empty() {
        return Ok(Vec::new());
    }

    let squared_query_norm = query_weights
        .iter()
        .map(|(_, weight)| weight * weight)
        .sum::<f64>();
    let query_norm = squared_query_norm.sqrt();
    if !query_norm.is_finite() || query_norm <= 0.0 {
        return Err(eyre!("vector search produced an invalid query norm"));
    }

    let mut dot_products = BTreeMap::<String, f64>::new();
    {
        let mut postings = conn
            .prepare(
                "SELECT memory_id, weight
                 FROM vector_postings
                 WHERE feature = ?1
                 ORDER BY memory_id ASC",
            )
            .map_err(index_query_error)?;
        for (feature, query_weight) in &query_weights {
            let rows = postings
                .query_map(params![feature], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, f64>(1)?))
                })
                .map_err(index_query_error)?;
            for row in rows {
                let (memory_id, document_weight) = row.map_err(index_query_error)?;
                if !document_weight.is_finite() || document_weight <= 0.0 {
                    return Err(corrupt_index_error(format!(
                        "invalid posting weight for memory {memory_id:?}"
                    )));
                }
                let dot_product = dot_products.entry(memory_id).or_default();
                *dot_product += query_weight * document_weight;
                if !dot_product.is_finite() {
                    return Err(corrupt_index_error(
                        "non-finite vector dot product".to_string(),
                    ));
                }
            }
        }
    }

    let mut hits = Vec::with_capacity(dot_products.len());
    let mut lookup_document = conn
        .prepare(
            "SELECT memory_type, title, path, norm
             FROM vector_documents WHERE memory_id = ?1",
        )
        .map_err(index_query_error)?;
    for (memory_id, dot_product) in dot_products {
        let document = lookup_document
            .query_row(params![&memory_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, f64>(3)?,
                ))
            })
            .optional()
            .map_err(index_query_error)?
            .ok_or_else(|| {
                corrupt_index_error(format!("posting references missing memory {memory_id:?}"))
            })?;
        let (memory_type, title, path, document_norm) = document;
        if !document_norm.is_finite() || document_norm <= 0.0 {
            return Err(corrupt_index_error(format!(
                "invalid norm for matched memory {memory_id:?}"
            )));
        }
        let score = dot_product / (query_norm * document_norm);
        if !score.is_finite() {
            return Err(corrupt_index_error(format!(
                "non-finite cosine score for memory {memory_id:?}"
            )));
        }
        if score > 0.0 {
            hits.push(VectorHit {
                id: memory_id,
                memory_type,
                title,
                path,
                score: score.min(1.0),
            });
        }
    }

    hits.sort_by(|left, right| {
        right
            .score
            .total_cmp(&left.score)
            .then(left.id.cmp(&right.id))
    });
    hits.truncate(VECTOR_RESULT_LIMIT);
    Ok(hits)
}

pub fn inspect(conn: &Connection) -> Result<Option<VectorIndexInfo>> {
    let Some(info) = read_index_info(conn)? else {
        return Ok(None);
    };

    validate_numeric_rows(conn, usize_to_i64(info.active_documents)?)?;

    let orphan_documents = count(
        conn,
        "SELECT COUNT(*)
         FROM vector_postings p
         LEFT JOIN vector_documents d ON d.memory_id = p.memory_id
         WHERE d.memory_id IS NULL",
    )?;
    let orphan_terms = count(
        conn,
        "SELECT COUNT(*)
         FROM vector_postings p
         LEFT JOIN vector_terms t ON t.feature = p.feature
         WHERE t.feature IS NULL",
    )?;
    if orphan_documents != 0 || orphan_terms != 0 {
        return Err(corrupt_index_error(format!(
            "found {orphan_documents} document-orphan and {orphan_terms} term-orphan postings"
        )));
    }

    let wrong_document_frequencies = count(
        conn,
        "SELECT COUNT(*)
         FROM vector_terms t
         WHERE t.document_frequency != (
           SELECT COUNT(*) FROM vector_postings p WHERE p.feature = t.feature
         )",
    )?;
    if wrong_document_frequencies != 0 {
        return Err(corrupt_index_error(format!(
            "found {wrong_document_frequencies} terms with inconsistent document frequencies"
        )));
    }

    let zero_norm_with_postings = count(
        conn,
        "SELECT COUNT(*)
         FROM vector_documents d
         WHERE d.norm = 0.0 AND EXISTS (
           SELECT 1 FROM vector_postings p WHERE p.memory_id = d.memory_id
         )",
    )?;
    if zero_norm_with_postings != 0 {
        return Err(corrupt_index_error(format!(
            "found {zero_norm_with_postings} zero-norm documents with postings"
        )));
    }

    Ok(Some(info))
}

// Search performs this bounded set of schema, metadata, and table-count checks.
// The public `inspect` path additionally scans every numeric row and validates
// posting relationships for doctor/maintenance without putting that O(index)
// work on every query.
fn read_index_info(conn: &Connection) -> Result<Option<VectorIndexInfo>> {
    if !table_exists(conn, "vector_meta")? {
        return Ok(None);
    }
    require_schema_tables(conn)?;

    let meta_rows = count(conn, "SELECT COUNT(*) FROM vector_meta")?;
    if meta_rows != 1 {
        return Err(corrupt_index_error(format!(
            "expected exactly one metadata row, found {meta_rows}"
        )));
    }

    let (schema_version, tokenizer_version, active_documents, terms) = conn
        .query_row(
            "SELECT schema_version, tokenizer_version, active_documents, terms
             FROM vector_meta WHERE singleton = 1",
            [],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            },
        )
        .map_err(index_query_error)?;

    if schema_version != VECTOR_SCHEMA_VERSION {
        return Err(corrupt_index_error(format!(
            "schema version {schema_version} is not supported (expected {VECTOR_SCHEMA_VERSION})"
        )));
    }
    if tokenizer_version != VECTOR_TOKENIZER_VERSION {
        return Err(corrupt_index_error(format!(
            "tokenizer version {tokenizer_version:?} is not supported"
        )));
    }
    if active_documents < 0 || terms < 0 {
        return Err(corrupt_index_error(
            "metadata contains a negative count".to_string(),
        ));
    }

    let actual_documents = count(conn, "SELECT COUNT(*) FROM vector_documents")?;
    let actual_terms = count(conn, "SELECT COUNT(*) FROM vector_terms")?;
    if actual_documents != active_documents {
        return Err(corrupt_index_error(format!(
            "metadata says {active_documents} active documents but found {actual_documents}"
        )));
    }
    if actual_terms != terms {
        return Err(corrupt_index_error(format!(
            "metadata says {terms} terms but found {actual_terms}"
        )));
    }

    Ok(Some(VectorIndexInfo {
        schema_version,
        tokenizer_version,
        active_documents: i64_to_usize(active_documents)?,
        terms: i64_to_usize(terms)?,
    }))
}

fn prepare_document(memory: &memory::Memory) -> Result<PreparedDocument> {
    let context = format!("memory {:?}", memory.metadata.id);
    let mut accumulator = FeatureAccumulator::new(
        FeatureLimits {
            max_tokens: MAX_DOCUMENT_TOKENS,
            max_unique_features: MAX_DOCUMENT_UNIQUE_FEATURES,
        },
        &context,
    );
    let title = memory.title();
    accumulator.add_text(&title, TITLE_WEIGHT)?;
    for tag in &memory.metadata.tags {
        accumulator.add_text(tag, TAG_WEIGHT)?;
    }
    accumulator.add_text(&memory.body, BODY_WEIGHT)?;

    Ok(PreparedDocument {
        id: memory.metadata.id.clone(),
        memory_type: memory.metadata.memory_type.to_string(),
        title,
        path: memory
            .path
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| format!("<memory:{}>", memory.metadata.id)),
        features: accumulator.features,
    })
}

impl FeatureAccumulator {
    fn new(limits: FeatureLimits, context: impl Into<String>) -> Self {
        Self {
            features: BTreeMap::new(),
            token_count: 0,
            limits,
            context: context.into(),
        }
    }

    fn add_text(&mut self, text: &str, field_weight: f64) -> Result<()> {
        let mut current = Vec::<char>::new();
        let mut previous = None::<String>;
        // NFKC handles compatibility forms, full default case folding handles
        // multi-character and non-lowercase-equivalent folds, and the final
        // NFKC composes any sequence introduced by folding. This deliberately
        // uses the locale-independent Unicode default rather than Turkic rules.
        for character in text.nfkc().default_case_fold().nfkc() {
            if character.is_alphanumeric() || character == '_' {
                if current.len() >= MAX_TOKEN_SCALARS {
                    self.finish_token(&mut current, &mut previous, field_weight)?;
                }
                current.push(character);
            } else {
                self.finish_token(&mut current, &mut previous, field_weight)?;
            }
        }
        self.finish_token(&mut current, &mut previous, field_weight)?;
        Ok(())
    }

    fn finish_token(
        &mut self,
        current: &mut Vec<char>,
        previous: &mut Option<String>,
        field_weight: f64,
    ) -> Result<()> {
        if current.is_empty() {
            return Ok(());
        }
        self.token_count += 1;
        if self.token_count > self.limits.max_tokens {
            return Err(eyre!(
                "{} contains more than {} indexable tokens",
                self.context,
                self.limits.max_tokens
            ));
        }

        let token = current.iter().collect::<String>();
        self.add_feature(format!("w:{token}"), field_weight * WORD_WEIGHT)?;
        if let Some(previous) = previous.as_ref() {
            self.add_feature(
                format!("b:{previous}\u{1f}{token}"),
                field_weight * BIGRAM_WEIGHT,
            )?;
        }

        let (minimum, maximum) = if current.iter().all(|character| character.is_ascii()) {
            (3, 5)
        } else {
            (2, 4)
        };
        for width in minimum..=maximum.min(current.len()) {
            for start in 0..=current.len() - width {
                let gram = current[start..start + width].iter().collect::<String>();
                self.add_feature(
                    format!("c{width}:{gram}"),
                    field_weight * CHARACTER_NGRAM_WEIGHT,
                )?;
            }
        }

        *previous = Some(token);
        current.clear();
        Ok(())
    }

    fn add_feature(&mut self, feature: String, amount: f64) -> Result<()> {
        if !amount.is_finite() || amount <= 0.0 {
            return Err(eyre!("invalid vector feature weight"));
        }
        if !self.features.contains_key(&feature)
            && self.features.len() >= self.limits.max_unique_features
        {
            return Err(eyre!(
                "{} contains more than {} unique vector features",
                self.context,
                self.limits.max_unique_features
            ));
        }
        let value = self.features.entry(feature).or_default();
        *value += amount;
        if !value.is_finite() {
            return Err(eyre!(
                "{} produced a non-finite feature count",
                self.context
            ));
        }
        Ok(())
    }
}

fn require_schema_tables(conn: &Connection) -> Result<()> {
    let mut missing = Vec::new();
    for table in REQUIRED_TABLES {
        if !table_exists(conn, table)? {
            missing.push(table);
        }
    }
    if missing.is_empty() {
        Ok(())
    } else {
        Err(corrupt_index_error(format!(
            "schema is missing {}",
            missing.join(", ")
        )))
    }
}

fn table_exists(conn: &Connection, table: &str) -> Result<bool> {
    conn.query_row(
        "SELECT EXISTS(
           SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = ?1
         )",
        params![table],
        |row| row.get::<_, bool>(0),
    )
    .map_err(index_query_error)
}

fn count(conn: &Connection, sql: &str) -> Result<i64> {
    conn.query_row(sql, [], |row| row.get::<_, i64>(0))
        .map_err(index_query_error)
}

fn validate_numeric_rows(conn: &Connection, active_documents: i64) -> Result<()> {
    let mut terms = conn
        .prepare(
            "SELECT feature, document_frequency, inverse_document_frequency
             FROM vector_terms ORDER BY feature ASC",
        )
        .map_err(index_query_error)?;
    let rows = terms
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, f64>(2)?,
            ))
        })
        .map_err(index_query_error)?;
    for row in rows {
        let (feature, document_frequency, idf) = row.map_err(index_query_error)?;
        if document_frequency <= 0
            || document_frequency > active_documents
            || !idf.is_finite()
            || idf <= 0.0
        {
            return Err(corrupt_index_error(format!(
                "invalid statistics for feature {feature:?}"
            )));
        }
    }

    let mut documents = conn
        .prepare("SELECT memory_id, norm FROM vector_documents ORDER BY memory_id ASC")
        .map_err(index_query_error)?;
    let rows = documents
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, f64>(1)?))
        })
        .map_err(index_query_error)?;
    for row in rows {
        let (memory_id, norm) = row.map_err(index_query_error)?;
        if !norm.is_finite() || norm < 0.0 {
            return Err(corrupt_index_error(format!(
                "invalid norm for memory {memory_id:?}"
            )));
        }
    }

    let mut postings = conn
        .prepare(
            "SELECT feature, memory_id, weight
             FROM vector_postings ORDER BY feature ASC, memory_id ASC",
        )
        .map_err(index_query_error)?;
    let rows = postings
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, f64>(2)?,
            ))
        })
        .map_err(index_query_error)?;
    for row in rows {
        let (feature, memory_id, weight) = row.map_err(index_query_error)?;
        if !weight.is_finite() || weight <= 0.0 {
            return Err(corrupt_index_error(format!(
                "invalid posting weight for feature {feature:?}, memory {memory_id:?}"
            )));
        }
    }
    Ok(())
}

fn missing_index_error() -> color_eyre::Report {
    eyre!("vector index does not exist; run `rem rebuild` before vector search")
}

fn corrupt_index_error(detail: String) -> color_eyre::Report {
    eyre!("vector index is stale or corrupt: {detail}; run `rem rebuild` to refresh the cache")
}

fn index_query_error(error: rusqlite::Error) -> color_eyre::Report {
    corrupt_index_error(error.to_string())
}

fn usize_to_i64(value: usize) -> Result<i64> {
    i64::try_from(value).map_err(|_| eyre!("vector index count exceeds SQLite integer range"))
}

fn i64_to_usize(value: i64) -> Result<usize> {
    usize::try_from(value).map_err(|_| corrupt_index_error("invalid count".to_string()))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::path::PathBuf;

    use super::*;
    use crate::memory::{MemoryKind, MemoryMetadata, MemoryScope, MemoryType};

    fn test_memory(
        id: &str,
        status: MemoryStatus,
        title: &str,
        body: &str,
        tags: &[&str],
    ) -> memory::Memory {
        memory::Memory {
            metadata: MemoryMetadata {
                id: id.to_string(),
                memory_type: MemoryType::Long,
                scope: MemoryScope::Project,
                kind: MemoryKind::Note,
                status,
                created_at: "1".to_string(),
                updated_at: "1".to_string(),
                tags: tags.iter().map(|tag| (*tag).to_string()).collect(),
                title: Some(title.to_string()),
                source: None,
                source_id: None,
                agent: None,
                session: None,
                confidence: Some("1.0".to_string()),
                promoted_from: None,
                supersedes: Vec::new(),
            },
            body: body.to_string(),
            path: Some(PathBuf::from(format!("memories/long/{id}.md"))),
        }
    }

    fn indexed(memories: &[memory::Memory]) -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        create_schema(&conn).unwrap();
        rebuild(&conn, memories).unwrap();
        conn
    }

    #[test]
    fn feature_extraction_is_nfkc_casefolded_weighted_and_multilingual() {
        let mut accumulator = FeatureAccumulator::new(
            FeatureLimits {
                max_tokens: 100,
                max_unique_features: 1_000,
            },
            "test",
        );
        accumulator
            .add_text("ＭＴＬＳ Cafe\u{301}", TITLE_WEIGHT)
            .unwrap();
        accumulator.add_text("복구를", BODY_WEIGHT).unwrap();
        accumulator
            .add_text("ΟΣ ος Straße STRASSE", BODY_WEIGHT)
            .unwrap();

        assert_eq!(accumulator.features.get("w:mtls"), Some(&3.0));
        assert_eq!(accumulator.features.get("w:café"), Some(&3.0));
        assert_eq!(accumulator.features.get("w:οσ"), Some(&2.0));
        assert!(!accumulator.features.contains_key("w:ος"));
        assert_eq!(accumulator.features.get("w:strasse"), Some(&2.0));
        assert!(!accumulator.features.contains_key("w:straße"));
        assert!(accumulator.features.contains_key("b:mtls\u{1f}café"));
        assert!(accumulator.features.contains_key("c3:mtl"));
        assert!(accumulator.features.contains_key("c2:복구"));
    }

    #[test]
    fn full_case_folding_matches_greek_final_sigma_and_expands_sharp_s() {
        let greek = test_memory("greek", MemoryStatus::Active, "ος", "τελικός όρος", &[]);
        let german = test_memory(
            "german",
            MemoryStatus::Active,
            "Straße",
            "Fußgänger route",
            &[],
        );
        let conn = indexed(&[greek, german]);

        let greek_hits = search(&conn, "ΟΣ").unwrap();
        assert_eq!(greek_hits[0].id, "greek");
        let german_hits = search(&conn, "STRASSE").unwrap();
        assert_eq!(german_hits[0].id, "german");
    }

    #[test]
    fn title_tags_and_body_have_distinct_field_weights() {
        let memory = test_memory(
            "weighted",
            MemoryStatus::Active,
            "alpha",
            "alpha",
            &["alpha"],
        );
        let document = prepare_document(&memory).unwrap();
        assert_eq!(document.features.get("w:alpha"), Some(&6.0));
    }

    #[test]
    fn rebuild_indexes_only_active_memories_and_inspect_validates_counts() {
        let active = test_memory(
            "active",
            MemoryStatus::Active,
            "Database Restore",
            "Safe database recovery procedure",
            &["backup"],
        );
        let archived = test_memory(
            "archived",
            MemoryStatus::Archived,
            "Database Restore",
            "Archived exact match",
            &["backup"],
        );
        let conn = Connection::open_in_memory().unwrap();
        assert_eq!(inspect(&conn).unwrap(), None);
        create_schema(&conn).unwrap();
        assert!(
            inspect(&conn)
                .unwrap_err()
                .to_string()
                .contains("rem rebuild")
        );

        let report = rebuild(&conn, &[active, archived]).unwrap();
        assert_eq!(report.active_documents, 1);
        assert!(report.terms > 0);
        assert!(report.postings >= report.terms);

        let info = inspect(&conn).unwrap().unwrap();
        assert_eq!(info.active_documents, 1);
        assert_eq!(info.terms, report.terms);
        assert_eq!(info.schema_version, VECTOR_SCHEMA_VERSION);
        assert_eq!(info.tokenizer_version, VECTOR_TOKENIZER_VERSION);
    }

    #[test]
    fn search_ranks_exact_phrase_and_fuzzy_character_overlap() {
        let phrase = test_memory(
            "a-phrase",
            MemoryStatus::Active,
            "Cold Wallet Recovery",
            "restore a cold wallet safely",
            &[],
        );
        let reversed = test_memory(
            "b-reversed",
            MemoryStatus::Active,
            "Wallet Cold Storage",
            "wallet cold unrelated restore",
            &[],
        );
        let conn = indexed(&[phrase, reversed]);

        let phrase_hits = search(&conn, "cold wallet").unwrap();
        assert_eq!(phrase_hits[0].id, "a-phrase");
        assert!(phrase_hits[0].score > phrase_hits[1].score);

        let fuzzy_hits = search(&conn, "recover").unwrap();
        assert_eq!(fuzzy_hits[0].id, "a-phrase");
        assert!(fuzzy_hits[0].score.is_finite());
        assert!(fuzzy_hits[0].score > 0.0 && fuzzy_hits[0].score <= 1.0);
    }

    #[test]
    fn search_handles_korean_suffixes_and_unicode_compatibility_forms() {
        let korean = test_memory(
            "korean",
            MemoryStatus::Active,
            "데이터베이스 복구 절차",
            "백업에서 데이터베이스 복구를 안전하게 수행한다",
            &[],
        );
        let fullwidth = test_memory(
            "mtls",
            MemoryStatus::Active,
            "mTLS configuration",
            "certificate authentication",
            &[],
        );
        let conn = indexed(&[korean, fullwidth]);

        assert_eq!(search(&conn, "복구").unwrap()[0].id, "korean");
        assert_eq!(search(&conn, "ＭＴＬＳ").unwrap()[0].id, "mtls");
    }

    #[test]
    fn punctuation_and_unknown_features_return_empty_success() {
        let conn = indexed(&[test_memory(
            "known",
            MemoryStatus::Active,
            "Known",
            "database restore",
            &[],
        )]);
        assert!(search(&conn, "!!! 🧠").unwrap().is_empty());
        assert!(search(&conn, "qzxqzxqzx").unwrap().is_empty());
    }

    #[test]
    fn ties_are_ordered_by_id_and_results_are_capped_at_fifty() {
        let memories = (0..55)
            .map(|index| {
                test_memory(
                    &format!("id-{index:02}"),
                    MemoryStatus::Active,
                    "Same title",
                    "identical vector fixture",
                    &[],
                )
            })
            .collect::<Vec<_>>();
        let conn = indexed(&memories);
        let hits = search(&conn, "identical vector fixture").unwrap();

        assert_eq!(hits.len(), VECTOR_RESULT_LIMIT);
        assert_eq!(hits.first().unwrap().id, "id-00");
        assert_eq!(hits.last().unwrap().id, "id-49");
        assert!(hits.windows(2).all(|pair| pair[0].id < pair[1].id));
    }

    #[test]
    fn repeated_rebuild_replaces_old_documents_and_preserves_zero_feature_docs() {
        let old = test_memory(
            "old",
            MemoryStatus::Active,
            "Old",
            "obsolete search needle",
            &[],
        );
        let punctuation = test_memory("punctuation", MemoryStatus::Active, "!!!", "🧠 ---", &[]);
        let conn = indexed(&[old]);
        let report = rebuild(&conn, &[punctuation]).unwrap();
        assert_eq!(report.active_documents, 1);
        assert_eq!(report.terms, 0);
        assert!(search(&conn, "obsolete").unwrap().is_empty());
        assert_eq!(inspect(&conn).unwrap().unwrap().active_documents, 1);
    }

    #[test]
    fn duplicate_ids_fail_safely_and_long_tokens_are_chunked_searchably() {
        let original = test_memory(
            "original",
            MemoryStatus::Active,
            "Original",
            "stable searchable content",
            &[],
        );
        let conn = indexed(std::slice::from_ref(&original));

        let duplicate_error = rebuild(&conn, &[original.clone(), original.clone()]).unwrap_err();
        assert!(
            duplicate_error
                .to_string()
                .contains("duplicate active memory id")
        );
        assert_eq!(
            search(&conn, "stable searchable").unwrap()[0].id,
            "original"
        );

        let long_token = "a".repeat(MAX_TOKEN_SCALARS + 1);
        let oversized = test_memory(
            "long-token",
            MemoryStatus::Active,
            "Generated identifier",
            &long_token,
            &[],
        );
        rebuild(&conn, &[oversized]).unwrap();
        let hits = search(&conn, &long_token).unwrap();
        assert_eq!(hits[0].id, "long-token");
    }

    #[test]
    fn query_size_limit_is_exact_and_empty_text_is_rejected() {
        let conn = indexed(&[test_memory("a", MemoryStatus::Active, "A", "a", &[])]);
        let at_limit = "a ".repeat(MAX_VECTOR_QUERY_BYTES / 2);
        assert_eq!(at_limit.len(), MAX_VECTOR_QUERY_BYTES);
        assert!(search(&conn, &at_limit).is_ok());

        let over_limit = format!("{at_limit}a");
        let error = search(&conn, &over_limit).unwrap_err();
        assert!(error.to_string().contains("too large"));
        assert!(
            search(&conn, "   ")
                .unwrap_err()
                .to_string()
                .contains("empty")
        );
    }

    #[test]
    fn old_partial_and_numerically_corrupt_indexes_fail_with_rebuild_advice() {
        let partial = Connection::open_in_memory().unwrap();
        partial
            .execute("CREATE TABLE vector_meta (singleton INTEGER)", [])
            .unwrap();
        let error = inspect(&partial).unwrap_err().to_string();
        assert!(error.contains("schema is missing"));
        assert!(error.contains("rem rebuild"));

        let conn = indexed(&[test_memory(
            "valid",
            MemoryStatus::Active,
            "Valid",
            "finite vector values",
            &[],
        )]);
        conn.execute("UPDATE vector_meta SET schema_version = 0", [])
            .unwrap();
        let error = inspect(&conn).unwrap_err().to_string();
        assert!(error.contains("schema version"));
        assert!(error.contains("rem rebuild"));

        conn.execute(
            "UPDATE vector_meta SET schema_version = ?1",
            params![VECTOR_SCHEMA_VERSION],
        )
        .unwrap();
        conn.execute(
            "UPDATE vector_meta SET tokenizer_version = 'nfkc-lower-word-bigram-char-v1'",
            [],
        )
        .unwrap();
        let error = inspect(&conn).unwrap_err().to_string();
        assert!(error.contains("tokenizer version"));
        assert!(error.contains("rem rebuild"));

        conn.execute(
            "UPDATE vector_meta SET tokenizer_version = ?1",
            params![VECTOR_TOKENIZER_VERSION],
        )
        .unwrap();
        conn.execute_batch("PRAGMA ignore_check_constraints = ON;")
            .unwrap();
        conn.execute(
            "UPDATE vector_documents SET norm = 'not-a-number' WHERE memory_id = 'valid'",
            [],
        )
        .unwrap();
        let error = inspect(&conn).unwrap_err().to_string();
        assert!(error.contains("rem rebuild"));
    }

    #[test]
    fn feature_limits_bound_many_tokens_and_unique_terms_deterministically() {
        let mut token_limited = FeatureAccumulator::new(
            FeatureLimits {
                max_tokens: 2,
                max_unique_features: 100,
            },
            "token fixture",
        );
        let error = token_limited.add_text("one two three", 1.0).unwrap_err();
        assert!(error.to_string().contains("more than 2 indexable tokens"));

        let mut feature_limited = FeatureAccumulator::new(
            FeatureLimits {
                max_tokens: 10,
                max_unique_features: 1,
            },
            "feature fixture",
        );
        let error = feature_limited.add_text("alpha", 1.0).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("more than 1 unique vector features")
        );
    }

    #[test]
    fn build_is_deterministic_across_input_order() {
        let a = test_memory("a", MemoryStatus::Active, "Alpha", "shared body", &[]);
        let b = test_memory("b", MemoryStatus::Active, "Beta", "shared body", &[]);
        let first = indexed(&[a.clone(), b.clone()]);
        let second = indexed(&[b, a]);

        let first_hits = search(&first, "shared body").unwrap();
        let second_hits = search(&second, "shared body").unwrap();
        assert_eq!(first_hits, second_hits);

        let first_features = feature_rows(&first);
        let second_features = feature_rows(&second);
        assert_eq!(first_features, second_features);
    }

    fn feature_rows(conn: &Connection) -> BTreeSet<(String, String, String)> {
        let mut statement = conn
            .prepare(
                "SELECT feature, memory_id, printf('%.17g', weight)
                 FROM vector_postings ORDER BY feature, memory_id",
            )
            .unwrap();
        statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }
}
