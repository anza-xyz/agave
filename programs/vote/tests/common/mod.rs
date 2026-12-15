#![allow(dead_code)]

use {
    solana_account::{Account, AccountSharedData, state_traits::StateMutWincode as _},
    solana_clock::Clock,
    solana_instruction::Instruction,
    solana_instruction_error::InstructionError,
    solana_program_runtime::execution_budget::DEFAULT_INSTRUCTION_COMPUTE_UNIT_LIMIT,
    solana_pubkey::Pubkey,
    solana_rent::Rent,
    solana_sdk_ids::{native_loader, sysvar},
    solana_svm::conformance::{
        callback::ConformanceCallback,
        instr::{context::InstrContext, harness::execute_instr_with_callback},
        programs::keyed_account_for_builtin_pubkey,
    },
    solana_svm_feature_set::SVMFeatureSet,
    solana_sysvar_id::SysvarId,
    solana_transaction_context::{
        instruction::InstructionContext, instruction_accounts::InstructionAccount,
        transaction::TransactionContext,
    },
    solana_vote_interface::state::BLS_PUBLIC_KEY_COMPRESSED_SIZE,
    solana_vote_program::{
        vote_processor::DEFAULT_COMPUTE_UNITS,
        vote_state::{self, VoteStateV4},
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

/// Owns a `TransactionContext` whose only instruction account is a vote
/// account, so tests can borrow it to build a `VoteStateHandler`:
///
/// ```ignore
/// let fixture = VoteAccountFixture::new(vote_pubkey);
/// let instruction_context = fixture.instruction_context();
/// let mut vote_account = instruction_context.try_borrow_instruction_account(0).unwrap();
/// let handler = VoteStateHandler::new_v4(vote_state, &mut vote_account);
/// ```
pub struct VoteAccountFixture {
    transaction_context: TransactionContext<'static>,
}

impl VoteAccountFixture {
    /// A rent-exempt, zeroed vote account sized for `VoteStateV4`.
    pub fn new(vote_pubkey: Pubkey) -> Self {
        let rent = Rent::default();
        let size = VoteStateV4::size_of();
        let vote_account = AccountSharedData::new_with_data(
            rent.minimum_balance(size),
            vec![0; size],
            &solana_vote_program::id(),
        );
        let program_account = AccountSharedData::empty(0, &native_loader::id());
        let mut transaction_context = TransactionContext::new(
            vec![
                (solana_vote_program::id(), program_account),
                (vote_pubkey, vote_account),
            ],
            rent,
            0,
            0,
            1,
        );
        transaction_context
            .configure_top_level_instruction_for_tests(
                0,
                vec![InstructionAccount::new(1, false, true)],
                vec![],
            )
            .unwrap();
        Self {
            transaction_context,
        }
    }

    /// The vote account is at instruction account index 0.
    pub fn instruction_context(&self) -> InstructionContext<'_, '_> {
        self.transaction_context
            .get_next_instruction_context()
            .unwrap()
    }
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
