//! Vote Account v5 (SIMD-0701) coverage for every vote program instruction that reads or writes
//! vote state.
//!
//! Each case runs the same instruction against an equivalent V4 and V5 account and checks that:
//! * both return the same result,
//! * a successful V5 instruction leaves the account a valid 951-byte V5 with a zeroed tail,
//! * the resulting authorities, collectors and commissions match on both versions.

use {
    common::{VoteProgramFeatures, process_instruction_with_conformance_harness},
    solana_account::{Account, ReadableAccount},
    solana_clock::Clock,
    solana_instruction::{AccountMeta, Instruction},
    solana_instruction_error::InstructionError,
    solana_pubkey::Pubkey,
    solana_rent::Rent,
    solana_sdk_ids::{system_program, sysvar},
    solana_vote_interface::{
        instruction::CommissionKind,
        state::{
            BLS_PUBLIC_KEY_COMPRESSED_SIZE, VoteAuthorizeCheckedWithSeedArgs,
            VoteAuthorizeWithSeedArgs,
        },
    },
    solana_vote_program::{
        id,
        vote_instruction::VoteInstruction,
        vote_state::{
            VoteAuthorize, VoteInitV2, VoteStateV4, create_v4_account_with_authorized,
            vote_state_v5::{VOTE_STATE_V5_SIZE, VoteStateV5},
        },
    },
    std::mem::size_of,
    test_case::test_case,
};

mod common;

/// Lamports above the rent-exempt minimum in every test account.
const SURPLUS: u64 = 1_000;
/// Seed and owner used to derive the authorized withdrawer, so the `*WithSeed` instructions can
/// sign for it.
const WITHDRAWER_SEED: &str = "withdrawer";
const WITHDRAWER_SEED_OWNER: Pubkey = Pubkey::new_from_array([7; 32]);

#[derive(Clone, Copy, Debug)]
enum Version {
    V4,
    V5,
}

struct Keys {
    vote: Pubkey,
    node: Pubkey,
    voter: Pubkey,
    withdrawer_base: Pubkey,
    withdrawer: Pubkey,
    bls_pubkey: [u8; BLS_PUBLIC_KEY_COMPRESSED_SIZE],
}

impl Keys {
    fn new() -> Self {
        let withdrawer_base = Pubkey::new_unique();
        Self {
            vote: Pubkey::new_unique(),
            node: Pubkey::new_unique(),
            voter: Pubkey::new_unique(),
            withdrawer: Pubkey::create_with_seed(
                &withdrawer_base,
                WITHDRAWER_SEED,
                &WITHDRAWER_SEED_OWNER,
            )
            .unwrap(),
            withdrawer_base,
            bls_pubkey: [3; BLS_PUBLIC_KEY_COMPRESSED_SIZE],
        }
    }
}

/// The fields every vote state version shares, read back from account data.
#[derive(Clone, Debug, PartialEq, Eq)]
struct CommonFields {
    node: Pubkey,
    voter: Pubkey,
    withdrawer: Pubkey,
    inflation_rewards_collector: Pubkey,
    block_revenue_collector: Pubkey,
    inflation_rewards_commission_bps: u16,
    block_revenue_commission_bps: u16,
    pending_delegator_rewards: u64,
}

impl CommonFields {
    /// Reads the common fields from `data`, which must hold a vote state of `version`.
    fn from_account_data(version: Version, data: &[u8], vote: &Pubkey) -> Self {
        match version {
            Version::V4 => {
                let v4 = VoteStateV4::deserialize(data, vote).unwrap();
                Self {
                    node: v4.node_pubkey,
                    voter: v4
                        .authorized_voters
                        .last()
                        .map(|(_, voter)| *voter)
                        .unwrap(),
                    withdrawer: v4.authorized_withdrawer,
                    inflation_rewards_collector: v4.inflation_rewards_collector,
                    block_revenue_collector: v4.block_revenue_collector,
                    inflation_rewards_commission_bps: v4.inflation_rewards_commission_bps,
                    block_revenue_commission_bps: v4.block_revenue_commission_bps,
                    pending_delegator_rewards: v4.pending_delegator_rewards,
                }
            }
            Version::V5 => {
                let v5 = VoteStateV5::from_account_data_unaligned(data).unwrap();
                Self {
                    node: v5.node_pubkey,
                    voter: v5.authorized_voter().pubkey,
                    withdrawer: v5.authorized_withdrawer,
                    inflation_rewards_collector: v5.inflation_rewards_collector,
                    block_revenue_collector: v5.block_revenue_collector,
                    inflation_rewards_commission_bps: v5
                        .inflation_rewards_commission_bps
                        .get_unclamped(),
                    block_revenue_commission_bps: v5.block_revenue_commission_bps.get_unclamped(),
                    pending_delegator_rewards: v5.pending_delegator_rewards,
                }
            }
        }
    }
}

