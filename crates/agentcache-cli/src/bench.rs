//! In-process benchmark suite for AgentCache v0.1.
//!
//! The benchmark opens temporary SQLite disk stores under a unique directory
//! and never touches a live cache or requires a running daemon. Each
//! benchmark uses its own subdirectory so stores are fully isolated and can be
//! dropped cleanly before the temporary directory is removed.

use std::cmp::Ordering;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use agentcache_core::{
    generate_version, DiskStore, GetRequest, GetState, HybridCache, KeySpec, Limits, Persistence,
    Policy, SetRequest, SystemClock,
};
use agentcache_disk::{DiskConfig, SqliteDiskStore};
use serde::Serialize;

/// Plaintext value size used by every benchmark (1 KiB).
const VALUE_BYTES: usize = 1024;
/// Concurrent callers in the single-flight stampede benchmark.
const SINGLE_FLIGHT_THREADS: usize = 32;
/// Time the single-flight loader spends loading.
const SINGLE_FLIGHT_LOADER_DELAY: Duration = Duration::from_millis(25);
/// Upper bound for disk writes so default iterations finish quickly.
const MAX_DISK_WRITES: usize = 500;
/// Maximum number of seeded keys for the L1 hit pool.
const L1_POOL_MAX: usize = 256;
/// Maximum number of seeded keys for the disk read pool.
const DISK_READ_POOL_MAX: usize = 64;
/// Entry TTL used by benchmark data.
const BENCH_TTL_MS: u64 = 300_000;

/// Options for the in-process benchmark command.
#[derive(Debug, Clone)]
pub struct BenchOptions {
    /// Parent directory for the temporary benchmark directory. `None` uses
    /// the system temporary directory.
    pub parent_home: Option<PathBuf>,
    /// Number of iterations for the latency benchmarks.
    pub iterations: usize,
    /// When true, print a JSON report; otherwise print a text table.
    pub json: bool,
}

#[derive(Debug, Serialize)]
struct BenchReport {
    version: &'static str,
    iterations: usize,
    value_bytes: usize,
    benchmarks: Benchmarks,
    single_flight: SingleFlightReport,
}

#[derive(Debug, Serialize)]
struct Benchmarks {
    l1_hits: LatencyReport,
    disk_reads: LatencyReport,
    disk_writes: LatencyReport,
}

#[derive(Debug, Clone, Serialize)]
struct LatencyReport {
    count: usize,
    elapsed_ms: f64,
    ops_per_sec: f64,
    p50_us: f64,
    p95_us: f64,
    p99_us: f64,
    mean_us: f64,
    max_us: f64,
}

#[derive(Debug, Clone, Serialize)]
struct SingleFlightReport {
    threads: usize,
    loader_runs: usize,
    elapsed_ms: f64,
    count: usize,
    ops_per_sec: f64,
    p50_us: f64,
    p95_us: f64,
    p99_us: f64,
}

/// Removes the temporary benchmark directory on drop.
struct TempRoot {
    path: PathBuf,
}

