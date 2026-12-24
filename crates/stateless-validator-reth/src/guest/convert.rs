//! Conversions from the canonical stateless input to the reth structures.

use alloc::{
    collections::BTreeMap,
    string::{String, ToString},
    sync::Arc,
    vec::Vec,
};
use alloy_consensus::Block;
use alloy_eips::eip7840::BlobParams;
use alloy_primitives::{Address, B256, Bloom, Bytes, U256, address};
use alloy_rpc_types_engine::{
    CancunPayloadFields, ExecutionData, ExecutionPayloadSidecar, PayloadError,
};
use reth_chainspec::{ChainSpec, EthereumHardforks};
use reth_evm_ethereum::EthEvmConfig;
use reth_payload_validator::{amsterdam, cancun, prague, shanghai};
use reth_primitives_traits::{Block as _, SealedBlock, SignedTransaction};
use stateless::Genesis;
use stateless_validator_common::{
    Sha256Hasher, SszEncode, SszList,
    guest::input::{
        ExecutionWitness, ProtocolFork,
        new_payload_request::{
            ExecutionPayloadV2, ExecutionPayloadV3, ExecutionPayloadV4,
            ExecutionRequestsElectraFulu, ExecutionRequestsGloas, Hash32, NewPayloadRequest,
            VersionedHashes, Withdrawals,
        },
    },
};

use crate::guest::{crypto, error::Error};

/// EIP-7685 request type prefixes.
const DEPOSIT_REQUEST_TYPE: u8 = 0x00;
const WITHDRAWAL_REQUEST_TYPE: u8 = 0x01;
const CONSOLIDATION_REQUEST_TYPE: u8 = 0x02;
const BUILDER_DEPOSIT_REQUEST_TYPE: u8 = 0x03;
const BUILDER_EXIT_REQUEST_TYPE: u8 = 0x04;

/// Reconstructed reth validation input consumed by `stateless_validation_with_trie`.
pub(crate) struct ValidationInput {
    pub(crate) chain_spec: Arc<ChainSpec>,
    pub(crate) evm_config: EthEvmConfig,
    pub(crate) block: Block<reth_ethereum_primitives::TransactionSigned>,
    pub(crate) witness: stateless::ExecutionWitness,
}

/// Converts the decoded canonical stateless input into the reth validation
/// input consumed by `stateless_validation_with_trie`.
pub(crate) fn into_validation_input(
    fork: ProtocolFork,
    new_payload_request: NewPayloadRequest,
    witness: ExecutionWitness,
    chain_id: u64,
) -> Result<ValidationInput, Error> {
    let chain_spec = Arc::new(to_reth_chain_spec(fork, chain_id));
    let evm_config = EthEvmConfig::new(chain_spec.clone());
    let execution_data = new_payload_request_to_execution_data(new_payload_request);
    let block = ensure_well_formed_payload(chain_spec.clone(), execution_data)?.into_block();
    let witness = to_reth_witness(witness);
    Ok(ValidationInput { chain_spec, evm_config, block, witness })
}

/// Builds the chain spec with all forks up to the given one active at genesis.
///
/// The genesis is converted without its chain ID, because [`ChainSpec::from`] loads the known chain
/// with that ID. For mainnet, that parses and hashes the full genesis in every guest run.
fn to_reth_chain_spec(fork: ProtocolFork, chain_id: u64) -> ChainSpec {
    let mut config = to_reth_chain_config(fork, chain_id);
    config.chain_id = 0;
    let mut chain_spec = ChainSpec::from(Genesis { config, ..Default::default() });
    chain_spec.chain = chain_id.into();
    chain_spec.genesis.config.chain_id = chain_id;
    chain_spec
}

