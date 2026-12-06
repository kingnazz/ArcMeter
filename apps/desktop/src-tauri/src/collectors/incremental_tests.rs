//! Regression tests for checkpointed, incremental ingestion.
use super::*;
use std::io::Write;

const CLAUDE_FIXTURE: &str = include_str!("../../tests/fixtures/claude.jsonl");
const CODEX_FIXTURE: &str = include_str!("../../tests/fixtures/codex.jsonl");
const GROK_FIXTURE: &str = include_str!("../../tests/fixtures/grok.jsonl");

type LedgerRow = (String, i64, Option<String>, Option<String>, String);

struct Harness {
    _temporary: tempfile::TempDir,
    root: PathBuf,
    db_path: PathBuf,
    database: Database,
    device_id: String,
}

impl Harness {
    fn new() -> Self {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("sources");
        std::fs::create_dir_all(&root).unwrap();
        let db_path = temporary.path().join("arcmeter.db");
        let database = Database::open(&db_path).unwrap();
        let device_id = database.ensure_device("test").unwrap().id;
        Self {
            _temporary: temporary,
            root,
            db_path,
            database,
            device_id,
        }
    }

    fn spec(&self, provider: &'static str) -> CollectorSpec {
        let roots = vec![self.root.clone()];
        match provider {
            "codex" => CollectorSpec::new("codex", "Codex", roots, &["jsonl"]),
            "claude" => CollectorSpec::new("claude", "Claude Code CLI", roots, &["jsonl"]),
            "grok" => CollectorSpec::new("grok", "Grok Build", roots, &["jsonl"]),
            _ => CollectorSpec::new("gemini", "Gemini CLI", roots, &["jsonl", "json"]),
        }
    }

    fn scan_scoped(
        &self,
        provider: &'static str,
        scope: &ScanScope,
    ) -> (SourceScanResult, PassStats) {
        let mut stats = PassStats::default();
        let result = scan_provider_scoped(
            &self.database,
            &self.device_id,
            self.spec(provider),
            scope,
            &mut stats,
        );
        (result, stats)
    }

    fn scan(&self, provider: &'static str) -> (SourceScanResult, PassStats) {
        self.scan_scoped(provider, &ScanScope::Full)
    }

    /// Simulates an application restart: a fresh `Database` handle and no in-memory
    /// collector cache, only what was persisted in SQLite survives.
    fn restart(&mut self) {
        reset_cache_for_tests(&self.database);
        self.database = Database::open(&self.db_path).unwrap();
    }

    fn ledger(&self) -> Vec<LedgerRow> {
        let connection = rusqlite::Connection::open(&self.db_path).unwrap();
        let mut statement = connection
            .prepare(
                "SELECT id, total_tokens, model, superseded_by_event_id, pricing_status
                 FROM usage_events ORDER BY id",
            )
            .unwrap();
        statement
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    }

    fn checkpoint(&self, provider: &str, path: &Path) -> FileCheckpoint {
        self.database
            .load_checkpoints(provider)
            .unwrap()
            .remove(&safe_path_key(provider, path))
            .expect("checkpoint saved")
    }
}

fn append(path: &Path, text: &str) {
    let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
    file.write_all(text.as_bytes()).unwrap();
    file.sync_all().unwrap();
}

/// Ensures the next write is observable through mtime even on coarse clocks.
fn bump_mtime(path: &Path, seconds: u64) {
    let file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
    file.set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(seconds))
        .unwrap();
}

fn codex_token_line(ordinal: Option<i64>, total: i64) -> String {
    let mut record = serde_json::json!({
        "timestamp": "2026-08-27T12:00:02Z",
        "type": "event_msg",
        "payload": {"type": "token_count", "info": {"last_token_usage": {
            "input_tokens": total - 10, "cached_input_tokens": 0, "output_tokens": 10,
            "total_tokens": total
        }}}
    });
    if let Some(ordinal) = ordinal {
        record["ordinal"] = serde_json::json!(ordinal);
    }
    format!("{record}\n")
}

