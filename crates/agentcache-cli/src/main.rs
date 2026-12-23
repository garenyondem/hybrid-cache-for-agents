//! `agentcache` command-line interface for AgentCache v0.1.
//!
//! Subcommands: `serve`, `mcp`, `doctor`, `stats`, `get`, `set`, `delete`,
//! `invalidate`, `erase`, `prune`, `stop`, and `bench`.
//!
//! Client commands resolve the daemon URL from `--url` or `AGENTCACHE_URL` first
//! and otherwise discover it from `--home`, `AGENTCACHE_HOME`, or the default
//! home. Bearer tokens come from `--token`, `AGENTCACHE_TOKEN`, or a matching
//! `daemon.json`. Error messages never print bearer tokens.

#![forbid(unsafe_code)]

mod bench;
mod doctor;

use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use agentcache_client::{
    CacheClient, ClientError, DeleteRequestWire, EntryWire, EraseRequestWire, GetRequestWire,
    GetState, InvalidateRequestWire, KeySpec, Persistence, SetRequestWire,
};
use agentcache_protocol::encode_base64;
use clap::{Args, Parser, Subcommand, ValueEnum};

/// Default TTL for `agentcache set` in milliseconds.
const DEFAULT_TTL_MS: u64 = 300_000;
/// Default content type for values supplied with `--value`.
const DEFAULT_TEXT_CONTENT_TYPE: &str = "text/plain; charset=utf-8";
/// Default content type for values supplied with `--file`.
const DEFAULT_BINARY_CONTENT_TYPE: &str = "application/octet-stream";
/// Default iteration count for `agentcache bench`.
const DEFAULT_BENCH_ITERATIONS: usize = 2000;

#[derive(Debug, Parser)]
#[command(
    name = "agentcache",
    version,
    about = "AgentCache v0.1 cache daemon, MCP server, and client CLI",
    disable_help_subcommand = true
)]
struct Cli {
    /// AgentCache home directory (default: AGENTCACHE_HOME or ~/.agentcache)
    #[arg(long, global = true, value_name = "DIR")]
    home: Option<PathBuf>,
    /// Bearer token override (default: AGENTCACHE_TOKEN or daemon.json)
    #[arg(long, global = true, value_name = "TOKEN")]
    token: Option<String>,
    /// Explicit daemon base URL (default: AGENTCACHE_URL or daemon.json)
    #[arg(long, global = true, value_name = "URL")]
    url: Option<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run the local AgentCache daemon
    Serve(ServeArgs),
    /// Run the stdio MCP server
    Mcp(McpArgs),
    /// Check daemon discovery, health, disk directory, and lock state
    Doctor {
        /// Emit a JSON report
        #[arg(long)]
        json: bool,
    },
    /// Show cache statistics
    Stats {
        /// Emit the wire JSON response
        #[arg(long)]
        json: bool,
    },
    /// Read a cached value
    Get(GetArgs),
    /// Store a cached value
    Set(SetArgs),
    /// Delete a cached value
    Delete(DeleteArgs),
    /// Invalidate tags in a namespace
    Invalidate(InvalidateArgs),
    /// Erase a namespace or data subjects
    Erase(EraseArgs),
    /// Prune expired entries from memory and disk
    Prune {
        /// Emit the wire JSON response
        #[arg(long)]
        json: bool,
    },
    /// Shut down the running daemon
    Stop,
    /// Run the in-process benchmark suite
    Bench(BenchArgs),
}

#[derive(Debug, Args)]
struct ServeArgs {
    /// Path to a JSON configuration file
    #[arg(long, value_name = "FILE")]
    config: Option<PathBuf>,
    /// Loopback port to bind; 0 selects an ephemeral port
    #[arg(long, value_name = "PORT")]
    port: Option<u16>,
}

#[derive(Debug, Args)]
struct McpArgs {
    /// Config file forwarded to an auto-started daemon
    #[arg(long, value_name = "FILE")]
    config: Option<PathBuf>,
}

