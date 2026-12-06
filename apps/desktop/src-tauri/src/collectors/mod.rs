pub mod claude;
pub mod codex;
pub mod discovery;
pub mod gemini;
pub mod grok;
pub mod ingest;
pub mod watch;

#[cfg(test)]
use crate::db::CollectorState;
use crate::db::{Database, DatabaseError, FileCheckpoint};
use crate::domain::{CollectorDiagnostic, CollectorOutput};
use chrono::{DateTime, Utc};
use directories::UserDirs;
use discovery::{DirCache, DiscoveryStats, Layout};
use ingest::{FileIdentity, Plan, StartReason};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

const DEFAULT_PARSER_VERSION: i64 = 1;
const CODEX_PARSER_VERSION: i64 = 2;
const CLAUDE_PARSER_VERSION: i64 = 2;
const GROK_PARSER_VERSION: i64 = 2;

/// Files whose last observed modification is older than this are "archived" and are not
/// even stat'ed by the polling fallback's light passes (full reconciliation still
/// checks them). Filesystem-event passes never consult it.
pub const HOT_WINDOW_MS: i64 = 24 * 60 * 60 * 1_000;
/// Persist parsed files in one transaction once this many events are pending.
const BATCH_MAX_EVENTS: usize = 5_000;
const BATCH_MAX_FILES: usize = 256;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceScanResult {
    pub provider: String,
    pub label: String,
    pub detected: bool,
    pub files_seen: usize,
    pub records_seen: usize,
    pub records_inserted: usize,
    pub measured_records: i64,
    pub measured_sessions: i64,
    pub measured_turns: i64,
    pub measured_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    pub native_cost_usd_ticks: Option<i64>,
    pub last_scan_at: DateTime<Utc>,
    pub last_usage_at: Option<DateTime<Utc>>,
    pub status: String,
    pub diagnostics: Vec<CollectorDiagnostic>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScanReport {
    pub sources: Vec<SourceScanResult>,
    pub total_inserted: usize,
}

/// What a collection pass looks at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScanScope {
    /// Re-list every directory and stat every source (safety-net reconciliation).
    Full,
    /// Polling fallback: re-list only directories whose mtime changed and stat only
    /// new or recently modified sources.
    Light,
    /// Filesystem-event pass: only these paths (anything outside the provider roots
    /// or layouts is ignored).
    Paths(Vec<PathBuf>),
}

impl ScanScope {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Light => "light",
            Self::Paths(_) => "events",
        }
    }
}

/// Measured work of one pass, exposed through the diagnostics command and the
/// benchmark harness.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PassStats {
    pub mode: String,
    pub duration_ms: f64,
    pub dirs_listed: usize,
    pub dirs_reused: usize,
    pub files_discovered: usize,
    pub files_stated: usize,
    pub files_skipped_unchanged: usize,
    pub files_skipped_cold: usize,
    pub files_parsed: usize,
    pub files_resumed: usize,
    pub files_reparsed_from_start: usize,
    pub bytes_read: u64,
    pub records_parsed: usize,
    pub rows_inserted: usize,
    pub files_persisted: usize,
    pub write_transactions: usize,
    pub rows_repriced: usize,
    pub full_reprice: bool,
    pub summaries_recomputed: usize,
    pub errors: usize,
}

impl PassStats {
    /// Whether the pass changed anything a dashboard could display.
    pub fn changed_ledger(&self) -> bool {
        self.files_persisted > 0 || self.rows_repriced > 0 || self.full_reprice
    }
}

#[derive(Debug, Clone, Default)]
struct ProviderSummary {
    records: i64,
    sessions: i64,
    turns: i64,
    tokens: i64,
    cache_read_tokens: i64,
    cache_write_tokens: i64,
    native_cost_usd_ticks: Option<i64>,
    last_usage_at: Option<DateTime<Utc>>,
    unreconciled_legacy_records: i64,
}

/// Process-wide, per-database collector memory. It only avoids repeated work; every
/// decision that affects accounting is made against the durable checkpoints.
#[derive(Default)]
struct ProviderCache {
    summary: Option<ProviderSummary>,
    files_seen: usize,
    dirs: DirCache,
}

