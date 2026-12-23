use {
    common::{
        VoteProgramFeatures, create_test_account_with_authorized,
        process_instruction_with_conformance_harness,
        process_instruction_with_conformance_harness_and_cu_check,
    },
    ml_dsa::{Keypair, MlDsa44, SigningKey},
    solana_account::Account,
    solana_clock::Clock,
    solana_instruction::Instruction,
    solana_instruction_error::InstructionError,
    solana_pubkey::Pubkey,
    solana_rent::Rent,
    solana_sdk_ids::system_program,
    solana_svm::conformance::programs::keyed_account_for_system_program,
    solana_system_program::system_processor::DEFAULT_COMPUTE_UNITS as SYSTEM_PROGRAM_CUS,
    solana_vote_program::{
        id,
        vote_instruction::{
            derive_ml_dsa_44_pubkey_address, register_ml_dsa_44_pubkey, unregister_ml_dsa_44_pubkey,
        },
        vote_processor::{
            DEFAULT_COMPUTE_UNITS, ML_DSA_44_PROOF_OF_POSSESSION_VERIFICATION_COMPUTE_UNITS,
        },
        vote_state::{
            ML_DSA_44_POP_CONTEXT, ML_DSA_44_PUBLIC_KEY_SIZE,
            ML_DSA_44_REGISTRATION_INSTRUCTION_TAG, ML_DSA_44_REGISTRATION_TAG,
            RegisterMlDsa44PubkeyArgs, VoteInit, VoteStateV3, VoteStateV4, VoteStateVersions,
            generate_ml_dsa_44_pop_message,
            vote_state_v5::{Location, VOTE_STATE_V5_SIZE, VoteStateV5},
        },
    },
    test_case::test_case,
};

mod common;

const REGISTRATION_CUS: u64 =
    DEFAULT_COMPUTE_UNITS + ML_DSA_44_PROOF_OF_POSSESSION_VERIFICATION_COMPUTE_UNITS;
const REGISTRATION_SIZE: usize = ML_DSA_44_REGISTRATION_TAG.len() + ML_DSA_44_PUBLIC_KEY_SIZE;

fn registration_args(vote: &Pubkey, seed: u8) -> RegisterMlDsa44PubkeyArgs {
    let key = SigningKey::<MlDsa44>::from_seed(&[seed; 32].into());
    let public_key = key.verifying_key().encode().into();
    let message = generate_ml_dsa_44_pop_message(vote, &public_key);
    let signature = key
        .expanded_key()
        .sign_deterministic(&message, ML_DSA_44_POP_CONTEXT)
        .unwrap();
    RegisterMlDsa44PubkeyArgs {
        public_key,
        proof_of_possession: signature.encode().into(),
    }
}

#[test_case(0, true, false; "withdrawer funds registration")]
#[test_case(1, false, false; "payer covers shortfall")]
#[test_case(100_000_000, false, false; "prefunded above rent exemption")]
#[test_case(0, true, true; "V5 vote state")]
#[allow(clippy::arithmetic_side_effects)]
fn test_registration_lifecycle(prefunded: u64, withdrawer_pays: bool, use_v5: bool) {
    let (vote, _, withdrawer, mut vote_account) = create_test_account_with_authorized();
    if use_v5 {
        let v4 = VoteStateV4::deserialize(&vote_account.data, &vote).unwrap();
        let v5 = VoteStateV5::from_v4(v4, Location::default()).unwrap();
        vote_account.data.resize(VOTE_STATE_V5_SIZE, 0);
        v5.write_account_data(&mut vote_account.data).unwrap();
    }
    let (pda, _) = derive_ml_dsa_44_pubkey_address(&vote);
    let payer = if withdrawer_pays {
        withdrawer
    } else {
        Pubkey::new_unique()
    };
    let rent = Rent::default().minimum_balance(REGISTRATION_SIZE);
    let shortfall = rent.saturating_sub(prefunded);
    let mut accounts = vec![
        (vote, vote_account.clone()),
        (pda, Account::empty(prefunded, &system_program::id())),
        (payer, Account::empty(rent, &system_program::id())),
        keyed_account_for_system_program(),
    ];
    if !withdrawer_pays {
        accounts.push((withdrawer, Account::default()));
    }

    // Create, repeat the same registration, then rotate to a different key.
    let create_cus = REGISTRATION_CUS + (2 + u64::from(shortfall > 0)) * SYSTEM_PROGRAM_CUS;
    let first = registration_args(&vote, 1);
    for (args, cus) in [
        (first.clone(), create_cus),
        (first, REGISTRATION_CUS),
        (registration_args(&vote, 2), REGISTRATION_CUS),
    ] {
        let public_key = args.public_key;
        let mut instruction = register_ml_dsa_44_pubkey(&vote, &withdrawer, &payer, args);
        if cus == create_cus {
            instruction.data.push(0xff); // Trailing bytes are ignored.
        }
        accounts = process_instruction_with_conformance_harness_and_cu_check(
            VoteProgramFeatures::all_enabled(),
            instruction,
            accounts,
            Ok(()),
            cus,
        );
        let registration = &accounts[1].1;
        assert_eq!(registration.owner, id());
        let (tag, key) = registration.data.split_at(ML_DSA_44_REGISTRATION_TAG.len());
        assert_eq!(tag, ML_DSA_44_REGISTRATION_TAG);
        assert_eq!(key, public_key);
        assert_eq!(registration.lamports, rent.max(prefunded));
        assert_eq!(accounts[2].1.lamports, rent - shortfall);
        assert_eq!(accounts[0].1, vote_account);
    }

    let accounts = process_instruction_with_conformance_harness(
        VoteProgramFeatures::all_enabled(),
        unregister_ml_dsa_44_pubkey(&vote, &withdrawer, &payer),
        accounts,
        Ok(()),
    );
    assert_eq!(accounts[0].1, vote_account);
    assert_eq!(accounts[1].1.owner, system_program::id());
    assert!(accounts[1].1.data.is_empty());
    assert_eq!(accounts[1].1.lamports, 0);
    assert_eq!(accounts[2].1.lamports, rent + prefunded);
}

