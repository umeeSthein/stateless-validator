//! Subprocess-based coverage worker for parallel profraw generation.
//!
//! `minicov` uses process-global LLVM coverage counters, so only one validation
//! can capture coverage at a time within a single process. This module enables
//! parallelism by running each block's validation in a dedicated short-lived
//! subprocess, where each process gets its own independent counter array.
//!
//! Protocol:
//! 1. Main process serializes [`CoverageWorkerInput`] to a temp file.
//! 2. Main process spawns: `<self> --internal-coverage-worker --worker-input <path> --worker-profraw-output <path>`
//! 3. Subprocess deserializes inputs, runs validation + coverage capture, writes profraw.
//! 4. Subprocess prints [`CoverageWorkerOutput`] as JSON to stdout and exits.

use std::{
    collections::HashMap,
    fs,
    io::{BufReader, BufWriter},
    path::Path,
    process::{Command, Stdio},
};

use alloy_genesis::Genesis;
use alloy_primitives::B256;
use alloy_rpc_types_eth::Block;
use op_alloy_rpc_types::Transaction as OpTransaction;
use revm::state::Bytecode;
use salt::SaltWitness;
use serde::{Deserialize, Serialize};
use validator_core::{
    chain_spec::ChainSpec,
    executor::validate_block,
    withdrawals::MptWitness,
};

/// Serialized inputs sent to a coverage worker subprocess.
#[derive(Serialize, Deserialize)]
pub struct CoverageWorkerInput {
    /// Genesis JSON string for reconstructing ChainSpec.
    pub genesis_json: String,
    /// Block serialized as JSON (Block<OpTransaction> has serde attrs incompatible with bincode).
    pub block_json: Vec<u8>,
    /// SaltWitness serialized with bincode.
    pub salt_witness_bin: Vec<u8>,
    /// MptWitness serialized with bincode.
    pub mpt_witness_bin: Vec<u8>,
    /// Contract bytecodes: (code_hash, bincode-serialized Bytecode).
    pub contracts_bin: Vec<(B256, Vec<u8>)>,
}

/// Result reported by the coverage worker subprocess on stdout.
#[derive(Serialize, Deserialize)]
pub struct CoverageWorkerOutput {
    pub success: bool,
    pub error: Option<String>,
}

const BINCODE_CONFIG: bincode::config::Configuration = bincode::config::standard();

impl CoverageWorkerInput {
    /// Build a [`CoverageWorkerInput`] from the live types used in `validate_one`.
    pub fn new(
        genesis: &Genesis,
        block: &Block<OpTransaction>,
        salt_witness: &SaltWitness,
        mpt_witness: &MptWitness,
        contracts: &HashMap<B256, Bytecode>,
    ) -> eyre::Result<Self> {
        let genesis_json =
            serde_json::to_string(genesis).map_err(|e| eyre::eyre!("serialize genesis: {e}"))?;
        let block_json =
            serde_json::to_vec(block).map_err(|e| eyre::eyre!("serialize block: {e}"))?;
        let salt_witness_bin = bincode::serde::encode_to_vec(salt_witness, BINCODE_CONFIG)
            .map_err(|e| eyre::eyre!("serialize salt_witness: {e}"))?;
        let mpt_witness_bin = bincode::serde::encode_to_vec(mpt_witness, BINCODE_CONFIG)
            .map_err(|e| eyre::eyre!("serialize mpt_witness: {e}"))?;
        let contracts_bin = contracts
            .iter()
            .map(|(hash, bytecode)| {
                let bytes = bincode::serde::encode_to_vec(bytecode, BINCODE_CONFIG)
                    .map_err(|e| eyre::eyre!("serialize bytecode: {e}"))?;
                Ok((*hash, bytes))
            })
            .collect::<eyre::Result<Vec<_>>>()?;

        Ok(Self { genesis_json, block_json, salt_witness_bin, mpt_witness_bin, contracts_bin })
    }

    /// Write this input to a file for the subprocess to read.
    pub fn write_to_file(&self, path: &Path) -> eyre::Result<()> {
        let file = fs::File::create(path)?;
        let mut writer = BufWriter::new(file);
        bincode::serde::encode_into_std_write(self, &mut writer, BINCODE_CONFIG)
            .map_err(|e| eyre::eyre!("write worker input: {e}"))?;
        Ok(())
    }

    /// Read input from a file written by the main process.
    pub fn read_from_file(path: &Path) -> eyre::Result<Self> {
        let file = fs::File::open(path)?;
        let mut reader = BufReader::new(file);
        let input: Self =
            bincode::serde::decode_from_std_read::<Self, _, _>(&mut reader, BINCODE_CONFIG)
                .map_err(|e| eyre::eyre!("read worker input: {e}"))?;
        Ok(input)
    }

