#![allow(dead_code)]

use {
    solana_account::{Account, AccountSharedData, state_traits::StateMutWincode as _},
    solana_clock::Clock,
    solana_epoch_schedule::EpochSchedule,
    solana_instruction::{AccountMeta, Instruction},
    solana_instruction_error::InstructionError,
    solana_program_runtime::{
        execution_budget::DEFAULT_INSTRUCTION_COMPUTE_UNIT_LIMIT,
        invoke_context::mock_process_instruction_with_feature_set,
        program_cache::entry::ProgramCacheEntry,
        solana_sbpf::{program::BuiltinFunctionDefinition, vm::ContextObject},
    },
    solana_pubkey::Pubkey,
    solana_rent::Rent,
    solana_sdk_ids::sysvar,
    solana_slot_hashes::SlotHashes,
    solana_svm::conformance::{
        callback::ConformanceCallback,
        instr::{context::InstrContext, harness::execute_instr_with_callback},
        programs::keyed_account_for_builtin_pubkey,
    },
    solana_svm_feature_set::SVMFeatureSet,
    solana_sysvar_id::SysvarId,
    solana_vote_interface::state::BLS_PUBLIC_KEY_COMPRESSED_SIZE,
    solana_vote_program::{
        id,
        vote_processor::{DEFAULT_COMPUTE_UNITS, Entrypoint},
        vote_state::{self, VoteStateV4, handler::VoteStateHandler},
    },
    std::{cell::RefCell, collections::HashSet, str::FromStr, sync::Arc},
};

pub fn create_sysvar_account<T>(value: &T) -> AccountSharedData
where
    T: wincode::SchemaWrite<solana_account::WincodeConfig, Src = T>
        + for<'de> wincode::SchemaRead<'de, solana_account::WincodeConfig, Dst = T>
        + SysvarId,
{
    let serialized_len =
        wincode::config::serialized_size(value, solana_account::WINCODE_CONFIG).unwrap() as usize;
    let canonical_data_len = match T::id() {
        sysvar::clock::ID => solana_clock::SIZE,
        sysvar::epoch_schedule::ID => solana_epoch_schedule::SIZE,
        sysvar::rent::ID => solana_rent::SIZE,
        sysvar::slot_hashes::ID => solana_slot_hashes::SIZE,
        id => panic!("unsupported sysvar: {id}"),
    };
    let required_data_len = canonical_data_len.max(serialized_len);
    AccountSharedData::new_data_with_space(1, value, required_data_len, &sysvar::id()).unwrap()
}

pub fn vote_state_size_of() -> usize {
    VoteStateV4::size_of()
}

pub fn deserialize_vote_state_for_test(
    account_data: &[u8],
    vote_pubkey: &Pubkey,
) -> VoteStateHandler {
    VoteStateHandler::new_v4(VoteStateV4::deserialize(account_data, vote_pubkey).unwrap())
}

#[derive(Clone, Copy, Default)]
pub struct VoteProgramFeatures {
    pub block_revenue_sharing: bool,
    pub vote_account_initialize_v2: bool,
}

impl VoteProgramFeatures {
    pub fn all_enabled() -> Self {
        Self {
            block_revenue_sharing: true,
            vote_account_initialize_v2: true,
        }
    }
}

pub fn process_instruction(
    features: VoteProgramFeatures,
    instruction_data: &[u8],
    transaction_accounts: Vec<(Pubkey, AccountSharedData)>,
    instruction_accounts: Vec<AccountMeta>,
    expected_result: Result<(), InstructionError>,
) -> Vec<AccountSharedData> {
    process_instruction_with_cu_check(
        features,
        instruction_data,
        transaction_accounts,
        instruction_accounts,
        expected_result,
        DEFAULT_COMPUTE_UNITS,
    )
}