fn assert_rejected(
    instruction: Instruction,
    accounts: &[(Pubkey, Account)],
    error: InstructionError,
    cus: u64,
) {
    let result = process_instruction_with_conformance_harness_and_cu_check(
        VoteProgramFeatures::all_enabled(),
        instruction,
        accounts.to_vec(),
        Err(error),
        cus,
    );
    assert_eq!(&result[..accounts.len()], accounts);
}

#[test]
fn test_register_checks_before_funding() {
    let (vote, _, withdrawer, vote_account) = create_test_account_with_authorized();
    let (pda, _) = derive_ml_dsa_44_pubkey_address(&vote);
    let payer = Pubkey::new_unique();
    let accounts = vec![
        (vote, vote_account),
        (pda, Account::default()),
        (withdrawer, Account::default()),
        (
            payer,
            Account::empty(
                Rent::default().minimum_balance(REGISTRATION_SIZE),
                &system_program::id(),
            ),
        ),
        keyed_account_for_system_program(),
    ];
    let register =
        register_ml_dsa_44_pubkey(&vote, &withdrawer, &payer, registration_args(&vote, 1));

    let mut truncated = register.clone();
    truncated.data.pop();
    assert_rejected(
        truncated,
        &accounts,
        InstructionError::InvalidInstructionData,
        DEFAULT_COMPUTE_UNITS,
    );

    let mut unsigned = register.clone();
    unsigned.accounts[3].is_signer = false;
    assert_rejected(
        unsigned,
        &accounts,
        InstructionError::MissingRequiredSignature,
        DEFAULT_COMPUTE_UNITS,
    );

    let mut wrong_program = register.clone();
    wrong_program.accounts[4].pubkey = payer;
    assert_rejected(
        wrong_program,
        &accounts,
        InstructionError::IncorrectProgramId,
        DEFAULT_COMPUTE_UNITS,
    );

    let mut occupied = accounts.clone();
    occupied[1].1.data.push(0);
    assert_rejected(
        register.clone(),
        &occupied,
        InstructionError::InvalidAccountData,
        REGISTRATION_CUS,
    );

    let mut foreign_payer = accounts.clone();
    foreign_payer[3].1.owner = Pubkey::new_unique();
    assert_rejected(
        register.clone(),
        &foreign_payer,
        InstructionError::InvalidAccountOwner,
        DEFAULT_COMPUTE_UNITS,
    );

    // Proofs cannot be reused across vote accounts.
    let args = registration_args(&Pubkey::new_unique(), 1);
    assert_rejected(
        register_ml_dsa_44_pubkey(&vote, &withdrawer, &payer, args),
        &accounts,
        InstructionError::InvalidArgument,
        REGISTRATION_CUS,
    );
    let mut malformed = register;
    *malformed.data.last_mut().unwrap() = 0xff;
    assert_rejected(
        malformed,
        &accounts,
        InstructionError::InvalidArgument,
        REGISTRATION_CUS,
    );
}

