//! SIMD-0772 finalization key registration.
use {
    crate::vote_processor::ML_DSA_44_PROOF_OF_POSSESSION_VERIFICATION_COMPUTE_UNITS,
    ml_dsa::{MlDsa44, Signature, VerifyingKey},
    solana_instruction_error::InstructionError,
    solana_program_runtime::invoke_context::InvokeContext,
    solana_pubkey::Pubkey,
    solana_sdk_ids::system_program,
    solana_system_interface::instruction as system_instruction,
    solana_transaction_context::{
        IndexOfAccount, instruction::InstructionContext,
        instruction_accounts::BorrowedInstructionAccount,
    },
    solana_vote_interface::{
        instruction::derive_ml_dsa_44_pubkey_address,
        program::id,
        state::{
            ML_DSA_44_PDA_SEED, ML_DSA_44_POP_CONTEXT, ML_DSA_44_PUBLIC_KEY_SIZE,
            ML_DSA_44_REGISTRATION_TAG, RegisterMlDsa44PubkeyArgs, VoteStateV4,
            generate_ml_dsa_44_pop_message, vote_state_v5::VoteStateV5,
        },
    },
};

const REGISTRATION_SIZE: usize = ML_DSA_44_REGISTRATION_TAG.len() + ML_DSA_44_PUBLIC_KEY_SIZE;

// Both registration and unregistration use the same first three accounts.
const VOTE_ACCOUNT_INDEX: IndexOfAccount = 0;
const REGISTRATION_ACCOUNT_INDEX: IndexOfAccount = 1;
const WITHDRAWER_ACCOUNT_INDEX: IndexOfAccount = 2;

fn check_withdrawer_and_get_vote_pubkey(
    context: &InstructionContext,
) -> Result<Pubkey, InstructionError> {
    let vote = context.try_borrow_instruction_account(VOTE_ACCOUNT_INDEX)?;
    let data = vote.get_data();
    let withdrawer = if VoteStateV4::is_correct_size_and_initialized(data) {
        VoteStateV4::deserialize(data, vote.get_key())?.authorized_withdrawer
    } else {
        VoteStateV5::from_account_data_unaligned(data)?.authorized_withdrawer
    };

    if *context.get_key_of_instruction_account(WITHDRAWER_ACCOUNT_INDEX)? != withdrawer
        || !context.is_instruction_account_signer(WITHDRAWER_ACCOUNT_INDEX)?
    {
        return Err(InstructionError::MissingRequiredSignature);
    }
    Ok(*vote.get_key())
}

fn check_registration_pda_and_get_bump(
    vote: &Pubkey,
    registration: &BorrowedInstructionAccount,
) -> Result<u8, InstructionError> {
    let (address, bump) = derive_ml_dsa_44_pubkey_address(vote);
    if registration.get_key() != &address {
        return Err(InstructionError::InvalidArgument);
    }
    if !registration.is_writable() {
        return Err(InstructionError::ReadonlyDataModified);
    }
    Ok(bump)
}

fn check_existing_registration(
    registration: &BorrowedInstructionAccount,
) -> Result<(), InstructionError> {
    if registration.get_owner() != &id() {
        return Err(InstructionError::InvalidAccountOwner);
    }
    let data = registration.get_data();
    if data.len() != REGISTRATION_SIZE || !data.starts_with(ML_DSA_44_REGISTRATION_TAG) {
        return Err(InstructionError::InvalidAccountData);
    }
    Ok(())
}

fn verify_proof(vote: &Pubkey, args: &RegisterMlDsa44PubkeyArgs) -> Result<(), InstructionError> {
    let signature = Signature::<MlDsa44>::decode((&args.proof_of_possession).into())
        .ok_or(InstructionError::InvalidArgument)?;
    let key = VerifyingKey::<MlDsa44>::decode((&args.public_key).into());
    let message = generate_ml_dsa_44_pop_message(vote, &args.public_key);
    if !key.verify_with_context(&message, ML_DSA_44_POP_CONTEXT, &signature) {
        return Err(InstructionError::InvalidArgument);
    }
    Ok(())
}

