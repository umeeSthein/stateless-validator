//! RPC client for fetching missing data during stateless validation.
use std::{path::PathBuf, time::Instant};

use alloy_primitives::{B256, Bytes, U64};
use alloy_provider::{Provider, ProviderBuilder, RootProvider};
use alloy_rpc_types_eth::{Block, BlockId, BlockNumberOrTag};
use eyre::{Context, Result, ensure, eyre};
use op_alloy_network::Optimism;
use op_alloy_rpc_types::Transaction;
use salt::SaltWitness;
use serde::{Deserialize, Serialize};
use validator_core::{executor::verify_block_integrity, withdrawals::MptWitness};

use crate::metrics;

/// Serialized witness data read from local `.w` files.
///
/// Contains all necessary information to verify the state transition
/// and execution of a block without requiring the full state.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WitnessFileContent {
    /// Hash of operation attributes for execution verification
    pub op_attributes_hash: B256,
    /// Parent block hash for chain continuity verification
    pub parent_hash: B256,
    /// Cryptographic witness proving state transitions
    pub salt_witness: SaltWitness,
    /// MPT witness for withdrawal proof verification
    pub withdrawal_witness: MptWitness,
}

/// Response from `mega_setValidatedBlocks` RPC call.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetValidatedBlocksResponse {
    /// Whether the upstream node accepted the validation report.
    pub accepted: bool,
    /// Upstream's last validated block as `(number, hash)`.
    pub last_validated_block: (U64, B256),
}

/// RPC client for MegaETH blockchain data.
///
/// Fetches contract bytecode, blocks, and witness data during stateless validation.
#[derive(Debug, Clone)]
pub struct RpcClient {
    /// Upstream MegaETH node providing blocks and contract bytecode.
    pub data_provider: RootProvider<Optimism>,
    /// Witness provider for fetching SALT witness data.
    pub witness_provider: RootProvider,
    /// Optional directory path for reading witness files from disk instead of RPC.
    witness_dir: Option<PathBuf>,
}

impl RpcClient {
    /// Creates a new RPC client connected to MegaETH blockchain nodes.
    ///
    /// # Arguments
    /// * `data_api` - HTTP URL of the standard JSON-RPC endpoint for blocks and contract data
    /// * `witness_api` - HTTP URL of the witness RPC endpoint for SALT witness data
    ///
    /// # Returns
    /// Configured RPC client ready to make requests to the MegaETH blockchain.
    ///
    /// # Errors
    /// Returns error if either API URL is malformed or invalid.
    pub fn new(data_api: &str, witness_api: &str) -> Result<Self> {
        Ok(Self {
            data_provider: ProviderBuilder::<_, _, Optimism>::default()
                .connect_http(data_api.parse().context("Failed to parse API URL")?),
            witness_provider: ProviderBuilder::default()
                .connect_http(witness_api.parse().context("Failed to parse API URL")?),
            witness_dir: None,
        })
    }

    /// Sets the witness directory for reading witness files from disk.
    pub fn with_witness_dir(mut self, witness_dir: PathBuf) -> Self {
        self.witness_dir = Some(witness_dir);
        self
    }

    /// Gets contract bytecode for a code hash.
    ///
    /// # Arguments
    /// * `hash` - Contract code hash to fetch bytecode for
    ///
    /// # Returns
    /// The bytecode for the given hash.
    pub async fn get_code(&self, hash: B256) -> Result<Bytes> {
        let start = Instant::now();
        let result: Result<Bytes> = self
            .data_provider
            .client()
            .request("eth_getCodeByHash", (hash,))
            .await
            .map_err(|e| eyre!("eth_getCodeByHash for hash {hash:?} failed: {e}"));

        metrics::on_rpc_complete(
            metrics::RpcMethod::EthGetCodeByHash,
            result.is_ok(),
            Some(start.elapsed().as_secs_f64()),
        );
        result
    }

    /// Gets a block by its identifier with optional transaction details.
    ///
    /// Performs data integrity checks on the returned block:
    /// - Verifies block_id matches the returned block
    /// - Verifies block hash matches the computed hash from header
    /// - If full transactions: verifies transaction hashes and roots, and signers
    ///
    /// # Arguments
    /// * `block_id` - Block identifier (number, hash, latest, etc.)
    /// * `full_txs` - If true, includes full transaction objects; if false, only transaction hashes
    ///
    /// # Returns
    /// Complete block data including header, transactions, and metadata.
    ///
    /// # Errors
    /// Returns error if block doesn't exist, RPC call fails, or integrity checks fail.
    pub async fn get_block(&self, block_id: BlockId, full_txs: bool) -> Result<Block<Transaction>> {
        let start = Instant::now();

        let block = if full_txs {
            self.data_provider.get_block(block_id).full().await?
        } else {
            self.data_provider.get_block(block_id).await?
        };

        metrics::on_rpc_complete(
            metrics::RpcMethod::EthGetBlockByNumber,
            block.is_some(),
            Some(start.elapsed().as_secs_f64()),
        );

        let block = block.ok_or_else(|| eyre!("Block {:?} not found", block_id))?;

        // Verify block_id matches the returned block
        match block_id {
            BlockId::Number(BlockNumberOrTag::Number(num)) => {
                ensure!(
                    block.header.number == num,
                    "Block number mismatch: requested {}, got {}",
                    num,
                    block.header.number
                );
            }
            BlockId::Hash(hash) => {
                ensure!(
                    block.header.hash == hash.block_hash,
                    "Block hash mismatch: requested {:?}, got {:?}",
                    hash.block_hash,
                    block.header.hash
                );
            }
            _ => {} // Skip for latest, earliest, pending, etc.
        }

        verify_block_integrity(&block)?;

        Ok(block)
    }