type CacheKey = (PathBuf, &'static str);

fn cache() -> &'static Mutex<HashMap<CacheKey, ProviderCache>> {
    static CACHE: OnceLock<Mutex<HashMap<CacheKey, ProviderCache>>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

fn with_cache<T>(
    database: &Database,
    provider: &'static str,
    action: impl FnOnce(&mut ProviderCache) -> T,
) -> T {
    let mut guard = cache().lock().unwrap_or_else(|poison| poison.into_inner());
    action(
        guard
            .entry((database.path().to_path_buf(), provider))
            .or_default(),
    )
}

/// Drops cached per-provider totals, e.g. after a sync downloaded rows written by
/// another device. The next pass recomputes them.
pub fn invalidate_summaries(database: &Database) {
    let mut guard = cache().lock().unwrap_or_else(|poison| poison.into_inner());
    for ((path, _), entry) in guard.iter_mut() {
        if path == database.path() {
            entry.summary = None;
        }
    }
}

#[cfg(test)]
pub(crate) fn reset_cache_for_tests(database: &Database) {
    let mut guard = cache().lock().unwrap_or_else(|poison| poison.into_inner());
    guard.retain(|(path, _), _| path != database.path());
}

pub fn specifications() -> Vec<CollectorSpec> {
    vec![
        CollectorSpec::new("codex", "Codex", codex_roots(), &["jsonl"]),
        CollectorSpec::new("claude", "Claude Code CLI", claude_roots(), &["jsonl"]),
        CollectorSpec::new("grok", "Grok Build", grok_roots(), &["jsonl"]),
        CollectorSpec::new("gemini", "Gemini CLI", gemini_roots(), &["jsonl", "json"]),
    ]
}

/// Every directory that a filesystem watcher should observe.
pub fn watch_roots() -> Vec<PathBuf> {
    specifications()
        .into_iter()
        .flat_map(|specification| specification.roots)
        .collect()
}

/// Full reconciliation pass.
#[cfg(test)]
pub fn scan_all(database: &Database, device_id: &str) -> ScanReport {
    scan(database, device_id, &ScanScope::Full).0
}

pub fn scan(database: &Database, device_id: &str, scope: &ScanScope) -> (ScanReport, PassStats) {
    let started = Instant::now();
    let mut stats = PassStats {
        mode: scope.label().into(),
        ..Default::default()
    };
    let mut report = ScanReport::default();
    for specification in specifications() {
        let result = scan_provider_scoped(database, device_id, specification, scope, &mut stats);
        report.total_inserted += result.records_inserted;
        report.sources.push(result);
    }
    // Rows written in this pass were valued inside its transactions. A full
    // revaluation is only needed when the pricing table itself changed.
    if matches!(scope, ScanScope::Full) {
        match crate::pricing::reprice_if_rules_changed(database) {
            Ok(Some(changed)) => {
                stats.full_reprice = true;
                stats.rows_repriced += changed;
            }
            Ok(None) => {}
            Err(_) => stats.errors += 1,
        }
    }
    stats.duration_ms = started.elapsed().as_secs_f64() * 1_000.0;
    (report, stats)
}

pub struct CollectorSpec {
    provider: &'static str,
    label: &'static str,
    roots: Vec<PathBuf>,
    extensions: &'static [&'static str],
}

impl CollectorSpec {
    fn new(
        provider: &'static str,
        label: &'static str,
        roots: Vec<PathBuf>,
        extensions: &'static [&'static str],
    ) -> Self {
        Self {
            provider,
            label,
            roots,
            extensions,
        }
    }

    fn layout(&self) -> Layout {
        if self.provider == "grok" {
            Layout::GrokSessions
        } else {
            Layout::Extensions(self.extensions)
        }
    }

    fn owns(&self, path: &Path) -> bool {
        let layout = self.layout();
        self.roots
            .iter()
            .any(|root| layout.accepts_relative(root, path))
    }
}

#[cfg(test)]
fn scan_provider(
    database: &Database,
    device_id: &str,
    specification: CollectorSpec,
) -> SourceScanResult {
    scan_provider_scoped(
        database,
        device_id,
        specification,
        &ScanScope::Full,
        &mut PassStats::default(),
    )
}

/// One parsed source waiting to be persisted.
struct ParsedSource {
    output: CollectorOutput,
    checkpoint: FileCheckpoint,
}

