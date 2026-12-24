use crate::{StatelessTrie, StatelessTrieError, WitnessDbError};
use alloc::{format, vec::Vec};
use alloy_primitives::{Address, B256, Bytes, U256, keccak256, map::B256IndexMap};
use alloy_rlp::Decodable;
use alloy_rpc_types_debug::ExecutionWitness;
use alloy_trie::{EMPTY_ROOT_HASH, TrieAccount, nodes::TrieNode};
use itertools::Itertools;
use reth_trie_common::{DecodedMultiProofV2, HashedPostState, Nibbles};
use reth_trie_sparse::{
    LeafUpdate, RevealableSparseTrie, SparseStateTrie, TrieNodeEpoch,
    errors::{
        SparseStateTrieErrorKind, SparseStateTrieResult, SparseTrieError, SparseTrieErrorKind,
    },
};

const POST_STATE_EPOCH: TrieNodeEpoch = TrieNodeEpoch::new(1);

/// `StatelessSparseTrie` structure for usage during stateless validation
///
/// Witnesses from the execution-specs can leave out nodes that reth's sparse trie asks for, such as
/// the branch below an extension that is split or merged, so the state root calculation can fail
/// for valid blocks. Witnesses from reth contain these nodes.
#[derive(Debug)]
pub struct StatelessSparseTrie {
    inner: SparseStateTrie,
}

impl StatelessSparseTrie {
    /// Initialize the stateless trie using the `ExecutionWitness`
    ///
    /// Note: Currently this method does not check that the `ExecutionWitness`
    /// is complete for all of the preimage keys.
    pub fn new(
        witness: ExecutionWitness,
        pre_state_root: B256,
    ) -> Result<(Self, B256IndexMap<Bytes>), StatelessTrieError> {
        verify_execution_witness(witness, pre_state_root)
            .map(|(inner, bytecode)| (Self { inner }, bytecode))
    }

    /// Returns the `TrieAccount` that corresponds to the `Address`
    ///
    /// This method will error if the `ExecutionWitness` is not able to guarantee
    /// that the account is missing from the Trie _and_ the witness was complete.
    pub fn account(&self, address: Address) -> Result<Option<TrieAccount>, WitnessDbError> {
        let hashed_address = keccak256(address);

        if let Some(bytes) = self.inner.get_account_value(&hashed_address) {
            let account = TrieAccount::decode(&mut bytes.as_slice())?;
            return Ok(Some(account));
        }

        if !self.inner.is_account_revealed(hashed_address) {
            return Err(WitnessDbError::TrieWitness(format!(
                "incomplete account witness for {hashed_address:?}"
            )));
        }

        Ok(None)
    }

    /// Returns the storage slot value that corresponds to the given (address, slot) tuple.
    ///
    /// This method will error if the `ExecutionWitness` is not able to guarantee
    /// that the storage was missing from the Trie _and_ the witness was complete.
    pub fn storage(&self, address: Address, slot: U256) -> Result<U256, WitnessDbError> {
        let hashed_address = keccak256(address);
        let hashed_slot = keccak256(B256::from(slot));

        if let Some(raw) = self.inner.get_storage_slot_value(&hashed_address, &hashed_slot) {
            return Ok(U256::decode(&mut raw.as_slice())?);
        }

        // Storage slot value is not present in the trie, validate that the witness is complete.
        // If the account exists in the trie...
        if let Some(bytes) = self.inner.get_account_value(&hashed_address) {
            // ...check that its storage is either empty or the storage trie was sufficiently
            // revealed...
            let account = TrieAccount::decode(&mut bytes.as_slice())?;
            if account.storage_root != EMPTY_ROOT_HASH
                && !self.inner.check_valid_storage_witness(hashed_address, hashed_slot)
            {
                return Err(WitnessDbError::TrieWitness(format!(
                    "incomplete storage witness: prover must supply exclusion proof for slot {hashed_slot:?} in account {hashed_address:?}"
                )));
            }
        } else if !self.inner.is_account_revealed(hashed_address) {
            // ...else if account is missing, validate that the account trie was sufficiently
            // revealed.
            return Err(WitnessDbError::TrieWitness(format!(
                "incomplete account witness for {hashed_address:?}"
            )));
        }

        Ok(U256::ZERO)
    }