fn data_size(version: Version) -> usize {
    match version {
        Version::V4 => VoteStateV4::size_of(),
        Version::V5 => VOTE_STATE_V5_SIZE,
    }
}

fn create_v5_data(keys: &Keys) -> Vec<u8> {
    let v5 = VoteStateV5::new(
        &VoteInitV2 {
            node_pubkey: keys.node,
            authorized_voter: keys.voter,
            authorized_voter_bls_pubkey: keys.bls_pubkey,
            authorized_withdrawer: keys.withdrawer,
            ..VoteInitV2::default()
        },
        keys.vote,
        keys.vote,
        &Clock::default(),
    );
    let mut data = vec![0; VOTE_STATE_V5_SIZE];
    v5.write_account_data(&mut data).unwrap();
    data
}

/// Creates a V4 or V5 account with the same authorities, collectors (the vote account itself),
/// commissions (0) and BLS key.
fn create_account(version: Version, keys: &Keys) -> Account {
    let lamports = Rent::default()
        .minimum_balance(data_size(version))
        .checked_add(SURPLUS)
        .unwrap();
    match version {
        Version::V4 => create_v4_account_with_authorized(
            &keys.node,
            &keys.voter,
            keys.bls_pubkey,
            &keys.withdrawer,
            0,
            &keys.vote,
            0,
            &keys.vote,
            lamports,
        )
        .into(),
        Version::V5 => Account::new_with_data(lamports, create_v5_data(keys), &id()),
    }
}

/// Instructions under test. Each is built for a given set of keys.
#[derive(Clone, Copy, Debug)]
enum Op {
    AuthorizeWithdrawer,
    AuthorizeWithdrawerSignedByVoter,
    AuthorizeVoterWithoutBls,
    AuthorizeCheckedWithdrawer,
    AuthorizeCheckedWithdrawerNewAuthorityNotSigner,
    AuthorizeWithSeedWithdrawer,
    AuthorizeWithSeedWithdrawerBaseNotSigner,
    AuthorizeCheckedWithSeedWithdrawer,
    UpdateValidatorIdentity,
    UpdateValidatorIdentityNodeNotSigner,
    UpdateCommission,
    UpdateCommissionBpsInflationRewards,
    UpdateCommissionBpsBlockRevenue,
    UpdateCommissionBpsSignedByVoter,
    UpdateCommissionCollectorInflationRewards,
    UpdateCommissionCollectorBlockRevenue,
    UpdateCommissionCollectorNotSystemOwned,
    WithdrawPartial,
    WithdrawBelowRentExemption,
    WithdrawSignedByVoter,
}

/// A new pubkey that every case derives the same way, so the V4 and V5 runs authorize the same
/// key.
const NEW_AUTHORITY: Pubkey = Pubkey::new_from_array([9; 32]);
const NEW_NODE: Pubkey = Pubkey::new_from_array([10; 32]);
const NEW_COLLECTOR: Pubkey = Pubkey::new_from_array([11; 32]);
const RECIPIENT: Pubkey = Pubkey::new_from_array([12; 32]);

fn signer(pubkey: Pubkey) -> AccountMeta {
    AccountMeta::new_readonly(pubkey, true)
}

fn clock_meta() -> AccountMeta {
    AccountMeta::new_readonly(sysvar::clock::id(), false)
}