fn scan_provider_scoped(
    database: &Database,
    device_id: &str,
    specification: CollectorSpec,
    scope: &ScanScope,
    stats: &mut PassStats,
) -> SourceScanResult {
    let now = Utc::now();
    let provider = specification.provider;
    let parser_version = parser_version(provider);
    let layout = specification.layout();
    let mut discovery_stats = DiscoveryStats::default();
    let (files, discovered) = match scope {
        ScanScope::Full => {
            let files =
                discovery::discover(&specification.roots, layout, None, &mut discovery_stats);
            // A full pass also refreshes the light-pass directory cache.
            with_cache(database, provider, |cache| {
                cache.dirs = DirCache::default();
                cache.files_seen = files.len();
            });
            (files, true)
        }
        ScanScope::Light => {
            let mut dirs = with_cache(database, provider, |cache| std::mem::take(&mut cache.dirs));
            let files = discovery::discover(
                &specification.roots,
                layout,
                Some(&mut dirs),
                &mut discovery_stats,
            );
            with_cache(database, provider, |cache| {
                cache.dirs = dirs;
                cache.files_seen = files.len();
            });
            (files, true)
        }
        ScanScope::Paths(paths) => {
            let mut seen = HashSet::new();
            let files = paths
                .iter()
                .filter(|path| specification.owns(path))
                .filter(|path| seen.insert((*path).clone()))
                .cloned()
                .collect::<Vec<_>>();
            (files, false)
        }
    };
    stats.dirs_listed += discovery_stats.dirs_listed;
    stats.dirs_reused += discovery_stats.dirs_reused;
    if discovered {
        stats.files_discovered += files.len();
    }
    let detected = specification.roots.iter().any(|root| root.exists());
    let mut diagnostics = Vec::new();
    let mut inserted = 0;
    let mut records_seen = 0;
    let mut last_usage_at: Option<DateTime<Utc>> = None;
    let mut files_persisted = 0;

    let checkpoints = if files.is_empty() {
        HashMap::new()
    } else {
        match database.load_checkpoints(provider) {
            Ok(checkpoints) => checkpoints,
            Err(error) => {
                stats.errors += 1;
                diagnostics.push(diagnostic(
                    "error",
                    "state_read_failed",
                    &error.to_string(),
                    None,
                ));
                HashMap::new()
            }
        }
    };
    let cold_before = now.timestamp_millis() - HOT_WINDOW_MS;
    let mut batch: Vec<ParsedSource> = Vec::new();
    let mut batch_events = 0;

    for path in &files {
        let source_key = safe_path_key(provider, path);
        let checkpoint = checkpoints.get(&source_key);
        if matches!(scope, ScanScope::Light)
            && checkpoint.is_some_and(|checkpoint| {
                checkpoint.parser_version == parser_version
                    && checkpoint.modified_at_ms < cold_before
            })
        {
            stats.files_skipped_cold += 1;
            continue;
        }
        stats.files_stated += 1;
        let Ok(metadata) = fs::metadata(path) else {
            if discovered {
                diagnostics.push(diagnostic(
                    "warning",
                    "metadata_unavailable",
                    "A source file changed during scanning",
                    None,
                ));
            }
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let identity = FileIdentity::from_metadata(&metadata);
        let plan = ingest::plan(provider, checkpoint, &identity, parser_version);
        if plan == Plan::Skip {
            stats.files_skipped_unchanged += 1;
            continue;
        }
        let read = match ingest::read_source(provider, path, device_id, plan, &identity) {
            Ok(read) => read,
            Err(_) => {
                stats.errors += 1;
                diagnostics.push(diagnostic(
                    "error",
                    "source_unreadable",
                    "ArcMeter could not read a session file",
                    None,
                ));
                continue;
            }
        };
        stats.files_parsed += 1;
        stats.bytes_read += read.bytes_read;
        if read.resumed {
            stats.files_resumed += 1;
        } else if !matches!(read.start_reason, Some(StartReason::New)) {
            stats.files_reparsed_from_start += 1;
        }
        let output = read.output;
        records_seen += output.records_seen;
        stats.records_parsed += output.records_seen;
        diagnostics.extend(output.diagnostics.iter().take(20).cloned());
        let latest = output.events.iter().map(|event| event.occurred_at).max();
        if let Some(latest) = latest {
            last_usage_at = Some(last_usage_at.map_or(latest, |current| current.max(latest)));
        }
        let previous_usage = if read.resumed {
            checkpoint.and_then(|checkpoint| checkpoint.last_usage_at)
        } else {
            None
        };
        let file_status = if output
            .diagnostics
            .iter()
            .any(|item| item.severity == "error")
        {
            "error"
        } else if output.diagnostics.is_empty() {
            "healthy"
        } else {
            "warning"
        };
        let checkpoint = FileCheckpoint {
            source_key,
            provider: provider.into(),
            safe_file_fingerprint: safe_file_fingerprint(
                path,
                identity.size,
                identity.modified_at_ms,
            ),
            file_size: identity.size,
            modified_at_ms: identity.modified_at_ms,
            last_processed_offset: read.offset as i64,
            parser_version,
            state_json: serde_json::to_string(&read.state).unwrap_or_else(|_| "{}".into()),
            last_scan_at: now,
            last_usage_at: match (previous_usage, latest) {
                (Some(previous), Some(latest)) => Some(previous.max(latest)),
                (previous, latest) => latest.or(previous),
            },
            status: file_status.into(),
            diagnostic: output
                .diagnostics
                .first()
                .map(|item| item.message.chars().take(240).collect::<String>()),
            file_inode: identity.inode,
            file_device: identity.device,
            checkpoint_version: if ingest::is_resumable(provider) {
                ingest::CHECKPOINT_VERSION
            } else {
                0
            },
        };
        batch_events += output.events.len();
        batch.push(ParsedSource { output, checkpoint });
        if batch_events >= BATCH_MAX_EVENTS || batch.len() >= BATCH_MAX_FILES {
            let (count, persisted) =
                persist_batch(database, provider, &mut batch, &mut diagnostics, stats);
            inserted += count;
            files_persisted += persisted;
            batch_events = 0;
        }
    }
    if !batch.is_empty() {
        let (count, persisted) =
            persist_batch(database, provider, &mut batch, &mut diagnostics, stats);
        inserted += count;
        files_persisted += persisted;
    }

    let cached = with_cache(database, provider, |cache| {
        if files_persisted > 0 {
            cache.summary = None;
        }
        if !discovered && cache.files_seen == 0 {
            cache.files_seen = files.len();
        }
        (cache.summary.clone(), cache.files_seen)
    });
    let summary = match cached.0 {
        Some(summary) => summary,
        None => {
            stats.summaries_recomputed += 1;
            let summary = provider_summary(database, provider).unwrap_or_default();
            with_cache(database, provider, |cache| {
                cache.summary = Some(summary.clone())
            });
            summary
        }
    };
    if provider == "grok" && summary.unreconciled_legacy_records > 0 {
        diagnostics.push(diagnostic(
            "warning",
            "legacy_grok_reconciliation_required",
            "Legacy Grok measurements remain active because ArcMeter could not map them uniquely to completed turns",
            None,
        ));
    }
    if provider == "claude" && summary.unreconciled_legacy_records > 0 {
        diagnostics.push(diagnostic(
            "warning",
            "legacy_claude_reconciliation_required",
            "Legacy Claude measurements remain active because ArcMeter could not map them uniquely to request-level replacements",
            None,
        ));
    }
    let status = if diagnostics.iter().any(|item| item.severity == "error") {
        "error"
    } else if diagnostics.is_empty() {
        "healthy"
    } else {
        "warning"
    };
    SourceScanResult {
        provider: provider.into(),
        label: specification.label.into(),
        detected,
        files_seen: if discovered { files.len() } else { cached.1 },
        records_seen,
        records_inserted: inserted,
        measured_records: summary.records,
        measured_sessions: summary.sessions,
        measured_turns: summary.turns,
        measured_tokens: summary.tokens,
        cache_read_tokens: summary.cache_read_tokens,
        cache_write_tokens: summary.cache_write_tokens,
        native_cost_usd_ticks: summary.native_cost_usd_ticks,
        last_scan_at: now,
        last_usage_at: summary.last_usage_at.or(last_usage_at),
        status: status.into(),
        diagnostics: diagnostics.into_iter().take(20).collect(),
    }
}

/// Persists parsed sources in one write transaction, one savepoint per source: a
/// failing source is rolled back (its checkpoint is not advanced, so it is retried)
/// without discarding the others. Returns (rows inserted, sources persisted).
fn persist_batch(
    database: &Database,
    provider: &str,
    batch: &mut Vec<ParsedSource>,
    diagnostics: &mut Vec<CollectorDiagnostic>,
    stats: &mut PassStats,
) -> (usize, usize) {
    let sources = std::mem::take(batch);
    let result = (|| -> crate::db::Result<(usize, usize)> {
        let mut connection = database.connection()?;
        let mut transaction =
            connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut inserted = 0;
        let mut persisted = 0;
        for mut source in sources {
            let savepoint = transaction.savepoint()?;
            match persist_source(&savepoint, provider, &mut source) {
                Ok((count, repriced)) => {
                    savepoint.commit()?;
                    inserted += count;
                    persisted += 1;
                    stats.rows_repriced += repriced;
                }
                Err((code, error)) => {
                    drop(savepoint);
                    stats.errors += 1;
                    diagnostics.push(diagnostic("error", code, &error.to_string(), None));
                }
            }
        }
        transaction.commit()?;
        Ok((inserted, persisted))
    })();
    stats.write_transactions += 1;
    match result {
        Ok((inserted, persisted)) => {
            stats.rows_inserted += inserted;
            stats.files_persisted += persisted;
            (inserted, persisted)
        }
        Err(error) => {
            stats.errors += 1;
            diagnostics.push(diagnostic(
                "error",
                "database_write_failed",
                &error.to_string(),
                None,
            ));
            (0, 0)
        }
    }
}

type PersistError = (&'static str, DatabaseError);

fn persist_source(
    connection: &rusqlite::Connection,
    provider: &str,
    source: &mut ParsedSource,
) -> Result<(usize, usize), PersistError> {
    let events = &mut source.output.events;
    let inserted = match provider {
        "claude" => {
            crate::pricing::price_usage_events_in(connection, events)
                .map_err(|error| ("claude_pricing_failed", error))?;
            let summary = crate::db::upsert_claude_request_events_in(connection, events)
                .map_err(|error| ("database_write_failed", error))?;
            crate::db::reconcile_claude_events_in(
                connection,
                events,
                &source.output.reconciliation_hints,
            )
            .map_err(|error| ("claude_reconciliation_failed", error))?;
            summary.inserted
        }
        "codex" => {
            crate::db::upsert_codex_cache_write_events_in(connection, events)
                .map_err(|error| ("database_write_failed", error))?
                .inserted
        }
        "grok" => {
            let inserted = crate::db::insert_usage_events_in(connection, events)
                .map_err(|error| ("database_write_failed", error))?;
            crate::db::reconcile_grok_events_in(connection, events)
                .map_err(|error| ("grok_reconciliation_failed", error))?;
            inserted
        }
        _ => crate::db::insert_usage_events_in(connection, events)
            .map_err(|error| ("database_write_failed", error))?,
    };
    // Targeted valuation of exactly the rows this source touched (the previous design
    // revalued the whole ledger after every pass).
    let ids = events
        .iter()
        .map(|event| event.id.clone())
        .collect::<Vec<_>>();
    let repriced = crate::pricing::reprice_ids_in(connection, &ids)
        .map_err(|error| ("database_write_failed", error))?;
    crate::db::save_checkpoint_in(connection, &source.checkpoint)
        .map_err(|error| ("state_write_failed", error))?;
    Ok((inserted, repriced))
}

fn parser_version(provider: &str) -> i64 {
    match provider {
        "codex" => CODEX_PARSER_VERSION,
        "claude" => CLAUDE_PARSER_VERSION,
        "grok" => GROK_PARSER_VERSION,
        _ => DEFAULT_PARSER_VERSION,
    }
}

/// Recomputed only when a pass wrote rows for the provider. The unary `+` keeps SQLite
/// on the (provider, occurred_at) index: nearly every row is `measured`, so the
/// measurement index would visit the whole ledger for each provider.
fn provider_summary(database: &Database, provider: &str) -> crate::db::Result<ProviderSummary> {
    let connection = rusqlite::Connection::open(database.path())?;
    let (records, sessions, turns, tokens, cache_read_tokens, cache_write_tokens,
        native_cost_usd_ticks, last_usage_at, legacy) =
        connection
            .query_row(
                "SELECT COUNT(*), COUNT(DISTINCT native_session_id),
                    COUNT(DISTINCT CASE
                      WHEN provider = 'grok' AND native_event_id LIKE 'turn:%:model:%'
                      THEN substr(native_event_id, 1, instr(native_event_id, ':model:') - 1)
                      ELSE id END),
                    COALESCE(SUM(total_tokens), 0), COALESCE(SUM(cached_input_tokens), 0),
                    COALESCE(SUM(cache_write_tokens), 0), SUM(native_cost_usd_ticks), MAX(occurred_at),
                    COALESCE(SUM(CASE
                      WHEN provider = 'grok' AND native_event_id NOT LIKE 'turn:%:model:%' THEN 1
                      WHEN provider = 'claude'
                        AND native_event_id NOT LIKE 'request:%'
                        AND native_event_id NOT LIKE 'message:%'
                        AND native_event_id NOT LIKE 'uuid:%'
                        AND native_event_id NOT LIKE 'request_fingerprint:%' THEN 1
                      ELSE 0 END), 0)
             FROM usage_events WHERE provider = ?1 AND +measurement_kind = 'measured'
               AND superseded_by_event_id IS NULL",
                [provider],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, i64>(4)?,
                        row.get::<_, i64>(5)?,
                        row.get::<_, Option<i64>>(6)?,
                        row.get::<_, Option<String>>(7)?,
                        row.get::<_, i64>(8)?,
                    ))
                },
            )
            .map_err(DatabaseError::from)?;
    let last_usage_at = last_usage_at
        .map(|value| {
            DateTime::parse_from_rfc3339(&value)
                .map(|date| date.with_timezone(&Utc))
                .map_err(|error| DatabaseError::Invalid(error.to_string()))
        })
        .transpose()?;
    Ok(ProviderSummary {
        records,
        sessions,
        turns,
        tokens,
        cache_read_tokens,
        cache_write_tokens,
        native_cost_usd_ticks,
        last_usage_at,
        unreconciled_legacy_records: legacy,
    })
}

