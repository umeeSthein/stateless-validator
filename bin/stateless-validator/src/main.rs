use std::{
    collections::HashSet,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime},
};

use alloy_genesis::Genesis;
use alloy_primitives::{B256, BlockHash, hex};
use alloy_rpc_types_eth::BlockId;
use clap::Parser;
#[cfg(feature = "coverage")]
use coverage::CoverageConfig;
use coverage::CoverageState;
use coverage_analyzer::CoverageAnalyzer;
use eyre::{Result, anyhow, ensure};
use futures::{StreamExt, future};
use revm::{primitives::KECCAK_EMPTY, state::Bytecode};
use salt::SaltWitness;
use stateless_common::logging::{LogArgs, migrate_legacy_env_vars};
use tokio::{signal, task};
use tracing::{debug, error, info, warn};
use validator_core::{
    ChainSyncConfig, FetchResult, RpcClient, RpcClientConfig, ValidatorDB,
    chain_spec::ChainSpec,
    data_types::{PlainKey, PlainValue},
    executor::{ValidationResult, validate_block},
    remote_chain_tracker,
};

mod coverage;
mod coverage_analyzer;
mod coverage_worker;
mod metrics;

/// Database filename for the validator.
const VALIDATOR_DB_FILENAME: &str = "validator.redb";

/// Convert hex string to BlockHash
///
/// Accepts hex strings with or without "0x" prefix. Must be exactly 32 bytes when decoded.
fn parse_block_hash(hex_str: &str) -> Result<BlockHash> {
    let hash_bytes = hex::decode(hex_str)?;
    ensure!(hash_bytes.len() == 32, "Block hash must be 32 bytes, got {}", hash_bytes.len());
    Ok(BlockHash::from_slice(&hash_bytes))
}

/// Loads or creates a ChainSpec from either the database or a genesis file.
///
/// This function implements the following logic:
/// 1. If `genesis_file` is provided: load from file, store in DB, return ChainSpec
/// 2. If `genesis_file` is None: load from DB
/// 3. If neither source available: return error
///
/// # Arguments
/// * `validator_db` - Database to load/store genesis configuration
/// * `genesis_file` - Optional path to genesis JSON file
///
/// # Returns
/// * `Ok(ChainSpec)` - Successfully loaded chain specification
/// * `Err(eyre::Error)` - Failed to load genesis from any source
fn load_or_create_chain_spec(
    validator_db: &ValidatorDB,
    genesis_file: Option<&str>,
) -> Result<ChainSpec> {
    let genesis = match genesis_file {
        Some(path) => {
            info!("[ChainSpec] Loading genesis from file: {path}");
            let genesis = serde_json::from_str::<Genesis>(&std::fs::read_to_string(path)?)?;
            validator_db.store_genesis(&genesis)?;
            genesis
        }
        None => {
            info!("[ChainSpec] Loading genesis from database");
            validator_db.load_genesis()?.ok_or_else(|| {
                anyhow!("No genesis config found. Please provide --genesis-file on first run.")
            })?
        }
    };

    Ok(ChainSpec::from_genesis(genesis))
}

/// Command line arguments for the stateless validator.
#[derive(Parser, Debug)]
#[clap(author, version, about, long_about = None)]
struct CommandLineArgs {
    /// Directory path where validator data and database files will be stored.
    #[clap(long, env = "STATELESS_VALIDATOR_DATA_DIR")]
    data_dir: String,

    /// Comma-separated URL(s) of Ethereum JSON-RPC endpoint(s) for fetching blockchain data.
    /// Multiple endpoints enable round-robin load balancing (e.g. "http://node1:8545,http://node2:8545").
    #[clap(long, env = "STATELESS_VALIDATOR_RPC_ENDPOINT")]
    rpc_endpoint: String,

    /// The URL of the MegaETH JSON-RPC API endpoint for fetching witness data.
    #[clap(long, env = "STATELESS_VALIDATOR_WITNESS_ENDPOINT")]
    witness_endpoint: String,

    /// Optional trusted block hash to start validation from.
    #[clap(long, env = "STATELESS_VALIDATOR_START_BLOCK")]
    start_block: Option<String>,

    /// Path to the genesis JSON file for chain configuration.
    /// Required on first run, optional on subsequent runs (loads from database).
    #[clap(long, env = "STATELESS_VALIDATOR_GENESIS_FILE")]
    genesis_file: Option<String>,

    /// Endpoint for reporting validated blocks via mega_setValidatedBlocks RPC.
    /// If not provided, validation reporting is disabled.
    #[clap(long, env = "STATELESS_VALIDATOR_REPORT_VALIDATION_ENDPOINT")]
    report_validation_endpoint: Option<String>,

    /// Enable Prometheus metrics endpoint.
    /// When enabled, metrics are exposed at http://0.0.0.0:<metrics-port>/metrics
    #[clap(long, env = "STATELESS_VALIDATOR_METRICS_ENABLED")]
    metrics_enabled: bool,

    /// Port for Prometheus metrics HTTP endpoint.
    #[clap(long, env = "STATELESS_VALIDATOR_METRICS_PORT", default_value_t = metrics::DEFAULT_METRICS_PORT)]
    metrics_port: u16,

    /// Enable per-block coverage capture mode.
    /// Forces single validation worker and disables the validation reporter.
    #[clap(long, env = "STATELESS_VALIDATOR_COVERAGE")]
    coverage: bool,

    /// Directory for per-block .profraw files (defaults to ./coverage_output).
    #[clap(long, env = "STATELESS_VALIDATOR_COVERAGE_DIR")]
    coverage_dir: Option<String>,

    /// Path to JSONL coverage manifest file (defaults to <coverage-dir>/manifest.jsonl).
    #[clap(long, env = "STATELESS_VALIDATOR_COVERAGE_MANIFEST")]
    coverage_manifest: Option<String>,

    /// Enable inline coverage analysis (requires --coverage).
    /// Analyzes each block's coverage contribution and merges incrementally.
    #[clap(long, env = "STATELESS_VALIDATOR_COVERAGE_ANALYZE")]
    coverage_analyze: bool,

    /// Directory for merged coverage results (defaults to ./merged_results).
    #[clap(long, env = "STATELESS_VALIDATOR_COVERAGE_RESULTS_DIR")]
    coverage_results_dir: Option<String>,

    /// Path to the instrumented validator binary (defaults to current executable).
    #[clap(long, env = "STATELESS_VALIDATOR_COVERAGE_BINARY")]
    coverage_binary: Option<String>,

    /// Path to llvm-profdata binary (defaults to auto-detect).
    #[clap(long, env = "STATELESS_VALIDATOR_LLVM_PROFDATA")]
    llvm_profdata: Option<String>,

    /// Path to llvm-cov binary (defaults to auto-detect).
    #[clap(long, env = "STATELESS_VALIDATOR_LLVM_COV")]
    llvm_cov: Option<String>,

    /// Number of concurrent coverage worker subprocesses (defaults to number of CPUs).
    /// Controls how many blocks are validated in parallel during coverage mode.
    #[clap(long, env = "STATELESS_VALIDATOR_COVERAGE_WORKERS")]
    coverage_workers: Option<usize>,

    /// Discrete block mode: comma-separated list of specific block numbers to validate
    /// and generate profdata for. Requires --coverage. Skips chain sync entirely.
    #[clap(long, env = "STATELESS_VALIDATOR_DISCRETE_BLOCKS", value_delimiter = ',')]
    discrete_blocks: Option<Vec<u64>>,

    /// Maximum number of concurrent witness RPC requests.
    /// Limits in-flight witness fetches to avoid overwhelming the witness endpoint.
    #[clap(long, env = "STATELESS_VALIDATOR_MAX_CONCURRENT_WITNESS_REQUESTS")]
    max_concurrent_witness_requests: Option<usize>,

    /// Logging configuration.
    #[command(flatten)]
    log: LogArgs,

    /// Internal: run as a coverage worker subprocess. Not for end-user use.
    #[clap(long, hide = true)]
    internal_coverage_worker: bool,