/// Converts a chain configuration into an [`alloy_genesis::ChainConfig`].
fn to_reth_chain_config(fork: ProtocolFork, chain_id: u64) -> alloy_genesis::ChainConfig {
    let time_at = |target| (fork >= target).then_some(0);

    alloy_genesis::ChainConfig {
        chain_id,
        homestead_block: Some(0),
        dao_fork_block: Some(0),
        dao_fork_support: true,
        eip150_block: Some(0),
        eip155_block: Some(0),
        eip158_block: Some(0),
        byzantium_block: Some(0),
        constantinople_block: Some(0),
        petersburg_block: Some(0),
        istanbul_block: Some(0),
        muir_glacier_block: Some(0),
        berlin_block: Some(0),
        london_block: Some(0),
        arrow_glacier_block: Some(0),
        gray_glacier_block: Some(0),
        merge_netsplit_block: Some(0),
        shanghai_time: time_at(ProtocolFork::Shanghai),
        cancun_time: time_at(ProtocolFork::Cancun),
        prague_time: time_at(ProtocolFork::Prague),
        osaka_time: time_at(ProtocolFork::Osaka),
        bpo1_time: time_at(ProtocolFork::BPO1),
        bpo2_time: time_at(ProtocolFork::BPO2),
        bpo3_time: None,
        bpo4_time: None,
        bpo5_time: None,
        amsterdam_time: time_at(ProtocolFork::Amsterdam),
        terminal_total_difficulty: Some(U256::ZERO),
        terminal_total_difficulty_passed: true,
        blob_schedule: active_fork_blob_schedule(fork),
        deposit_contract_address: Some(deposit_contract_address(chain_id)),
        ..Default::default()
    }
}

/// The EIP-6110 deposit contract of the chain. Deposit requests are parsed
/// from this contract's logs, so a block carrying deposits on a chain whose
/// contract is not the mainnet one would otherwise fail validation with a
/// requests hash mismatch. Chains not listed here use the mainnet address,
/// which Hoodi shares.
fn deposit_contract_address(chain_id: u64) -> Address {
    match chain_id {
        // Sepolia.
        11155111 => address!("0x7f02c3e3c98b133055b8b348b2ac625669ed295d"),
        // Holesky.
        17000 => address!("0x4242424242424242424242424242424242424242"),
        _ => alloy_eips::eip6110::MAINNET_DEPOSIT_CONTRACT_ADDRESS,
    }
}

/// Builds a reth blob schedule for the active fork.
fn active_fork_blob_schedule(fork: ProtocolFork) -> BTreeMap<String, BlobParams> {
    let (key, params) = match fork {
        ProtocolFork::Cancun => ("cancun", BlobParams::cancun()),
        ProtocolFork::Prague => ("prague", BlobParams::prague()),
        ProtocolFork::Osaka => ("osaka", BlobParams::osaka()),
        ProtocolFork::BPO1 => ("bpo1", BlobParams::bpo1()),
        ProtocolFork::BPO2 => ("bpo2", BlobParams::bpo2()),
        ProtocolFork::Amsterdam => ("amsterdam", BlobParams::bpo2()),
        _ => return BTreeMap::new(),
    };
    BTreeMap::from([(key.to_string(), params)])
}

/// Builds the alloy V1 payload from any canonical payload version, which all
/// share the V1 field subset.
macro_rules! to_alloy_payload_v1 {
    ($payload:expr) => {
        alloy_rpc_types_engine::ExecutionPayloadV1 {
            parent_hash: B256::from($payload.parent_hash),
            fee_recipient: Address::from($payload.fee_recipient),
            state_root: B256::from($payload.state_root),
            receipts_root: B256::from($payload.receipts_root),
            logs_bloom: Bloom::from_slice(&$payload.logs_bloom[..]),
            prev_randao: B256::from($payload.prev_randao),
            block_number: $payload.block_number,
            gas_limit: $payload.gas_limit,
            gas_used: $payload.gas_used,
            timestamp: $payload.timestamp,
            extra_data: Bytes::from($payload.extra_data.into_inner()),
            base_fee_per_gas: U256::from_le_bytes($payload.base_fee_per_gas),
            block_hash: B256::from($payload.block_hash),
            transactions: $payload
                .transactions
                .into_iter()
                .map(|tx| Bytes::from(tx.into_inner()))
                .collect(),
        }
    };
}