impl TempRoot {
    fn create(parent: &Path) -> Result<Self, String> {
        fs::create_dir_all(parent).map_err(|error| {
            format!(
                "cannot create benchmark parent directory {}: {error}",
                parent.display()
            )
        })?;
        let unique = generate_version().unwrap_or_else(|_| {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0);
            format!("{nanos:x}")
        });
        let path = parent.join(format!("bench-{}-{unique}", std::process::id()));
        fs::create_dir_all(&path).map_err(|error| {
            format!(
                "cannot create benchmark directory {}: {error}",
                path.display()
            )
        })?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        for _ in 0..5 {
            match fs::remove_dir_all(&self.path) {
                Ok(()) => break,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
                Err(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
    }
}

/// Runs the benchmark suite and prints either JSON or a text table.
pub fn run(options: BenchOptions) -> Result<(), String> {
    if options.iterations == 0 {
        return Err("iterations must be at least 1".to_string());
    }
    let parent = options.parent_home.unwrap_or_else(std::env::temp_dir);
    let temp = TempRoot::create(&parent)?;
    let value = test_value();

    let l1_hits = bench_l1_hits(temp.path(), &value, options.iterations)?;
    let disk_reads = bench_disk_reads(temp.path(), &value, options.iterations)?;
    let disk_writes = bench_disk_writes(temp.path(), &value, options.iterations)?;
    let single_flight = bench_single_flight(temp.path(), &value)?;

    let report = BenchReport {
        version: env!("CARGO_PKG_VERSION"),
        iterations: options.iterations,
        value_bytes: value.len(),
        benchmarks: Benchmarks {
            l1_hits,
            disk_reads,
            disk_writes,
        },
        single_flight,
    };
    if options.json {
        let encoded = serde_json::to_string_pretty(&report)
            .map_err(|error| format!("cannot serialize benchmark report: {error}"))?;
        println!("{encoded}");
    } else {
        print_text_report(&report);
    }
    Ok(())
}

fn test_value() -> Vec<u8> {
    (0..VALUE_BYTES)
        .map(|index| b'a' + (index % 26) as u8)
        .collect()
}

fn open_cache(dir: &Path, policy: Policy) -> Result<(Arc<dyn DiskStore>, HybridCache), String> {
    let store = SqliteDiskStore::open(DiskConfig::new(dir)).map_err(|error| {
        format!(
            "cannot open benchmark disk store at {}: {error}",
            dir.display()
        )
    })?;
    let disk: Arc<dyn DiskStore> = Arc::new(store);
    let cache = HybridCache::open(disk.clone(), policy, Arc::new(SystemClock))
        .map_err(|error| format!("cannot open benchmark cache at {}: {error}", dir.display()))?;
    Ok((disk, cache))
}

fn bench_l1_hits(root: &Path, value: &[u8], iterations: usize) -> Result<LatencyReport, String> {
    let dir = root.join("l1-hits");
    let (disk, cache) = open_cache(&dir, Policy::default())?;
    let pool_size = iterations.min(L1_POOL_MAX);
    let mut requests = Vec::with_capacity(pool_size);
    for index in 0..pool_size {
        let key = format!("l1-{index}");
        let mut set = SetRequest::new(
            "bench",
            KeySpec::raw(key.clone()),
            value.to_vec(),
            BENCH_TTL_MS,
        );
        set.persistence = Persistence::MemoryOnly;
        let result = cache
            .set(&set)
            .map_err(|error| format!("benchmark seed failed: {error}"))?;
        if result.persisted {
            return Err("memory-only benchmark seed unexpectedly persisted".to_string());
        }
        requests.push(GetRequest::new("bench", KeySpec::raw(key)));
    }

    let report = timed_loop(iterations, |index| {
        let result = cache
            .get(&requests[index % pool_size])
            .map_err(|error| format!("benchmark L1 lookup failed: {error}"))?;
        match result.state {
            GetState::Fresh if result.entry.is_some() => Ok(()),
            state => Err(format!("benchmark L1 lookup returned {state:?}")),
        }
    })?;
    drop(cache);
    drop(disk);
    Ok(report)
}

fn bench_disk_reads(root: &Path, value: &[u8], iterations: usize) -> Result<LatencyReport, String> {
    let dir = root.join("disk-reads");
    let policy = Policy {
        limits: Limits {
            max_memory_bytes: 0,
            ..Limits::default()
        },
        encryption_enabled: false,
    };
    let (disk, cache) = open_cache(&dir, policy)?;
    let pool_size = iterations.min(DISK_READ_POOL_MAX);
    let mut requests = Vec::with_capacity(pool_size);
    for index in 0..pool_size {
        let key = format!("disk-read-{index}");
        let mut set = SetRequest::new(
            "bench",
            KeySpec::raw(key.clone()),
            value.to_vec(),
            BENCH_TTL_MS,
        );
        set.persistence = Persistence::Disk;
        let result = cache
            .set(&set)
            .map_err(|error| format!("benchmark disk seed failed: {error}"))?;
        if !result.persisted {
            return Err("disk benchmark seed did not persist".to_string());
        }
        requests.push(GetRequest::new("bench", KeySpec::raw(key)));
    }

    let report = timed_loop(iterations, |index| {
        let result = cache
            .get(&requests[index % pool_size])
            .map_err(|error| format!("benchmark disk read failed: {error}"))?;
        match result.state {
            GetState::Fresh if result.entry.is_some() => Ok(()),
            state => Err(format!("benchmark disk read returned {state:?}")),
        }
    })?;
    let stats = cache
        .stats()
        .map_err(|error| format!("benchmark stats failed: {error}"))?;
    if stats.core.l1_entries != 0 {
        return Err("L1 must be disabled for the disk read benchmark".to_string());
    }
    drop(cache);
    drop(disk);
    Ok(report)
}

fn bench_disk_writes(
    root: &Path,
    value: &[u8],
    iterations: usize,
) -> Result<LatencyReport, String> {
    let dir = root.join("disk-writes");
    let (disk, cache) = open_cache(&dir, Policy::default())?;
    let count = iterations.min(MAX_DISK_WRITES);
    let mut requests = Vec::with_capacity(count);
    for index in 0..count {
        let key = format!("disk-write-{index}");
        let mut set = SetRequest::new("bench", KeySpec::raw(key), value.to_vec(), BENCH_TTL_MS);
        set.persistence = Persistence::Disk;
        requests.push(set);
    }

    let report = timed_loop(count, |index| {
        let result = cache
            .set(&requests[index])
            .map_err(|error| format!("benchmark disk write failed: {error}"))?;
        if result.persisted {
            Ok(())
        } else {
            Err("benchmark disk write was not persisted".to_string())
        }
    })?;
    drop(cache);
    drop(disk);
    Ok(report)
}

fn bench_single_flight(root: &Path, value: &[u8]) -> Result<SingleFlightReport, String> {
    let dir = root.join("single-flight");
    let (disk, cache) = open_cache(&dir, Policy::default())?;
    let start_barrier = Arc::new(Barrier::new(SINGLE_FLIGHT_THREADS));
    let loader_runs = Arc::new(AtomicUsize::new(0));
    let wall_start = Instant::now();

    let outcomes: Vec<Result<f64, String>> = {
        let cache_ref = &cache;
        std::thread::scope(|scope| {
            let handles: Vec<_> =
                (0..SINGLE_FLIGHT_THREADS)
                    .map(|_| {
                        let barrier = Arc::clone(&start_barrier);
                        let runs = Arc::clone(&loader_runs);
                        let load_value = value.to_vec();
                        let expected_value = value.to_vec();
                        scope.spawn(move || -> Result<f64, String> {
                            let request = GetRequest::new("bench", KeySpec::raw("stampede"));
                            barrier.wait();
                            let operation_start = Instant::now();
                            let result = cache_ref
                                .get_or_load(&request, move || {
                                    runs.fetch_add(1, AtomicOrdering::SeqCst);
                                    std::thread::sleep(SINGLE_FLIGHT_LOADER_DELAY);
                                    Ok(SetRequest::new(
                                        "bench",
                                        KeySpec::raw("stampede"),
                                        load_value,
                                        BENCH_TTL_MS,
                                    ))
                                })
                                .map_err(|error| {
                                    format!("single-flight get_or_load failed: {error}")
                                })?;
                            let elapsed_us = operation_start.elapsed().as_nanos() as f64 / 1000.0;
                            match (result.state, &result.entry) {
                                (GetState::Fresh, Some(entry)) if entry.value == expected_value => {
                                    Ok(elapsed_us)
                                }
                                _ => Err("single-flight call did not return the loaded value"
                                    .to_string()),
                            }
                        })
                    })
                    .collect();
            handles
                .into_iter()
                .map(|handle| {
                    handle
                        .join()
                        .unwrap_or_else(|_| Err("single-flight worker panicked".to_string()))
                })
                .collect()
        })
    };

    let elapsed = wall_start.elapsed();
    drop(cache);
    drop(disk);

    let mut latencies = Vec::with_capacity(outcomes.len());
    for outcome in outcomes {
        latencies.push(outcome?);
    }
    let loader_run_count = loader_runs.load(AtomicOrdering::SeqCst);
    if loader_run_count != 1 {
        return Err(format!(
            "single-flight loader ran {loader_run_count} times; expected 1"
        ));
    }
    let latency = LatencyReport::from_latencies(latencies, elapsed);
    Ok(SingleFlightReport {
        threads: SINGLE_FLIGHT_THREADS,
        loader_runs: loader_run_count,
        elapsed_ms: latency.elapsed_ms,
        count: latency.count,
        ops_per_sec: latency.ops_per_sec,
        p50_us: latency.p50_us,
        p95_us: latency.p95_us,
        p99_us: latency.p99_us,
    })
}

fn timed_loop<F>(count: usize, mut operation: F) -> Result<LatencyReport, String>
where
    F: FnMut(usize) -> Result<(), String>,
{
    let mut latencies = Vec::with_capacity(count);
    let wall_start = Instant::now();
    for index in 0..count {
        let operation_start = Instant::now();
        operation(index)?;
        latencies.push(operation_start.elapsed().as_nanos() as f64 / 1000.0);
    }
    let elapsed = wall_start.elapsed();
    Ok(LatencyReport::from_latencies(latencies, elapsed))
}

impl LatencyReport {
    fn from_latencies(mut latencies: Vec<f64>, elapsed: Duration) -> Self {
        let count = latencies.len();
        let elapsed_secs = elapsed.as_secs_f64();
        let mean_us = if count == 0 {
            0.0
        } else {
            latencies.iter().sum::<f64>() / count as f64
        };
        latencies.sort_by(|left, right| left.partial_cmp(right).unwrap_or(Ordering::Equal));
        let p50_us = percentile(&latencies, 0.50);
        let p95_us = percentile(&latencies, 0.95);
        let p99_us = percentile(&latencies, 0.99);
        let max_us = latencies.last().copied().unwrap_or(0.0);
        Self {
            count,
            elapsed_ms: round(elapsed_secs * 1000.0, 3),
            ops_per_sec: if elapsed_secs > 0.0 {
                round(count as f64 / elapsed_secs, 2)
            } else {
                0.0
            },
            p50_us: round(p50_us, 3),
            p95_us: round(p95_us, 3),
            p99_us: round(p99_us, 3),
            mean_us: round(mean_us, 3),
            max_us: round(max_us, 3),
        }
    }
}

fn percentile(sorted: &[f64], fraction: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let last = sorted.len() - 1;
    let index = ((last as f64) * fraction).round() as usize;
    sorted[index.min(last)]
}

fn round(value: f64, digits: i32) -> f64 {
    let factor = 10f64.powi(digits);
    (value * factor).round() / factor
}

fn print_text_report(report: &BenchReport) {
    println!(
        "AgentCache bench {} (iterations={}, value_bytes={})",
        report.version, report.iterations, report.value_bytes
    );
    println!(
        "{:<14} {:>7} {:>12} {:>10} {:>10} {:>10} {:>11}",
        "benchmark", "count", "ops/sec", "p50_us", "p95_us", "p99_us", "elapsed_ms"
    );
    print_row("l1_hits", &report.benchmarks.l1_hits);
    print_row("disk_reads", &report.benchmarks.disk_reads);
    print_row("disk_writes", &report.benchmarks.disk_writes);
    let flight = &report.single_flight;
    println!(
        "{:<14} {:>7} {:>12.2} {:>10.3} {:>10.3} {:>10.3} {:>11.3}",
        "single_flight",
        flight.threads,
        flight.ops_per_sec,
        flight.p50_us,
        flight.p95_us,
        flight.p99_us,
        flight.elapsed_ms
    );
    println!(
        "single_flight: threads={} loader_runs={} elapsed_ms={:.3}",
        flight.threads, flight.loader_runs, flight.elapsed_ms
    );
}

fn print_row(name: &str, report: &LatencyReport) {
    println!(
        "{:<14} {:>7} {:>12.2} {:>10.3} {:>10.3} {:>10.3} {:>11.3}",
        name,
        report.count,
        report.ops_per_sec,
        report.p50_us,
        report.p95_us,
        report.p99_us,
        report.elapsed_ms
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentile_handles_empty_single_and_multiple_samples() {
        assert_eq!(percentile(&[], 0.5), 0.0);
        assert_eq!(percentile(&[10.0], 0.99), 10.0);
        let sorted = [1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0, 10.0];
        assert_eq!(percentile(&sorted, 0.50), 6.0);
        assert_eq!(percentile(&sorted, 0.95), 10.0);
        assert_eq!(percentile(&sorted, 0.99), 10.0);
    }

    #[test]
    fn latency_report_rounds_and_computes_rates() {
        let report = LatencyReport::from_latencies(
            vec![1000.0, 2000.0, 3000.0, 4000.0],
            Duration::from_millis(100),
        );
        assert_eq!(report.count, 4);
        assert_eq!(report.elapsed_ms, 100.0);
        assert_eq!(report.ops_per_sec, 40.0);
        assert_eq!(report.p50_us, 3000.0);
        assert_eq!(report.p95_us, 4000.0);
        assert_eq!(report.max_us, 4000.0);
        assert_eq!(report.mean_us, 2500.0);
    }

    #[test]
    fn benchmark_suite_runs_in_process_without_a_daemon() {
        let temp = TempRoot::create(&std::env::temp_dir()).unwrap();
        let value = test_value();
        let l1 = bench_l1_hits(temp.path(), &value, 5).unwrap();
        let reads = bench_disk_reads(temp.path(), &value, 5).unwrap();
        let writes = bench_disk_writes(temp.path(), &value, 5).unwrap();
        let flight = bench_single_flight(temp.path(), &value).unwrap();
        assert_eq!(l1.count, 5);
        assert_eq!(reads.count, 5);
        assert_eq!(writes.count, 5);
        assert_eq!(flight.threads, SINGLE_FLIGHT_THREADS);
        assert_eq!(flight.loader_runs, 1);
        assert!(flight.elapsed_ms > 0.0);
    }
}
