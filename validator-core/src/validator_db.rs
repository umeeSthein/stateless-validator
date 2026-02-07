//! ValidatorDB - Central coordination database for stateless blockchain validation
//!
//! This module implements the core database layer that coordinates between the chain synchronizer
//! and validation workers in the stateless validator architecture. It manages the complete
//! workflow from task creation to result storage, enabling parallel validation of blockchain blocks.
//!
//! ## Architecture Overview
//!
//! The ValidatorDB serves as the central workspace with two primary user types:
//! - **Chain Synchronizer**: Creates validation tasks, tracks chain progression, manages finality
//! - **Validation Workers**: Pull tasks, perform validation, store results
//!
//! ## Database Schema
//!
//! The database consists of 6 on-disk tables plus an in-memory pending block store:
//! - `CANONICAL_CHAIN`: Local view of the canonical blockchain (BlockNumber → (BlockHash, PostStateRoot, PostWithdrawalsRoot))
//! - `REMOTE_CHAIN`: Remote chain used to guide chain advancement (BlockNumber → BlockHash)
//! - `VALIDATION_RESULTS`: Outcomes with block identifiers and status (BlockHash → ValidationResult)
//! - `BLOCK_RECORDS`: Complete history including forks for efficient pruning (BlockNumber, BlockHash) → ()
//! - `CONTRACTS`: On-demand contract bytecode cache (CodeHash → Bytecode)
//! - `GENESIS_CONFIG`: Genesis configuration stored on first run (singleton key → Genesis JSON)
//! - `pending_blocks` (in-memory): BTreeMap of pending validation tasks keyed by (block_number, block_hash)
//!
//! ## Chain Synchronization
//!
//! The system maintains two chains for efficient synchronization:
//! - **CANONICAL_CHAIN**: The locally confirmed canonical chain (validated blocks only)
//! - **REMOTE_CHAIN**: A lookahead chain with unvalidated blocks that stays ahead of CANONICAL_CHAIN
//!
//! **Workflow:**
//! 1. New blocks are received and added to REMOTE_CHAIN via `grow_remote_chain()` (unvalidated)
//! 2. Validation tasks are created for blocks in REMOTE_CHAIN
//! 3. Once validated successfully, blocks move from REMOTE_CHAIN to CANONICAL_CHAIN via `grow_local_chain()`
//! 4. Failed validations keep blocks in REMOTE_CHAIN until rollback or retry
//!
//! This architecture allows the chain synchronizer to receive and track new blocks while
//! validation happens asynchronously in the background.
//!
//! ## Key Operations
//!
//! **For Chain Synchronizer:**
//! - `grow_remote_chain()` - Add newly received unvalidated blocks to remote chain
//! - `add_validation_task()` - Queue blocks from remote chain for validation with witness data
//! - `grow_local_chain()` - Move successfully validated blocks from remote chain to canonical chain
//! - `rollback_chain()` - Handle chain reorganizations by rolling back both chains
//! - `get_validation_result()` - Retrieve validation outcomes for chain progression decisions
//! - `get_local_tip()` - Get the current local chain head
//! - `prune_history()` - Remove old block data to control storage usage
//!
//! **For Validation Workers:**
//! - `get_next_task()` - Claim next validation task atomically from in-memory pending blocks
//! - `complete_validation()` - Store validation results
//! - `add_contract_codes()` - Cache contract bytecodes needed during validation in batch
//! - `get_contract_codes()` - Retrieve cached contract bytecodes by code hashes in batch

use std::{collections::BTreeMap, collections::HashMap, fmt, sync::Mutex};

use alloy_genesis::Genesis;
use alloy_primitives::{B256, BlockHash, BlockNumber};
use alloy_rpc_types_eth::{Block, Header};
use op_alloy_rpc_types::Transaction;
use rayon::prelude::*;
use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition};
use revm::state::Bytecode;
use salt::SaltWitness;
use serde_json;
use thiserror::Error;

use crate::{
    executor::{ValidationError, ValidationResult},
    withdrawals::MptWitness,
};