/// Converts the new payload request into engine-API execution data.
fn new_payload_request_to_execution_data(request: NewPayloadRequest) -> ExecutionData {
    let hasher = crypto::sha256_hasher();
    match request {
        NewPayloadRequest::Bellatrix(request) => ExecutionData::new(
            alloy_rpc_types_engine::ExecutionPayload::V1(to_alloy_payload_v1!(
                request.execution_payload
            )),
            ExecutionPayloadSidecar::none(),
        ),
        NewPayloadRequest::Capella(request) => ExecutionData::new(
            alloy_rpc_types_engine::ExecutionPayload::V2(to_alloy_payload_v2(
                request.execution_payload,
            )),
            ExecutionPayloadSidecar::none(),
        ),
        NewPayloadRequest::Deneb(request) => ExecutionData::new(
            alloy_rpc_types_engine::ExecutionPayload::V3(to_alloy_payload_v3(
                request.execution_payload,
            )),
            ExecutionPayloadSidecar::v3(cancun_fields(
                request.versioned_hashes,
                request.parent_beacon_block_root,
            )),
        ),
        NewPayloadRequest::ElectraFulu(request) => ExecutionData::new(
            alloy_rpc_types_engine::ExecutionPayload::V3(to_alloy_payload_v3(
                request.execution_payload,
            )),
            ExecutionPayloadSidecar::v4(
                cancun_fields(request.versioned_hashes, request.parent_beacon_block_root),
                alloy_rpc_types_engine::PraguePayloadFields::new(
                    compute_requests_hash_electra_fulu(&request.execution_requests, &hasher),
                ),
            ),
        ),
        NewPayloadRequest::Gloas(request) => ExecutionData::new(
            alloy_rpc_types_engine::ExecutionPayload::V4(to_alloy_payload_v4(
                request.execution_payload,
            )),
            ExecutionPayloadSidecar::v4(
                cancun_fields(request.versioned_hashes, request.parent_beacon_block_root),
                alloy_rpc_types_engine::PraguePayloadFields::new(compute_requests_hash_gloas(
                    &request.execution_requests,
                    &hasher,
                )),
            ),
        ),
    }
}

fn to_alloy_payload_v2(payload: ExecutionPayloadV2) -> alloy_rpc_types_engine::ExecutionPayloadV2 {
    let withdrawals = to_alloy_withdrawals(payload.withdrawals);
    alloy_rpc_types_engine::ExecutionPayloadV2 {
        payload_inner: to_alloy_payload_v1!(payload),
        withdrawals,
    }
}

fn to_alloy_payload_v3(payload: ExecutionPayloadV3) -> alloy_rpc_types_engine::ExecutionPayloadV3 {
    let blob_gas_used = payload.blob_gas_used;
    let excess_blob_gas = payload.excess_blob_gas;
    let withdrawals = to_alloy_withdrawals(payload.withdrawals);
    alloy_rpc_types_engine::ExecutionPayloadV3 {
        payload_inner: alloy_rpc_types_engine::ExecutionPayloadV2 {
            payload_inner: to_alloy_payload_v1!(payload),
            withdrawals,
        },
        blob_gas_used,
        excess_blob_gas,
    }
}

fn to_alloy_payload_v4(payload: ExecutionPayloadV4) -> alloy_rpc_types_engine::ExecutionPayloadV4 {
    let blob_gas_used = payload.blob_gas_used;
    let excess_blob_gas = payload.excess_blob_gas;
    let block_access_list = Bytes::from(payload.block_access_list.into_inner());
    let slot_number = payload.slot_number;
    let withdrawals = to_alloy_withdrawals(payload.withdrawals);
    alloy_rpc_types_engine::ExecutionPayloadV4 {
        payload_inner: alloy_rpc_types_engine::ExecutionPayloadV3 {
            payload_inner: alloy_rpc_types_engine::ExecutionPayloadV2 {
                payload_inner: to_alloy_payload_v1!(payload),
                withdrawals,
            },
            blob_gas_used,
            excess_blob_gas,
        },
        block_access_list,
        slot_number,
    }
}

/// Converts canonical withdrawals into the alloy list. The list bound matches
/// the canonical bound.
fn to_alloy_withdrawals(withdrawals: Withdrawals) -> Vec<alloy_eips::eip4895::Withdrawal> {
    withdrawals
        .into_iter()
        .map(|withdrawal| alloy_eips::eip4895::Withdrawal {
            index: withdrawal.index,
            validator_index: withdrawal.validator_index,
            address: Address::from(withdrawal.address),
            amount: withdrawal.amount,
        })
        .collect()
}

fn cancun_fields(
    versioned_hashes: VersionedHashes,
    parent_beacon_block_root: Hash32,
) -> CancunPayloadFields {
    CancunPayloadFields::new(
        B256::from(parent_beacon_block_root),
        versioned_hashes.into_iter().map(B256::from).collect(),
    )
}

/// Computes the EIP-7685 requests hash over the Electra/Fulu execution requests.
fn compute_requests_hash_electra_fulu(
    requests: &ExecutionRequestsElectraFulu,
    hasher: &impl Sha256Hasher,
) -> B256 {
    compute_requests_hash(
        [
            encode_execution_requests(DEPOSIT_REQUEST_TYPE, &requests.deposits),
            encode_execution_requests(WITHDRAWAL_REQUEST_TYPE, &requests.withdrawals),
            encode_execution_requests(CONSOLIDATION_REQUEST_TYPE, &requests.consolidations),
        ],
        hasher,
    )
}