const CODEX_HEAD: &str = concat!(
    "{\"timestamp\":\"2026-08-27T12:00:00Z\",\"type\":\"session_meta\",\"payload\":{\"id\":\"resume-session\",\"cwd\":\"/work/ArcMeter\"}}\n",
    "{\"timestamp\":\"2026-08-27T12:00:01Z\",\"type\":\"turn_context\",\"payload\":{\"turn_id\":\"t1\",\"model\":\"gpt-5.6-sol\"}}\n",
);

#[test]
fn append_resumes_at_checkpoint_with_parser_context() {
    let harness = Harness::new();
    let session = harness.root.join("session.jsonl");
    // No ordinals: identities fall back to fingerprints that embed the line number,
    // and token records rely on session/model context from earlier lines.
    let mut text = CODEX_HEAD.to_owned();
    text.push_str(&codex_token_line(None, 100));
    std::fs::write(&session, &text).unwrap();
    let (first, first_stats) = harness.scan("codex");
    assert_eq!(first.records_inserted, 1);
    assert_eq!(first_stats.bytes_read, text.len() as u64);

    let appended = codex_token_line(None, 200) + &codex_token_line(None, 300);
    append(&session, &appended);
    bump_mtime(&session, 2);
    let (second, stats) = harness.scan("codex");
    assert_eq!(stats.files_resumed, 1);
    assert_eq!(stats.files_reparsed_from_start, 0);
    assert_eq!(
        stats.bytes_read,
        appended.len() as u64,
        "only the tail is read"
    );
    assert_eq!(second.records_seen, 2);
    assert_eq!(second.records_inserted, 2);
    assert_eq!(second.measured_tokens, 600);

    // Byte-for-byte identical ledger to a one-shot parse of the whole file.
    let reference = Harness::new();
    std::fs::write(reference.root.join("session.jsonl"), text + &appended).unwrap();
    reference.scan("codex");
    let resumed = harness.ledger();
    assert_eq!(resumed, reference.ledger());
    assert!(
        resumed
            .iter()
            .all(|row| row.2.as_deref() == Some("gpt-5.6-sol"))
    );

    let checkpoint = harness.checkpoint("codex", &session);
    assert_eq!(checkpoint.checkpoint_version, ingest::CHECKPOINT_VERSION);
    assert_eq!(checkpoint.last_processed_offset, checkpoint.file_size);
    let state: ingest::ResumeState = serde_json::from_str(&checkpoint.state_json).unwrap();
    assert_eq!(state.lines, 5);
    assert_eq!(
        state.codex.unwrap().session_id.as_deref(),
        Some("resume-session")
    );
}

#[test]
fn every_split_point_matches_a_one_shot_parse() {
    for (provider, fixture, relative) in [
        ("codex", CODEX_FIXTURE, "session.jsonl"),
        ("claude", CLAUDE_FIXTURE, "session.jsonl"),
        ("grok", GROK_FIXTURE, "project/grok-session-1/updates.jsonl"),
    ] {
        let reference = Harness::new();
        let reference_path = reference.root.join(relative);
        std::fs::create_dir_all(reference_path.parent().unwrap()).unwrap();
        std::fs::write(&reference_path, fixture).unwrap();
        reference.scan(provider);
        let expected = reference.ledger();
        assert!(!expected.is_empty(), "{provider} fixture produced rows");

        let lines = fixture.split_inclusive('\n').collect::<Vec<_>>();
        for split in 1..lines.len() {
            let harness = Harness::new();
            let path = harness.root.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, lines[..split].concat()).unwrap();
            harness.scan(provider);
            append(&path, &lines[split..].concat());
            bump_mtime(&path, 2);
            let (_, stats) = harness.scan(provider);
            assert_eq!(stats.files_resumed, 1, "{provider} split {split}");
            assert_eq!(harness.ledger(), expected, "{provider} split {split}");
        }
    }
}