#[test]
fn test_register_and_unregister_checks() {
    let (vote, voter, withdrawer, vote_account) = create_test_account_with_authorized();
    let (pda, _) = derive_ml_dsa_44_pubkey_address(&vote);
    let payer = Pubkey::new_unique();
    let rent = Rent::default().minimum_balance(REGISTRATION_SIZE);
    let mut data = vec![0; REGISTRATION_SIZE];
    data[..ML_DSA_44_REGISTRATION_TAG.len()].copy_from_slice(ML_DSA_44_REGISTRATION_TAG);
    let accounts = vec![
        (vote, vote_account),
        (pda, Account::new_with_data(rent, data, &id())),
        (withdrawer, Account::default()),
        (payer, Account::empty(rent, &system_program::id())),
        (voter, Account::default()),
        keyed_account_for_system_program(),
    ];
    let register =
        register_ml_dsa_44_pubkey(&vote, &withdrawer, &payer, registration_args(&vote, 1));
    let unregister = unregister_ml_dsa_44_pubkey(&vote, &withdrawer, &payer);

    // Even a rotation must verify possession before overwriting the old key.
    let mut bad_proof = register.clone();
    const PROOF_OFFSET: usize =
        ML_DSA_44_REGISTRATION_INSTRUCTION_TAG.len() + ML_DSA_44_PUBLIC_KEY_SIZE;
    bad_proof.data[PROOF_OFFSET] ^= 1;
    assert_rejected(
        bad_proof,
        &accounts,
        InstructionError::InvalidArgument,
        REGISTRATION_CUS,
    );
    assert_rejected(
        unregister_ml_dsa_44_pubkey(&vote, &withdrawer, &pda),
        &accounts,
        InstructionError::InvalidArgument,
        DEFAULT_COMPUTE_UNITS,
    );

    let mut overflowing = accounts.clone();
    overflowing[3].1.lamports = u64::MAX;
    assert_rejected(
        unregister.clone(),
        &overflowing,
        InstructionError::ArithmeticOverflow,
        DEFAULT_COMPUTE_UNITS,
    );

    for (instruction, cus) in [
        (register, REGISTRATION_CUS),
        (unregister, DEFAULT_COMPUTE_UNITS),
    ] {
        process_instruction_with_conformance_harness(
            VoteProgramFeatures::default(),
            instruction.clone(),
            accounts.clone(),
            Err(InstructionError::InvalidInstructionData),
        );

        let mut unsigned = instruction.clone();
        unsigned.accounts[2].is_signer = false;
        assert_rejected(
            unsigned,
            &accounts,
            InstructionError::MissingRequiredSignature,
            DEFAULT_COMPUTE_UNITS,
        );

        let mut readonly = instruction.clone();
        readonly.accounts[1].is_writable = false;
        assert_rejected(
            readonly,
            &accounts,
            InstructionError::ReadonlyDataModified,
            cus,
        );

        // The correct signer at an extra index cannot substitute for account 2.
        let mut wrong_authority = instruction.clone();
        wrong_authority
            .accounts
            .push(instruction.accounts[2].clone());
        wrong_authority.accounts[2].pubkey = voter;
        assert_rejected(
            wrong_authority,
            &accounts,
            InstructionError::MissingRequiredSignature,
            DEFAULT_COMPUTE_UNITS,
        );

        let mut legacy = accounts.clone();
        let v3 = VoteStateV3::new(
            &VoteInit {
                authorized_voter: voter,
                authorized_withdrawer: withdrawer,
                ..VoteInit::default()
            },
            &Clock::default(),
        );
        legacy[0].1.data = wincode::serialize(&VoteStateVersions::new_v3(v3)).unwrap();
        legacy[0].1.data.resize(VoteStateV3::size_of(), 0);
        assert_rejected(
            instruction.clone(),
            &legacy,
            InstructionError::InvalidAccountData,
            DEFAULT_COMPUTE_UNITS,
        );

        let mut wrong_pda = instruction.clone();
        let mut noncanonical = accounts.clone();
        noncanonical[1].0 = Pubkey::new_unique();
        wrong_pda.accounts[1].pubkey = noncanonical[1].0;
        assert_rejected(
            wrong_pda,
            &noncanonical,
            InstructionError::InvalidArgument,
            cus,
        );

        let mut foreign = accounts.clone();
        foreign[1].1.owner = Pubkey::new_unique();
        assert_rejected(
            instruction.clone(),
            &foreign,
            InstructionError::InvalidAccountOwner,
            cus,
        );

        let mut malformed = accounts.clone();
        malformed[1].1.data.pop();
        assert_rejected(
            instruction.clone(),
            &malformed,
            InstructionError::InvalidAccountData,
            cus,
        );

        let mut bad_tag = accounts.clone();
        bad_tag[1].1.data[0] ^= 1;
        assert_rejected(
            instruction,
            &bad_tag,
            InstructionError::InvalidAccountData,
            cus,
        );
    }
}