    /// Reconstruct the live types from serialized form.
    #[allow(clippy::type_complexity)]
    fn into_parts(
        self,
    ) -> eyre::Result<(
        ChainSpec,
        Block<OpTransaction>,
        SaltWitness,
        MptWitness,
        HashMap<B256, Bytecode>,
    )> {
        let genesis: Genesis = serde_json::from_str(&self.genesis_json)
            .map_err(|e| eyre::eyre!("deserialize genesis: {e}"))?;
        let chain_spec = ChainSpec::from_genesis(genesis);

        let block: Block<OpTransaction> = serde_json::from_slice(&self.block_json)
            .map_err(|e| eyre::eyre!("deserialize block: {e}"))?;

        let (salt_witness, _): (SaltWitness, _) =
            bincode::serde::decode_from_slice(&self.salt_witness_bin, BINCODE_CONFIG)
                .map_err(|e| eyre::eyre!("deserialize salt_witness: {e}"))?;

        let (mpt_witness, _): (MptWitness, _) =
            bincode::serde::decode_from_slice(&self.mpt_witness_bin, BINCODE_CONFIG)
                .map_err(|e| eyre::eyre!("deserialize mpt_witness: {e}"))?;

        let contracts = self
            .contracts_bin
            .into_iter()
            .map(|(hash, bytes)| {
                let (bytecode, _): (Bytecode, _) =
                    bincode::serde::decode_from_slice(&bytes, BINCODE_CONFIG)
                        .map_err(|e| eyre::eyre!("deserialize bytecode: {e}"))?;
                Ok((hash, bytecode))
            })
            .collect::<eyre::Result<HashMap<_, _>>>()?;

        Ok((chain_spec, block, salt_witness, mpt_witness, contracts))
    }
}

/// Entry point for the coverage worker subprocess.
///
/// This function never returns — it calls `std::process::exit()`.
pub fn run_coverage_worker(input_path: &Path, profraw_output: &Path) -> ! {
    let exit_code = match run_coverage_worker_inner(input_path, profraw_output) {
        Ok(output) => {
            let json = serde_json::to_string(&output).unwrap_or_default();
            println!("{json}");
            0
        }
        Err(e) => {
            let output = CoverageWorkerOutput { success: false, error: Some(format!("{e:#}")) };
            let json = serde_json::to_string(&output).unwrap_or_default();
            println!("{json}");
            1
        }
    };
    std::process::exit(exit_code);
}

fn run_coverage_worker_inner(
    input_path: &Path,
    #[allow(unused_variables)] profraw_output: &Path,
) -> eyre::Result<CoverageWorkerOutput> {
    let input = CoverageWorkerInput::read_from_file(input_path)?;
    let (chain_spec, block, salt_witness, mpt_witness, contracts) = input.into_parts()?;

    // Reset coverage counters (each subprocess has its own)
    #[cfg(feature = "coverage")]
    minicov::reset_coverage();

    let result = validate_block(&chain_spec, &block, salt_witness, mpt_witness, &contracts, None);

    // Capture coverage counters and write profraw
    #[cfg(feature = "coverage")]
    {
        let mut buf = Vec::new();
        // SAFETY: This is the only thread doing validation in this subprocess.
        if let Err(e) = unsafe { minicov::capture_coverage(&mut buf) } {
            return Err(eyre::eyre!("capture_coverage failed: {e}"));
        }
        fs::write(profraw_output, &buf)?;
    }

    match result {
        Ok(_) => Ok(CoverageWorkerOutput { success: true, error: None }),
        Err(e) => Ok(CoverageWorkerOutput { success: false, error: Some(e.to_string()) }),
    }
}

/// Spawn a coverage worker subprocess and wait for its result.
///
/// Returns `(CoverageWorkerOutput, profraw_path)`.
pub fn spawn_coverage_worker(
    input: &CoverageWorkerInput,
    coverage_dir: &Path,
    block_number: u64,
    profraw_output: &Path,
) -> eyre::Result<CoverageWorkerOutput> {
    let input_path = coverage_dir.join(format!("worker_input_{block_number}.bin"));
    input.write_to_file(&input_path)?;

    let exe = std::env::current_exe().map_err(|e| eyre::eyre!("current_exe: {e}"))?;
    let output = Command::new(exe)
        .args([
            "--internal-coverage-worker",
            "--worker-input",
            &input_path.display().to_string(),
            "--worker-profraw-output",
            &profraw_output.display().to_string(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| eyre::eyre!("spawn coverage worker: {e}"))?;

    // Clean up input file
    let _ = fs::remove_file(&input_path);

    // Log subprocess stderr so errors are visible in the main process logs
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !stderr.is_empty() {
        eprintln!("[CoverageWorker block={block_number}] stderr:\n{stderr}");
    }

    if !output.status.success() {
        // Try to parse stdout for structured output even on failure
        if let Ok(worker_output) =
            serde_json::from_slice::<CoverageWorkerOutput>(&output.stdout)
        {
            return Ok(worker_output);
        }
        return Err(eyre::eyre!(
            "coverage worker block {block_number} exited with {}: {stderr}",
            output.status
        ));
    }

    let worker_output: CoverageWorkerOutput = serde_json::from_slice(&output.stdout)
        .map_err(|e| {
            let stdout = String::from_utf8_lossy(&output.stdout);
            eyre::eyre!("parse worker output: {e}, stdout: {stdout}")
        })?;

    Ok(worker_output)
}