#[cfg(test)]
fn discover_grok_files(session_roots: &[PathBuf]) -> Vec<PathBuf> {
    discovery::discover(
        session_roots,
        Layout::GrokSessions,
        None,
        &mut DiscoveryStats::default(),
    )
}

#[cfg(test)]
fn discover_files(roots: &[PathBuf], extensions: &'static [&'static str]) -> Vec<PathBuf> {
    discovery::discover(
        roots,
        Layout::Extensions(extensions),
        None,
        &mut DiscoveryStats::default(),
    )
}

fn codex_roots() -> Vec<PathBuf> {
    let mut roots = env_roots("CODEX_HOME")
        .into_iter()
        .flat_map(|root| [root.join("sessions"), root.join("archived_sessions")])
        .collect::<Vec<_>>();
    if let Some(home) = home_dir() {
        roots.push(home.join(".codex").join("sessions"));
        roots.push(home.join(".codex").join("archived_sessions"));
    }
    unique_roots(roots)
}

fn claude_roots() -> Vec<PathBuf> {
    claude_roots_from(env_path_roots("CLAUDE_CONFIG_DIR"), home_dir())
}

fn claude_roots_from(config_dirs: Vec<PathBuf>, home: Option<PathBuf>) -> Vec<PathBuf> {
    let mut roots = config_dirs
        .into_iter()
        .map(|root| root.join("projects"))
        .collect::<Vec<_>>();
    if let Some(home) = home {
        roots.push(home.join(".claude").join("projects"));
        roots.push(home.join(".config").join("claude").join("projects"));
    }
    unique_roots(roots)
}