#[allow(clippy::arithmetic_side_effects)]
pub fn process_instruction_with_cu_check(
    features: VoteProgramFeatures,
    instruction_data: &[u8],
    transaction_accounts: Vec<(Pubkey, AccountSharedData)>,
    instruction_accounts: Vec<AccountMeta>,
    expected_result: Result<(), InstructionError>,
    expected_cus: u64,
) -> Vec<AccountSharedData> {
    let VoteProgramFeatures {
        block_revenue_sharing,
        vote_account_initialize_v2,
    } = features;
    let cu_consumed = RefCell::new(0u64);
    let accounts = mock_process_instruction_with_feature_set(
        &id(),
        instruction_data,
        transaction_accounts,
        instruction_accounts,
        expected_result,
        Entrypoint::register,
        |invoke_context| {
            // Register system program for CPI support.
            invoke_context.program_cache_for_tx_batch.replenish(
                solana_sdk_ids::system_program::id(),
                Arc::new(ProgramCacheEntry::new_builtin(
                    solana_system_program::system_processor::Entrypoint::register,
                )),
            );
            *cu_consumed.borrow_mut() = invoke_context.get_remaining();
        },
        |invoke_context| {
            *cu_consumed.borrow_mut() -= invoke_context.get_remaining();
        },
        &SVMFeatureSet {
            block_revenue_sharing,
            vote_account_initialize_v2,
            ..SVMFeatureSet::all_enabled()
        },
    );
    assert_eq!(
        *cu_consumed.borrow(),
        expected_cus,
        "Expected {} CU consumed, got {}",
        expected_cus,
        *cu_consumed.borrow()
    );
    accounts
}

/// Run an instruction through the conformance harness, which emits a fixture
/// when `EMIT_CONFORMANCE_FIXTURES` is set.
pub fn process_instruction_with_conformance_harness(
    features: VoteProgramFeatures,
    instruction: Instruction,
    transaction_accounts: Vec<(Pubkey, Account)>,
    expected_result: Result<(), InstructionError>,
) -> Vec<(Pubkey, Account)> {
    process_instruction_with_conformance_harness_and_cu_check(
        features,
        instruction,
        transaction_accounts,
        expected_result,
        DEFAULT_COMPUTE_UNITS,
    )
}

pub fn process_instruction_with_conformance_harness_and_cu_check(
    features: VoteProgramFeatures,
    instruction: Instruction,
    mut transaction_accounts: Vec<(Pubkey, Account)>,
    expected_result: Result<(), InstructionError>,
    expected_cus: u64,
) -> Vec<(Pubkey, Account)> {
    let VoteProgramFeatures {
        block_revenue_sharing,
        vote_account_initialize_v2,
    } = features;
    add_required_accounts(&mut transaction_accounts, &instruction.program_id);

    let cu_avail = DEFAULT_INSTRUCTION_COMPUTE_UNIT_LIMIT as u64;
    let context = InstrContext {
        feature_set: SVMFeatureSet {
            block_revenue_sharing,
            vote_account_initialize_v2,
            ..SVMFeatureSet::all_enabled()
        },
        accounts: transaction_accounts,
        instruction,
        cu_avail,
    };
    let effects = execute_instr_with_callback(&context, &ConformanceCallback::default());

    assert_eq!(effects.result, expected_result.err());
    assert_eq!(cu_avail.saturating_sub(effects.cu_avail), expected_cus);

    effects.resulting_accounts
}

fn add_required_accounts(accounts: &mut Vec<(Pubkey, Account)>, program_id: &Pubkey) {
    let required = [
        Some((
            sysvar::clock::id(),
            create_sysvar_account(&Clock::default()).into(),
        )),
        Some((
            sysvar::rent::id(),
            create_sysvar_account(&Rent::default()).into(),
        )),
        keyed_account_for_builtin_pubkey(program_id),
    ];
    for (address, account) in required.into_iter().flatten() {
        if !accounts.iter().any(|(key, _)| *key == address) {
            accounts.push((address, account));
        }
    }
}

pub fn process_instruction_as_one_arg(
    features: VoteProgramFeatures,
    instruction: &Instruction,
    expected_result: Result<(), InstructionError>,
) -> Vec<AccountSharedData> {
    process_instruction_as_one_arg_with_cu_check(
        features,
        instruction,
        expected_result,
        DEFAULT_COMPUTE_UNITS,
    )
}

