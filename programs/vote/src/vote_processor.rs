//! Vote program processor

use {
    crate::{
        state::v4::{deserialize_into_v4, serialize_v4_checked},
        version::{Version, peek_version},
        vote_state::{
            self, authorize, update_commission, update_commission_bps, update_commission_collector,
            update_validator_identity, withdraw,
        },
    },
    log::*,
    solana_clock::Clock,
    solana_instruction_error::InstructionError,
    solana_packet::PACKET_DATA_WINCODE_CONFIG,
    solana_program_runtime::{
        declare_process_instruction, invoke_context::InvokeContext,
        sysvar_cache::get_sysvar_with_account_check,
    },
    solana_pubkey::Pubkey,
    solana_transaction_context::{
        instruction::InstructionContext, instruction_accounts::BorrowedInstructionAccount,
    },
    solana_vote_interface::{
        instruction::{CommissionKind, VoteInstruction},
        program::id,
        state::{VoteAuthorize, vote_state_v5::VoteStateV5},
    },
    std::collections::HashSet,
};

#[allow(clippy::too_many_arguments)]
fn process_authorize<S: std::hash::BuildHasher, F>(
    vote_account: &mut BorrowedInstructionAccount,
    is_v5_enabled: bool,
    authorized: &Pubkey,
    vote_authorize: VoteAuthorize,
    signers: &HashSet<Pubkey, S>,
    clock: &Clock,
    consume_pop_compute_units: F,
) -> Result<(), InstructionError>
where
    F: FnOnce() -> Result<(), InstructionError>,
{
    match peek_version(vote_account.get_data())? {
        Version::V4OrOlder => {
            let mut v4 = deserialize_into_v4(vote_account)?;
            authorize(
                &mut v4,
                vote_account.get_key(),
                authorized,
                vote_authorize,
                signers,
                clock,
                consume_pop_compute_units,
            )?;
            serialize_v4_checked(vote_account, &v4)
        }
        Version::V5 if is_v5_enabled => {
            let mut v5 = VoteStateV5::from_account_data_unaligned(vote_account.get_data())?;
            authorize(
                &mut v5,
                vote_account.get_key(),
                authorized,
                vote_authorize,
                signers,
                clock,
                consume_pop_compute_units,
            )?;
            v5.write_account_data(vote_account.get_data_mut()?)
        }
        Version::V5 => Err(InstructionError::InvalidAccountData),
    }
}

#[allow(clippy::too_many_arguments)]
fn process_authorize_with_seed_instruction<F>(
    invoke_context: &InvokeContext,
    instruction_context: &InstructionContext,
    vote_account: &mut BorrowedInstructionAccount,
    is_v5_enabled: bool,
    new_authority: &Pubkey,
    authorization_type: VoteAuthorize,
    current_authority_derived_key_owner: &Pubkey,
    current_authority_derived_key_seed: &str,
    consume_pop_compute_units: F,
) -> Result<(), InstructionError>
where
    F: FnOnce() -> Result<(), InstructionError>,
{
    let clock = get_sysvar_with_account_check::clock(invoke_context, instruction_context, 1)?;
    let mut expected_authority_keys: HashSet<Pubkey> = HashSet::default();
    if instruction_context.is_instruction_account_signer(2)? {
        let base_pubkey = instruction_context.get_key_of_instruction_account(2)?;
        // The conversion from `PubkeyError` to `InstructionError` through
        // num-traits is incorrect, but it's the existing behavior.
        expected_authority_keys.insert(
            Pubkey::create_with_seed(
                base_pubkey,
                current_authority_derived_key_seed,
                current_authority_derived_key_owner,
            )
            .map_err(|e| e as u64)?,
        );
    };
    process_authorize(
        vote_account,
        is_v5_enabled,
        new_authority,
        authorization_type,
        &expected_authority_keys,
        &clock,
        consume_pop_compute_units,
    )
}

fn is_init_account_v2_enabled(invoke_context: &InvokeContext) -> bool {
    let feature_set = invoke_context.get_feature_set();
    feature_set.bls_pubkey_management_in_vote_account
        && feature_set.block_revenue_sharing
        && feature_set.vote_account_initialize_v2
}

fn is_block_revenue_sharing_enabled(invoke_context: &InvokeContext) -> bool {
    invoke_context.get_feature_set().block_revenue_sharing
}

fn is_vote_state_v5_enabled(invoke_context: &InvokeContext) -> bool {
    invoke_context.get_feature_set().vote_state_v5
}

// Citing `runtime/src/block_cost_limit.rs`, vote has statically defined 2100
// units; can consume based on instructions in the future like `bpf_loader` does.
pub const DEFAULT_COMPUTE_UNITS: u64 = 2_100;

/// Cost in compute units for BLS proof-of-possession verification (SIMD-0387).
pub const BLS_PROOF_OF_POSSESSION_VERIFICATION_COMPUTE_UNITS: u64 = 34_500;

