//! Provides the [`WitnessDatabase`] type, an implementation of [`evm2::evm::Database`]
//! specifically designed for stateless execution environments.

use alloc::{collections::btree_map::BTreeMap, format};
use alloy_primitives::{Address, B256, Bytes, map::B256IndexMap};
use evm2::{
    bytecode::Bytecode,
    evm::{AccountInfo, Database},
    interpreter::Word,
};
use tries::{StatelessTrie, WitnessDbError};

/// An EVM database implementation backed by witness data.
///
/// This struct implements the [`evm2::evm::Database`] trait, allowing the EVM to execute
/// transactions using:
///  - Account and storage slot data provided by a [`StatelessTrie`] implementation.
///  - Bytecode and ancestor block hashes provided by in-memory maps.
///
/// This is designed for stateless execution scenarios where direct access to a full node's
/// database is not available or desired.
#[derive(Debug)]
pub(crate) struct WitnessDatabase<'a, T>
where
    T: StatelessTrie,
{
    /// Map of block numbers to block hashes.
    /// This is used to service the `BLOCKHASH` opcode.
    block_hashes_by_block_number: BTreeMap<u64, B256>,
    /// Map of code hashes to bytecode.
    /// Used to fetch contract code needed during execution.
    bytecode: B256IndexMap<Bytes>,
    /// The sparse Merkle Patricia Trie containing account and storage state.
    /// This is used to provide account/storage values during EVM execution.
    trie: &'a T,
}

impl<'a, T> WitnessDatabase<'a, T>
where
    T: StatelessTrie,
{
    /// Creates a new [`WitnessDatabase`] instance.
    ///
    /// # Assumptions
    ///
    /// This function assumes:
    /// 1. The provided `trie` has been populated with state data consistent with a known state root
    ///    (e.g., using witness data and verifying against a parent block's state root).
    /// 2. The `bytecode` map contains all bytecode corresponding to code hashes present in the
    ///    account data within the `trie`.
    /// 3. The `ancestor_hashes` map contains the block hashes for the relevant ancestor blocks (up
    ///    to 256 including the current block number). It assumes these hashes correspond to a
    ///    contiguous chain of blocks. The caller is responsible for verifying the contiguity and
    ///    the block limit.
    pub(crate) const fn new(
        trie: &'a T,
        bytecode: B256IndexMap<Bytes>,
        ancestor_hashes: BTreeMap<u64, B256>,
    ) -> Self {
        Self { trie, block_hashes_by_block_number: ancestor_hashes, bytecode }
    }
}

impl<T> Database for WitnessDatabase<'_, T>
where
    T: StatelessTrie,
{
    /// The database error type.
    type Error = WitnessDbError;

    /// Get basic account information by hashing the address and looking up the account RLP
    /// in the underlying [`StatelessTrie`] implementation.
    ///
    /// Returns `Ok(None)` if the account is not found in the trie.
    fn get_account(&mut self, address: &Address) -> Result<Option<AccountInfo>, Self::Error> {
        self.trie.account(*address).map(|opt| {
            opt.map(|account| {
                AccountInfo::new(account.balance, account.nonce, account.code_hash, None)
            })
        })
    }

    /// Get storage value of an account at a specific slot.
    ///
    /// Returns `U256::ZERO` if the slot is not found in the trie.
    fn get_storage(&mut self, address: &Address, slot: &Word) -> Result<Word, Self::Error> {
        self.trie.storage(*address, *slot)
    }

    /// Get account code by its hash from the provided bytecode map.
    ///
    /// Returns an error if the bytecode for the given hash is not found in the map.
    fn get_code_by_hash(&mut self, code_hash: &B256) -> Result<Bytecode, Self::Error> {
        let raw = self.bytecode.get(code_hash).cloned().ok_or_else(|| {
            WitnessDbError::TrieWitness(format!("bytecode for {code_hash} not found"))
        })?;
        Ok(Bytecode::from_stored(raw))
    }

    /// Get block hash by block number from the provided ancestor hashes map.
    ///
    /// Returns an error if the hash for the given block number is not found in the map.
    fn get_block_hash(&mut self, block_number: &Word) -> Result<B256, Self::Error> {
        let block_number = block_number.saturating_to::<u64>();
        self.block_hashes_by_block_number
            .get(&block_number)
            .copied()
            .ok_or(WitnessDbError::StateNotFound(block_number))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use alloy_consensus::constants::EMPTY_ROOT_HASH;
    use alloy_primitives::{bytes, keccak256};
    use alloy_rpc_types_debug::ExecutionWitness;
    use tries::zeth::SparseState;

    /// Code from before EIP-3541 can start with the EIP-7702 magic `0xef01`.
    #[test]
    fn code_with_eip7702_magic_is_legacy_unless_it_is_a_delegation() {
        let delegation = bytes!("ef01000000000000000000000000000000000000000001");
        let unsupported_version = bytes!("ef01010000000000000000000000000000000000000001");
        let too_short = bytes!("ef0100");

        let codes = vec![delegation.clone(), unsupported_version.clone(), too_short.clone()];
        let witness = ExecutionWitness { codes, ..Default::default() };
        let (trie, bytecode) = SparseState::new(witness, EMPTY_ROOT_HASH).unwrap();
        let mut db = WitnessDatabase::new(&trie, bytecode, BTreeMap::new());

        let code = db.get_code_by_hash(&keccak256(&delegation)).unwrap();
        assert_eq!(code.eip7702_address(), Some(Address::with_last_byte(1)));

        for raw in [unsupported_version, too_short] {
            let code = db.get_code_by_hash(&keccak256(&raw)).unwrap();
            assert!(code.is_legacy());
            assert_eq!(code.original_bytes(), raw);
        }
    }
}