fn grok_roots() -> Vec<PathBuf> {
    let mut roots = env_roots("GROK_HOME")
        .into_iter()
        .map(|root| root.join("sessions"))
        .collect::<Vec<_>>();
    if let Some(home) = home_dir() {
        roots.push(home.join(".grok").join("sessions"));
    }
    unique_roots(roots)
}

fn gemini_roots() -> Vec<PathBuf> {
    let mut roots = env_roots("GEMINI_DATA_DIR");
    if let Some(home) = home_dir() {
        roots.push(home.join(".gemini"));
    }
    unique_roots(roots)
}

fn env_roots(variable: &str) -> Vec<PathBuf> {
    std::env::var_os(variable)
        .map(PathBuf::from)
        .into_iter()
        .collect()
}

fn env_path_roots(variable: &str) -> Vec<PathBuf> {
    std::env::var_os(variable)
        .map(|value| std::env::split_paths(&value).collect())
        .unwrap_or_default()
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .or_else(|| UserDirs::new().map(|directories| directories.home_dir().to_path_buf()))
}

fn unique_roots(roots: Vec<PathBuf>) -> Vec<PathBuf> {
    roots
        .into_iter()
        .fold(BTreeMap::<String, PathBuf>::new(), |mut output, path| {
            let canonical = path.canonicalize().unwrap_or_else(|_| path.clone());
            output.insert(canonical.to_string_lossy().to_lowercase(), canonical);
            output
        })
        .into_values()
        .collect()
}

fn safe_path_key(provider: &str, path: &Path) -> String {
    let digest = Sha256::digest(path.to_string_lossy().as_bytes());
    format!("{provider}:{}", hex::encode(digest))
}

fn safe_file_fingerprint(path: &Path, size: i64, modified: i64) -> String {
    let name = path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("source");
    let canonical = format!("{name}\u{1f}{size}\u{1f}{modified}");
    hex::encode(Sha256::digest(canonical.as_bytes()))
}

pub(crate) fn diagnostic(
    severity: &str,
    code: &str,
    message: &str,
    record_number: Option<usize>,
) -> CollectorDiagnostic {
    CollectorDiagnostic {
        severity: severity.into(),
        code: code.into(),
        message: message.into(),
        record_number,
    }
}