declare_process_instruction!(Entrypoint, DEFAULT_COMPUTE_UNITS, |invoke_context| {
    let transaction_context = &invoke_context.transaction_context;
    let instruction_context = transaction_context.get_current_instruction_context()?;
    let data = instruction_context.get_instruction_data();

    trace!("process_instruction: {data:?}");

    let mut me = instruction_context.try_borrow_instruction_account(0)?;
    if *me.get_owner() != id() {
        return Err(InstructionError::InvalidAccountOwner);
    }

    let signers = instruction_context.get_signers()?;
    let is_init_account_v2_enabled = is_init_account_v2_enabled(invoke_context);
    let is_block_revenue_sharing_enabled = is_block_revenue_sharing_enabled(invoke_context);
    let is_v5_enabled = is_vote_state_v5_enabled(invoke_context);
    let consume_pop_compute_units = || {
        invoke_context
            .consume_checked(BLS_PROOF_OF_POSSESSION_VERIFICATION_COMPUTE_UNITS)
            .map_err(|_| InstructionError::ComputationalBudgetExceeded)
    };
    let instruction: VoteInstruction =
        wincode::config::deserialize(data, PACKET_DATA_WINCODE_CONFIG)
            .map_err(|_| InstructionError::InvalidInstructionData)?;
    match instruction {
        VoteInstruction::InitializeAccount(vote_init) => {
            let rent =
                get_sysvar_with_account_check::rent(invoke_context, &instruction_context, 1)?;
            if !rent.is_exempt(me.get_lamports(), me.get_data().len()) {
                return Err(InstructionError::InsufficientFunds);
            }
            let clock =
                get_sysvar_with_account_check::clock(invoke_context, &instruction_context, 2)?;
            vote_state::initialize_account(&mut me, &vote_init, &signers, &clock)
        }
        VoteInstruction::Authorize(voter_pubkey, vote_authorize) => {
            let clock =
                get_sysvar_with_account_check::clock(invoke_context, &instruction_context, 1)?;
            process_authorize(
                &mut me,
                is_v5_enabled,
                &voter_pubkey,
                vote_authorize,
                &signers,
                &clock,
                consume_pop_compute_units,
            )
        }
        VoteInstruction::AuthorizeWithSeed(args) => {
            instruction_context.check_number_of_instruction_accounts(3)?;
            process_authorize_with_seed_instruction(
                invoke_context,
                &instruction_context,
                &mut me,
                is_v5_enabled,
                &args.new_authority,
                args.authorization_type,
                &args.current_authority_derived_key_owner,
                args.current_authority_derived_key_seed.as_str(),
                consume_pop_compute_units,
            )
        }
        VoteInstruction::AuthorizeCheckedWithSeed(args) => {
            instruction_context.check_number_of_instruction_accounts(4)?;
            let new_authority = instruction_context.get_key_of_instruction_account(3)?;
            if !instruction_context.is_instruction_account_signer(3)? {
                return Err(InstructionError::MissingRequiredSignature);
            }
            process_authorize_with_seed_instruction(
                invoke_context,
                &instruction_context,
                &mut me,
                is_v5_enabled,
                new_authority,
                args.authorization_type,
                &args.current_authority_derived_key_owner,
                args.current_authority_derived_key_seed.as_str(),
                consume_pop_compute_units,
            )
        }
        VoteInstruction::UpdateValidatorIdentity => {
            instruction_context.check_number_of_instruction_accounts(2)?;
            let node_pubkey = instruction_context.get_key_of_instruction_account(1)?;
            match peek_version(me.get_data())? {
                Version::V4OrOlder => {
                    let mut v4 = deserialize_into_v4(&me)?;
                    update_validator_identity(&mut v4, node_pubkey, &signers)?;
                    serialize_v4_checked(&mut me, &v4)
                }
                Version::V5 if is_v5_enabled => {
                    let mut v5 = VoteStateV5::from_account_data_unaligned(me.get_data())?;
                    update_validator_identity(&mut v5, node_pubkey, &signers)?;
                    v5.write_account_data(me.get_data_mut()?)
                }
                Version::V5 => Err(InstructionError::InvalidAccountData),
            }
        }
        VoteInstruction::UpdateCommission(commission) => match peek_version(me.get_data())? {
            Version::V4OrOlder => {
                let mut v4 = deserialize_into_v4(&me)?;
                update_commission(&mut v4, commission, &signers)?;
                serialize_v4_checked(&mut me, &v4)
            }
            Version::V5 if is_v5_enabled => {
                let mut v5 = VoteStateV5::from_account_data_unaligned(me.get_data())?;
                update_commission(&mut v5, commission, &signers)?;
                v5.write_account_data(me.get_data_mut()?)
            }
            Version::V5 => Err(InstructionError::InvalidAccountData),
        },
        VoteInstruction::RemovedVote
        | VoteInstruction::RemovedVoteSwitch
        | VoteInstruction::RemovedUpdateVoteState
        | VoteInstruction::RemovedUpdateVoteStateSwitch
        | VoteInstruction::RemovedCompactUpdateVoteState
        | VoteInstruction::RemovedCompactUpdateVoteStateSwitch
        | VoteInstruction::RemovedTowerSync
        | VoteInstruction::RemovedTowerSyncSwitch => Err(InstructionError::InvalidInstructionData),
        VoteInstruction::Withdraw(lamports) => {
            instruction_context.check_number_of_instruction_accounts(2)?;
            let rent_sysvar = invoke_context
                .environment_config
                .sysvar_cache()
                .get_rent()?;
            let clock_sysvar = invoke_context
                .environment_config
                .sysvar_cache()
                .get_clock()?;

            match peek_version(me.get_data())? {
                Version::V4OrOlder => {
                    let v4 = deserialize_into_v4(&me)?;
                    drop(me);
                    withdraw(
                        &v4,
                        &instruction_context,
                        0,
                        lamports,
                        1,
                        &signers,
                        &rent_sysvar,
                        &clock_sysvar,
                    )
                }
                Version::V5 if is_v5_enabled => {
                    let v5 = VoteStateV5::from_account_data_unaligned(me.get_data())?;
                    drop(me);
                    withdraw(
                        &v5,
                        &instruction_context,
                        0,
                        lamports,
                        1,
                        &signers,
                        &rent_sysvar,
                        &clock_sysvar,
                    )
                }
                Version::V5 => Err(InstructionError::InvalidAccountData),
            }
        }
        VoteInstruction::AuthorizeChecked(vote_authorize) => {
            instruction_context.check_number_of_instruction_accounts(4)?;
            let voter_pubkey = instruction_context.get_key_of_instruction_account(3)?;
            if !instruction_context.is_instruction_account_signer(3)? {
                return Err(InstructionError::MissingRequiredSignature);
            }
            let clock =
                get_sysvar_with_account_check::clock(invoke_context, &instruction_context, 1)?;
            process_authorize(
                &mut me,
                is_v5_enabled,
                voter_pubkey,
                vote_authorize,
                &signers,
                &clock,
                consume_pop_compute_units,
            )
        }
        VoteInstruction::InitializeAccountV2(vote_init_v2) => {
            if !is_init_account_v2_enabled {
                return Err(InstructionError::InvalidInstructionData);
            }

            instruction_context.check_number_of_instruction_accounts(4)?;

            let sysvar_cache = invoke_context.environment_config.sysvar_cache();
            let clock = sysvar_cache.get_clock()?;
            let rent = sysvar_cache.get_rent()?;

            drop(me);
            vote_state::initialize_account_v2(
                &instruction_context,
                /* vote_account_index */ 0,
                &vote_init_v2,
                /* inflation_rewards_collector_index */ 2,
                /* block_revenue_collector_index */ 3,
                &signers,
                &clock,
                &rent,
                consume_pop_compute_units,
            )
        }
        VoteInstruction::UpdateCommissionBps {
            commission_bps,
            kind,
        } => {
            // Per SIMD-0291: BlockRevenue returns InvalidInstructionData unless
            // SIMD-0123 (block_revenue_sharing) is enabled.
            if matches!(kind, CommissionKind::BlockRevenue) && !is_block_revenue_sharing_enabled {
                return Err(InstructionError::InvalidInstructionData);
            }
            match peek_version(me.get_data())? {
                Version::V4OrOlder => {
                    let mut v4 = deserialize_into_v4(&me)?;
                    update_commission_bps(&mut v4, commission_bps, kind, &signers)?;
                    serialize_v4_checked(&mut me, &v4)
                }
                Version::V5 if is_v5_enabled => {
                    let mut v5 = VoteStateV5::from_account_data_unaligned(me.get_data())?;
                    update_commission_bps(&mut v5, commission_bps, kind, &signers)?;
                    v5.write_account_data(me.get_data_mut()?)
                }
                Version::V5 => Err(InstructionError::InvalidAccountData),
            }
        }
        VoteInstruction::UpdateCommissionCollector(kind) => {
            instruction_context.check_number_of_instruction_accounts(3)?;

            let rent = invoke_context
                .environment_config
                .sysvar_cache()
                .get_rent()?;

            match peek_version(me.get_data())? {
                Version::V4OrOlder => {
                    let mut v4 = deserialize_into_v4(&me)?;
                    update_commission_collector(
                        &mut v4,
                        &instruction_context,
                        &me,
                        /* new_collector_index */ 1,
                        kind,
                        &signers,
                        &rent,
                    )?;
                    serialize_v4_checked(&mut me, &v4)
                }
                Version::V5 if is_v5_enabled => {
                    let mut v5 = VoteStateV5::from_account_data_unaligned(me.get_data())?;
                    update_commission_collector(
                        &mut v5,
                        &instruction_context,
                        &me,
                        /* new_collector_index */ 1,
                        kind,
                        &signers,
                        &rent,
                    )?;
                    v5.write_account_data(me.get_data_mut()?)
                }
                Version::V5 => Err(InstructionError::InvalidAccountData),
            }
        }
        VoteInstruction::DepositDelegatorRewards { .. } => {
            return Err(InstructionError::InvalidInstructionData);
        }
    }
});