/// Computes the EIP-7685 requests hash over the Gloas execution requests.
fn compute_requests_hash_gloas(
    requests: &ExecutionRequestsGloas,
    hasher: &impl Sha256Hasher,
) -> B256 {
    compute_requests_hash(
        [
            encode_execution_requests(DEPOSIT_REQUEST_TYPE, &requests.deposits),
            encode_execution_requests(WITHDRAWAL_REQUEST_TYPE, &requests.withdrawals),
            encode_execution_requests(CONSOLIDATION_REQUEST_TYPE, &requests.consolidations),
            encode_execution_requests(BUILDER_DEPOSIT_REQUEST_TYPE, &requests.builder_deposits),
            encode_execution_requests(BUILDER_EXIT_REQUEST_TYPE, &requests.builder_exits),
        ],
        hasher,
    )
}

fn compute_requests_hash(
    requests: impl IntoIterator<Item = Option<Vec<u8>>>,
    hasher: &impl Sha256Hasher,
) -> B256 {
    let hashes = requests
        .into_iter()
        .flatten()
        .flat_map(|request| hasher.hash(&request))
        .collect::<Vec<_>>();
    hasher.hash(&hashes).into()
}

/// Encodes one request list as its type byte followed by the concatenated SSZ-encoded requests,
/// mirroring `encode_execution_requests` in [`requests.py`]. A list holding no items has no wire
/// form and contributes nothing to the commitment.
///
/// [`requests.py`]: https://github.com/ethereum/execution-specs/blob/tests-zkevm@v21.0.7/src/ethereum/forks/amsterdam/execution_engine/requests.py
fn encode_execution_requests<T: SszEncode>(request_type: u8, requests: &[T]) -> Option<Vec<u8>> {
    if requests.is_empty() {
        return None;
    }

    let mut buf = Vec::with_capacity(1 + requests.len() * T::fixed_size());
    buf.push(request_type);
    requests.iter().for_each(|request| request.ssz_append(&mut buf));
    Some(buf)
}

/// Validates payload well-formedness, copied from [`validator.rs`] in the reth
/// ethereum payload builder. That crate pulls blst and other dependencies
/// unsuited to zkVM targets, so the function is vendored until it can be used
/// with minimal alloy-consensus features.
///
/// [`validator.rs`]: https://github.com/paradigmxyz/reth/blob/749867fecaafa39bdc1b176976df0cee2c8f8f37/crates/ethereum/payload/src/validator.rs#L66
fn ensure_well_formed_payload<ChainSpec, T>(
    chain_spec: ChainSpec,
    payload: ExecutionData,
) -> Result<SealedBlock<Block<T>>, Error>
where
    ChainSpec: EthereumHardforks,
    T: SignedTransaction,
{
    let ExecutionData { payload, sidecar } = payload;

    let expected_hash = payload.block_hash();

    let sealed_block = payload.try_into_block_with_sidecar(&sidecar)?.seal_slow();

    // The hash included in the payload must match the computed block hash.
    if expected_hash != sealed_block.hash() {
        Err(PayloadError::BlockHash { execution: sealed_block.hash(), consensus: expected_hash })?;
    }

    shanghai::ensure_well_formed_fields(
        sealed_block.body(),
        chain_spec.is_shanghai_active_at_timestamp(sealed_block.timestamp),
    )?;

    cancun::ensure_well_formed_fields(
        &sealed_block,
        sidecar.cancun(),
        chain_spec.is_cancun_active_at_timestamp(sealed_block.timestamp),
    )?;

    prague::ensure_well_formed_fields(
        sealed_block.body(),
        sidecar.prague(),
        chain_spec.is_prague_active_at_timestamp(sealed_block.timestamp),
    )?;

    amsterdam::ensure_well_formed_fields(
        &sealed_block,
        chain_spec.is_amsterdam_active_at_timestamp(sealed_block.timestamp),
    )?;

    Ok(sealed_block)
}

/// Converts the canonical execution witness into the reth container.
fn to_reth_witness(witness: ExecutionWitness) -> stateless::ExecutionWitness {
    stateless::ExecutionWitness {
        state: to_bytes_vec(witness.state),
        codes: to_bytes_vec(witness.codes),
        keys: Vec::new(),
        headers: to_bytes_vec(witness.headers),
    }
}