/// Stores our local view of the canonical chain.
///
/// **Schema:** Maps BlockNumber (u64) to (BlockHash, PostStateRoot, PostWithdrawalsRoot) as ([u8; 32], [u8; 32], [u8; 32])
/// - Key: Block height as BlockNumber (u64)
/// - Value: (Block hash as [u8; 32], Post-state root as [u8; 32], Post-withdrawals root as [u8; 32])
///
/// Updated by main orchestrator via grow_local_chain() and rollback_chain().
/// Only successfully validated blocks can be added to this chain.
#[allow(clippy::type_complexity)]
const CANONICAL_CHAIN: TableDefinition<u64, ([u8; 32], [u8; 32], [u8; 32])> =
    TableDefinition::new("canonical_chain");

/// Stores the remote chain with unvalidated blocks used to guide chain advancement.
///
/// **Schema:** Maps BlockNumber (u64) to BlockHash ([u8; 32])
/// - Key: Block height as BlockNumber (u64)
/// - Value: Hash of the remote block at that height as BlockHash ([u8; 32])
///
/// Contains newly received blocks that have not yet been validated. The chain synchronizer
/// maintains this table to stay a few blocks ahead of CANONICAL_CHAIN. Once blocks in
/// REMOTE_CHAIN are validated, they can be moved to CANONICAL_CHAIN via grow_local_chain().
/// Updated via grow_remote_chain() (add unvalidated blocks) and rollback_chain().
const REMOTE_CHAIN: TableDefinition<u64, [u8; 32]> = TableDefinition::new("remote_chain");


/// Outcomes of completed block validation attempts.
///
/// **Schema:** Maps BlockHash ([u8; 32]) to serialized ValidationResult (Vec<u8>)
/// - Key: Block hash as BlockHash ([u8; 32])
/// - Value: Serialized ValidationResult struct as Vec<u8>
///
/// Records success/failure, block identifiers, and error details. Written by
/// workers via complete_validation() and read by orchestrator to make chain
/// progression decisions.
const VALIDATION_RESULTS: TableDefinition<[u8; 32], Vec<u8>> =
    TableDefinition::new("validation_results");

/// Complete record of all known blocks, including forks.
///
/// **Schema:** Maps (BlockNumber, BlockHash) as (u64, [u8; 32]) to unit type (())
/// - Key: (Block number, Block hash) as (BlockNumber as u64, BlockHash as [u8; 32])
/// - Value: Unit type (()) - presence in table indicates known block
///
/// Tracks multiple blocks at the same height during forks. Used for
/// efficient pruning operations and fork handling. CANONICAL_CHAIN
/// entries are a subset of this table.
const BLOCK_RECORDS: TableDefinition<(u64, [u8; 32]), ()> = TableDefinition::new("block_records");

/// Cache of contract bytecode fetched on-demand during validation.
///
/// **Schema:** Maps code hash as B256 ([u8; 32]) to serialized Bytecode (Vec<u8>)
/// - Key: Contract code hash as B256 ([u8; 32])
/// - Value: Serialized contract Bytecode as Vec<u8>
///
/// Improves performance by avoiding repeated fetches of the same contracts.
/// Populated by workers via add_contract_codes() when new bytecode is needed
/// and retrieved via get_contract_codes().
const CONTRACTS: TableDefinition<[u8; 32], Vec<u8>> = TableDefinition::new("contracts");

/// Genesis configuration for the chain.
///
/// **Schema:** Maps a singleton key (&str) to serialized Genesis (Vec<u8>)
/// - Key: String "genesis" as &str
/// - Value: Serialized Genesis JSON as Vec<u8>
///
/// Stores the genesis configuration on first run. Subsequent runs load from this table
/// instead of requiring the genesis file again. Provides better UX and portability.
const GENESIS_CONFIG: TableDefinition<&str, Vec<u8>> = TableDefinition::new("genesis_config");

/// Initial trusted block that validation started from.
///
/// **Schema:** Maps a singleton key (&str) to (BlockNumber, BlockHash) as (u64, [u8; 32])
/// - Key: String "anchor" as &str
/// - Value: (Block number as u64, Block hash as [u8; 32])
const ANCHOR_BLOCK: TableDefinition<&str, (u64, [u8; 32])> = TableDefinition::new("anchor_block");

#[derive(Debug, Error)]
pub enum ValidationDbError {
    #[error("Database error: {0}")]
    Database(String),