#[test]
fn truncation_reparses_from_start_without_double_counting() {
    let harness = Harness::new();
    let session = harness.root.join("session.jsonl");
    let full = format!(
        "{CODEX_HEAD}{}{}{}",
        codex_token_line(Some(2), 100),
        codex_token_line(Some(3), 200),
        codex_token_line(Some(4), 300)
    );
    std::fs::write(&session, &full).unwrap();
    harness.scan("codex");
    assert_eq!(harness.database.event_count_and_tokens().unwrap(), (3, 600));

    // The log is truncated and restarted (shorter than the checkpoint offset).
    let shorter = format!("{CODEX_HEAD}{}", codex_token_line(Some(2), 100));
    std::fs::write(&session, &shorter).unwrap();
    bump_mtime(&session, 2);
    let (result, stats) = harness.scan("codex");
    assert_eq!(stats.files_reparsed_from_start, 1);
    assert_eq!(stats.files_resumed, 0);
    assert_eq!(result.records_inserted, 0);
    assert_eq!(harness.database.event_count_and_tokens().unwrap(), (3, 600));
    assert_eq!(
        harness.checkpoint("codex", &session).last_processed_offset,
        shorter.len() as i64
    );

    // Growth after the truncation resumes from the new, shorter checkpoint.
    append(&session, &codex_token_line(Some(5), 50));
    bump_mtime(&session, 4);
    let (after, stats) = harness.scan("codex");
    assert_eq!(stats.files_resumed, 1);
    assert_eq!(after.records_inserted, 1);
    assert_eq!(harness.database.event_count_and_tokens().unwrap(), (4, 650));
}

#[test]
fn same_size_rewrite_is_detected_by_prefix_digest() {
    let harness = Harness::new();
    let session = harness.root.join("session.jsonl");
    std::fs::write(
        &session,
        format!("{CODEX_HEAD}{}", codex_token_line(Some(2), 100)),
    )
    .unwrap();
    harness.scan("codex");
    // Rewritten in place with different content that is longer: a naive resume
    // would start mid-record.
    std::fs::write(
        &session,
        format!(
            "{}{}{}",
            CODEX_HEAD.replace("resume-session", "other-session"),
            codex_token_line(Some(2), 100),
            codex_token_line(Some(3), 100)
        ),
    )
    .unwrap();
    bump_mtime(&session, 2);
    let (result, stats) = harness.scan("codex");
    assert_eq!(stats.files_reparsed_from_start, 1);
    assert_eq!(result.records_inserted, 2);
    assert!(
        result
            .diagnostics
            .iter()
            .all(|item| item.code != "malformed_json")
    );
}

#[cfg(unix)]
#[test]
fn rotation_to_a_new_inode_reparses_without_double_counting() {
    let harness = Harness::new();
    let session = harness.root.join("session.jsonl");
    let original = format!(
        "{CODEX_HEAD}{}{}",
        codex_token_line(Some(2), 100),
        codex_token_line(Some(3), 200)
    );
    std::fs::write(&session, &original).unwrap();
    harness.scan("codex");
    let before = harness.checkpoint("codex", &session);

    // Atomic replacement (write elsewhere, rename over) with the old content plus a
    // new record: identical prefix, but a different file.
    let replacement = harness.root.join("session.jsonl.tmp");
    std::fs::write(
        &replacement,
        original.clone() + &codex_token_line(Some(4), 300),
    )
    .unwrap();
    std::fs::rename(&replacement, &session).unwrap();
    bump_mtime(&session, 2);
    let (result, stats) = harness.scan("codex");
    let after = harness.checkpoint("codex", &session);
    assert_ne!(before.file_inode, after.file_inode);
    assert_eq!(stats.files_reparsed_from_start, 1);
    assert_eq!(stats.files_resumed, 0);
    assert_eq!(result.records_inserted, 1);
    assert_eq!(harness.database.event_count_and_tokens().unwrap(), (3, 600));
}