/// Returns the instruction and the accounts it needs, other than the vote account.
fn build(op: Op, keys: &Keys) -> (Instruction, Vec<(Pubkey, Account)>) {
    let vote_meta = AccountMeta::new(keys.vote, false);
    let authorize = |vote_authorize, authority| {
        (
            VoteInstruction::Authorize(NEW_AUTHORITY, vote_authorize),
            vec![vote_meta.clone(), clock_meta(), signer(authority)],
        )
    };
    let authorize_checked = |new_authority_signs| {
        (
            VoteInstruction::AuthorizeChecked(VoteAuthorize::Withdrawer),
            vec![
                vote_meta.clone(),
                clock_meta(),
                signer(keys.withdrawer),
                AccountMeta::new_readonly(NEW_AUTHORITY, new_authority_signs),
            ],
        )
    };
    let authorize_with_seed = |base_signs| {
        (
            VoteInstruction::AuthorizeWithSeed(VoteAuthorizeWithSeedArgs {
                authorization_type: VoteAuthorize::Withdrawer,
                current_authority_derived_key_owner: WITHDRAWER_SEED_OWNER,
                current_authority_derived_key_seed: WITHDRAWER_SEED.to_string(),
                new_authority: NEW_AUTHORITY,
            }),
            vec![
                vote_meta.clone(),
                clock_meta(),
                AccountMeta::new_readonly(keys.withdrawer_base, base_signs),
            ],
        )
    };
    let update_validator_identity = |node_signs| {
        (
            VoteInstruction::UpdateValidatorIdentity,
            vec![
                vote_meta.clone(),
                AccountMeta::new_readonly(NEW_NODE, node_signs),
                signer(keys.withdrawer),
            ],
        )
    };
    let update_commission_bps = |commission_bps, kind, authority| {
        (
            VoteInstruction::UpdateCommissionBps {
                commission_bps,
                kind,
            },
            vec![vote_meta.clone(), signer(authority)],
        )
    };
    let update_commission_collector = |kind| {
        (
            VoteInstruction::UpdateCommissionCollector(kind),
            vec![
                vote_meta.clone(),
                AccountMeta::new(NEW_COLLECTOR, false),
                signer(keys.withdrawer),
            ],
        )
    };
    let withdraw = |lamports, authority| {
        (
            VoteInstruction::Withdraw(lamports),
            vec![
                vote_meta.clone(),
                AccountMeta::new(RECIPIENT, false),
                signer(authority),
            ],
        )
    };

    let (instruction, metas) = match op {
        Op::AuthorizeWithdrawer => authorize(VoteAuthorize::Withdrawer, keys.withdrawer),
        Op::AuthorizeWithdrawerSignedByVoter => authorize(VoteAuthorize::Withdrawer, keys.voter),
        Op::AuthorizeVoterWithoutBls => authorize(VoteAuthorize::Voter, keys.withdrawer),
        Op::AuthorizeCheckedWithdrawer => authorize_checked(true),
        Op::AuthorizeCheckedWithdrawerNewAuthorityNotSigner => authorize_checked(false),
        Op::AuthorizeWithSeedWithdrawer => authorize_with_seed(true),
        Op::AuthorizeWithSeedWithdrawerBaseNotSigner => authorize_with_seed(false),
        Op::AuthorizeCheckedWithSeedWithdrawer => (
            VoteInstruction::AuthorizeCheckedWithSeed(VoteAuthorizeCheckedWithSeedArgs {
                authorization_type: VoteAuthorize::Withdrawer,
                current_authority_derived_key_owner: WITHDRAWER_SEED_OWNER,
                current_authority_derived_key_seed: WITHDRAWER_SEED.to_string(),
            }),
            vec![
                vote_meta.clone(),
                clock_meta(),
                signer(keys.withdrawer_base),
                signer(NEW_AUTHORITY),
            ],
        ),
        Op::UpdateValidatorIdentity => update_validator_identity(true),
        Op::UpdateValidatorIdentityNodeNotSigner => update_validator_identity(false),
        Op::UpdateCommission => (
            VoteInstruction::UpdateCommission(42),
            vec![vote_meta.clone(), signer(keys.withdrawer)],
        ),
        // Stored unclamped, per SIMD-0123.
        Op::UpdateCommissionBpsInflationRewards => {
            update_commission_bps(u16::MAX, CommissionKind::InflationRewards, keys.withdrawer)
        }
        Op::UpdateCommissionBpsBlockRevenue => {
            update_commission_bps(1_234, CommissionKind::BlockRevenue, keys.withdrawer)
        }
        Op::UpdateCommissionBpsSignedByVoter => {
            update_commission_bps(1_234, CommissionKind::InflationRewards, keys.voter)
        }
        Op::UpdateCommissionCollectorInflationRewards
        | Op::UpdateCommissionCollectorNotSystemOwned => {
            update_commission_collector(CommissionKind::InflationRewards)
        }
        Op::UpdateCommissionCollectorBlockRevenue => {
            update_commission_collector(CommissionKind::BlockRevenue)
        }
        Op::WithdrawPartial => withdraw(SURPLUS, keys.withdrawer),
        Op::WithdrawBelowRentExemption => withdraw(SURPLUS + 1, keys.withdrawer),
        Op::WithdrawSignedByVoter => withdraw(SURPLUS, keys.voter),
    };

    let collector_owner = match op {
        Op::UpdateCommissionCollectorNotSystemOwned => id(),
        _ => system_program::id(),
    };
    let mut accounts = vec![
        (keys.voter, Account::default()),
        (keys.withdrawer, Account::default()),
        (keys.withdrawer_base, Account::default()),
        (NEW_AUTHORITY, Account::default()),
        (NEW_NODE, Account::default()),
        (
            NEW_COLLECTOR,
            Account::empty(Rent::default().minimum_balance(0), &collector_owner),
        ),
        (RECIPIENT, Account::default()),
    ];
    accounts.retain(|(pubkey, _)| metas.iter().any(|meta| meta.pubkey == *pubkey));
    (
        Instruction::new_with_bytes(id(), &wincode::serialize(&instruction).unwrap(), metas),
        accounts,
    )
}