/// Converts a canonical SSZ byte list collection into alloy byte vectors.
fn to_bytes_vec<const M: usize>(items: impl IntoIterator<Item = SszList<u8, M>>) -> Vec<Bytes> {
    items.into_iter().map(|item| Bytes::from(item.into_inner())).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use reth_chainspec::MAINNET;
    use reth_primitives_traits::sync::LazyLock;

    #[test]
    fn activates_each_selected_fork_at_genesis() {
        for fork_index in ProtocolFork::Paris.as_u64()..=ProtocolFork::Amsterdam.as_u64() {
            let fork = ProtocolFork::from_u64(fork_index).unwrap();
            let config = to_reth_chain_config(fork, 42);

            assert_eq!(config.chain_id, 42);
            assert_eq!(config.merge_netsplit_block, Some(0));
            assert_eq!(config.shanghai_time, (fork >= ProtocolFork::Shanghai).then_some(0));
            assert_eq!(config.cancun_time, (fork >= ProtocolFork::Cancun).then_some(0));
            assert_eq!(config.prague_time, (fork >= ProtocolFork::Prague).then_some(0));
            assert_eq!(config.osaka_time, (fork >= ProtocolFork::Osaka).then_some(0));
            assert_eq!(config.bpo1_time, (fork >= ProtocolFork::BPO1).then_some(0));
            assert_eq!(config.bpo2_time, (fork >= ProtocolFork::BPO2).then_some(0));
            assert_eq!(config.amsterdam_time, (fork >= ProtocolFork::Amsterdam).then_some(0));

            let expected_blob_schedule = match fork {
                ProtocolFork::Paris | ProtocolFork::Shanghai => BTreeMap::new(),
                ProtocolFork::Cancun => {
                    BTreeMap::from([("cancun".to_string(), BlobParams::cancun())])
                }
                ProtocolFork::Prague => {
                    BTreeMap::from([("prague".to_string(), BlobParams::prague())])
                }
                ProtocolFork::Osaka => BTreeMap::from([("osaka".to_string(), BlobParams::osaka())]),
                ProtocolFork::BPO1 => BTreeMap::from([("bpo1".to_string(), BlobParams::bpo1())]),
                ProtocolFork::BPO2 => BTreeMap::from([("bpo2".to_string(), BlobParams::bpo2())]),
                ProtocolFork::Amsterdam => {
                    BTreeMap::from([("amsterdam".to_string(), BlobParams::bpo2())])
                }
            };
            assert_eq!(config.blob_schedule, expected_blob_schedule);
            assert_eq!(
                config.deposit_contract_address,
                Some(alloy_eips::eip6110::MAINNET_DEPOSIT_CONTRACT_ADDRESS)
            );
        }
    }

    #[test]
    fn uses_the_deposit_contract_of_the_chain() {
        let deposit_contract = |chain_id| {
            to_reth_chain_config(ProtocolFork::Prague, chain_id).deposit_contract_address.unwrap()
        };
        assert_eq!(deposit_contract(1), alloy_eips::eip6110::MAINNET_DEPOSIT_CONTRACT_ADDRESS);
        assert_eq!(
            deposit_contract(11155111),
            address!("0x7f02c3e3c98b133055b8b348b2ac625669ed295d")
        );
        assert_eq!(deposit_contract(17000), address!("0x4242424242424242424242424242424242424242"));
        // Hoodi reuses the mainnet address.
        assert_eq!(deposit_contract(560048), alloy_eips::eip6110::MAINNET_DEPOSIT_CONTRACT_ADDRESS);
    }

    #[test]
    fn chain_spec_equals_direct_conversion_without_loading_mainnet() {
        to_reth_chain_spec(ProtocolFork::Osaka, 1);
        // The direct conversion below loads it, so this check has to come first.
        assert!(LazyLock::get(&MAINNET).is_none());

        for fork_index in ProtocolFork::Paris.as_u64()..=ProtocolFork::Amsterdam.as_u64() {
            let fork = ProtocolFork::from_u64(fork_index).unwrap();
            for chain_id in [1, 1337, 17000, 560048, 11155111, 42] {
                let config = to_reth_chain_config(fork, chain_id);
                let direct = ChainSpec::from(Genesis { config, ..Default::default() });
                assert_eq!(to_reth_chain_spec(fork, chain_id), direct);
            }
        }
    }
}