pub fn process_instruction_as_one_arg_with_cu_check(
    features: VoteProgramFeatures,
    instruction: &Instruction,
    expected_result: Result<(), InstructionError>,
    expected_cus: u64,
) -> Vec<AccountSharedData> {
    let mut pubkeys: HashSet<Pubkey> = instruction
        .accounts
        .iter()
        .map(|meta| meta.pubkey)
        .collect();
    pubkeys.insert(sysvar::clock::id());
    pubkeys.insert(sysvar::epoch_schedule::id());
    pubkeys.insert(sysvar::rent::id());
    pubkeys.insert(sysvar::slot_hashes::id());
    let transaction_accounts: Vec<_> = pubkeys
        .iter()
        .map(|pubkey| {
            (
                *pubkey,
                if sysvar::clock::check_id(pubkey) {
                    create_sysvar_account(&Clock::default())
                } else if sysvar::epoch_schedule::check_id(pubkey) {
                    create_sysvar_account(&EpochSchedule::without_warmup())
                } else if sysvar::slot_hashes::check_id(pubkey) {
                    create_sysvar_account(&SlotHashes::default())
                } else if sysvar::rent::check_id(pubkey) {
                    create_sysvar_account(&Rent::free())
                } else if *pubkey == invalid_vote_state_pubkey() {
                    AccountSharedData::from(Account {
                        owner: invalid_vote_state_pubkey(),
                        ..Account::default()
                    })
                } else {
                    AccountSharedData::from(Account {
                        owner: id(),
                        ..Account::default()
                    })
                },
            )
        })
        .collect();
    process_instruction_with_cu_check(
        features,
        &instruction.data,
        transaction_accounts,
        instruction.accounts.clone(),
        expected_result,
        expected_cus,
    )
}

pub fn invalid_vote_state_pubkey() -> Pubkey {
    Pubkey::from_str("BadVote111111111111111111111111111111111111").unwrap()
}

pub fn create_default_rent_account() -> AccountSharedData {
    create_sysvar_account(&Rent::free())
}

pub fn create_default_clock_account() -> AccountSharedData {
    create_sysvar_account(&Clock::default())
}

pub fn create_test_account() -> (Pubkey, AccountSharedData) {
    let rent = Rent::default();
    let vote_pubkey = solana_pubkey::new_rand();
    let node_pubkey = solana_pubkey::new_rand();

    let balance = rent.minimum_balance(VoteStateV4::size_of());
    let account = vote_state::create_v4_account_with_authorized(
        &node_pubkey,
        &vote_pubkey,
        [0u8; BLS_PUBLIC_KEY_COMPRESSED_SIZE],
        &vote_pubkey,
        0,
        &vote_pubkey,
        0,
        &node_pubkey,
        balance,
    );

    (vote_pubkey, account)
}

pub fn create_test_account_with_authorized() -> (Pubkey, Pubkey, Pubkey, AccountSharedData) {
    let vote_pubkey = solana_pubkey::new_rand();
    let authorized_voter = solana_pubkey::new_rand();
    let authorized_withdrawer = solana_pubkey::new_rand();
    let account =
        create_test_account_with_provided_authorized(&authorized_voter, &authorized_withdrawer);

    (
        vote_pubkey,
        authorized_voter,
        authorized_withdrawer,
        account,
    )
}

pub fn create_test_account_with_provided_authorized(
    authorized_voter: &Pubkey,
    authorized_withdrawer: &Pubkey,
) -> AccountSharedData {
    let node_pubkey = solana_pubkey::new_rand();

    vote_state::create_v4_account_with_authorized(
        &node_pubkey,
        authorized_voter,
        [0u8; BLS_PUBLIC_KEY_COMPRESSED_SIZE],
        authorized_withdrawer,
        0,
        authorized_withdrawer,
        0,
        &node_pubkey,
        100,
    )
}