    /// Computes the new state root from the `HashedPostState`.
    pub fn calculate_state_root(
        &mut self,
        state: HashedPostState,
    ) -> Result<B256, StatelessTrieError> {
        calculate_state_root(&mut self.inner, state)
            .map_err(|_e| StatelessTrieError::StatelessStateRootCalculationFailed)
    }
}

impl StatelessTrie for StatelessSparseTrie {
    fn new(
        witness: ExecutionWitness,
        pre_state_root: B256,
    ) -> Result<(Self, B256IndexMap<Bytes>), StatelessTrieError> {
        Self::new(witness, pre_state_root)
    }

    fn account(&self, address: Address) -> Result<Option<TrieAccount>, WitnessDbError> {
        self.account(address)
    }

    fn storage(&self, address: Address, slot: U256) -> Result<U256, WitnessDbError> {
        self.storage(address, slot)
    }

    fn clear_storage(&mut self, hashed_address: B256) {
        self.inner.insert_storage_trie(hashed_address, RevealableSparseTrie::revealed_empty());
    }

    fn calculate_state_root(&mut self, state: HashedPostState) -> Result<B256, StatelessTrieError> {
        self.calculate_state_root(state)
    }
}

/// Verifies execution witness [`ExecutionWitness`] against an expected pre-state root.
///
/// This function takes the RLP-encoded values provided in [`ExecutionWitness`]
/// (which includes state trie nodes, storage trie nodes, and contract bytecode)
/// and uses it to populate a new [`SparseStateTrie`].
///
/// If the computed root hash matches the `pre_state_root`, it signifies that the
/// provided execution witness is consistent with that pre-state root. In this case, the function
/// returns the populated [`SparseStateTrie`] and a [`B256IndexMap`] containing the
/// contract bytecode (mapping code hash to [`Bytecode`]).
///
/// The bytecode has a separate mapping because the [`SparseStateTrie`] does not store the
/// contract bytecode, only the hash of it (code hash).
///
/// If the roots do not match, it returns an error indicating the witness is invalid
/// for the given `pre_state_root` (see [`StatelessTrieError::PreStateRootMismatch`]).
fn verify_execution_witness(
    witness: ExecutionWitness,
    pre_state_root: B256,
) -> Result<(SparseStateTrie, B256IndexMap<Bytes>), StatelessTrieError> {
    let mut trie = SparseStateTrie::new();
    let mut bytecode = B256IndexMap::default();

    // Build a hash-indexed map of witness nodes.
    let mut nodes_by_hash = B256IndexMap::default();
    for rlp_encoded in witness.state {
        let hash = keccak256(&rlp_encoded);
        nodes_by_hash.insert(hash, rlp_encoded);
    }
    for rlp_encoded in witness.codes {
        let hash = keccak256(&rlp_encoded);
        bytecode.insert(hash, rlp_encoded);
    }

    // Build a DecodedMultiProofV2 by walking the witness from the root.
    let multiproof = DecodedMultiProofV2::from_witness_with(pre_state_root, |hash| {
        nodes_by_hash.get(hash).map(|node| TrieNode::decode(&mut node.as_ref())).transpose()
    })
    .map_err(|_| StatelessTrieError::WitnessRevealFailed { pre_state_root })?;

    // Reveal the witness into the sparse trie.
    trie.reveal_decoded_multiproof_v2(multiproof)
        .map_err(|_e| StatelessTrieError::WitnessRevealFailed { pre_state_root })?;

    // Calculate the root
    let computed_root = trie
        .root(TrieNodeEpoch::UNMODIFIED)
        .map_err(|_e| StatelessTrieError::StatelessPreStateRootCalculationFailed)?;

    if computed_root == pre_state_root {
        Ok((trie, bytecode))
    } else {
        Err(StatelessTrieError::PreStateRootMismatch {
            got: computed_root,
            expected: pre_state_root,
        })
    }
}