/// The common fields expected after `op` succeeds.
fn expected_fields(op: Op, mut fields: CommonFields) -> CommonFields {
    match op {
        Op::AuthorizeWithdrawer
        | Op::AuthorizeCheckedWithdrawer
        | Op::AuthorizeWithSeedWithdrawer
        | Op::AuthorizeCheckedWithSeedWithdrawer => fields.withdrawer = NEW_AUTHORITY,
        Op::UpdateValidatorIdentity => fields.node = NEW_NODE,
        Op::UpdateCommission => fields.inflation_rewards_commission_bps = 4_200,
        Op::UpdateCommissionBpsInflationRewards => {
            fields.inflation_rewards_commission_bps = u16::MAX
        }
        Op::UpdateCommissionBpsBlockRevenue => fields.block_revenue_commission_bps = 1_234,
        Op::UpdateCommissionCollectorInflationRewards => {
            fields.inflation_rewards_collector = NEW_COLLECTOR
        }
        Op::UpdateCommissionCollectorBlockRevenue => fields.block_revenue_collector = NEW_COLLECTOR,
        Op::WithdrawPartial => {}
        _ => panic!("{op:?} is not expected to succeed"),
    }
    fields
}

fn run(
    op: Op,
    keys: &Keys,
    vote_account: Account,
    expected_result: Result<(), InstructionError>,
) -> Account {
    let (instruction, mut accounts) = build(op, keys);
    accounts.insert(0, (keys.vote, vote_account));
    let resulting_accounts = process_instruction_with_conformance_harness(
        VoteProgramFeatures::all_enabled(),
        instruction,
        accounts,
        expected_result,
    );
    resulting_accounts[0].1.clone()
}

fn assert_valid_v5_account(account: &Account) {
    assert_eq!(account.owner(), &id());
    assert_eq!(account.data().len(), VOTE_STATE_V5_SIZE);
    assert!(
        account.data()[size_of::<VoteStateV5>()..]
            .iter()
            .all(|byte| *byte == 0),
        "V5 tail must stay zeroed",
    );
    VoteStateV5::from_account_data_unaligned(account.data()).unwrap();
}