#[test]
fn partial_trailing_record_is_not_checkpointed_until_complete() {
    let harness = Harness::new();
    let session = harness.root.join("session.jsonl");
    let complete = format!("{CODEX_HEAD}{}", codex_token_line(Some(2), 100));
    let next = codex_token_line(Some(3), 200);
    let (half, rest) = next.split_at(next.len() / 2);
    std::fs::write(&session, format!("{complete}{half}")).unwrap();
    let (first, _) = harness.scan("codex");
    assert_eq!(first.records_inserted, 1);
    assert!(
        first
            .diagnostics
            .iter()
            .all(|item| item.code != "malformed_json"),
        "an in-progress write is not reported as corruption"
    );
    let checkpoint = harness.checkpoint("codex", &session);
    assert_eq!(checkpoint.last_processed_offset, complete.len() as i64);
    assert_eq!(checkpoint.file_size, (complete.len() + half.len()) as i64);

    append(&session, rest);
    bump_mtime(&session, 2);
    let (second, stats) = harness.scan("codex");
    assert_eq!(stats.files_resumed, 1);
    assert_eq!(stats.bytes_read, next.len() as u64);
    assert_eq!(second.records_inserted, 1);
    assert_eq!(harness.database.event_count_and_tokens().unwrap(), (2, 300));
}

#[test]
fn unterminated_complete_final_record_is_counted_once() {
    let harness = Harness::new();
    let session = harness.root.join("session.jsonl");
    let last = codex_token_line(Some(3), 200);
    let unterminated = last.trim_end_matches('\n');
    std::fs::write(
        &session,
        format!(
            "{CODEX_HEAD}{}{unterminated}",
            codex_token_line(Some(2), 100)
        ),
    )
    .unwrap();
    let (first, _) = harness.scan("codex");
    assert_eq!(
        first.records_inserted, 2,
        "a writer without a final newline"
    );
    append(&session, &format!("\n{}", codex_token_line(Some(4), 300)));
    bump_mtime(&session, 2);
    let (second, stats) = harness.scan("codex");
    assert_eq!(stats.files_resumed, 1);
    assert_eq!(second.records_inserted, 1);
    assert_eq!(harness.database.event_count_and_tokens().unwrap(), (3, 600));
}

#[test]
fn parser_version_bump_reprocesses_a_resumable_checkpoint() {
    let harness = Harness::new();
    let session = harness.root.join("session.jsonl");
    std::fs::write(
        &session,
        format!("{CODEX_HEAD}{}", codex_token_line(Some(2), 100)),
    )
    .unwrap();
    harness.scan("codex");
    let mut checkpoint = harness.checkpoint("codex", &session);
    checkpoint.parser_version -= 1;
    let connection = harness.database.connection().unwrap();
    crate::db::save_checkpoint_in(&connection, &checkpoint).unwrap();
    drop(connection);

    let (result, stats) = harness.scan("codex");
    assert_eq!(stats.files_reparsed_from_start, 1);
    assert_eq!(stats.bytes_read, std::fs::metadata(&session).unwrap().len());
    assert_eq!(result.records_inserted, 0);
    assert_eq!(
        harness.checkpoint("codex", &session).parser_version,
        CODEX_PARSER_VERSION
    );
    let (_, again) = harness.scan("codex");
    assert_eq!(again.files_parsed, 0);
    assert_eq!(again.files_skipped_unchanged, 1);
}

#[test]
fn legacy_whole_file_checkpoint_is_reparsed_once_on_growth() {
    let harness = Harness::new();
    let session = harness.root.join("session.jsonl");
    let text = format!("{CODEX_HEAD}{}", codex_token_line(None, 100));
    std::fs::write(&session, &text).unwrap();
    harness.scan("codex");
    // Downgrade to what v0.5.1 stored: offset = size, no parser context.
    let mut checkpoint = harness.checkpoint("codex", &session);
    checkpoint.checkpoint_version = 0;
    checkpoint.state_json = "{}".into();
    checkpoint.file_inode = None;
    checkpoint.file_device = None;
    let connection = harness.database.connection().unwrap();
    crate::db::save_checkpoint_in(&connection, &checkpoint).unwrap();
    drop(connection);

    append(&session, &codex_token_line(None, 200));
    bump_mtime(&session, 2);
    let (result, stats) = harness.scan("codex");
    assert_eq!(stats.files_reparsed_from_start, 1);
    assert_eq!(
        result.records_inserted, 1,
        "context from line 1 is still applied"
    );
    assert_eq!(harness.database.event_count_and_tokens().unwrap(), (2, 300));
}