// Copied and modified from ress: https://github.com/paradigmxyz/ress/blob/06bf2c4788e45b8fcbd640e38b6243e6f87c4d0e/crates/engine/src/tree/root.rs
/// Calculates the post-execution state root by applying state changes to a sparse trie.
///
/// This function takes a [`SparseStateTrie`] with the pre-state and a [`HashedPostState`]
/// containing account and storage changes resulting from block execution (state diff).
///
/// It modifies the input `trie` in place to reflect these changes and then calculates the
/// final post-execution state root.
fn calculate_state_root(
    trie: &mut SparseStateTrie,
    state: HashedPostState,
) -> SparseStateTrieResult<B256> {
    // 1. Apply storage‑slot updates and compute each contract's storage root
    //
    //
    // We walk over every (address, storage) pair in deterministic order
    // and update the corresponding per‑account storage trie in‑place.
    // When we're done we collect (address, updated_storage_trie) in a `Vec`
    // so that we can insert them back into the outer state trie afterwards ― this avoids
    // borrowing issues.
    let mut storage_results = Vec::with_capacity(state.storages.len());

    for (address, storage) in state.storages.into_iter().sorted_unstable_by_key(|(addr, _)| *addr) {
        // Take the existing storage trie (or create an empty, "revealed" one)
        let mut storage_trie =
            trie.take_storage_trie(&address).unwrap_or_else(RevealableSparseTrie::revealed_empty);

        let updates = storage.storage.into_iter().map(|(hashed_slot, value)| {
            let value = if value.is_zero() {
                Vec::new()
            } else {
                alloy_rlp::encode_fixed_size(&value).to_vec()
            };
            (hashed_slot, value)
        });
        update_leaves(&mut storage_trie, updates)
            .map_err(|err| SparseStateTrieErrorKind::SparseStorageTrie(address, err))?;

        // Finalise the storage‑trie root before pushing the result
        storage_trie.root(POST_STATE_EPOCH);
        storage_results.push((address, storage_trie));
    }

    // Insert every updated storage trie back into the outer state trie
    for (address, storage_trie) in storage_results {
        trie.insert_storage_trie(address, storage_trie);
    }

    // 2. Apply account‑level updates and (re)encode the account nodes
    let mut updates = Vec::with_capacity(state.accounts.len());
    for (hashed_address, account) in state.accounts {
        let value = if let Some(account) = account {
            let storage_root =
                if let Some(storage_trie) = trie.storage_tries_mut().get_mut(&hashed_address) {
                    storage_trie.root(POST_STATE_EPOCH).ok_or(SparseTrieErrorKind::Blind)?
                } else if let Some(value) = trie.get_account_value(&hashed_address) {
                    TrieAccount::decode(&mut &value[..])?.storage_root
                } else {
                    EMPTY_ROOT_HASH
                };
            alloy_rlp::encode(account.into_trie_account(storage_root))
        } else {
            Vec::new()
        };
        updates.push((hashed_address, value));
    }
    update_leaves(trie.trie_mut(), updates)?;

    // Return new state root
    trie.root(POST_STATE_EPOCH)
}

/// Sets the leaves of `trie` to the given values, where an empty value deletes the leaf.
///
/// All values are inserted before any leaf is deleted. A deletion that leaves a branch with a
/// single child needs the node of that child, and canonical witnesses
/// ([`ExecutionWitnessMode::Canonical`]) only contain it if the insertions don't add another child.
///
/// [`ExecutionWitnessMode::Canonical`]: reth_trie_common::ExecutionWitnessMode::Canonical
// Reth's batch leaf update API requires its `B256Map` alias.
#[allow(clippy::disallowed_types)]
fn update_leaves(
    trie: &mut RevealableSparseTrie,
    updates: impl IntoIterator<Item = (B256, Vec<u8>)>,
) -> Result<(), SparseTrieErrorKind> {
    use alloy_primitives::map::B256Map;

    let (deletions, insertions) = updates
        .into_iter()
        .map(|(key, value)| (key, LeafUpdate::Changed(value)))
        .partition::<B256Map<_>, _>(|(_, update)| *update == LeafUpdate::Changed(Vec::new()));
    for mut updates in [insertions, deletions] {
        trie.update_leaves(&mut updates, |_, _| {}).map_err(SparseTrieError::into_kind)?;
        // The updates that remain need a node that is not in the witness.
        if let Some(key) = updates.into_keys().next() {
            return Err(SparseTrieErrorKind::BlindedNode(Nibbles::unpack(key)));
        }
    }
    Ok(())
}