#[test_case(Op::AuthorizeWithdrawer, Ok(()))]
#[test_case(
    Op::AuthorizeWithdrawerSignedByVoter,
    Err(InstructionError::MissingRequiredSignature)
)]
// Both accounts already have a BLS key, so the non-BLS voter authorization is rejected.
#[test_case(
    Op::AuthorizeVoterWithoutBls,
    Err(InstructionError::InvalidInstructionData)
)]
#[test_case(Op::AuthorizeCheckedWithdrawer, Ok(()))]
#[test_case(
    Op::AuthorizeCheckedWithdrawerNewAuthorityNotSigner,
    Err(InstructionError::MissingRequiredSignature)
)]
#[test_case(Op::AuthorizeWithSeedWithdrawer, Ok(()))]
#[test_case(
    Op::AuthorizeWithSeedWithdrawerBaseNotSigner,
    Err(InstructionError::MissingRequiredSignature)
)]
#[test_case(Op::AuthorizeCheckedWithSeedWithdrawer, Ok(()))]
#[test_case(Op::UpdateValidatorIdentity, Ok(()))]
#[test_case(
    Op::UpdateValidatorIdentityNodeNotSigner,
    Err(InstructionError::MissingRequiredSignature)
)]
#[test_case(Op::UpdateCommission, Ok(()))]
#[test_case(Op::UpdateCommissionBpsInflationRewards, Ok(()))]
#[test_case(Op::UpdateCommissionBpsBlockRevenue, Ok(()))]
#[test_case(
    Op::UpdateCommissionBpsSignedByVoter,
    Err(InstructionError::MissingRequiredSignature)
)]
#[test_case(Op::UpdateCommissionCollectorInflationRewards, Ok(()))]
#[test_case(Op::UpdateCommissionCollectorBlockRevenue, Ok(()))]
#[test_case(
    Op::UpdateCommissionCollectorNotSystemOwned,
    Err(InstructionError::InvalidAccountOwner)
)]
#[test_case(Op::WithdrawPartial, Ok(()))]
#[test_case(
    Op::WithdrawBelowRentExemption,
    Err(InstructionError::InsufficientFunds)
)]
#[test_case(
    Op::WithdrawSignedByVoter,
    Err(InstructionError::MissingRequiredSignature)
)]
fn test_v5_matches_v4(op: Op, expected_result: Result<(), InstructionError>) {
    let keys = Keys::new();
    let v4_account = create_account(Version::V4, &keys);
    let v5_account = create_account(Version::V5, &keys);
    let initial_fields =
        CommonFields::from_account_data(Version::V4, v4_account.data(), &keys.vote);
    assert_eq!(
        CommonFields::from_account_data(Version::V5, v5_account.data(), &keys.vote),
        initial_fields,
        "test accounts must start equivalent",
    );

    let v4_result = run(op, &keys, v4_account.clone(), expected_result.clone());
    let v5_result = run(op, &keys, v5_account.clone(), expected_result.clone());

    // Same lamport change on both versions.
    assert_eq!(
        v4_account.lamports().checked_sub(v4_result.lamports()),
        v5_account.lamports().checked_sub(v5_result.lamports()),
    );

    if expected_result.is_ok() {
        assert_valid_v5_account(&v5_result);
        assert_eq!(v4_result.data().len(), VoteStateV4::size_of());
        let expected = expected_fields(op, initial_fields);
        assert_eq!(
            CommonFields::from_account_data(Version::V4, v4_result.data(), &keys.vote),
            expected
        );
        assert_eq!(
            CommonFields::from_account_data(Version::V5, v5_result.data(), &keys.vote),
            expected
        );
    } else {
        // Failed instructions leave the account untouched.
        assert_eq!(v5_result, v5_account);
    }
}

/// Instructions that read vote state, and so must reject a V5 account of the wrong size.
const STATE_READING_OPS: [Op; 6] = [
    Op::AuthorizeWithdrawer,
    Op::UpdateValidatorIdentity,
    Op::UpdateCommission,
    Op::UpdateCommissionBpsInflationRewards,
    Op::UpdateCommissionCollectorInflationRewards,
    Op::WithdrawPartial,
];

// SIMD-0701: a V5 account MUST fail to deserialize unless it is exactly 951 bytes.
#[test_case(VOTE_STATE_V5_SIZE - 1; "one_byte_short")]
#[test_case(VOTE_STATE_V5_SIZE + 1; "one_byte_long")]
#[test_case(VoteStateV4::size_of(); "v4_size")]
fn test_v5_wrong_size_rejected(size: usize) {
    let keys = Keys::new();
    let mut data = create_v5_data(&keys);
    data.resize(size, 0);
    let lamports = Rent::default()
        .minimum_balance(data.len())
        .checked_add(SURPLUS)
        .unwrap();
    let vote_account = Account::new_with_data(lamports, data, &id());

    for op in STATE_READING_OPS {
        let result = run(
            op,
            &keys,
            vote_account.clone(),
            Err(InstructionError::InvalidAccountData),
        );
        assert_eq!(result, vote_account, "{op:?} must not modify the account");
    }
}