    #[error(transparent)]
    Serialization(#[from] SerializationError),

    #[error("missing {kind} for block {block_hash:?}")]
    MissingData {
        kind: MissingDataKind,
        block_hash: BlockHash,
    },

    #[error("Block validation failed: {0}")]
    FailedValidation(String),

    #[error(
        "validation result mismatch: remote=({expected_block_number}, {expected_block_hash:?}) result=({actual_block_number}, {actual_block_hash:?})"
    )]
    ValidationResultMismatch {
        expected_block_number: BlockNumber,
        expected_block_hash: BlockHash,
        actual_block_number: BlockNumber,
        actual_block_hash: BlockHash,
    },

    #[error(
        "block {block_number} must extend parent block with hash {expected_parent_hash:?}, found {actual_parent_hash:?}"
    )]
    InvalidChainExtension {
        block_number: BlockNumber,
        expected_parent_hash: BlockHash,
        actual_parent_hash: BlockHash,
    },
}

// Macro to generate From implementations for all redb error types
macro_rules! impl_database_error_from {
    ($($error_type:ty),*) => {
        $(
            impl From<$error_type> for ValidationDbError {
                fn from(err: $error_type) -> Self {
                    Self::Database(err.to_string())
                }
            }
        )*
    };
}

impl_database_error_from!(
    redb::Error,
    redb::DatabaseError,
    redb::TransactionError,
    redb::TableError,
    redb::StorageError,
    redb::CommitError
);

#[derive(Clone, Copy, Debug)]
pub enum MissingDataKind {
    ValidationResult,
}

impl fmt::Display for MissingDataKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self {
            MissingDataKind::ValidationResult => "validation result",
        };
        f.write_str(label)
    }
}