#[test]
fn restart_with_reopened_database_never_double_counts() {
    let mut harness = Harness::new();
    let claude = harness.root.join("claude.jsonl");
    let lines = CLAUDE_FIXTURE.split_inclusive('\n').collect::<Vec<_>>();
    let split = lines.len() / 2;
    std::fs::write(&claude, lines[..split].concat()).unwrap();
    harness.scan("claude");
    let after_first = harness.database.event_count_and_tokens().unwrap();

    harness.restart();
    let (unchanged, stats) = harness.scan("claude");
    assert_eq!(stats.files_parsed, 0);
    assert_eq!(unchanged.records_inserted, 0);
    assert_eq!(
        harness.database.event_count_and_tokens().unwrap(),
        after_first
    );

    append(&claude, &lines[split..].concat());
    bump_mtime(&claude, 2);
    harness.restart();
    let (_, stats) = harness.scan("claude");
    assert_eq!(stats.files_resumed, 1);
    harness.restart();
    harness.scan("claude");

    let reference = Harness::new();
    std::fs::write(reference.root.join("claude.jsonl"), CLAUDE_FIXTURE).unwrap();
    reference.scan("claude");
    assert_eq!(
        harness.database.event_count_and_tokens().unwrap(),
        reference.database.event_count_and_tokens().unwrap()
    );
    assert_eq!(harness.ledger(), reference.ledger());
}

#[test]
fn unchanged_passes_skip_without_reading_and_reuse_cached_totals() {
    let harness = Harness::new();
    for index in 0..20 {
        std::fs::write(
            harness.root.join(format!("session-{index}.jsonl")),
            CODEX_HEAD.replace("resume-session", &format!("s{index}"))
                + &codex_token_line(Some(2), 100),
        )
        .unwrap();
    }
    let (first, stats) = harness.scan("codex");
    assert_eq!(stats.files_parsed, 20);
    assert_eq!(stats.write_transactions, 1, "one batched transaction");
    assert_eq!(first.records_inserted, 20);

    let (second, stats) = harness.scan("codex");
    assert_eq!(stats.files_stated, 20);
    assert_eq!(stats.files_skipped_unchanged, 20);
    assert_eq!(stats.files_parsed, 0);
    assert_eq!(stats.bytes_read, 0);
    assert_eq!(stats.write_transactions, 0);
    assert_eq!(stats.summaries_recomputed, 0);
    assert_eq!(second.measured_tokens, first.measured_tokens);
}

#[test]
fn light_pass_skips_archived_files_and_finds_new_ones() {
    let harness = Harness::new();
    let archived_dir = harness.root.join("2025").join("01");
    std::fs::create_dir_all(&archived_dir).unwrap();
    let archived = archived_dir.join("old.jsonl");
    std::fs::write(
        &archived,
        CODEX_HEAD.to_owned() + &codex_token_line(Some(2), 100),
    )
    .unwrap();
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(10 * 24 * 3_600);
    std::fs::OpenOptions::new()
        .append(true)
        .open(&archived)
        .unwrap()
        .set_modified(old)
        .unwrap();
    harness.scan("codex");
    let (_, warm) = harness.scan_scoped("codex", &ScanScope::Light);
    assert_eq!(warm.files_skipped_cold, 1);
    assert_eq!(warm.files_stated, 0);

    // Unchanged directories are not re-listed.
    let (_, idle) = harness.scan_scoped("codex", &ScanScope::Light);
    assert_eq!(idle.dirs_listed, 0);
    assert!(idle.dirs_reused >= 3);

    let today = harness.root.join("2026").join("12");
    std::fs::create_dir_all(&today).unwrap();
    std::fs::write(
        today.join("new.jsonl"),
        CODEX_HEAD.replace("resume-session", "fresh") + &codex_token_line(Some(2), 50),
    )
    .unwrap();
    let (result, stats) = harness.scan_scoped("codex", &ScanScope::Light);
    assert_eq!(result.records_inserted, 1);
    assert_eq!(stats.files_parsed, 1);
    assert_eq!(stats.files_skipped_cold, 1);
}

