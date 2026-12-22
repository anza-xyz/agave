#![allow(dead_code)]

use {
    solana_account::{Account, state_traits::StateMutWincode as _},
    solana_clock::Clock,
    solana_instruction::Instruction,
    solana_instruction_error::InstructionError,
    solana_program_runtime::execution_budget::DEFAULT_INSTRUCTION_COMPUTE_UNIT_LIMIT,
    solana_pubkey::Pubkey,
    solana_rent::Rent,
    solana_sdk_ids::sysvar,
    solana_svm::conformance::{
        instr::{context::InstrContext, harness::execute_instr},
        programs::keyed_account_for_builtin_pubkey,
    },
    solana_svm_feature_set::SVMFeatureSet,
    solana_sysvar_id::SysvarId,
    solana_vote_interface::state::{
        BLS_PROOF_OF_POSSESSION_COMPRESSED_SIZE, BLS_PUBLIC_KEY_COMPRESSED_SIZE, VoteInitV2,
        vote_state_v5::{VOTE_STATE_V5_DISCRIMINANT, VOTE_STATE_V5_SIZE, VoteStateV5},
    },
    solana_vote_program::{
        VoteState,
        vote_processor::DEFAULT_COMPUTE_UNITS,
        vote_state::{self, VoteStateV4, VoteStateVersions},
    },
};

pub fn create_sysvar_account<T>(value: &T) -> Account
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
    Account::new_data_with_space(1, value, required_data_len, &sysvar::id()).unwrap()
}

pub fn vote_state_size_of() -> usize {
    VoteStateV4::size_of()
}

pub fn deserialize_vote_state_for_test(account_data: &[u8], vote_pubkey: &Pubkey) -> VoteStateV4 {
    VoteStateV4::deserialize(account_data, vote_pubkey).unwrap()
}

pub fn serialize_vote_state_v4(vote_state: VoteStateV4) -> Vec<u8> {
    let mut data = wincode::serialize(&VoteStateVersions::new_v4(vote_state)).unwrap();
    data.resize(VoteStateV4::size_of(), 0);
    data
}

#[derive(Clone, Copy, Debug)]
pub enum VoteStateVersion {
    V4,
    V5,
}

impl VoteStateVersion {
    pub fn size(self) -> usize {
        match self {
            Self::V4 => VoteStateV4::size_of(),
            Self::V5 => VOTE_STATE_V5_SIZE,
        }
    }
}

pub fn deserialize_vote_state(account_data: &[u8], vote_pubkey: &Pubkey) -> Box<dyn VoteState> {
    let discriminant = u32::from_le_bytes(*account_data.first_chunk::<4>().unwrap());
    if discriminant == VOTE_STATE_V5_DISCRIMINANT {
        Box::new(VoteStateV5::from_account_data_unaligned(account_data).unwrap())
    } else {
        Box::new(VoteStateV4::deserialize(account_data, vote_pubkey).unwrap())
    }
}

#[derive(Clone, Copy, Default)]
pub struct VoteProgramFeatures {
    pub block_revenue_sharing: bool,
    pub vote_account_initialize_v2: bool,
    pub vote_state_v5: bool,
}

impl VoteProgramFeatures {
    pub fn all_enabled() -> Self {
        Self {
            block_revenue_sharing: true,
            vote_account_initialize_v2: true,
            vote_state_v5: true,
        }
    }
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
        vote_state_v5,
    } = features;
    add_required_accounts(&mut transaction_accounts, &instruction.program_id);

    let cu_avail = DEFAULT_INSTRUCTION_COMPUTE_UNIT_LIMIT as u64;
    let context = InstrContext {
        feature_set: SVMFeatureSet {
            block_revenue_sharing,
            vote_account_initialize_v2,
            vote_state_v5,
            ..SVMFeatureSet::all_enabled()
        },
        accounts: transaction_accounts,
        instruction,
        cu_avail,
    };
    let effects = execute_instr(&context);

    assert_eq!(effects.result, expected_result.err());
    assert_eq!(cu_avail.saturating_sub(effects.cu_avail), expected_cus);

    effects.resulting_accounts
}

fn add_required_accounts(accounts: &mut Vec<(Pubkey, Account)>, program_id: &Pubkey) {
    let required = [
        Some((
            sysvar::clock::id(),
            create_sysvar_account(&Clock::default()),
        )),
        Some((sysvar::rent::id(), create_sysvar_account(&Rent::default()))),
        keyed_account_for_builtin_pubkey(program_id),
    ];
    for (address, account) in required.into_iter().flatten() {
        if !accounts.iter().any(|(key, _)| *key == address) {
            accounts.push((address, account));
        }
    }
}

pub fn create_default_rent_account() -> Account {
    create_sysvar_account(&Rent::free())
}

pub fn create_default_clock_account() -> Account {
    create_sysvar_account(&Clock::default())
}

pub fn create_test_account() -> (Pubkey, Account) {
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
    )
    .into();

    (vote_pubkey, account)
}

pub fn create_test_account_with_authorized() -> (Pubkey, Pubkey, Pubkey, Account) {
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
) -> Account {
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
    .into()
}

pub fn create_versioned_test_account(version: VoteStateVersion) -> (Pubkey, Account) {
    match version {
        VoteStateVersion::V4 => create_test_account(),
        VoteStateVersion::V5 => {
            let vote_pubkey = solana_pubkey::new_rand();
            let mut account = create_versioned_test_account_with_provided_authorized(
                version,
                &vote_pubkey,
                &vote_pubkey,
            );
            account.lamports = Rent::default().minimum_balance(VOTE_STATE_V5_SIZE);
            (vote_pubkey, account)
        }
    }
}

pub fn create_versioned_test_account_with_authorized(
    version: VoteStateVersion,
) -> (Pubkey, Pubkey, Pubkey, Account) {
    let vote_pubkey = solana_pubkey::new_rand();
    let authorized_voter = solana_pubkey::new_rand();
    let authorized_withdrawer = solana_pubkey::new_rand();
    let account = create_versioned_test_account_with_provided_authorized(
        version,
        &authorized_voter,
        &authorized_withdrawer,
    );

    (
        vote_pubkey,
        authorized_voter,
        authorized_withdrawer,
        account,
    )
}

pub fn create_versioned_test_account_with_provided_authorized(
    version: VoteStateVersion,
    authorized_voter: &Pubkey,
    authorized_withdrawer: &Pubkey,
) -> Account {
    match version {
        VoteStateVersion::V4 => {
            create_test_account_with_provided_authorized(authorized_voter, authorized_withdrawer)
        }
        VoteStateVersion::V5 => {
            let node_pubkey = solana_pubkey::new_rand();
            let vote_state = VoteStateV5::new(
                &VoteInitV2 {
                    node_pubkey,
                    authorized_voter: *authorized_voter,
                    authorized_voter_bls_pubkey: [0; BLS_PUBLIC_KEY_COMPRESSED_SIZE],
                    authorized_voter_bls_proof_of_possession: [0;
                        BLS_PROOF_OF_POSSESSION_COMPRESSED_SIZE],
                    authorized_withdrawer: *authorized_withdrawer,
                    inflation_rewards_commission_bps: 0,
                    block_revenue_commission_bps: 0,
                },
                *authorized_withdrawer,
                node_pubkey,
                &Clock::default(),
            );
            let mut data = vec![0; VOTE_STATE_V5_SIZE];
            vote_state.write_account_data(&mut data).unwrap();
            Account::new_with_data(100, data, &solana_vote_program::id())
        }
    }
}