#[derive(Debug, Args)]
struct GetArgs {
    /// Namespace to read from
    namespace: String,
    /// Raw key
    key: String,
    /// Return a stale entry when inside its stale window
    #[arg(long)]
    allow_stale: bool,
    /// Emit the wire JSON response
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum PersistenceArg {
    Auto,
    Memory,
    Disk,
}

impl From<PersistenceArg> for Persistence {
    fn from(value: PersistenceArg) -> Self {
        match value {
            PersistenceArg::Auto => Persistence::Auto,
            PersistenceArg::Memory => Persistence::MemoryOnly,
            PersistenceArg::Disk => Persistence::Disk,
        }
    }
}

#[derive(Debug, Args)]
struct SetArgs {
    /// Namespace to write to
    namespace: String,
    /// Raw key
    key: String,
    /// Value text to store
    #[arg(
        long,
        value_name = "TEXT",
        conflicts_with = "file",
        required_unless_present = "file"
    )]
    value: Option<String>,
    /// File whose bytes are stored
    #[arg(
        long,
        value_name = "PATH",
        conflicts_with = "value",
        required_unless_present = "value"
    )]
    file: Option<PathBuf>,
    /// Media type of the value
    #[arg(long, value_name = "MIME")]
    content_type: Option<String>,
    /// Time-to-live in milliseconds
    #[arg(long, value_name = "N", default_value_t = DEFAULT_TTL_MS)]
    ttl_ms: u64,
    /// Stale window in milliseconds after freshness ends
    #[arg(long, value_name = "N", default_value_t = 0)]
    stale_ms: u64,
    /// Tag attached to the entry (repeatable)
    #[arg(long = "tag", value_name = "TAG")]
    tags: Vec<String>,
    /// Data subject attached to the entry (repeatable)
    #[arg(long = "subject", value_name = "SUBJ")]
    subjects: Vec<String>,
    /// Persistence mode
    #[arg(long, value_enum, value_name = "MODE", default_value = "auto")]
    persistence: PersistenceArg,
    /// Emit the wire JSON response
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct DeleteArgs {
    /// Namespace to delete from
    namespace: String,
    /// Raw key
    key: String,
    /// Delete only when the current entry has this exact version
    #[arg(long, value_name = "VERSION")]
    expected_version: Option<String>,
    /// Emit the wire JSON response
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct InvalidateArgs {
    /// Namespace that owns the tags
    namespace: String,
    /// Tags to invalidate (one or more)
    #[arg(required = true, value_name = "TAG")]
    tags: Vec<String>,
    /// Emit the wire JSON response
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct EraseArgs {
    /// Namespace to erase from
    namespace: String,
    /// Erase every entry in the namespace
    #[arg(long)]
    all: bool,
    /// Data subject to erase (repeatable)
    #[arg(long = "subject", value_name = "SUBJ")]
    subjects: Vec<String>,
    /// Emit the wire JSON response
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct BenchArgs {
    /// Number of iterations for the latency benchmarks
    #[arg(long, value_name = "N", default_value_t = DEFAULT_BENCH_ITERATIONS)]
    iterations: usize,
    /// Emit a JSON report
    #[arg(long)]
    json: bool,
}

struct GlobalOptions {
    home: Option<PathBuf>,
    token: Option<String>,
    url: Option<String>,
}

impl GlobalOptions {
    fn resolved_home(&self) -> PathBuf {
        match self.home.as_deref() {
            Some(home) if !home.as_os_str().is_empty() => home.to_path_buf(),
            _ => agentcache_protocol::default_home(),
        }
    }

    fn explicit_token(&self) -> Option<&str> {
        self.token.as_deref().filter(|token| !token.is_empty())
    }

    fn client_result(&self) -> Result<CacheClient, ClientError> {
        let home = self.resolved_home();
        let url = self.url.as_deref().filter(|url| !url.is_empty());
        CacheClient::discover(Some(&home), url, self.explicit_token())
    }

    fn client(&self) -> Result<CacheClient, String> {
        self.client_result().map_err(|error| error.to_string())
    }

    fn bench_parent(&self) -> Option<PathBuf> {
        if let Some(home) = self
            .home
            .as_deref()
            .filter(|home| !home.as_os_str().is_empty())
        {
            return Some(home.to_path_buf());
        }
        std::env::var_os("AGENTCACHE_HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let global = GlobalOptions {
        home: cli.home,
        token: cli.token,
        url: cli.url,
    };
    let result = match cli.command {
        Command::Serve(args) => command_serve(&global, args).map(|()| ExitCode::SUCCESS),
        Command::Mcp(args) => command_mcp(&global, args).map(|()| ExitCode::SUCCESS),
        Command::Doctor { json } => doctor::run(&global.resolved_home(), json).map(|ok| {
            if ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }),
        Command::Stats { json } => command_stats(&global, json).map(|()| ExitCode::SUCCESS),
        Command::Get(args) => command_get(&global, args).map(|()| ExitCode::SUCCESS),
        Command::Set(args) => command_set(&global, args).map(|()| ExitCode::SUCCESS),
        Command::Delete(args) => command_delete(&global, args).map(|()| ExitCode::SUCCESS),
        Command::Invalidate(args) => command_invalidate(&global, args).map(|()| ExitCode::SUCCESS),
        Command::Erase(args) => command_erase(&global, args).map(|()| ExitCode::SUCCESS),
        Command::Prune { json } => command_prune(&global, json).map(|()| ExitCode::SUCCESS),
        Command::Stop => command_stop(&global).map(|()| ExitCode::SUCCESS),
        Command::Bench(args) => command_bench(&global, args).map(|()| ExitCode::SUCCESS),
    };
    match result {
        Ok(code) => code,
        Err(message) => {
            eprintln!("error: {message}");
            ExitCode::FAILURE
        }
    }
}

fn command_serve(global: &GlobalOptions, args: ServeArgs) -> Result<(), String> {
    let options = agentcache_daemon::ServeOptions {
        home: global.resolved_home(),
        config_path: args.config,
        port_override: args.port,
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("failed to start async runtime: {error}"))?;
    runtime
        .block_on(agentcache_daemon::serve(options))
        .map_err(|error| error.to_string())
}

fn command_mcp(global: &GlobalOptions, args: McpArgs) -> Result<(), String> {
    // Only an explicit --home suppresses ambient AGENTCACHE_URL in MCP; the home
    // directory itself still defaults to AGENTCACHE_HOME / ~/.agentcache.
    let options = agentcache_mcp::McpOptions {
        home: global.home.clone(),
        url: global.url.clone(),
        token: global.token.clone(),
        config: args.config,
        binary_path: None,
    };
    agentcache_mcp::run(options).map_err(|error| error.to_string())
}

fn command_stats(global: &GlobalOptions, json: bool) -> Result<(), String> {
    let client = global.client()?;
    let stats = client
        .stats()
        .map_err(|error| format!("stats failed: {error}"))?;
    if json {
        return print_json(&stats);
    }
    println!("AgentCache stats");
    println!(
        "core: gets={} fresh_hits={} stale_hits={} misses={} l1_hits={} l1_entries={} l1_bytes={} disk_errors={}",
        stats.core.gets,
        stats.core.fresh_hits,
        stats.core.stale_hits,
        stats.core.misses,
        stats.core.l1_hits,
        stats.core.l1_entries,
        stats.core.l1_bytes,
        stats.core.disk_errors
    );
    println!(
        "disk: engine={} entries={} bytes={} reads={} writes={} deletes={} evictions={} corruptions={} encrypted={}",
        stats.disk.engine,
        stats.disk.entries,
        stats.disk.bytes,
        stats.disk.reads,
        stats.disk.writes,
        stats.disk.deletes,
        stats.disk.evictions,
        stats.disk.corruptions,
        stats.disk.encryption_enabled
    );
    println!(
        "server: requests={} errors={} unauthorized={} forbidden={} leases_acquired={} lease_waits={} lease_releases={} active_leases={}",
        stats.server.requests,
        stats.server.errors,
        stats.server.unauthorized,
        stats.server.forbidden,
        stats.server.leases_acquired,
        stats.server.lease_waits,
        stats.server.lease_releases,
        stats.server.active_leases
    );
    Ok(())
}

fn command_get(global: &GlobalOptions, args: GetArgs) -> Result<(), String> {
    let client = global.client()?;
    let request = GetRequestWire::new(args.namespace, KeySpec::raw(args.key))
        .with_allow_stale(args.allow_stale);
    let response = client
        .get(&request)
        .map_err(|error| format!("get failed: {error}"))?;
    if args.json {
        return print_json(&response);
    }
    let entry = match (&response.state, &response.entry) {
        (GetState::Fresh | GetState::Stale, Some(entry)) => entry,
        _ => {
            println!("miss");
            return Ok(());
        }
    };
    write_entry_value(entry)
}

fn write_entry_value(entry: &EntryWire) -> Result<(), String> {
    let bytes = entry
        .decode_value()
        .map_err(|error| format!("get returned an invalid value: {error}"))?;
    let stdout = io::stdout();
    let mut handle = stdout.lock();
    if std::str::from_utf8(&bytes).is_ok() {
        handle
            .write_all(&bytes)
            .map_err(|error| format!("cannot write value to stdout: {error}"))?;
        if !bytes.ends_with(b"\n") {
            handle
                .write_all(b"\n")
                .map_err(|error| format!("cannot write value to stdout: {error}"))?;
        }
    } else {
        let encoded = encode_base64(&bytes);
        handle
            .write_all(encoded.as_bytes())
            .map_err(|error| format!("cannot write value to stdout: {error}"))?;
        handle
            .write_all(b"\n")
            .map_err(|error| format!("cannot write value to stdout: {error}"))?;
    }
    handle
        .flush()
        .map_err(|error| format!("cannot flush stdout: {error}"))
}

fn command_set(global: &GlobalOptions, args: SetArgs) -> Result<(), String> {
    let (bytes, default_content_type) = match (&args.value, &args.file) {
        (Some(text), None) => (text.as_bytes().to_vec(), DEFAULT_TEXT_CONTENT_TYPE),
        (None, Some(path)) => (
            fs::read(path)
                .map_err(|error| format!("cannot read --file {}: {error}", path.display()))?,
            DEFAULT_BINARY_CONTENT_TYPE,
        ),
        _ => return Err("set requires exactly one of --value or --file".to_string()),
    };
    let content_type = args
        .content_type
        .unwrap_or_else(|| default_content_type.to_string());
    let mut request =
        SetRequestWire::new(args.namespace, KeySpec::raw(args.key), &bytes, args.ttl_ms)
            .with_content_type(content_type)
            .with_persistence(args.persistence.into());
    if args.stale_ms > 0 {
        request = request.with_stale_ms(args.stale_ms);
    }
    if !args.tags.is_empty() {
        request = request.with_tags(args.tags);
    }
    if !args.subjects.is_empty() {
        request = request.with_subjects(args.subjects);
    }
    let client = global.client()?;
    let response = client
        .set(&request)
        .map_err(|error| format!("set failed: {error}"))?;
    if args.json {
        print_json(&response)
    } else {
        println!("stored (persisted={})", response.persisted);
        Ok(())
    }
}

fn command_delete(global: &GlobalOptions, args: DeleteArgs) -> Result<(), String> {
    let mut request = DeleteRequestWire::new(args.namespace, KeySpec::raw(args.key));
    if let Some(version) = args.expected_version {
        request = request.with_expected_version(version);
    }
    let client = global.client()?;
    let response = client
        .delete(&request)
        .map_err(|error| format!("delete failed: {error}"))?;
    if args.json {
        print_json(&response)
    } else {
        println!("deleted={}", response.deleted);
        Ok(())
    }
}

fn command_invalidate(global: &GlobalOptions, args: InvalidateArgs) -> Result<(), String> {
    if args.tags.is_empty() {
        return Err("invalidate requires at least one tag".to_string());
    }
    let request = InvalidateRequestWire::new(args.namespace, args.tags);
    let client = global.client()?;
    let response = client
        .invalidate(&request)
        .map_err(|error| format!("invalidate failed: {error}"))?;
    if args.json {
        return print_json(&response);
    }
    let summary: Vec<String> = response
        .generations
        .iter()
        .map(|(tag, generation)| format!("{tag}={generation}"))
        .collect();
    if summary.is_empty() {
        println!("invalidated 0 tags");
    } else {
        println!("invalidated tags: {}", summary.join(", "));
    }
    Ok(())
}

fn command_erase(global: &GlobalOptions, args: EraseArgs) -> Result<(), String> {
    let has_subjects = !args.subjects.is_empty();
    let request = match (args.all, has_subjects) {
        (true, false) => EraseRequestWire::all(args.namespace),
        (false, true) => EraseRequestWire::subjects(args.namespace, args.subjects),
        (true, true) => {
            return Err("erase accepts exactly one selector: --all or --subject".to_string());
        }
        (false, false) => {
            return Err("erase requires --all or at least one --subject".to_string());
        }
    };
    let client = global.client()?;
    let response = client
        .erase(&request)
        .map_err(|error| format!("erase failed: {error}"))?;
    if args.json {
        print_json(&response)
    } else {
        println!("erased entries: {}", response.erased_entries);
        Ok(())
    }
}

fn command_prune(global: &GlobalOptions, json: bool) -> Result<(), String> {
    let client = global.client()?;
    let response = client
        .prune()
        .map_err(|error| format!("prune failed: {error}"))?;
    if json {
        print_json(&response)
    } else {
        println!("pruned entries: {}", response.erased_entries);
        Ok(())
    }
}

fn command_stop(global: &GlobalOptions) -> Result<(), String> {
    let client = match global.client_result() {
        Ok(client) => client,
        Err(error) if error.code == ClientError::CONNECTION_ERROR => {
            println!("daemon not running");
            return Ok(());
        }
        Err(error) => return Err(format!("stop failed: {error}")),
    };
    match client.shutdown() {
        Ok(response) if response.ok => {
            println!("shutdown requested (ok={})", response.ok);
            Ok(())
        }
        Ok(_) => Err("daemon did not accept shutdown".to_string()),
        Err(error) if error.code == ClientError::CONNECTION_ERROR => {
            println!("daemon not running");
            Ok(())
        }
        Err(error) => Err(format!("stop failed: {error}")),
    }
}

fn command_bench(global: &GlobalOptions, args: BenchArgs) -> Result<(), String> {
    bench::run(bench::BenchOptions {
        parent_home: global.bench_parent(),
        iterations: args.iterations,
        json: args.json,
    })
}

fn print_json<T: serde::Serialize>(value: &T) -> Result<(), String> {
    let encoded = serde_json::to_string(value)
        .map_err(|error| format!("cannot serialize JSON output: {error}"))?;
    println!("{encoded}");
    Ok(())
}