pub(crate) fn register(
    invoke_context: &mut InvokeContext,
    args: &RegisterMlDsa44PubkeyArgs,
) -> Result<(), InstructionError> {
    const PAYER_ACCOUNT_INDEX: IndexOfAccount = 3;
    const SYSTEM_PROGRAM_INDEX: IndexOfAccount = 4;

    let context = invoke_context
        .transaction_context
        .get_current_instruction_context()?;
    let vote = check_withdrawer_and_get_vote_pubkey(&context)?;
    if !system_program::check_id(context.get_key_of_instruction_account(SYSTEM_PROGRAM_INDEX)?) {
        return Err(InstructionError::IncorrectProgramId);
    }
    let payer = {
        let account = context.try_borrow_instruction_account(PAYER_ACCOUNT_INDEX)?;
        if !account.is_signer() {
            return Err(InstructionError::MissingRequiredSignature);
        }
        if !system_program::check_id(account.get_owner()) {
            return Err(InstructionError::InvalidAccountOwner);
        }
        if !account.is_writable() || !account.get_data().is_empty() {
            return Err(InstructionError::InvalidArgument);
        }
        *account.get_key()
    };

    invoke_context
        .consume_checked(ML_DSA_44_PROOF_OF_POSSESSION_VERIFICATION_COMPUTE_UNITS)
        .map_err(|_| InstructionError::ComputationalBudgetExceeded)?;
    verify_proof(&vote, args)?;

    let registration = context.try_borrow_instruction_account(REGISTRATION_ACCOUNT_INDEX)?;
    let bump = check_registration_pda_and_get_bump(&vote, &registration)?;
    if system_program::check_id(registration.get_owner()) {
        if !registration.get_data().is_empty() {
            return Err(InstructionError::InvalidAccountData);
        }
        let address = *registration.get_key();
        let rent = invoke_context
            .environment_config
            .sysvar_cache()
            .get_rent()?;
        let shortfall = rent
            .minimum_balance(REGISTRATION_SIZE)
            .saturating_sub(registration.get_lamports());
        drop(registration);

        // A PDA can already hold lamports, so fund, allocate and assign separately.
        if shortfall > 0 {
            invoke_context.native_invoke_signed(
                system_instruction::transfer(&payer, &address, shortfall),
                &[],
            )?;
        }
        let seeds: &[&[u8]] = &[vote.as_ref(), ML_DSA_44_PDA_SEED, &[bump]];
        invoke_context.native_invoke_signed(
            system_instruction::allocate(&address, REGISTRATION_SIZE as u64),
            &[seeds],
        )?;
        invoke_context
            .native_invoke_signed(system_instruction::assign(&address, &id()), &[seeds])?;
    } else {
        check_existing_registration(&registration)?;
        drop(registration);
    }

    let context = invoke_context
        .transaction_context
        .get_current_instruction_context()?;
    let mut registration = context.try_borrow_instruction_account(REGISTRATION_ACCOUNT_INDEX)?;
    let (tag, key) = registration
        .get_data_mut()?
        .split_at_mut(ML_DSA_44_REGISTRATION_TAG.len());
    tag.copy_from_slice(ML_DSA_44_REGISTRATION_TAG);
    key.copy_from_slice(&args.public_key);
    Ok(())
}

pub(crate) fn unregister(context: &InstructionContext) -> Result<(), InstructionError> {
    const RECIPIENT_ACCOUNT_INDEX: IndexOfAccount = 3;

    let vote = check_withdrawer_and_get_vote_pubkey(context)?;
    let mut registration = context.try_borrow_instruction_account(REGISTRATION_ACCOUNT_INDEX)?;
    check_registration_pda_and_get_bump(&vote, &registration)?;
    check_existing_registration(&registration)?;
    if context.get_key_of_instruction_account(RECIPIENT_ACCOUNT_INDEX)? == registration.get_key() {
        return Err(InstructionError::InvalidArgument);
    }
    let mut recipient = context.try_borrow_instruction_account(RECIPIENT_ACCOUNT_INDEX)?;
    recipient.checked_add_lamports(registration.get_lamports())?;
    registration.set_lamports(0)?;
    registration.set_data_length(0)?;
    registration.set_owner(system_program::id().as_ref())
}
