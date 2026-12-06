//! Base-commit counterpart of `src/collectors/bench.rs`. `scripts/bench/run.sh` copies
//! this file into a worktree of the pre-optimisation commit as `src/collectors/bench.rs`
//! and registers it; it is not compiled in this tree. The measurement helpers and the
//! appended records are identical so the two runs are comparable. The base collector
//! has a single entry point (`scan_all`), which the old 60 s loop ran together with the
//! two tray dashboards on every tick.
use super::*;
use std::io::Write;

#[derive(Clone, Copy, Default)]
struct Sample {
    thread_cpu_ns: u64,
    process_cpu_ticks: u64,
    rchar: u64,
    wchar: u64,
    syscr: u64,
    syscw: u64,
}

fn sample() -> Sample {
    let read = |path: &str| std::fs::read_to_string(path).unwrap_or_default();
    let thread_cpu_ns = read("/proc/thread-self/schedstat")
        .split_whitespace()
        .next()
        .and_then(|value| value.parse().ok())
        .unwrap_or_default();
    let stat = read("/proc/self/stat");
    let fields = stat
        .rsplit_once(')')
        .map(|(_, rest)| rest.split_whitespace().collect::<Vec<_>>())
        .unwrap_or_default();
    // utime and stime are fields 14 and 15 (1-based), i.e. 11 and 12 after the name.
    let process_cpu_ticks = fields
        .get(11)
        .zip(fields.get(12))
        .and_then(|(user, system)| Some(user.parse::<u64>().ok()? + system.parse::<u64>().ok()?))
        .unwrap_or_default();
    let io = read("/proc/self/io");
    let value = |key: &str| {
        io.lines()
            .find_map(|line| line.strip_prefix(key))
            .and_then(|rest| rest.trim().parse().ok())
            .unwrap_or_default()
    };
    Sample {
        thread_cpu_ns,
        process_cpu_ticks,
        rchar: value("rchar:"),
        wchar: value("wchar:"),
        syscr: value("syscr:"),
        syscw: value("syscw:"),
    }
}

fn peak_rss_kib() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .unwrap_or_default()
        .lines()
        .find_map(|line| line.strip_prefix("VmHWM:"))
        .and_then(|rest| rest.trim().trim_end_matches("kB").trim().parse().ok())
        .unwrap_or_default()
}

/// Shows up in `strace` output so syscalls can be attributed to phases.
fn marker(name: &str) {
    let _ = std::fs::metadata(format!("/__arcmeter_bench__/{name}"));
}

fn phase<T>(name: &str, action: impl FnOnce() -> T, describe: impl FnOnce(&T) -> String) -> T {
    marker(&format!("begin-{name}"));
    let before = sample();
    let started = std::time::Instant::now();
    let output = action();
    let wall = started.elapsed();
    let after = sample();
    marker(&format!("end-{name}"));
    println!(
        "BENCH phase={name} wall_ms={:.1} thread_cpu_ms={:.1} process_cpu_ms={} rchar={} wchar={} syscr={} syscw={} peak_rss_kib={} {}",
        wall.as_secs_f64() * 1_000.0,
        (after.thread_cpu_ns - before.thread_cpu_ns) as f64 / 1e6,
        (after.process_cpu_ticks - before.process_cpu_ticks) * 10,
        after.rchar - before.rchar,
        after.wchar - before.wchar,
        after.syscr - before.syscr,
        after.syscw - before.syscw,
        peak_rss_kib(),
        describe(&output),
    );
    output
}

/// Appends deterministic records (identical in the base harness) to the active
/// sessions listed by the generator. Returns the touched paths.
pub(super) fn append_round(home: &Path, round: usize) -> Vec<PathBuf> {
    let listing = std::fs::read_to_string(home.join("active-sessions.txt")).unwrap();
    let mut touched = Vec::new();
    for (index, line) in listing.lines().enumerate() {
        let (provider, path) = line.split_once('\t').unwrap();
        let path = PathBuf::from(path);
        let mut file = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        for record in 0..20 {
            let text = if provider == "claude" {
                serde_json::json!({
                    "type": "assistant", "sessionId": format!("bench-{index}"),
                    "timestamp": "2026-12-01T10:00:00Z", "cwd": "/work/bench",
                    "requestId": format!("bench-{round}-{index}-{record}"),
                    "message": {"id": format!("bench-msg-{round}-{index}-{record}"),
                        "model": "claude-sonnet-5-20260801",
                        "content": [{"type": "text", "text": "x".repeat(2_000)}],
                        "usage": {"input_tokens": 100 + record, "cache_read_input_tokens": 1_000,
                            "cache_creation_input_tokens": 50, "output_tokens": 200}}
                })
            } else {
                serde_json::json!({
                    "timestamp": "2026-12-01T10:00:00Z",
                    "ordinal": 1_000_000 + round * 1_000 + record,
                    "type": "event_msg",
                    "payload": {"type": "token_count", "info": {"last_token_usage": {
                        "input_tokens": 1_000 + record, "cached_input_tokens": 500,
                        "output_tokens": 100, "total_tokens": 1_100 + record}}}
                })
            };
            writeln!(file, "{text}").unwrap();
        }
        touched.push(path);
    }
    touched
}

fn bench_paths() -> (PathBuf, PathBuf) {
    let home = PathBuf::from(std::env::var_os("ARCMETER_BENCH_HOME").expect("set ARCMETER_BENCH_HOME"));
    assert_eq!(
        std::env::var_os("HOME").map(PathBuf::from),
        Some(home.clone()),
        "HOME must point at the synthetic history"
    );
    let database = PathBuf::from(std::env::var_os("ARCMETER_BENCH_DB").expect("set ARCMETER_BENCH_DB"));
    let _ = std::fs::remove_file(&database);
    let _ = std::fs::remove_file(database.with_extension("db-wal"));
    let _ = std::fs::remove_file(database.with_extension("db-shm"));
    (home, database)
}

fn describe(report: &ScanReport) -> String {
    format!("sources={} rows_inserted={}", report.sources.len(), report.total_inserted)
}

#[test]
#[ignore = "benchmark: run scripts/bench/run.sh"]
fn collection_benchmark() {
    let (home, database_path) = bench_paths();
    let database = Database::open(&database_path).unwrap();
    let device = database.ensure_device("bench").unwrap();
    let pass = || scan_all(&database, &device.id);

    let report = phase("cold", pass, describe);
    for round in 0..3 {
        phase(&format!("idle_full_{round}"), pass, describe);
    }
    phase(
        "tray_dashboards",
        || {
            crate::analytics::dashboard(&database, "today", &report).unwrap();
            crate::analytics::dashboard(&database, "month", &report).unwrap();
        },
        |_| String::new(),
    );
    append_round(&home, 0);
    phase("append_events", pass, describe);
    append_round(&home, 1);
    phase("append_light", pass, describe);
    append_round(&home, 2);
    phase("append_full", pass, describe);
    let (events, tokens) = database.event_count_and_tokens().unwrap();
    println!("BENCH totals events={events} tokens={tokens}");
}