pub(crate) fn parse_timestamp(value: Option<&serde_json::Value>) -> Option<DateTime<Utc>> {
    value
        .and_then(serde_json::Value::as_str)
        .and_then(|text| DateTime::parse_from_rfc3339(text).ok())
        .map(|date| date.with_timezone(&Utc))
}

pub(crate) fn value_i64(value: Option<&serde_json::Value>) -> i64 {
    value
        .and_then(serde_json::Value::as_i64)
        .unwrap_or_default()
        .max(0)
}

pub(crate) fn value_string(value: Option<&serde_json::Value>) -> Option<String> {
    value
        .and_then(serde_json::Value::as_str)
        .map(ToOwned::to_owned)
}

#[cfg(test)]
mod bench;
#[cfg(test)]
mod incremental_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn claude_request_snapshot(
        timestamp: &str,
        input: i64,
        cache_read: i64,
        cache_write: i64,
        cache_write_5m: i64,
        cache_write_1h: i64,
        output: i64,
    ) -> String {
        format!(
            "{}\n",
            serde_json::json!({
                "type": "assistant",
                "requestId": "req-123",
                "sessionId": "session-123",
                "timestamp": timestamp,
                "cwd": "SyntheticProject",
                "message": {
                    "id": "message-123",
                    "model": "claude-sonnet-5-20260801",
                    "usage": {
                        "input_tokens": input,
                        "cache_read_input_tokens": cache_read,
                        "cache_creation_input_tokens": cache_write,
                        "cache_creation": {
                            "ephemeral_5m_input_tokens": cache_write_5m,
                            "ephemeral_1h_input_tokens": cache_write_1h
                        },
                        "output_tokens": output
                    }
                }
            })
        )
    }

    #[test]
    fn unchanged_scan_keeps_persisted_last_usage() {
        let temporary = tempfile::tempdir().unwrap();
        let source = temporary.path().join("claude");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/claude.jsonl"),
            source.join("session.jsonl"),
        )
        .unwrap();
        let database = Database::open(temporary.path().join("arcmeter.db")).unwrap();
        let device = database.ensure_device("test").unwrap();

        let first = scan_provider(
            &database,
            &device.id,
            CollectorSpec::new(
                "claude",
                "Claude Code CLI",
                vec![source.clone(), source.join(".")],
                &["jsonl"],
            ),
        );
        let second = scan_provider(
            &database,
            &device.id,
            CollectorSpec::new("claude", "Claude Code CLI", vec![source], &["jsonl"]),
        );

        assert!(first.last_usage_at.is_some());
        assert_eq!(second.records_inserted, 0);
        assert_eq!(second.last_usage_at, first.last_usage_at);
        assert_eq!(second.measured_records, first.measured_records);
        assert_eq!(second.measured_tokens, first.measured_tokens);
        assert_eq!(first.files_seen, 1);
        assert_eq!(first.measured_records, 9);
    }

    #[test]
    fn codex_parser_upgrade_replays_once_and_enriches_existing_rows() {
        let temporary = tempfile::tempdir().unwrap();
        let source = temporary.path().join("codex");
        std::fs::create_dir_all(&source).unwrap();
        let session = source.join("session.jsonl");
        std::fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/codex_cache_write.jsonl"),
            &session,
        )
        .unwrap();
        let database = Database::open(temporary.path().join("arcmeter.db")).unwrap();
        let device = database.ensure_device("test").unwrap();
        let parsed = codex::parse_file(&session, &device.id);
        let mut legacy = parsed.events[0].clone();
        legacy.tokens.cache_write_tokens = 0;
        database.insert_usage_events(&[legacy]).unwrap();

        let metadata = std::fs::metadata(&session).unwrap();
        let file_size = metadata.len() as i64;
        let modified_at_ms = metadata
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        database
            .save_collector_state(&CollectorState {
                source_key: safe_path_key("codex", &session),
                provider: "codex".into(),
                safe_file_fingerprint: safe_file_fingerprint(&session, file_size, modified_at_ms),
                file_size,
                modified_at_ms,
                last_processed_offset: file_size,
                parser_version: 1,
                last_scan_at: Utc::now(),
                last_usage_at: parsed.events.iter().map(|event| event.occurred_at).max(),
                status: "healthy".into(),
                diagnostic: None,
            })
            .unwrap();

        let first = scan_provider(
            &database,
            &device.id,
            CollectorSpec::new("codex", "Codex", vec![source.clone()], &["jsonl"]),
        );
        assert_eq!(first.records_inserted, 0);
        assert_eq!(first.measured_records, 1);
        assert_eq!(first.cache_write_tokens, 12_000);
        assert_eq!(
            database
                .collector_state(&safe_path_key("codex", &session))
                .unwrap()
                .unwrap()
                .parser_version,
            CODEX_PARSER_VERSION
        );

        let second = scan_provider(
            &database,
            &device.id,
            CollectorSpec::new("codex", "Codex", vec![source], &["jsonl"]),
        );
        assert_eq!(second.records_seen, 0);
        assert_eq!(second.records_inserted, 0);
        assert_eq!(second.cache_write_tokens, 12_000);
        assert_eq!(database.event_count_and_tokens().unwrap(), (1, 58_924));
    }

    #[test]
    fn codex_parser_upgrade_handles_large_history_without_repeated_rescans() {
        let temporary = tempfile::tempdir().unwrap();
        let source = temporary.path().join("codex");
        std::fs::create_dir_all(&source).unwrap();
        let session = source.join("large-session.jsonl");
        let mut history = String::from(
            "{\"timestamp\":\"2026-08-27T12:00:00Z\",\"ordinal\":0,\"type\":\"session_meta\",\"payload\":{\"id\":\"large-session\"}}\n",
        );
        history.push_str(
            "{\"timestamp\":\"2026-08-27T12:00:01Z\",\"ordinal\":1,\"type\":\"turn_context\",\"payload\":{\"turn_id\":\"large-turn\",\"model\":\"gpt-5.6-sol\"}}\n",
        );
        for ordinal in 2..1_002 {
            history.push_str(
                &serde_json::json!({
                    "timestamp": "2026-08-27T12:00:02Z",
                    "ordinal": ordinal,
                    "type": "event_msg",
                    "payload": {
                        "type": "token_count",
                        "info": {"last_token_usage": {
                            "input_tokens": 100,
                            "cached_input_tokens": 60,
                            "cache_write_input_tokens": 20,
                            "output_tokens": 20,
                            "reasoning_output_tokens": 5,
                            "total_tokens": 120
                        }}
                    }
                })
                .to_string(),
            );
            history.push('\n');
        }
        std::fs::write(&session, history).unwrap();

        let database = Database::open(temporary.path().join("arcmeter.db")).unwrap();
        let device = database.ensure_device("test").unwrap();
        let parsed = codex::parse_file(&session, &device.id);
        assert_eq!(parsed.events.len(), 1_000);
        let mut legacy_events = parsed.events.clone();
        for event in &mut legacy_events {
            event.tokens.cache_write_tokens = 0;
        }
        database.insert_usage_events(&legacy_events).unwrap();

        let metadata = std::fs::metadata(&session).unwrap();
        let file_size = metadata.len() as i64;
        let modified_at_ms = metadata
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        database
            .save_collector_state(&CollectorState {
                source_key: safe_path_key("codex", &session),
                provider: "codex".into(),
                safe_file_fingerprint: safe_file_fingerprint(&session, file_size, modified_at_ms),
                file_size,
                modified_at_ms,
                last_processed_offset: file_size,
                parser_version: 1,
                last_scan_at: Utc::now(),
                last_usage_at: parsed.events.iter().map(|event| event.occurred_at).max(),
                status: "healthy".into(),
                diagnostic: None,
            })
            .unwrap();

        let first = scan_provider(
            &database,
            &device.id,
            CollectorSpec::new("codex", "Codex", vec![source.clone()], &["jsonl"]),
        );
        assert_eq!(first.records_inserted, 0);
        assert_eq!(first.measured_records, 1_000);
        assert_eq!(first.cache_write_tokens, 20_000);
        assert_eq!(database.event_count_and_tokens().unwrap(), (1_000, 120_000));

        let second = scan_provider(
            &database,
            &device.id,
            CollectorSpec::new("codex", "Codex", vec![source], &["jsonl"]),
        );
        assert_eq!(second.records_seen, 0);
        assert_eq!(second.records_inserted, 0);
        assert_eq!(database.event_count_and_tokens().unwrap(), (1_000, 120_000));
    }

    #[test]
    fn changed_claude_file_revises_one_request_without_regression() {
        let temporary = tempfile::tempdir().unwrap();
        let source = temporary.path().join("claude");
        std::fs::create_dir_all(&source).unwrap();
        let session = source.join("session.jsonl");
        std::fs::write(
            &session,
            claude_request_snapshot("2026-08-29T00:00:00Z", 100, 0, 0, 0, 0, 20),
        )
        .unwrap();
        let database = Database::open(temporary.path().join("arcmeter.db")).unwrap();
        let device = database.ensure_device("test").unwrap();

        let first = scan_provider(
            &database,
            &device.id,
            CollectorSpec::new(
                "claude",
                "Claude Code CLI",
                vec![source.clone()],
                &["jsonl"],
            ),
        );
        assert_eq!(first.records_inserted, 1);
        assert_eq!(database.event_count_and_tokens().unwrap(), (1, 120));
        let connection = rusqlite::Connection::open(database.path()).unwrap();
        let (event_id, created_at): (String, String) = connection
            .query_row(
                "SELECT id, created_at FROM usage_events WHERE provider = 'claude'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        connection
            .execute(
                "UPDATE usage_events SET sync_status = 'synced',
                    updated_at = '2026-08-29T00:00:00Z' WHERE id = ?1",
                [&event_id],
            )
            .unwrap();
        drop(connection);

        std::fs::write(
            &session,
            claude_request_snapshot("2026-08-29T00:01:00Z", 100, 50, 20, 12, 8, 40),
        )
        .unwrap();
        let richer = scan_provider(
            &database,
            &device.id,
            CollectorSpec::new(
                "claude",
                "Claude Code CLI",
                vec![source.clone()],
                &["jsonl"],
            ),
        );
        assert_eq!(richer.records_inserted, 0);
        assert_eq!(richer.measured_records, 1);
        assert_eq!(richer.measured_tokens, 210);

        let connection = rusqlite::Connection::open(database.path()).unwrap();
        let revised: (i64, String, i64, i64, i64, i64, i64, String, String, String) = connection
            .query_row(
                "SELECT COUNT(*), id, input_tokens, cached_input_tokens, cache_write_tokens,
                        output_tokens, total_tokens, created_at, updated_at, sync_status
                 FROM usage_events WHERE provider = 'claude'",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                        row.get(7)?,
                        row.get(8)?,
                        row.get(9)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(revised.0, 1);
        assert_eq!(revised.1, event_id);
        assert_eq!(
            (revised.2, revised.3, revised.4, revised.5, revised.6),
            (100, 50, 20, 40, 210)
        );
        assert_eq!(revised.7, created_at);
        assert!(
            revised.8.parse::<DateTime<Utc>>().unwrap()
                > "2026-08-29T00:00:00Z".parse::<DateTime<Utc>>().unwrap()
        );
        assert_eq!(revised.9, "pending");
        drop(connection);

        let replay = scan_provider(
            &database,
            &device.id,
            CollectorSpec::new(
                "claude",
                "Claude Code CLI",
                vec![source.clone()],
                &["jsonl"],
            ),
        );
        assert_eq!(replay.records_inserted, 0);
        assert_eq!(database.event_count_and_tokens().unwrap(), (1, 210));

        std::fs::write(
            &session,
            claude_request_snapshot("2026-08-29T00:02:00Z", 50, 0, 0, 0, 0, 10),
        )
        .unwrap();
        let stale = scan_provider(
            &database,
            &device.id,
            CollectorSpec::new("claude", "Claude Code CLI", vec![source], &["jsonl"]),
        );
        assert_eq!(stale.records_inserted, 0);
        assert_eq!(stale.measured_records, 1);
        assert_eq!(stale.measured_tokens, 210);
        assert_eq!(database.event_count_and_tokens().unwrap(), (1, 210));
    }

    #[test]
    fn claude_roots_scan_only_known_project_directories_and_deduplicate() {
        let temporary = tempfile::tempdir().unwrap();
        let config = temporary.path().join("claude-config");
        std::fs::create_dir_all(config.join("projects")).unwrap();
        let roots = claude_roots_from(
            vec![config.clone(), config.join(".")],
            Some(temporary.path().join("home")),
        );
        assert_eq!(roots.len(), 3);
        assert!(roots.contains(&config.join("projects").canonicalize().unwrap()));
        assert!(
            roots
                .iter()
                .all(|root| root.file_name().and_then(|value| value.to_str()) == Some("projects"))
        );
    }

    #[test]
    fn grok_discovery_accepts_only_session_update_streams() {
        let temporary = tempfile::tempdir().unwrap();
        let sessions = temporary.path().join("sessions");
        let valid = sessions.join("encoded-project").join("session-id");
        std::fs::create_dir_all(&valid).unwrap();
        std::fs::write(valid.join("updates.jsonl"), "{}\n").unwrap();
        std::fs::write(valid.join("summary.json"), "{}").unwrap();
        std::fs::write(sessions.join("unified.jsonl"), "{}\n").unwrap();
        let unrelated = temporary.path().join("random").join("nested");
        std::fs::create_dir_all(&unrelated).unwrap();
        std::fs::write(unrelated.join("updates.jsonl"), "{}\n").unwrap();

        let files = discover_grok_files(&[sessions]);
        assert_eq!(files.len(), 1);
        assert_eq!(
            files[0].file_name().and_then(|value| value.to_str()),
            Some("updates.jsonl")
        );
        assert_eq!(
            files[0]
                .parent()
                .and_then(Path::file_name)
                .and_then(|value| value.to_str()),
            Some("session-id")
        );
    }

    #[test]
    #[ignore = "reads the current user's real Codex history for an explicit end-to-end validation"]
    fn real_codex_snapshot_is_measured_and_idempotent() {
        let source_files = discover_files(&codex_roots(), &["jsonl"]);
        assert!(
            !source_files.is_empty(),
            "no real Codex JSONL session files were detected"
        );

        let temporary = tempfile::tempdir().expect("create temporary validation directory");
        let snapshot = temporary.path().join("codex-snapshot");
        std::fs::create_dir_all(&snapshot).expect("create snapshot directory");
        for (index, source) in source_files.iter().enumerate() {
            let destination = snapshot.join(format!("{index:06}.jsonl"));
            std::fs::copy(source, destination).expect("copy a read-only local snapshot");
        }

        let database = Database::open(temporary.path().join("arcmeter-validation.db"))
            .expect("open validation database");
        let device = database.ensure_device("test").expect("register device");
        let first = scan_provider(
            &database,
            &device.id,
            CollectorSpec::new("codex", "Codex", vec![snapshot.clone()], &["jsonl"]),
        );
        let first_totals = database
            .event_count_and_tokens()
            .expect("read measured totals");
        let second = scan_provider(
            &database,
            &device.id,
            CollectorSpec::new("codex", "Codex", vec![snapshot], &["jsonl"]),
        );
        let second_totals = database
            .event_count_and_tokens()
            .expect("read repeated totals");

        assert!(
            first.measured_records > 0,
            "no measured Codex records parsed"
        );
        assert!(first.measured_tokens > 0, "no measured Codex tokens parsed");
        assert_eq!(second.records_inserted, 0);
        assert_eq!(first_totals, second_totals);
        println!(
            "ARCMETER_REAL_CODEX files={} records={} tokens={} first_inserted={} second_inserted={}",
            source_files.len(),
            first_totals.0,
            first_totals.1,
            first.records_inserted,
            second.records_inserted
        );
    }
}