    /// Gets the current latest block number from the blockchain.
    ///
    /// # Returns
    /// The highest block number that has been mined.
    ///
    /// # Errors
    /// Returns error if unable to connect to the blockchain or RPC fails.
    pub async fn get_latest_block_number(&self) -> Result<u64> {
        let result = self
            .data_provider
            .get_block_number()
            .await
            .context("Failed to get block number");

        metrics::on_rpc_complete(metrics::RpcMethod::EthBlockNumber, result.is_ok(), None);
        result
    }

    /// Reads witness data from a local `.w` file on disk.
    ///
    /// File path: `{witness_dir}/backup/witness/{number >> 10}/{number}.{hash}.w`
    fn read_witness_from_file(
        witness_dir: &std::path::Path,
        number: u64,
        hash: B256,
    ) -> Result<(SaltWitness, MptWitness)> {
        let path = witness_dir
            .join("backup/witness")
            .join((number >> 10).to_string())
            .join(format!("{number}.{hash}.w"));
        let data = std::fs::read(&path)
            .map_err(|e| eyre!("Failed to read witness file {}: {e}", path.display()))?;
        let (content, _): (WitnessFileContent, usize) =
            bincode::serde::decode_from_slice(&data, bincode::config::legacy())
                .map_err(|e| eyre!("Failed to deserialize witness file {}: {e}", path.display()))?;
        Ok((content.salt_witness, content.withdrawal_witness))
    }

    /// Gets execution witness data for a specific block.
    ///
    /// When `witness_dir` is configured, tries to read from a local file first,
    /// falling back to RPC on failure.
    ///
    /// # Arguments
    /// * `number` - Block number to fetch witness data for
    /// * `hash` - Block hash to fetch witness data for
    ///
    /// # Returns
    /// [`SaltWitness`] containing state access patterns and execution traces
    /// required for stateless validation.
    ///
    /// # Errors
    /// Returns error if block hash doesn't exist, witness unavailable
    pub async fn get_witness(&self, number: u64, hash: B256) -> Result<(SaltWitness, MptWitness)> {
        // Try reading from local file first if witness_dir is configured
        if let Some(ref witness_dir) = self.witness_dir {
            let dir = witness_dir.clone();
            match tokio::task::spawn_blocking(move || {
                Self::read_witness_from_file(&dir, number, hash)
            })
            .await
            {
                Ok(Ok(result)) => {
                    tracing::debug!(
                        "Witness loaded from file for block {number} ({hash})"
                    );
                    return Ok(result);
                }
                Ok(Err(e)) => {
                    tracing::warn!(
                        "Failed to load witness from file for block {number}, falling back to RPC: {e}"
                    );
                }
                Err(e) => {
                    tracing::warn!(
                        "Witness file read task panicked for block {number}, falling back to RPC: {e}"
                    );
                }
            }
        }

        let start = Instant::now();
        let result = self
            .witness_provider
            .client()
            .request("mega_getBlockWitness", (number.to_string(), hash))
            .await
            .map_err(|e| eyre!("Failed to get witness for block {hash}: {e}"));

        metrics::on_rpc_complete(
            metrics::RpcMethod::MegaGetBlockWitness,
            result.is_ok(),
            Some(start.elapsed().as_secs_f64()),
        );

        let (witness, mpt_witness): (SaltWitness, MptWitness) = result?;

        // Estimate sizes without full serialization (approximate but efficient)
        // SaltKey (8 bytes) + Option<SaltValue> (1 + 94 bytes) ≈ 103 bytes per entry
        let kvs_count = witness.kvs.len();
        let salt_kvs_size = kvs_count * 103;

        // Proof: commitments (64 bytes each) + IPA proof (~576 bytes) + levels (5 bytes each)
        let proof_size =
            witness.proof.parents_commitments.len() * 64 + 576 + witness.proof.levels.len() * 5;
        let salt_size = salt_kvs_size + proof_size;

        // MptWitness: storage_root (32 bytes) + sum of state bytes
        let mpt_size = 32 + mpt_witness.state.iter().map(|b| b.len()).sum::<usize>();

        metrics::on_witness_fetch(salt_size, kvs_count, salt_kvs_size, mpt_size);

        Ok((witness, mpt_witness))
    }

    /// Reports a range of validated blocks to the upstream node.
    ///
    /// Notifies the upstream node that the validator has successfully validated
    /// a contiguous range of blocks in its local chain.
    ///
    /// # Arguments
    /// * `first_block` - Tuple of (block number, block hash) for the earliest validated block
    /// * `last_block` - Tuple of (block number, block hash) for the latest validated block
    ///
    /// # Returns
    /// [`SetValidatedBlocksResponse`] containing:
    /// - `accepted`: Whether the upstream node accepted the report
    /// - `last_validated_block`: The upstream's current last validated block (number, hash)
    ///
    /// # Errors
    /// Returns error if the RPC call fails or connection is lost.
    pub async fn set_validated_blocks(
        &self,
        first_block: (u64, B256),
        last_block: (u64, B256),
    ) -> Result<SetValidatedBlocksResponse> {
        let result = self
            .data_provider
            .client()
            .request(
                "mega_setValidatedBlocks",
                (
                    (U64::from(first_block.0), first_block.1),
                    (U64::from(last_block.0), last_block.1),
                ),
            )
            .await
            .map_err(|e| eyre!("Failed to set validated blocks: {e}"));

        metrics::on_rpc_complete(
            metrics::RpcMethod::MegaSetValidatedBlocks,
            result.is_ok(),
            None,
        );
        result
    }
}