#[derive(Debug, Error)]
pub enum SerializationError {
    #[error(transparent)]
    BincodeEncode(#[from] bincode::error::EncodeError),
    #[error(transparent)]
    BincodeDecode(#[from] bincode::error::DecodeError),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

/// ValidatorDB - The central workspace for coordination between components
///
/// Provides the database interface according to the design document for:
/// - Main orchestrator to store validation tasks and retrieve results
/// - Validation workers to pull tasks and store results
pub struct ValidatorDB {
    /// The embedded redb database
    database: Database,
    /// In-memory store for pending validation tasks, ordered by block number.
    /// Key: (block_number, block_hash). Data is moved out when a worker claims a task.
    pending_blocks: Mutex<BTreeMap<(u64, [u8; 32]), (Block<Transaction>, SaltWitness, MptWitness)>>,
}

type Result<T, E = ValidationDbError> = std::result::Result<T, E>;
pub type ValidationDbResult<T> = Result<T>;

impl ValidatorDB {
    /// Create a new redb instance or open an existing one.
    ///
    /// Opens the database file at the given path. If the file already contains
    /// a valid redb database, it will be opened preserving all existing data.
    /// If the file doesn't exist or is empty, a new database will be created
    /// and initialized with all required tables.
    pub fn new(db_path: impl AsRef<std::path::Path>) -> ValidationDbResult<Self> {
        let database = Database::create(db_path)?;

        // Initialize all tables in a single write transaction
        let write_txn = database.begin_write()?;
        {
            // The table initialization process is safe for existing databases - it
            // ensures all required tables exist but does not overwrite existing data.
            let _canonical_chain = write_txn.open_table(CANONICAL_CHAIN)?;
            let _remote_chain = write_txn.open_table(REMOTE_CHAIN)?;
            let _validation_results = write_txn.open_table(VALIDATION_RESULTS)?;
            let _block_records = write_txn.open_table(BLOCK_RECORDS)?;
            let _contracts = write_txn.open_table(CONTRACTS)?;
            let _anchor_block = write_txn.open_table(ANCHOR_BLOCK)?;
        }
        write_txn.commit()?;

        Ok(Self {
            database,
            pending_blocks: Mutex::new(BTreeMap::new()),
        })
    }

    /// Queues blocks for validation by workers.
    ///
    /// This method stores blocks and their witness data, making them available
    /// for validation workers to process.
    ///
    /// # Arguments
    /// * `tasks` - A Vec of tuples, each containing:
    ///   - `Block<Transaction>` - The complete block data including header and transactions
    ///   - `SaltWitness` - The SALT-based execution witness required for stateless validation
    ///   - `MptWitness` - The MPT-based witness required for withdrawal validation
    pub fn add_validation_tasks(
        &self,
        tasks: Vec<(Block<Transaction>, SaltWitness, MptWitness)>,
    ) -> ValidationDbResult<()> {
        if tasks.is_empty() {
            return Ok(());
        }

        // Collect keys for BLOCK_RECORDS before moving data into pending_blocks
        let keys: Vec<(u64, [u8; 32])> = tasks
            .iter()
            .map(|(block, _, _)| (block.header.number, block.header.hash.0))
            .collect();

        // Insert into in-memory pending_blocks
        {
            let mut pending = self.pending_blocks.lock().unwrap();
            for (block, salt_witness, mpt_witness) in tasks {
                let key = (block.header.number, block.header.hash.0);
                pending.insert(key, (block, salt_witness, mpt_witness));
            }
        }

        // Write only BLOCK_RECORDS to redb
        let write_txn = self.database.begin_write()?;
        {
            let mut block_records = write_txn.open_table(BLOCK_RECORDS)?;
            for (number, hash) in keys {
                block_records.insert((number, hash), ())?;
            }
        }
        write_txn.commit()?;
        Ok(())
    }

    /// Stores multiple contract bytecodes in the cache
    ///
    /// Workers call this to populate the cache when they fetch new bytecodes,
    /// so future validations can retrieve it via get_contract_codes() instead
    /// of fetching externally. The code hash is computed automatically from
    /// the bytecode to ensure data integrity.
    pub fn add_contract_codes(&self, bytecodes: &[(B256, Bytecode)]) -> ValidationDbResult<()> {
        if bytecodes.is_empty() {
            return Ok(());
        }
        let bytecodes = bytecodes
            .par_iter()
            .map(|(code_hash, bytecode)| {
                Ok::<_, ValidationDbError>((code_hash, encode_to_vec(bytecode)?))
            })
            .collect::<Result<Vec<_>, _>>()?;

        let write_txn = self.database.begin_write()?;
        {
            let mut contracts = write_txn.open_table(CONTRACTS)?;
            for (code_hash, serialized_bytecode) in bytecodes {
                contracts.insert(code_hash.0, serialized_bytecode)?;
            }
        }
        write_txn.commit()?;
        Ok(())
    }

    /// Stores the genesis configuration in the database
    ///
    /// Serializes the Genesis object to JSON and stores it in the GENESIS_CONFIG table.
    /// This is typically called on first run when --genesis-file is provided.
    ///
    /// # Arguments
    /// * `genesis` - The Genesis configuration to store
    ///
    /// # Returns
    /// * `Ok(())` - Genesis successfully stored
    /// * `Err(ValidationDbError)` - Database or serialization error
    pub fn store_genesis(&self, genesis: &Genesis) -> ValidationDbResult<()> {
        let serialized_genesis = serde_json::to_vec(genesis).map_err(SerializationError::Json)?;

        let write_txn = self.database.begin_write()?;
        {
            let mut genesis_table = write_txn.open_table(GENESIS_CONFIG)?;
            genesis_table.insert("genesis", serialized_genesis)?;
        }
        write_txn.commit()?;
        Ok(())
    }

    /// Loads the genesis configuration from the database
    ///
    /// Retrieves and deserializes the Genesis object from the GENESIS_CONFIG table.
    /// Returns None if no genesis has been stored yet.
    ///
    /// # Returns
    /// * `Ok(Some(Genesis))` - Genesis successfully loaded
    /// * `Ok(None)` - No genesis stored in database
    /// * `Err(ValidationDbError)` - Database or deserialization error
    pub fn load_genesis(&self) -> ValidationDbResult<Option<Genesis>> {
        let read_txn = self.database.begin_read()?;
        let genesis_table = read_txn.open_table(GENESIS_CONFIG)?;

        genesis_table
            .get("genesis")?
            .map(|s| serde_json::from_slice(&s.value()).map_err(SerializationError::Json))
            .transpose()
            .map_err(Into::into)
    }

    /// Retrieves the initial trusted block.
    ///
    /// # Returns
    /// * `Ok(Some((block_number, block_hash)))` - Anchor block found
    /// * `Ok(None)` - No anchor block has been set
    /// * `Err(ValidationDbError)` - Database error
    pub fn get_anchor_block(&self) -> ValidationDbResult<Option<(BlockNumber, BlockHash)>> {
        let read_txn = self.database.begin_read()?;
        let anchor_block_table = read_txn.open_table(ANCHOR_BLOCK)?;

        Ok(anchor_block_table.get("anchor")?.map(|v| {
            let (block_number, block_hash) = v.value();
            (block_number, BlockHash::from(block_hash))
        }))
    }

    /// Extends the canonical chain with the next validated block
    ///
    /// Automatically gets the first block from the remote chain, verifies it has been
    /// successfully validated, and moves it to the canonical chain. Performs all necessary
    /// validations including parent hash matching and state root continuity.
    ///
    /// Returns `Ok(true)` if a block was advanced, `Ok(false)` if no work to do.
    pub fn grow_local_chain(&self) -> ValidationDbResult<bool> {
        // Read phase: gather all information and perform validations before acquiring write lock
        let validated_block = {
            let read_txn = self.database.begin_read()?;
            let remote_chain = read_txn.open_table(REMOTE_CHAIN)?;
            let validation_results = read_txn.open_table(VALIDATION_RESULTS)?;
            let canonical_chain = read_txn.open_table(CANONICAL_CHAIN)?;

            // Get first block from remote chain
            let Some(first_entry) = remote_chain.first()? else {
                return Ok(false);
            };
            let block_number = first_entry.0.value();
            let block_hash_bytes = first_entry.1.value();

            // Check if validation result exists
            let Some(serialized) = validation_results.get(block_hash_bytes)? else {
                return Ok(false);
            };
            let result: ValidationResult = decode_from_slice(&serialized.value());

            // Verify validation result matches the remote block
            if result.block_number != block_number || result.block_hash.0 != block_hash_bytes {
                return Err(ValidationDbError::ValidationResultMismatch {
                    expected_block_number: block_number,
                    expected_block_hash: BlockHash::from(block_hash_bytes),
                    actual_block_number: result.block_number,
                    actual_block_hash: result.block_hash,
                });
            }

            // Ensure validation succeeded
            if !result.success {
                return Err(ValidationDbError::FailedValidation(
                    result.error_message.unwrap_or_else(|| {
                        "Validation failed but no error message was provided".to_string()
                    }),
                ));
            }

            // Verify parent chain extension for non-genesis blocks
            if block_number > 0 {
                let parent_value = canonical_chain
                    .get(block_number - 1)?
                    .expect("parent block must exist in canonical chain")
                    .value();
                let parent_post_state = B256::from(parent_value.1);
                let parent_post_withdrawals = B256::from(parent_value.2);

                if result.pre_state_root != parent_post_state {
                    return Err(ValidationDbError::FailedValidation(
                        ValidationError::PreStateRootMismatch {
                            expected: parent_post_state,
                            actual: result.pre_state_root,
                        }
                        .to_string(),
                    ));
                }

                if result.pre_withdrawals_root != parent_post_withdrawals {
                    return Err(ValidationDbError::FailedValidation(
                        ValidationError::PreWithdrawalsRootMismatch {
                            expected: parent_post_withdrawals,
                            actual: result.pre_withdrawals_root,
                        }
                        .to_string(),
                    ));
                }
            }

            // All validations passed - return the data needed for the write phase
            (
                block_number,
                block_hash_bytes,
                result.post_state_root.0,
                result.post_withdrawals_root.0,
            )
        };

        // Write phase: only acquire write lock after confirming growth is valid
        let (block_number, block_hash_bytes, post_state_root, post_withdrawals_root) =
            validated_block;

        let write_txn = self.database.begin_write()?;
        {
            let mut canonical_chain = write_txn.open_table(CANONICAL_CHAIN)?;
            let mut remote_chain = write_txn.open_table(REMOTE_CHAIN)?;

            // Move block from remote to canonical chain
            canonical_chain.insert(
                block_number,
                (block_hash_bytes, post_state_root, post_withdrawals_root),
            )?;
            remote_chain.remove(block_number)?;
        }
        write_txn.commit()?;
        Ok(true)
    }

    /// Extends the remote chain with a sequence of unvalidated blocks.
    ///
    /// Adds newly received blocks to the remote chain for future validation.
    /// Verifies that each block's parent_hash matches the current remote chain
    /// tip to ensure proper chain extension.
    ///
    /// # Arguments
    /// * `headers` - A consecutive sequence of blocks to append.
    pub fn grow_remote_chain<'a, I>(&self, headers: I) -> ValidationDbResult<()>
    where
        I: IntoIterator<Item = &'a Header>,
    {
        let write_txn = self.database.begin_write()?;
        {
            let canonical_chain = write_txn.open_table(CANONICAL_CHAIN)?;
            let mut remote_chain = write_txn.open_table(REMOTE_CHAIN)?;

            // Compute parent block (from remote chain if not empty, otherwise canonical chain)
            let (mut parent_number, mut parent_hash) =
                if let Some(last_remote) = remote_chain.last()? {
                    (last_remote.0.value(), last_remote.1.value())
                } else if let Some(last_canonical) = canonical_chain.last()? {
                    let (canonical_number, canonical_value) = last_canonical;
                    let (canonical_hash, _, _) = canonical_value.value();
                    (canonical_number.value(), canonical_hash)
                } else {
                    (0, [0u8; 32])
                };

            // Validate chain structure and insert each header sequentially
            for header in headers {
                // Ensure block number increments by exactly 1 and parent hash links correctly
                if header.number != parent_number + 1 || header.parent_hash != parent_hash {
                    return Err(ValidationDbError::InvalidChainExtension {
                        block_number: header.number,
                        expected_parent_hash: BlockHash::from(header.parent_hash),
                        actual_parent_hash: BlockHash::from(parent_hash),
                    });
                }

                // Add header to remote chain and update parent for next iteration
                let block_hash = BlockHash::from(header.hash).0;
                remote_chain.insert(header.number, block_hash)?;
                (parent_number, parent_hash) = (header.number, block_hash);
            }
        }
        write_txn.commit()?;
        Ok(())
    }

    /// Rolls back the local chain view in response to chain reorg
    ///
    /// Removes blocks from both the remote chain and canonical chain when a reorg
    /// occurs, reverting to the specified block number.
    pub fn rollback_chain(&self, to_block: BlockNumber) -> ValidationDbResult<()> {
        let write_txn = self.database.begin_write()?;
        {
            let mut canonical_chain = write_txn.open_table(CANONICAL_CHAIN)?;
            let mut remote_chain = write_txn.open_table(REMOTE_CHAIN)?;

            // Rollback canonical chain to specified block
            let canonical_blocks_to_remove = canonical_chain
                .range((to_block + 1)..)?
                .map(|result| result.map(|(key, _)| key.value()))
                .collect::<Result<Vec<_>, _>>()?;

            for block_number in canonical_blocks_to_remove {
                canonical_chain.remove(block_number)?;
            }

            // Rollback remote chain to specified block
            let remote_blocks_to_remove = remote_chain
                .range((to_block + 1)..)?
                .map(|result| result.map(|(block_number, _)| block_number.value()))
                .collect::<Result<Vec<_>, _>>()?;

            for block_number in remote_blocks_to_remove {
                remote_chain.remove(block_number)?;
            }
        }
        write_txn.commit()?;
        Ok(())
    }

    /// Records the completion of a validation task
    ///
    /// Called by workers when they finish validating a block. Stores the validation
    /// result.
    pub fn complete_validation(&self, result: ValidationResult) -> ValidationDbResult<()> {
        let block_hash = result.block_hash.0;
        let serialized_result = encode_to_vec(&result)?;
        let write_txn = self.database.begin_write()?;
        {
            // Store validation result
            let mut validation_results = write_txn.open_table(VALIDATION_RESULTS)?;
            validation_results.insert(block_hash, serialized_result)?;
        }
        write_txn.commit()?;
        Ok(())
    }

    /// Claims the next validation task atomically
    ///
    /// Workers call this to get the next block that needs validation. The method
    /// atomically moves the lowest block number task from the pending queue to the
    /// in-progress state, preventing other workers from claiming the same task.
    ///
    /// # Behavior:
    /// - Returns tasks in ascending block number order (lowest first)
    /// - Skips tasks with block numbers ≤ current canonical chain tip (stale tasks)
    /// - Atomically removes the claimed task from the in-memory pending_blocks map
    /// - Returns the owned data directly — no deserialization needed
    /// - Returns None if no suitable tasks are available
    ///
    /// # Workflow:
    /// After claiming a task, workers should validate the block and call
    /// `complete_validation()` to record the result.
    ///
    /// # Returns:
    /// - `Ok(Some((block, witness, mpt_witness)))` - Next task with all required validation data
    /// - `Ok(None)` - No tasks available, worker should wait or exit
    /// - `Err(...)` - Database error
    pub fn get_next_task(
        &self,
    ) -> ValidationDbResult<Option<(Block<Transaction>, SaltWitness, MptWitness)>> {
        // Get canonical chain tip from redb
        let range_start = {
            let read_txn = self.database.begin_read()?;
            let canonical_chain = read_txn.open_table(CANONICAL_CHAIN)?;

            match canonical_chain.last()? {
                Some((canonical_key, _)) => {
                    let tip_block = canonical_key.value();
                    (tip_block + 1, [0u8; 32])
                }
                None => (0u64, [0u8; 32]),
            }
        };

        // Lock pending_blocks, find first entry above tip, and remove it
        let mut pending = self.pending_blocks.lock().unwrap();
        let key = pending
            .range(range_start..)
            .next()
            .map(|(k, _)| *k);

        match key {
            Some(k) => Ok(pending.remove(&k)),
            None => Ok(None),
        }
    }

    /// Retrieves the validation result for a block
    ///
    /// Returns the validation outcome if available, or None if the block
    /// hasn't been validated yet.
    pub fn get_validation_result(
        &self,
        block_hash: BlockHash,
    ) -> ValidationDbResult<Option<ValidationResult>> {
        let read_txn = self.database.begin_read()?;
        let validation_results = read_txn.open_table(VALIDATION_RESULTS)?;

        match validation_results.get(block_hash.0)? {
            Some(serialized_result) => Ok(Some(decode_from_slice(&serialized_result.value()))),
            None => Ok(None),
        }
    }

    /// Gets the latest block in the local chain
    ///
    /// Returns the highest block number and hash currently considered local canonical,
    /// or None if the chain is empty.
    pub fn get_local_tip(&self) -> ValidationDbResult<Option<(BlockNumber, BlockHash)>> {
        let read_txn = self.database.begin_read()?;
        let canonical_chain = read_txn.open_table(CANONICAL_CHAIN)?;

        match canonical_chain.last()? {
            Some((canonical_key, canonical_value)) => {
                let block_number = canonical_key.value();
                let (block_hash, _, _) = canonical_value.value();
                Ok(Some((block_number, block_hash.into())))
            }
            None => Ok(None),
        }
    }

    /// Gets the latest block in the remote chain
    ///
    /// Returns the highest block number and hash currently in the remote chain,
    /// or None if the remote chain is empty.
    pub fn get_remote_tip(&self) -> ValidationDbResult<Option<(BlockNumber, BlockHash)>> {
        let read_txn = self.database.begin_read()?;
        let remote_chain = read_txn.open_table(REMOTE_CHAIN)?;

        match remote_chain.last()? {
            Some((block_number, block_hash)) => {
                Ok(Some((block_number.value(), block_hash.value().into())))
            }
            None => Ok(None),
        }
    }

    /// Resets the chain anchor point and clears all chain state
    ///
    /// This method resets the validator to start from a specific trusted block.
    /// It clears both the canonical chain and remote chain, then sets the new
    /// anchor block as the sole entry in the canonical chain. This ensures
    /// a clean slate. Useful for initialization from a trusted block.
    pub fn reset_anchor_block(
        &self,
        block_number: BlockNumber,
        block_hash: BlockHash,
        post_state_root: B256,
        post_withdrawals_root: B256,
    ) -> ValidationDbResult<()> {
        let write_txn = self.database.begin_write()?;
        {
            let mut anchor_block_table = write_txn.open_table(ANCHOR_BLOCK)?;
            let mut canonical_chain = write_txn.open_table(CANONICAL_CHAIN)?;
            let mut remote_chain = write_txn.open_table(REMOTE_CHAIN)?;

            anchor_block_table.insert("anchor", (block_number, block_hash.0))?;
            canonical_chain.retain(|_, _| false)?;
            canonical_chain.insert(
                block_number,
                (block_hash.0, post_state_root.0, post_withdrawals_root.0),
            )?;
            remote_chain.retain(|_, _| false)?;
        }
        write_txn.commit()?;
        Ok(())
    }

    /// Retrieves multiple cached contract bytecodes
    ///
    /// Returns a tuple of (found_contracts, missing_hashes) where:
    /// - `found_contracts`: HashMap mapping code hash to bytecode for all found contracts
    /// - `missing_hashes`: Vec of code hashes that were not found in the cache
    pub fn get_contract_codes(
        &self,
        code_hashes: impl IntoIterator<Item = B256>,
    ) -> ValidationDbResult<(HashMap<B256, Bytecode>, Vec<B256>)> {
        let read_txn = self.database.begin_read()?;
        let contracts = read_txn.open_table(CONTRACTS)?;

        code_hashes.into_iter().try_fold(
            (HashMap::new(), Vec::new()),
            |(mut found, mut missing), code_hash| {
                match contracts.get(code_hash.0)? {
                    Some(bytes) => {
                        found.insert(code_hash, decode_from_slice(&bytes.value()));
                    }
                    None => missing.push(code_hash),
                }
                Ok::<_, ValidationDbError>((found, missing))
            },
        )
    }

    /// Cleans up old block data to save storage space
    ///
    /// Removes canonical chain entries, validation records, block data, and witnesses
    /// for blocks older than the specified block number.
    ///
    /// Returns the number of blocks that were actually pruned.
    pub fn prune_history(&self, before_block: BlockNumber) -> ValidationDbResult<u64> {
        let read_txn = self.database.begin_read()?;
        let block_records = read_txn.open_table(BLOCK_RECORDS)?;

        // Collect keys to remove (blocks older than before_block)
        let keys_to_remove = block_records
            .range(..(before_block, [0u8; 32]))?
            .map(|result| result.map(|(key, _)| key.value()))
            .collect::<Result<Vec<_>, _>>()?;
        let pruned_count = keys_to_remove.len() as u64;

        let write_txn = self.database.begin_write()?;
        {
            let mut canonical_chain = write_txn.open_table(CANONICAL_CHAIN)?;
            let mut block_records = write_txn.open_table(BLOCK_RECORDS)?;
            let mut validation_results = write_txn.open_table(VALIDATION_RESULTS)?;

            for (block_number, block_hash) in keys_to_remove {
                // Remove from all relevant tables
                canonical_chain.remove(block_number)?;
                block_records.remove((block_number, block_hash))?;
                validation_results.remove(block_hash)?;
            }
        }
        write_txn.commit()?;
        Ok(pruned_count)
    }

    /// Retrieves the block hash for a specific block number from the local view
    ///
    /// Searches the local view which consists of two sequential, non-overlapping chains:
    /// - CANONICAL_CHAIN: Lower block numbers (validated blocks)
    /// - REMOTE_CHAIN: Higher block numbers (unvalidated blocks extending canonical)
    ///
    /// # Parameters
    /// * `block_number` - The block number to look up in the local view
    ///
    /// # Returns
    /// * `Ok(Some(block_hash))` - Block found at the specified number
    /// * `Ok(None)` - No block exists at this number in the local view
    /// * `Err(...)` - Database error during lookup
    pub fn get_block_hash(
        &self,
        block_number: BlockNumber,
    ) -> ValidationDbResult<Option<BlockHash>> {
        let read_txn = self.database.begin_read()?;
        let canonical_chain = read_txn.open_table(CANONICAL_CHAIN)?;
        let remote_chain = read_txn.open_table(REMOTE_CHAIN)?;

        // Check canonical chain first, then remote chain (sequential, no overlap)
        if let Some(value) = canonical_chain.get(block_number)? {
            return Ok(Some(value.value().0.into()));
        }

        Ok(remote_chain.get(block_number)?.map(|v| v.value().into()))
    }

    /// Retrieves the earliest block in the canonical chain
    ///
    /// Returns the lowest block number and its hash currently stored in the canonical
    /// chain. This is useful for reorg detection and determining the local chain's
    /// starting point. Only includes blocks that have been successfully validated.
    ///
    /// # Returns
    /// * `Ok(Some((block_number, block_hash)))` - Earliest block found with its number and hash
    /// * `Ok(None)` - Canonical chain is empty (no validated blocks)
    /// * `Err(...)` - Database error during lookup
    pub fn get_earliest_local_block(&self) -> ValidationDbResult<Option<(BlockNumber, BlockHash)>> {
        let read_txn = self.database.begin_read()?;
        let canonical_chain = read_txn.open_table(CANONICAL_CHAIN)?;

        Ok(canonical_chain.first()?.map(|(key, value)| {
            let block_number = key.value();
            let (block_hash, _, _) = value.value();
            (block_number, block_hash.into())
        }))
    }
}

/// Helper method to serialize data using bincode with legacy config
fn encode_to_vec<T: serde::Serialize>(data: &T) -> Result<Vec<u8>> {
    let encoded = bincode::serde::encode_to_vec(data, bincode::config::legacy())
        .map_err(SerializationError::from)?;
    Ok(encoded)
}

/// Helper method to deserialize data using bincode with legacy config
fn decode_from_slice<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> T {
    let (decoded, _) = bincode::serde::decode_from_slice(bytes, bincode::config::legacy())
        .expect("serialization of previously stored data must succeed");
    decoded
}

