//! Per-block coverage capture for offline analysis with LLVM tools.
//!
//! When `--coverage` mode is enabled, one `.profraw` file is written per validated
//! block together with a JSONL manifest so that `llvm-profdata` / `llvm-cov` can be
//! driven offline.
//!
//! Requires the `coverage` Cargo feature and `-C instrument-coverage` RUSTFLAGS.

// Types are always compiled for use in function signatures, but only fully
// exercised when the `coverage` feature is active.
#![allow(dead_code)]

use std::{
    fs::{self, File, OpenOptions},
    io::{BufWriter, Write},
    path::{Path, PathBuf},
    sync::Mutex,
};

use alloy_primitives::{BlockHash, BlockNumber};
use serde::Serialize;
use tracing::info;

/// Configuration parsed from CLI flags.
#[derive(Debug, Clone)]
pub struct CoverageConfig {
    /// Directory where per-block `.profraw` files are written.
    pub coverage_dir: PathBuf,
    /// Path to the JSONL manifest file.
    pub manifest_path: PathBuf,
}

/// Runtime state shared across workers (there will be exactly one in coverage mode).
pub struct CoverageState {
    pub config: CoverageConfig,
    manifest: ManifestWriter,
}

impl CoverageState {
    pub fn new(config: CoverageConfig) -> eyre::Result<Self> {
        fs::create_dir_all(&config.coverage_dir)?;
        let manifest = ManifestWriter::new(&config.manifest_path)?;
        info!(
            "[Coverage] Enabled — profraw dir: {}, manifest: {}",
            config.coverage_dir.display(),
            config.manifest_path.display(),
        );
        Ok(Self { config, manifest })
    }

    /// Write a single block's coverage profile and append a manifest entry.
    #[allow(clippy::too_many_arguments)]
    pub fn write_block_coverage(
        &self,
        block_number: BlockNumber,
        block_hash: BlockHash,
        validation_success: bool,
        tx_count: u64,
        gas_used: u64,
        elapsed_ms: u64,
        profile_bytes: &[u8],
    ) -> eyre::Result<()> {
        let profile_path =
            write_profile(&self.config.coverage_dir, block_number, block_hash, profile_bytes)?;

        let entry = CoverageManifestEntry {
            block_number,
            block_hash: format!("{block_hash:#x}"),
            validation_success,
            profile_path: profile_path.display().to_string(),
            tx_count,
            gas_used,
            elapsed_ms,
        };
        self.manifest.write_entry(&entry)?;
        Ok(())
    }
}

/// One JSONL record per validated block.
#[derive(Debug, Serialize)]
struct CoverageManifestEntry {
    block_number: BlockNumber,
    block_hash: String,
    validation_success: bool,
    profile_path: String,
    tx_count: u64,
    gas_used: u64,
    elapsed_ms: u64,
}

/// Append-only JSONL writer protected by a mutex.
struct ManifestWriter {
    writer: Mutex<BufWriter<File>>,
}

impl ManifestWriter {
    fn new(path: &Path) -> eyre::Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        Ok(Self { writer: Mutex::new(BufWriter::new(file)) })
    }

    fn write_entry(&self, entry: &CoverageManifestEntry) -> eyre::Result<()> {
        let mut w = self.writer.lock().map_err(|e| eyre::eyre!("Manifest lock poisoned: {e}"))?;
        serde_json::to_writer(&mut *w, entry)?;
        writeln!(&mut *w)?;
        w.flush()?;
        Ok(())
    }
}

/// Write raw profile bytes to `<coverage_dir>/block_<number>_<hash>.profraw`.
fn write_profile(
    coverage_dir: &Path,
    block_number: BlockNumber,
    block_hash: BlockHash,
    data: &[u8],
) -> eyre::Result<PathBuf> {
    let path = profraw_path(coverage_dir, block_number, block_hash);
    fs::write(&path, data)?;
    Ok(path)
}

/// Compute the profraw file path for a given block without writing anything.
pub fn profraw_path(coverage_dir: &Path, block_number: BlockNumber, block_hash: BlockHash) -> PathBuf {
    let filename = format!("block_{block_number}_{block_hash:#x}.profraw");
    coverage_dir.join(filename)
}