    /// Internal: path to serialized worker input file.
    #[clap(long, hide = true)]
    worker_input: Option<String>,

    /// Internal: path to write profraw output.
    #[clap(long, hide = true)]
    worker_profraw_output: Option<String>,
}

fn main() -> Result<()> {
    // Coverage worker subprocess: intercept BEFORE clap parsing, because the
    // subprocess is invoked without the full set of required CLI args (--data-dir,
    // --rpc-endpoint, etc.) and clap would reject them.
    {
        let raw_args: Vec<String> = std::env::args().collect();
        if raw_args.iter().any(|a| a == "--internal-coverage-worker") {
            let input_path = raw_args
                .iter()
                .position(|a| a == "--worker-input")
                .and_then(|i| raw_args.get(i + 1))
                .expect("--worker-input required with --internal-coverage-worker");
            let profraw_output = raw_args
                .iter()
                .position(|a| a == "--worker-profraw-output")
                .and_then(|i| raw_args.get(i + 1))
                .expect("--worker-profraw-output required with --internal-coverage-worker");
            // This function never returns — it calls std::process::exit().
            coverage_worker::run_coverage_worker(
                std::path::Path::new(input_path),
                std::path::Path::new(profraw_output),
            );
        }
    }

    migrate_legacy_env_vars();
    let args = CommandLineArgs::parse();

    let _log_guard = args.log.init_tracing()?;

    let runtime = tokio::runtime::Runtime::new()
        .map_err(|e| anyhow!("Failed to build Tokio runtime: {e}"))?;
    let timeout = Duration::from_secs(1);
    let result = runtime.block_on(run(args));
    let shutdown_start = Instant::now();
    runtime.shutdown_timeout(timeout);
    if shutdown_start.elapsed() >= timeout {
        warn!("[Main] Tokio runtime shutdown reached the {:?} timeout.", timeout);
    }
    result
}