#[test]
fn event_scoped_pass_touches_only_owned_paths() {
    let harness = Harness::new();
    let session = harness.root.join("session.jsonl");
    std::fs::write(
        &session,
        CODEX_HEAD.to_owned() + &codex_token_line(Some(2), 100),
    )
    .unwrap();
    let outside = harness.db_path.with_file_name("elsewhere.jsonl");
    std::fs::write(
        &outside,
        CODEX_HEAD.to_owned() + &codex_token_line(Some(2), 100),
    )
    .unwrap();
    let ignored = harness.root.join("notes.txt");
    std::fs::write(&ignored, "x").unwrap();
    let (result, stats) = harness.scan_scoped(
        "codex",
        &ScanScope::Paths(vec![session.clone(), outside, ignored, session.clone()]),
    );
    assert_eq!(stats.files_stated, 1);
    assert_eq!(result.records_inserted, 1);
}

#[test]
fn repricing_runs_only_for_written_rows_or_changed_rules() {
    let harness = Harness::new();
    let session = harness.root.join("claude.jsonl");
    std::fs::write(&session, CLAUDE_FIXTURE).unwrap();
    // First valuation of an empty ledger records the pricing fingerprint.
    assert!(
        crate::pricing::reprice_if_rules_changed(&harness.database)
            .unwrap()
            .is_some()
    );
    assert!(
        crate::pricing::reprice_if_rules_changed(&harness.database)
            .unwrap()
            .is_none()
    );

    harness.scan("claude");
    let (_, idle) = harness.scan("claude");
    assert_eq!(idle.rows_repriced, 0);
    assert!(
        crate::pricing::reprice_if_rules_changed(&harness.database)
            .unwrap()
            .is_none()
    );

    let connection = rusqlite::Connection::open(&harness.db_path).unwrap();
    let valued_before: i64 = connection
        .query_row(
            "SELECT COALESCE(SUM(estimated_api_value_usd_micros), 0) FROM usage_events",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(valued_before > 0);
    connection
        .execute(
            "UPDATE pricing SET output_usd_micros_per_million = output_usd_micros_per_million * 2
             WHERE provider = 'claude'",
            [],
        )
        .unwrap();
    drop(connection);
    let repriced = crate::pricing::reprice_if_rules_changed(&harness.database)
        .unwrap()
        .expect("a changed pricing table triggers one full revaluation");
    assert!(repriced > 0);
    assert!(
        crate::pricing::reprice_if_rules_changed(&harness.database)
            .unwrap()
            .is_none()
    );
    let connection = rusqlite::Connection::open(&harness.db_path).unwrap();
    let valued_after: i64 = connection
        .query_row(
            "SELECT COALESCE(SUM(estimated_api_value_usd_micros), 0) FROM usage_events",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(valued_after > valued_before);
}

#[test]
fn targeted_reprice_values_rows_inserted_without_pricing() {
    // Gemini rows are inserted unpriced and valued inside the same transaction.
    let harness = Harness::new();
    std::fs::write(
        harness.root.join("session.jsonl"),
        include_str!("../../tests/fixtures/gemini.jsonl"),
    )
    .unwrap();
    let (result, stats) = harness.scan("gemini");
    assert!(result.records_inserted > 0);
    let full = Harness::new();
    std::fs::write(
        full.root.join("session.jsonl"),
        include_str!("../../tests/fixtures/gemini.jsonl"),
    )
    .unwrap();
    full.scan("gemini");
    crate::pricing::reprice_events(&full.database).unwrap();
    assert_eq!(
        harness.ledger(),
        full.ledger(),
        "same values as a full reprice"
    );
    let _ = stats;
}