async fn run(args: CommandLineArgs) -> Result<()> {
    let start = Instant::now();

    info!("[Main] Data directory: {}", args.data_dir);
    info!("[Main] RPC endpoint: {}", args.rpc_endpoint);
    info!("[Main] Witness endpoint: {}", args.witness_endpoint);
    if let Some(ref genesis_file) = args.genesis_file {
        info!("[Main] Genesis file: {}", genesis_file);
    }

    // Initialize metrics if enabled
    if args.metrics_enabled {
        let metrics_addr = std::net::SocketAddr::from(([0, 0, 0, 0], args.metrics_port));
        metrics::init_metrics(metrics_addr)?;
        info!("[Main] Metrics enabled on port {}", args.metrics_port);
    } else {
        info!("[Main] Metrics disabled");
    }

    let work_dir = PathBuf::from(args.data_dir);

    let mut rpc_config =
        RpcClientConfig::validator().with_metrics(Arc::new(metrics::ValidatorMetrics));
    if let Some(limit) = args.max_concurrent_witness_requests {
        info!("[Main] Max concurrent witness requests: {limit}");
        rpc_config = rpc_config.with_max_concurrent_witness_requests(limit);
    }
    let client = Arc::new(RpcClient::new_with_config(
        &args.rpc_endpoint,
        &args.witness_endpoint,
        rpc_config,
        args.report_validation_endpoint.as_deref(),
    )?);
    let validator_db =
        Arc::new(ValidatorDB::new_with_pending(work_dir.join(VALIDATOR_DB_FILENAME))?);

    // Load chain spec from file (first run) or database (subsequent runs)
    let chain_spec =
        Arc::new(load_or_create_chain_spec(&validator_db, args.genesis_file.as_deref())?);
    info!("[Main] Chain spec loaded successfully");

    // In coverage mode, cache the genesis JSON for subprocess workers.
    let genesis_json: Option<Arc<String>> = if args.coverage {
        let genesis = validator_db
            .load_genesis()?
            .ok_or_else(|| anyhow!("Genesis not found in DB; required for coverage mode"))?;
        Some(Arc::new(serde_json::to_string(&genesis)?))
    } else {
        None
    };

    // Handle optional start block initialization
    if let Some(start_block_str) = &args.start_block {
        info!("[Main] Initializing from start block: {}", start_block_str);

        let block_hash = parse_block_hash(start_block_str)?;
        let header = loop {
            match client.get_header(BlockId::Hash(block_hash.into()), true).await {
                Ok(header) => break header,
                Err(e) => {
                    warn!("[Main] Failed to fetch block {block_hash}: {e}, retrying...",);
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        };

        validator_db
            .reset_anchor_block(
                header.number,
                header.hash,
                header.state_root,
                header
                    .withdrawals_root
                    .ok_or_else(|| anyhow!("Block {} is missing withdrawals_root", block_hash))?,
            )
            .map_err(|e| anyhow!("Failed to reset anchor: {}", e))?;

        info!(
            "[Main] Successfully initialized from block {} (number: {})",
            header.hash, header.number
        );
    } else if args.discrete_blocks.is_none() {
        // If no start block was provided, ensure we have an existing canonical chain
        // (not required in discrete block mode)
        ensure!(
            validator_db.get_local_tip()?.is_some(),
            "No trusted starting point found. Specify a trusted block with --start-block <blockhash>"
        );
        info!("[Main] Continuing from existing canonical chain");
    }

    // Create chain sync configuration
    let coverage_state = if args.coverage {
        #[cfg(not(feature = "coverage"))]
        return Err(anyhow!(
            "--coverage requires the `coverage` feature. Rebuild with: \
             RUSTFLAGS=\"-C instrument-coverage\" cargo build --release --features coverage"
        ));

        #[cfg(feature = "coverage")]
        {
            let coverage_dir = args.coverage_dir.as_deref().unwrap_or("coverage_output");
            let manifest_path = args
                .coverage_manifest
                .clone()
                .unwrap_or_else(|| format!("{coverage_dir}/manifest.jsonl"));
            Some(Arc::new(CoverageState::new(CoverageConfig {
                coverage_dir: PathBuf::from(coverage_dir),
                manifest_path: PathBuf::from(manifest_path),
            })?))
        }
    } else {
        None
    };

    let coverage_analyzer = if args.coverage_analyze {
        if !args.coverage {
            return Err(anyhow!("--coverage-analyze requires --coverage to be enabled"));
        }

        let results_dir = args
            .coverage_results_dir
            .as_deref()
            .unwrap_or("merged_results");
        let binary_path = match &args.coverage_binary {
            Some(p) => p.clone(),
            None => std::env::current_exe()?
                .to_string_lossy()
                .into_owned(),
        };
        let llvm_profdata = coverage_analyzer::find_llvm_tool(
            "llvm-profdata",
            args.llvm_profdata.as_deref(),
        )?;
        let llvm_cov = coverage_analyzer::find_llvm_tool(
            "llvm-cov",
            args.llvm_cov.as_deref(),
        )?;

        info!("[Main] Coverage analyzer enabled — results: {results_dir}, binary: {binary_path}");
        info!("[Main] llvm-profdata: {llvm_profdata}");
        info!("[Main] llvm-cov: {llvm_cov}");

        Some(Arc::new(Mutex::new(CoverageAnalyzer::new(
            llvm_profdata,
            llvm_cov,
            binary_path,
            PathBuf::from(results_dir),
        )?)))
    } else {
        None
    };

    let concurrent_workers = if args.coverage {
        let workers = args.coverage_workers.unwrap_or_else(num_cpus::get);
        info!("[Main] Coverage mode: {workers} concurrent subprocess workers");
        workers
    } else {
        num_cpus::get()
    };

    let config = Arc::new(ChainSyncConfig {
        concurrent_workers,
        report_validation_results: if args.coverage {
            info!("[Main] Coverage mode: disabling validation reporter");
            false
        } else {
            args.report_validation_endpoint.is_some()
        },
        metrics_enabled: args.metrics_enabled,
        metrics_port: args.metrics_port,
        ..ChainSyncConfig::default()
    });
    info!("[Main] Number of concurrent tasks: {}", config.concurrent_workers);
    info!(
        "[Main] Validation result reporting: {}",
        if config.report_validation_results { "enabled" } else { "disabled" }
    );

    // Branch: discrete block mode vs continuous chain sync
    let validator_logic = if let Some(ref block_numbers) = args.discrete_blocks {
        ensure!(args.coverage, "--discrete-blocks requires --coverage to be enabled");
        ensure!(!block_numbers.is_empty(), "--discrete-blocks must specify at least one block number");
        info!(
            "[Main] Discrete block mode: {} blocks to process",
            block_numbers.len()
        );
        let blocks = block_numbers.clone();
        tokio::spawn(discrete_block_coverage(
            client.clone(),
            validator_db.clone(),
            config,
            chain_spec,
            coverage_state,
            coverage_analyzer,
            genesis_json,
            blocks,
        ))
    } else {
        tokio::spawn(chain_sync(
            client.clone(),
            validator_db.clone(),
            config,
            chain_spec,
            coverage_state,
            coverage_analyzer,
            genesis_json,
        ))
    };

    let mut sigterm = signal::unix::signal(signal::unix::SignalKind::terminate())
        .map_err(|e| anyhow!("Failed to register SIGTERM handler: {e}"))?;

    tokio::select! {
        res = validator_logic => res??,
        _ = signal::ctrl_c() => {
            info!("[Main] SIGINT received, shutting down.");
        }
        _ = sigterm.recv() => {
            info!("[Main] SIGTERM received, shutting down.");
        }
    }

    info!("[Main] Total execution time: {:?}", start.elapsed());
    Ok(())
}

/// Chain synchronizer entry point - orchestrates the complete chain synchronization pipeline
///
/// Implements a multi-phase startup process for stateless block validation:
/// 1. **Task Recovery** - Recovers interrupted validation tasks from previous crashes
/// 2. **Remote Chain Tracking** - Spawns background tracker to maintain block lookahead
/// 3. **Validation Reporter** - Optionally spawns background task to report validated blocks to a
///    dedicated report endpoint (when `report_validation_endpoint` is provided)
/// 4. **History Pruning** - Spawns background pruner to manage storage overhead
/// 5. **Validation Workers** - Spawns configured number of parallel validation workers
/// 6. **Main Sync Loop** - Continuously advances canonical chain as blocks are validated
///
/// Runs indefinitely unless a sync target is configured. Background components operate
/// independently while the main thread advances the canonical chain.
///
/// # Arguments
/// * `client` - RPC client for communicating with remote blockchain node
/// * `validator_db` - Database interface for task coordination and chain state management
/// * `config` - Configuration including worker count, polling intervals, optional sync target, and
///   validation reporting
/// * `chain_spec` - Chain specification defining the EVM rules and parameters
///
/// # Returns
/// * `Ok(())` - When sync target is reached (if configured)
/// * `Err(eyre::Error)` - On critical failures during task recovery
async fn chain_sync(
    client: Arc<RpcClient>,
    validator_db: Arc<ValidatorDB>,
    config: Arc<ChainSyncConfig>,
    chain_spec: Arc<ChainSpec>,
    coverage: Option<Arc<CoverageState>>,
    coverage_analyzer: Option<Arc<Mutex<CoverageAnalyzer>>>,
    genesis_json: Option<Arc<String>>,
) -> Result<()> {
    info!("[Chain Sync] Starting with {} validation workers", config.concurrent_workers);

    // Step 1: Recover any interrupted tasks from previous crashes
    info!("[Chain Sync] Recovering interrupted validation tasks from previous runs...");
    validator_db
        .recover_interrupted_tasks()
        .map_err(|e| anyhow!("Failed to recover interrupted tasks: {}", e))?;
    info!("[Chain Sync] Task recovery completed");

    // Step 2: Spawn remote chain tracker
    info!("[Chain Sync] Starting remote chain tracker...");
    task::spawn(remote_chain_tracker(
        Arc::clone(&client),
        Arc::clone(&validator_db),
        Arc::clone(&config),
        Some(metrics::on_chain_reorg),
        None::<fn(&FetchResult)>,
    ));

    // Step 3: Spawn validation reporter (optional, based on config)
    if config.report_validation_results {
        info!("[Chain Sync] Starting validation reporter...");
        task::spawn(validation_reporter(
            Arc::clone(&client),
            Arc::clone(&validator_db),
            Arc::clone(&config),
        ));
    } else {
        info!("[Chain Sync] Validation reporter disabled (validation reporting not enabled)");
    }

    // Step 4: Spawn history pruner
    task::spawn(history_pruner(Arc::clone(&validator_db), Arc::clone(&config)));

    // Step 5: Spawn validation workers as tokio tasks
    info!("[Chain Sync] Spawning {} validation workers...", config.concurrent_workers);
    for worker_id in 0..config.concurrent_workers {
        task::spawn(validation_worker(
            worker_id,
            Arc::clone(&client),
            Arc::clone(&validator_db),
            Arc::clone(&config),
            Arc::clone(&chain_spec),
            coverage.clone(),
            coverage_analyzer.clone(),
            genesis_json.clone(),
        ));
    }
    info!("[Chain Sync] All validation workers started");

    // Step 6: Main chain synchronizer loop
    info!("[Chain Sync] Starting main synchronizer loop...");

    loop {
        if let Some(target) = config.sync_target &&
            let Ok(Some((local_block_number, _))) = validator_db.get_local_tip() &&
            local_block_number >= target
        {
            debug!("[Chain Sync] Reached sync target height {target}, terminating");
            return Ok(());
        }

        if let Err(e) = async {
            // Advance the canonical chain with newly validated blocks
            let mut blocks_advanced = 0;
            while validator_db.grow_local_chain()? {
                blocks_advanced += 1;
            }

            if blocks_advanced > 0 {
                debug!("[Chain Sync] Advanced canonical chain by {blocks_advanced} blocks");
            } else {
                // No work to do, wait a bit before polling again
                tokio::time::sleep(config.sync_poll_interval).await;
            }

            // Update chain height metrics
            if let (Ok(Some((local_tip, _))), Ok(remote_tip)) =
                (validator_db.get_local_tip(), validator_db.get_remote_tip())
            {
                let remote_height = remote_tip.map(|(n, _)| n).unwrap_or(local_tip);
                metrics::set_chain_heights(local_tip, remote_height);

                let earliest = validator_db
                    .get_earliest_local_block()
                    .ok()
                    .flatten()
                    .map(|(n, _)| n)
                    .unwrap_or(0);
                metrics::set_db_block_range(earliest, local_tip);
            }

            Ok::<(), eyre::Error>(())
        }
        .await
        {
            // NOTE: We do NOT retry on errors here. All errors from grow_local_chain()
            // represent non-retriable conditions:
            //
            // 1. ValidationDbError::FailedValidation
            //    - Block validation failed, or state/withdrawals root mismatch
            //    - These are deterministic failures; the block will never become valid on retry
            //
            // 2. ValidationDbError::Database
            //    - Database I/O errors, corruption, disk full, permission denied
            //    - These are persistent infrastructure issues requiring operator intervention
            //    - Retrying won't help; the underlying issue must be fixed
            //
            // 3. ValidationDbError::MissingData
            //    - Block data, witness, or validation result not found in database
            //    - This should NEVER occur in normal operation because block data and witnesses are
            //      written atomically during validation
            //    - If this occurs, it indicates either a bug in the validation pipeline or database
            //      corruption
            //
            // 4. ValidationDbError::ValidationResultMismatch
            //    - Validation result does not match the first remote chain entry
            //    - Indicates database inconsistency or logic error in the pipeline
            //
            // The chain sync process terminates immediately and returns the error to the caller.
            // Operators should investigate the root cause.

            error!("[Chain Sync] Failed to advance canonical chain: {}", e);
            return Err(e);
        }
    }
}

/// Discrete block coverage mode: fetch and validate specific block numbers, then exit.
///
/// Instead of running the full chain sync, this fetches each specified block from RPC,
/// queues it for validation, and waits for all blocks to be processed. Each block gets
/// its own profraw file via the subprocess coverage worker.
#[allow(clippy::too_many_arguments)]
async fn discrete_block_coverage(
    client: Arc<RpcClient>,
    validator_db: Arc<ValidatorDB>,
    config: Arc<ChainSyncConfig>,
    chain_spec: Arc<ChainSpec>,
    coverage: Option<Arc<CoverageState>>,
    coverage_analyzer: Option<Arc<Mutex<CoverageAnalyzer>>>,
    genesis_json: Option<Arc<String>>,
    block_numbers: Vec<u64>,
) -> Result<()> {
    let total_blocks = block_numbers.len();
    info!(
        "[Discrete] Fetching {} blocks from RPC...",
        total_blocks
    );

    // Step 1: Fetch all blocks from RPC and queue them
    let mut fetch_tasks = futures::stream::FuturesUnordered::new();
    for block_number in &block_numbers {
        let client = Arc::clone(&client);
        let block_number = *block_number;
        fetch_tasks.push(async move {
            let block_hash = client.get_block_hash(block_number).await?;
            let (witness_result, block_result) = tokio::join!(
                client.get_witness(block_number, block_hash),
                client.get_block(BlockId::Number(block_number.into()), true)
            );
            let (salt_witness, mpt_witness) = witness_result?;
            let block = block_result?;
            Ok::<_, eyre::Error>((block, salt_witness, mpt_witness))
        });
    }

    let mut queued = 0usize;
    while let Some(result) = fetch_tasks.next().await {
        match result {
            Ok((block, salt_witness, mpt_witness)) => {
                let bn = block.header.number;
                validator_db.add_single_validation_task(block, salt_witness, mpt_witness)?;
                queued += 1;
                info!("[Discrete] Queued block {bn} ({queued}/{total_blocks})");
            }
            Err(e) => {
                error!("[Discrete] Failed to fetch block: {e}");
                return Err(e);
            }
        }
    }
    info!("[Discrete] All {total_blocks} blocks queued. Starting validation workers...");

    // Step 2: Spawn validation workers
    for worker_id in 0..config.concurrent_workers {
        task::spawn(validation_worker(
            worker_id,
            Arc::clone(&client),
            Arc::clone(&validator_db),
            Arc::clone(&config),
            Arc::clone(&chain_spec),
            coverage.clone(),
            coverage_analyzer.clone(),
            genesis_json.clone(),
        ));
    }

    // Step 3: Wait for all blocks to be validated.
    // complete_validation is called for EVERY block (success or failure), so we
    // simply wait until completed_result_count reaches the total.
    let mut last_log = Instant::now();
    loop {
        let completed = validator_db.completed_result_count();

        if completed >= total_blocks {
            info!("[Discrete] All {total_blocks} blocks processed. Done.");
            break;
        }

        if last_log.elapsed() >= Duration::from_secs(5) {
            let pending = validator_db.pending_task_count();
            let in_flight = total_blocks - completed - pending;
            info!("[Discrete] Progress: {completed}/{total_blocks} completed, {in_flight} in-flight, {pending} pending");
            last_log = Instant::now();
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }

    Ok(())
}

/// Validation worker that continuously processes blocks from the task queue
///
/// Runs in an infinite loop, claiming validation tasks from ValidatorDB and processing
/// them via `validate_one()`. Infrastructure errors (database, RPC failures) are logged
/// and contained.
///
/// # Arguments
/// * `worker_id` - Worker identifier for logging
/// * `client` - RPC client for fetching data on demand
/// * `validator_db` - Database interface for task coordination
/// * `config` - Configuration for worker behavior
/// * `chain_spec` - Chain specification defining the EVM rules and parameters
///
/// # Returns
/// * Never returns under normal operation - runs indefinitely until externally terminated
#[allow(clippy::too_many_arguments)]
async fn validation_worker(
    worker_id: usize,
    client: Arc<RpcClient>,
    validator_db: Arc<ValidatorDB>,
    config: Arc<ChainSyncConfig>,
    chain_spec: Arc<ChainSpec>,
    coverage: Option<Arc<CoverageState>>,
    coverage_analyzer: Option<Arc<Mutex<CoverageAnalyzer>>>,
    genesis_json: Option<Arc<String>>,
) -> Result<()> {
    info!("[Worker {}] Started", worker_id);
    loop {
        match validate_one(
            worker_id,
            &client,
            &validator_db,
            chain_spec.clone(),
            coverage.as_deref(),
            coverage_analyzer.as_ref(),
            genesis_json.as_ref(),
        )
        .await
        {
            Ok(true) => {}
            Ok(false) => {
                // No tasks available, wait before checking again
                tokio::time::sleep(config.worker_idle_sleep).await;
            }
            Err(e) => {
                // RPC/DB failures may get resolved over time, introduce a small
                // delay to prevent tight error loops
                error!("[Worker {worker_id}] Error during task processing: {e}");
                tokio::time::sleep(config.worker_error_sleep).await;
            }
        }
    }
}

/// Processes a single validation task
///
/// This function encapsulates the workflow for processing one validation task,
/// including task acquisition, contract code fetching, block validation, and
/// result storage. All errors are propagated to the caller for centralized error
/// handling.
///
/// # Arguments
/// * `worker_id` - Worker identifier for logging
/// * `client` - RPC client for fetching contract bytecode from remote nodes
/// * `validator_db` - Database for tasks and data
/// * `chain_spec` - Chain specification defining the EVM rules and parameters
///
/// # Returns
/// * `Ok(true)` - Task was processed (validation success/failure stored in DB)
/// * `Ok(false)` - No tasks available, no work performed
/// * `Err(eyre::Error)` - Infrastructure error (DB/RPC failures)
async fn validate_one(
    worker_id: usize,
    client: &RpcClient,
    validator_db: &ValidatorDB,
    chain_spec: Arc<ChainSpec>,
    coverage: Option<&CoverageState>,
    coverage_analyzer: Option<&Arc<Mutex<CoverageAnalyzer>>>,
    genesis_json: Option<&Arc<String>>,
) -> Result<bool> {
    let t0 = Instant::now();
    match validator_db.get_next_task()? {
        Some((block, witness, mpt_witness)) => {
            let block_number = block.header.number;
            let block_hash = block.header.hash;

            // Run the inner validation logic, catching any infrastructure errors.
            // This ensures complete_validation is ALWAYS called even if contract
            // fetching, subprocess spawning, etc. fail — otherwise the block would
            // be consumed from the pending queue but never counted as completed.
            let inner_result = validate_one_inner(
                worker_id,
                client,
                validator_db,
                chain_spec,
                coverage,
                coverage_analyzer,
                genesis_json,
                t0,
                block,
                witness,
                mpt_witness,
            )
            .await;

            let (success, error_message, roots) = match inner_result {
                Ok(roots) => (true, None, Some(roots)),
                Err(e) => {
                    error!("[Worker {worker_id}] Failed to validate block {block_number}: {e}");
                    (false, Some(format!("{e:#}")), None)
                }
            };
            metrics::on_worker_task_done(worker_id, success);

            validator_db.complete_validation(ValidationResult {
                pre_state_root: roots.as_ref().map_or(B256::ZERO, |r| r.pre_state_root),
                post_state_root: roots.as_ref().map_or(B256::ZERO, |r| r.post_state_root),
                pre_withdrawals_root: roots.as_ref().map_or(B256::ZERO, |r| r.pre_withdrawals_root),
                post_withdrawals_root: roots.as_ref().map_or(B256::ZERO, |r| r.post_withdrawals_root),
                block_number,
                block_hash,
                success,
                error_message,
                completed_at: SystemTime::now(),
            })?;

            Ok(true)
        }
        None => Ok(false),
    }
}

/// Reports validated blocks to the dedicated report endpoint
///
/// Periodically monitors the canonical chain and reports the complete validated range
/// (first to last block) to the report endpoint via `mega_setValidatedBlocks` RPC.
/// Only reports when new blocks have been validated.
///
/// # Arguments
/// * `client` - RPC client with a configured report provider
/// * `validator_db` - Database interface for reading canonical chain
/// * `config` - Configuration containing sync_poll_interval
///
/// # Returns
/// * `Ok(())` - Never returns under normal operation
/// * `Err(eyre::Error)` - Terminates if validation gap detected (upstream's last validated block <
///   local chain start)
async fn validation_reporter(
    client: Arc<RpcClient>,
    validator_db: Arc<ValidatorDB>,
    config: Arc<ChainSyncConfig>,
) -> Result<()> {
    info!("[Reporter] Starting validation reporter");
    let mut last_reported_block = (0u64, BlockHash::ZERO);

    loop {
        tokio::time::sleep(config.sync_poll_interval).await;

        // Get canonical chain bounds
        let (first_block, last_block) =
            match (validator_db.get_anchor_block(), validator_db.get_local_tip()) {
                (Ok(Some(first)), Ok(Some(last))) => (first, last),
                _ => continue,
            };

        // Skip if no new blocks
        if last_block == last_reported_block {
            continue;
        }

        // Report validated range to upstream
        let result = client
            .set_validated_blocks(
                (first_block.0, B256::from(first_block.1.0)),
                (last_block.0, B256::from(last_block.1.0)),
            )
            .await;

        match result {
            Ok(response) if response.accepted => {
                debug!("[Reporter] Reported blocks successfully: {first_block:?} - {last_block:?}");
                last_reported_block = last_block;
            }
            Ok(response) => {
                // Check for validation gap
                if response.last_validated_block.0 < first_block.0 {
                    debug!(
                        "[Reporter] Validation gap detected: upstream at block {}, but local chain starts at {}. Cannot advance validation.",
                        response.last_validated_block.0, first_block.0
                    );
                    return Err(anyhow!(
                        "Validation gap detected: upstream at block {}, but local chain starts at {}. Cannot advance validation.",
                        response.last_validated_block.0,
                        first_block.0
                    ));
                }
                debug!(
                    "[Reporter] Report rejected for blocks {first_block:?}-{last_block:?}, upstream at {:?}",
                    response.last_validated_block
                );
                error!(
                    "[Reporter] Report rejected for blocks {first_block:?}-{last_block:?}, upstream at {:?}",
                    response.last_validated_block
                );
            }
            Err(e) => {
                debug!("[Reporter] Failed to report blocks: {e}");
                error!("[Reporter] Failed to report blocks: {e}");
            }
        }
    }
}

/// Periodically prunes old block data to maintain constant storage overhead
///
/// Runs in an infinite loop, removing blocks older than `blocks_to_keep` from the
/// local chain tip at regular intervals. Pruning errors are logged but don't stop
/// the pruner from continuing.
///
/// # Arguments
/// * `validator_db` - Database interface for pruning operations
/// * `config` - Configuration for pruning behavior
///
/// # Returns
/// * Never returns under normal operation - runs indefinitely until externally terminated
async fn history_pruner(
    validator_db: Arc<ValidatorDB>,
    config: Arc<ChainSyncConfig>,
) -> Result<()> {
    info!("[Pruner] Starting with interval {:?}", config.pruner_interval);

    loop {
        if let Ok(Some((current_tip, _))) = validator_db.get_local_tip() {
            let prune_before = current_tip.saturating_sub(config.pruner_blocks_to_keep);
            match validator_db.prune_history(prune_before) {
                Ok(blocks_pruned) if blocks_pruned > 0 => {
                    debug!("[Pruner] Pruned {blocks_pruned} blocks before block {prune_before}");
                    metrics::on_blocks_pruned(blocks_pruned);
                }
                Err(e) => warn!("[Pruner] Failed to prune old block data: {e}"),
                _ => {}
            }

            // Update DB block range metrics
            let earliest =
                validator_db.get_earliest_local_block().ok().flatten().map(|(n, _)| n).unwrap_or(0);
            metrics::set_db_block_range(earliest, current_tip);
        }

        tokio::time::sleep(config.pruner_interval).await;
    }
}

/// State roots extracted during validation, needed for `complete_validation`.
struct BlockRoots {
    pre_state_root: B256,
    post_state_root: B256,
    pre_withdrawals_root: B256,
    post_withdrawals_root: B256,
}

/// Inner logic for validate_one, separated so that errors can be caught
/// and complete_validation is always called.
#[allow(clippy::too_many_arguments)]
async fn validate_one_inner(
    worker_id: usize,
    client: &RpcClient,
    validator_db: &ValidatorDB,
    chain_spec: Arc<ChainSpec>,
    coverage: Option<&CoverageState>,
    coverage_analyzer: Option<&Arc<Mutex<CoverageAnalyzer>>>,
    genesis_json: Option<&Arc<String>>,
    t0: Instant,
    block: alloy_rpc_types_eth::Block<op_alloy_rpc_types::Transaction>,
    witness: SaltWitness,
    mpt_witness: validator_core::withdrawals::MptWitness,
) -> Result<BlockRoots> {
    let t_task = t0.elapsed();
    let block_number = block.header.number;
    let block_hash = block.header.hash;
    let tx_count = block.transactions.len() as u64;
    let gas_used = block.header.gas_used;
    debug!("[Worker {}] Validating block {}", worker_id, block_number);

    let start = Instant::now();

    // Prepare the contract map to be used by validation
    let codehashes = extract_contract_codes(&witness);
    let t_extract = start.elapsed();

    let (mut contracts, missing_contracts) = validator_db.get_contract_codes(codehashes)?;
    let t_cache = start.elapsed();

    metrics::on_contract_cache_read(contracts.len() as u64, missing_contracts.len() as u64);

    // Fetch missing contract codes via RPC concurrently and update the local DB
    let codes = future::try_join_all(
        missing_contracts.iter().map(|&hash| async move { client.get_code(hash).await }),
    )
    .await?;
    let t_rpc = start.elapsed();

    // Validate all fetched bytecodes match expected hashes
    let new_bytecodes: Vec<_> = missing_contracts
        .into_iter()
        .zip(codes.iter())
        .map(|(code_hash, bytes)| {
            let bytecode = Bytecode::new_raw(bytes.clone());
            let computed_hash = bytecode.hash_slow();

            ensure!(
                computed_hash == code_hash,
                "RPC provider returned bytecode with unexpected codehash: expected {code_hash:?}, got {computed_hash:?}",
            );

            Ok((computed_hash, bytecode))
        })
        .collect::<Result<_>>()?;

    validator_db.add_contract_codes(&new_bytecodes)?;
    let t_store = start.elapsed();
    let missing_count = new_bytecodes.len();
    contracts.extend(new_bytecodes);
    let cached_count = contracts.len() as u64;

    let pre_state_root = B256::from(witness.state_root()?);
    let post_state_root = block.header.state_root;
    let pre_withdrawals_root = mpt_witness.storage_root;
    let post_withdrawals_root = block
        .header
        .withdrawals_root
        .ok_or(eyre::eyre!("Withdrawals root not found in block {block_hash}"))?;

    // Validate the block. In coverage mode, spawn a subprocess so each block
    // gets its own LLVM counter array (enabling parallel profraw generation).
    // Without coverage, run in-process on the blocking thread pool.
    let (validation_result, coverage_profraw_path) = if let Some(cov_state) = coverage {
        let genesis_json = genesis_json
            .expect("genesis_json must be set in coverage mode")
            .clone();
        let profraw_path = coverage::profraw_path(
            &cov_state.config.coverage_dir,
            block_number,
            block_hash,
        );
        let worker_input = coverage_worker::CoverageWorkerInput::new(
            &serde_json::from_str::<alloy_genesis::Genesis>(&genesis_json)?,
            &block,
            &witness,
            &mpt_witness,
            &contracts,
        )?;
        let coverage_dir = cov_state.config.coverage_dir.clone();
        let profraw_out = profraw_path.clone();
        let worker_output = task::spawn_blocking(move || {
            coverage_worker::spawn_coverage_worker(
                &worker_input,
                &coverage_dir,
                block_number,
                &profraw_out,
            )
        })
        .await
        .map_err(|e| eyre::eyre!("Coverage worker task panicked: {e}"))??;

        let result: Result<(), String> = if worker_output.success {
            Ok(())
        } else {
            Err(worker_output.error.unwrap_or_else(|| "unknown error".to_string()))
        };
        (result, Some(profraw_path))
    } else {
        let result = task::spawn_blocking(move || {
            validate_block(&chain_spec, &block, witness, mpt_witness, &contracts, None)
        })
        .await
        .map_err(|e| eyre::eyre!("Validation task panicked: {e}"))?;

        let result = match result {
            Ok(stats) => {
                metrics::on_validation_success(
                    start.elapsed().as_secs_f64(),
                    stats.witness_verification_time,
                    stats.block_replay_time,
                    stats.salt_update_time,
                    tx_count,
                    gas_used,
                    stats.state_reads,
                    stats.state_writes,
                );
                Ok(())
            }
            Err(e) => Err(e.to_string()),
        };
        (result, None)
    };
    let t_validate = start.elapsed();

    match &validation_result {
        Ok(()) => {
            info!(
                "[Worker {worker_id}] Validated block {block_number} \
                 get_task={t_task_ms}ms extract={t_extract_ms}ms cache={t_cache_ms}ms \
                 rpc={t_rpc_ms}ms store={t_store_ms}ms validate={t_validate_ms}ms \
                 total={t_total_ms}ms cached={cached} missing={missing} txs={tx_count}",
                t_task_ms = t_task.as_millis(),
                t_extract_ms = t_extract.as_millis(),
                t_cache_ms = (t_cache - t_extract).as_millis(),
                t_rpc_ms = (t_rpc - t_cache).as_millis(),
                t_store_ms = (t_store - t_rpc).as_millis(),
                t_validate_ms = (t_validate - t_store).as_millis(),
                t_total_ms = t_validate.as_millis(),
                cached = cached_count,
                missing = missing_count,
            );
        }
        Err(e) => {
            error!("[Worker {worker_id}] Block {block_number} validation error: {e}");
        }
    }

    // Inline coverage analysis: check if this block contributes new coverage
    if let (Some(analyzer), Some(profraw_path)) = (coverage_analyzer, &coverage_profraw_path)
        && profraw_path.is_file()
    {
        match analyzer.lock() {
            Ok(mut a) => {
                if let Err(e) = a.analyze_block(
                    profraw_path,
                    block_number,
                    &format!("{block_hash:#x}"),
                ) {
                    warn!(
                        "[Worker {worker_id}] Coverage analysis failed for block {block_number}: {e}"
                    );
                }
            }
            Err(e) => {
                warn!(
                    "[Worker {worker_id}] Failed to lock coverage analyzer: {e}"
                );
            }
        }
    }

    // Propagate validation failure as an error so the caller knows
    if let Err(e) = validation_result {
        return Err(eyre::eyre!("Block {block_number} validation failed: {e}"));
    }

    Ok(BlockRoots {
        pre_state_root,
        post_state_root,
        pre_withdrawals_root,
        post_withdrawals_root,
    })
}

/// Returns all contract addresses and their code hashes from the witness.
///
/// Filters witness data to find accounts with non-empty bytecode, which are
/// needed for contract code fetching during block execution.
fn extract_contract_codes(salt_witness: &SaltWitness) -> HashSet<B256> {
    salt_witness
        .kvs
        .values()
        .filter_map(|salt_val| salt_val.as_ref())
        .filter_map(|val| match (PlainKey::decode(val.key()), PlainValue::decode(val.value())) {
            (PlainKey::Account(_), PlainValue::Account(acc)) => {
                acc.codehash.filter(|&codehash| codehash != KECCAK_EMPTY)
            }
            _ => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{BTreeMap, HashMap},
        fs::File,
        io::{BufRead, BufReader},
        path::Path,
    };

    use alloy_primitives::{BlockHash, BlockNumber};
    use alloy_rpc_types_eth::Block;
    use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
    use eyre::Context;
    use jsonrpsee::{
        RpcModule,
        server::{ServerBuilder, ServerConfigBuilder},
    };
    use jsonrpsee_types::error::{
        CALL_EXECUTION_FAILED_CODE, ErrorObject, ErrorObjectOwned, INVALID_PARAMS_CODE,
    };
    use op_alloy_rpc_types::Transaction;
    use serde::{Deserialize, Serialize, de::DeserializeOwned};
    use tracing_subscriber::EnvFilter;
    use validator_core::{rpc_client::WitnessRequestKeys, withdrawals::MptWitness};

    use super::*;

    /// Serialized witness data for a blockchain block.
    ///
    /// Contains all necessary information to verify the state transition
    /// and execution of a block without requiring the full state.
    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub(crate) struct WitnessFileContent {
        /// Hash of operation attributes for execution verification
        pub op_attributes_hash: B256,
        /// Parent block hash for chain continuity verification
        pub parent_hash: BlockHash,
        /// Cryptographic witness proving state transitions
        pub salt_witness: SaltWitness,
    }

    /// Maximum response body size for the RPC server.
    /// This is set to 100 MB to accommodate large block data and witness information.
    const MAX_RESPONSE_BODY_SIZE: u32 = 1024 * 1024 * 100;

    /// Helper function to create RPC errors with consistent format
    fn make_rpc_error(code: i32, msg: String) -> ErrorObject<'static> {
        ErrorObject::owned(code, msg, None::<()>)
    }

    /// Directory containing test block data files for mock RPC server.
    ///
    /// Files in this directory should be named with block numbers and hashes,
    /// e.g., "280.0xabc123.json" for block 280 with hash 0xabc123.
    const TEST_BLOCK_DIR: &str = "../../test_data/blocks";

    /// Path to the test contracts data file.
    ///
    /// This file contains contract bytecode data with one JSON array per line
    /// in the format `[hash, bytecode]` for use in integration tests.
    const CONTRACTS_FILE: &str = "../../test_data/contracts.txt";

    /// Directory containing test witness data files for integration testing.
    ///
    /// Files in this directory should have `.w` extension and contain serialized
    /// SaltWitness data.
    const TEST_WITNESS_DIR: &str = "../../test_data/stateless/witness";

    /// Path to the genesis configuration file for integration testing.
    const TEST_GENESIS_FILE: &str = "../../genesis/genesis.json";

    /// Context object containing pre-loaded test data for efficient RPC serving
    ///
    /// This struct holds all test data (blocks, witnesses, contracts) loaded once during
    /// setup to eliminate file system access during RPC calls.
    #[derive(Debug, Clone)]
    struct RpcModuleContext {
        /// Block data indexed by block hash (single storage)
        blocks_by_hash: HashMap<BlockHash, Block<Transaction>>,

        /// Ordered block number to hash mapping for number-based lookups
        block_hashes: BTreeMap<u64, BlockHash>,

        /// Salt Witness data indexed by block hash
        witness_data: HashMap<BlockHash, SaltWitness>,

        /// Mpt Witness data indexed by block hash
        mpt_witness_data: HashMap<BlockHash, MptWitness>,

        /// Contract bytecode indexed by code hash for eth_getCodeByHash RPC
        bytecodes: HashMap<B256, Bytecode>,

        /// Minimum block in the test data set (block number and hash)
        min_block: (u64, BlockHash),

        /// Maximum block in the test data set (block number and hash)
        max_block: (u64, BlockHash),
    }

    /// Parse block number and hash from string
    ///
    /// Parses strings in the format "{block_number}.{block_hash}" where
    /// the block hash can optionally have a "0x" prefix.
    ///
    /// # Arguments
    /// * `input` - String in format "280.0xabc123def456"
    ///
    /// # Returns
    /// * `Ok((BlockNumber, BlockHash))` - Successfully parsed block identifiers
    /// * `Err(eyre::Error)` - Invalid format or malformed hash
    fn parse_block_num_and_hash(input: &str) -> Result<(BlockNumber, BlockHash)> {
        let (block_str, hash_str) =
            input.split_once('.').ok_or_else(|| anyhow!("Invalid format: {input}"))?;

        Ok((block_str.parse()?, parse_block_hash(hash_str)?))
    }

    /// Creates a ValidatorDB instance for integration testing with pre-populated test data.
    ///
    /// Sets up a temporary database and initializes it with the necessary test data for
    /// integration testing. The function performs the following setup steps:
    /// 1. Creates a temporary directory and ValidatorDB instance
    /// 2. Initializes the canonical chain tip using the minimum block from test data
    /// 3. Populates the CONTRACTS table with test contract bytecode from `CONTRACTS_FILE`
    ///
    /// The temporary directory will be cleaned up automatically after the test ends.
    ///
    /// # Returns
    ///
    /// `Arc<ValidatorDB>` - Database instance with initialized chain tip and contract cache
    ///
    /// # Errors
    ///
    /// Returns error if temporary directory creation, database initialization,
    /// test data loading, or contract population fails.
    fn setup_test_db(context: &RpcModuleContext) -> Result<Arc<ValidatorDB>> {
        // Create a temporary directory and then keep it alive by leaking it.
        // OS will clean it when test process ends.
        let temp_dir = tempfile::tempdir()
            .map_err(|e| anyhow!("Failed to create temporary directory: {e}"))?;
        let validator_db =
            ValidatorDB::new_with_pending(temp_dir.path().join(VALIDATOR_DB_FILENAME))?;
        std::mem::forget(temp_dir);

        // Set the local chain tip to the first block in test data.
        let (block_num, block_hash) = context.min_block;
        let block = context
            .blocks_by_hash
            .get(&block_hash)
            .ok_or_else(|| anyhow!("Local tip {block_hash} not found"))?;
        let state_root = block.header.state_root;
        let withdrawals_root = block
            .header
            .withdrawals_root
            .ok_or_else(|| anyhow!("Block {} is missing withdrawals_root", block_hash))?;
        validator_db.reset_anchor_block(block_num, block_hash, state_root, withdrawals_root)?;

        Ok(Arc::new(validator_db))
    }

    /// Set up mock RPC server with pre-loaded context and return the handle and URL.
    async fn setup_mock_rpc_server(
        context: RpcModuleContext,
    ) -> (jsonrpsee::server::ServerHandle, String) {
        let mut module = RpcModule::new(context);

        module
            .register_method("eth_getBlockByNumber", |params, context, _| {
                let (hex_number, full_block): (String, bool) = params.parse().unwrap();

                let block_number = u64::from_str_radix(&hex_number[2..], 16).unwrap_or(0);

                // Look up block by number
                let block = context
                    .block_hashes
                    .get(&block_number)
                    .and_then(|hash| context.blocks_by_hash.get(hash))
                    .ok_or_else(|| {
                        make_rpc_error(
                            CALL_EXECUTION_FAILED_CODE,
                            format!("Block {block_number} not found"),
                        )
                    })?;

                let result_block = if full_block {
                    block.clone()
                } else {
                    Block {
                        transactions: block.transactions.clone().into_hashes(),
                        ..block.clone()
                    }
                };
                Ok::<_, ErrorObject<'static>>(result_block)
            })
            .unwrap();

        module
            .register_method("eth_blockNumber", |_params, context, _| {
                // Return the largest block number available in test data
                Ok::<String, ErrorObjectOwned>(format!("0x{:x}", context.max_block.0))
            })
            .unwrap();

        module
            .register_method("eth_getHeaderByNumber", |params, context, _| {
                let (hex_number,): (String,) = params.parse().unwrap();
                let block_number = u64::from_str_radix(&hex_number[2..], 16).unwrap_or(0);

                let block = context
                    .block_hashes
                    .get(&block_number)
                    .and_then(|hash| context.blocks_by_hash.get(hash))
                    .ok_or_else(|| {
                        make_rpc_error(
                            CALL_EXECUTION_FAILED_CODE,
                            format!("Block {block_number} not found"),
                        )
                    })?;

                Ok::<_, ErrorObject<'static>>(block.header.clone())
            })
            .unwrap();

        module
            .register_method("eth_getHeaderByHash", |params, context, _| {
                let (hash,): (B256,) = params.parse().map_err(|e| {
                    make_rpc_error(INVALID_PARAMS_CODE, format!("Invalid params: {e}"))
                })?;

                let block_hash = BlockHash::from(hash.0);
                let block = context.blocks_by_hash.get(&block_hash).ok_or_else(|| {
                    make_rpc_error(CALL_EXECUTION_FAILED_CODE, format!("Block {hash} not found"))
                })?;

                Ok::<_, ErrorObject<'static>>(block.header.clone())
            })
            .unwrap();

        module
            .register_method("eth_getCodeByHash", |params, context, _| {
                let (hash,): (B256,) = params.parse().map_err(|e| {
                    make_rpc_error(INVALID_PARAMS_CODE, format!("Invalid params: {e}"))
                })?;

                let code = context.bytecodes.get(&hash).cloned().unwrap_or_default();

                Ok::<_, ErrorObject<'static>>(code.original_bytes())
            })
            .unwrap();

        module
            .register_method("mega_getBlockWitness", |params, context, _| {
                // Parse the worker-compatible request object.
                let (keys,): (WitnessRequestKeys,) = params.parse().map_err(|e| {
                    make_rpc_error(INVALID_PARAMS_CODE, format!("Invalid params: {e}"))
                })?;
                let block_hash = BlockHash::from(keys.block_hash.0);

                // Look up witness data by block hash
                let salt_witness =
                    context.witness_data.get(&block_hash).cloned().ok_or_else(|| {
                        make_rpc_error(
                            CALL_EXECUTION_FAILED_CODE,
                            format!("Witness for block {block_hash} not found"),
                        )
                    })?;

                let mpt_witness =
                    context.mpt_witness_data.get(&block_hash).cloned().ok_or_else(|| {
                        make_rpc_error(
                            CALL_EXECUTION_FAILED_CODE,
                            format!("Witness for block {block_hash} not found"),
                        )
                    })?;

                let encoded = bincode::serde::encode_to_vec(
                    &(salt_witness, mpt_witness),
                    bincode::config::legacy(),
                )
                .map_err(|e| {
                    make_rpc_error(
                        CALL_EXECUTION_FAILED_CODE,
                        format!("Failed to serialize witness for block {block_hash}: {e}"),
                    )
                })
                .and_then(|raw| {
                    zstd::encode_all(raw.as_slice(), 9).map_err(|e| {
                        make_rpc_error(
                            CALL_EXECUTION_FAILED_CODE,
                            format!("Failed to compress witness for block {block_hash}: {e}"),
                        )
                    })
                })
                .map(|compressed| format!("v0:{}", BASE64.encode(compressed)))?;

                Ok::<_, ErrorObject<'static>>(encoded)
            })
            .unwrap();

        module
            .register_method("mega_setValidatedBlocks", |params, _context, _| {
                let (_first_block, last_block): ((u64, String), (u64, String)) =
                    params.parse().unwrap();
                let last_hash = parse_block_hash(&last_block.1).unwrap();

                // Return response with accepted=true and the last validated block
                let response = serde_json::json!({
                    "accepted": true,
                    "lastValidatedBlock": [last_block.0, last_hash]
                });
                Ok::<serde_json::Value, ErrorObjectOwned>(response)
            })
            .unwrap();

        let cfg =
            ServerConfigBuilder::default().max_response_body_size(MAX_RESPONSE_BODY_SIZE).build();
        let server = ServerBuilder::default().set_config(cfg).build("0.0.0.0:0").await.unwrap();

        let url = format!("http://{}", server.local_addr().unwrap());
        (server.start(module), url)
    }

    /// Loads and deserializes JSON data from a file.
    ///
    /// This generic function reads a JSON file and deserializes it into any type
    /// that implements `serde::de::DeserializeOwned`.
    ///
    /// # Arguments
    ///
    /// * `file_path`: The path to the JSON file to load.
    ///
    /// # Returns
    ///
    /// Returns `Ok(T)` containing the deserialized data if successful.
    /// Returns an `Err` if any step (file opening, reading, or deserialization) fails.
    fn load_json<T: DeserializeOwned>(file_path: impl AsRef<Path>) -> Result<T> {
        let path = file_path.as_ref();
        let contents = std::fs::read(path)
            .with_context(|| format!("Failed to read file {path}", path = path.display()))?;
        serde_json::from_slice(&contents)
            .with_context(|| format!("Failed to parse JSON from {path}", path = path.display()))
    }

    /// Loads contract bytecode from a test data file.
    ///
    /// Reads a file where each line contains a JSON array with contract hash and bytecode:
    /// `[hash, bytecode]`. Empty lines are ignored.
    ///
    /// # Arguments
    /// * `path` - Path to the contracts file
    ///
    /// # Returns
    /// A HashMap mapping contract hashes (B256) to bytecode (Bytecode)
    fn load_contracts(path: impl AsRef<Path>) -> HashMap<B256, Bytecode> {
        let file = File::open(path).expect("Failed to open contracts file");
        BufReader::new(file)
            .lines()
            .map_while(Result::ok)
            .filter(|line| !line.trim().is_empty())
            .map(|line| serde_json::from_str(&line).expect("Failed to parse contract"))
            .collect()
    }

    /// Creates RPC module context by pre-loading all test data
    ///
    /// This function scans the test directories and loads all block data, witness data,
    /// and contracts into memory for efficient RPC serving. It eliminates file system
    /// access during RPC calls by pre-loading everything into HashMap/BTreeMap structures.
    ///
    /// # Returns
    /// * `Ok(RpcModuleContext)` - Context with all test data loaded
    /// * `Err(eyre::Error)` - If directories cannot be read or data is malformed
    fn create_rpc_module_context() -> Result<RpcModuleContext> {
        let mut blocks_by_hash = HashMap::new();
        let mut block_hashes = BTreeMap::new();
        let mut witness_data = HashMap::new();
        let mut mpt_witness_data = HashMap::new();

        // Load block data from TEST_BLOCK_DIR
        debug!("Loading block data from {}", TEST_BLOCK_DIR);
        let test_block_dir = PathBuf::from(TEST_BLOCK_DIR);
        let block_entries = std::fs::read_dir(&test_block_dir)
            .map_err(|e| anyhow!("Failed to read test block directory {TEST_BLOCK_DIR}: {e}"))?;

        let mut block_numbers = Vec::new();

        for entry in block_entries {
            let file = entry.map_err(|e| anyhow!("Failed to read directory entry: {e}"))?;
            let file_name = file.file_name();
            let file_str = file_name.to_string_lossy();

            // Skip non-JSON files
            if !file_str.ends_with(".json") {
                continue;
            }

            // Parse filename in format "{block_number}.{block_hash}.json"
            if let Some(dot_pos) = file_str.find('.') {
                let block_number_str = &file_str[..dot_pos];
                if let Ok(block_number) = block_number_str.parse::<u64>() {
                    // Load the block data
                    let block: Block<Transaction> = load_json(file.path())
                        .map_err(|e| anyhow!("Failed to load block file {file_str}: {e}"))?;

                    let block_hash = BlockHash::from(block.header.hash);

                    // Store block by hash and create number->hash mapping
                    blocks_by_hash.insert(block_hash, block);
                    block_hashes.insert(block_number, block_hash);
                    block_numbers.push(block_number);
                }
            }
        }

        if block_numbers.is_empty() {
            return Err(anyhow!("No valid block files found in {TEST_BLOCK_DIR}"));
        }

        block_numbers.sort_unstable();
        let min_block_num = *block_numbers.first().unwrap();
        let max_block_num = *block_numbers.last().unwrap();

        // Get the hashes for the minimum and maximum block numbers
        let min_block_hash = *block_hashes.get(&min_block_num).unwrap();
        let max_block_hash = *block_hashes.get(&max_block_num).unwrap();
        let min_block = (min_block_num, min_block_hash);
        let max_block = (max_block_num, max_block_hash);

        debug!("Loaded {} blocks (range: {} - {})", block_numbers.len(), min_block.0, max_block.0);

        // Load witness data from TEST_WITNESS_DIR
        debug!("Loading witness data from {}", TEST_WITNESS_DIR);
        let test_witness_dir = PathBuf::from(TEST_WITNESS_DIR);
        if test_witness_dir.exists() {
            let witness_entries = std::fs::read_dir(&test_witness_dir)
                .map_err(|e| anyhow!("Failed to read test witness directory: {e}"))?;

            for entry in witness_entries {
                let entry = entry?;
                let file_path = entry.path();
                let Some(ext) = file_path.extension().and_then(|s| s.to_str()) else {
                    continue;
                };

                let block_num_and_hash = file_path.file_stem().unwrap().to_str().unwrap();
                let (_, block_hash) = parse_block_num_and_hash(block_num_and_hash)?;
                let file_data = std::fs::read(&file_path)?;

                match ext {
                    "salt" => {
                        let salt_witness: WitnessFileContent = bincode::serde::decode_from_slice(&file_data, bincode::config::legacy())
                            .map_err(|e| anyhow!("Failed to deserialize SaltWitness from file_data {block_num_and_hash}: {e}"))?.0;
                        witness_data.insert(block_hash, salt_witness.salt_witness);
                    }
                    "mpt" => {
                        let (mpt_witness, _): (MptWitness, usize) = bincode::serde::decode_from_slice(&file_data, bincode::config::legacy())
                            .map_err(|e| anyhow!("Failed to deserialize MptWitness from file_data {block_num_and_hash}: {e}"))?;
                        mpt_witness_data.insert(block_hash, mpt_witness);
                    }
                    _ => {}
                }
            }
            debug!("Loaded {} salt witness files", witness_data.len());
            debug!("Loaded {} mpt witness files", mpt_witness_data.len());
        } else {
            debug!("Witness directory {} does not exist, skipping witness data", TEST_WITNESS_DIR);
        }

        // Load contract data and build address-to-bytecode mapping from witness data
        let bytecodes = load_contracts(CONTRACTS_FILE);
        debug!("Loaded {} contracts from {CONTRACTS_FILE}", bytecodes.len());

        Ok(RpcModuleContext {
            blocks_by_hash,
            block_hashes,
            witness_data,
            mpt_witness_data,
            bytecodes,
            min_block,
            max_block,
        })
    }

    #[tokio::test]
    async fn integration_test() {
        // Initialize logging for tests with debug level
        let _ = tracing_subscriber::fmt()
            .with_env_filter(
                EnvFilter::new("warn").add_directive("stateless_validator=debug".parse().unwrap()),
            )
            .try_init();

        // Create RPC module context with pre-loaded test data
        debug!("=== Creating RPC Module Context ===");
        let context = create_rpc_module_context().unwrap();
        debug!(
            "Context created with {} blocks, {} witnesses, {} contracts",
            context.blocks_by_hash.len(),
            context.witness_data.len(),
            context.bytecodes.len()
        );
        debug!("Block range: {} - {}", context.min_block.0, context.max_block.0);

        let sync_target = Some(context.max_block.0);
        let validator_db = setup_test_db(&context).unwrap();
        let (handle, url) = setup_mock_rpc_server(context).await;
        let client = Arc::new(RpcClient::new(&url, &url).unwrap());

        // Load chain spec using helper function
        let chain_spec =
            Arc::new(load_or_create_chain_spec(&validator_db, Some(TEST_GENESIS_FILE)).unwrap());

        // Create test configuration with faster intervals for testing
        let config = Arc::new(ChainSyncConfig {
            concurrent_workers: 1,
            sync_target,
            ..ChainSyncConfig::default()
        });

        chain_sync(client.clone(), validator_db, config, chain_spec, None, None, None).await.unwrap();

        handle.stop().unwrap();
        info!("Mock RPC server has been shut down.");
    }
}
