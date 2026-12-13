use {
    bytemuck::{Pod, bytes_of},
    solana_account::{Account, state_traits::StateMutWincode as _},
    solana_clock::Clock,
    solana_instruction::Instruction,
    solana_instruction_error::InstructionError,
    solana_program_runtime::execution_budget::MAX_COMPUTE_UNIT_LIMIT,
    solana_pubkey::Pubkey,
    solana_rent::Rent,
    solana_sdk_ids::sysvar,
    solana_svm::conformance::{
        instr::{context::InstrContext, harness::execute_instr},
        programs::keyed_account_for_builtin_pubkey,
    },
    solana_svm_feature_set::SVMFeatureSet,
    solana_zk_elgamal_proof_interface::{
        self, instruction::*, proof_data::*, state::ProofContextState,
    },
    solana_zk_sdk::{
        encryption::{
            elgamal::{ElGamalKeypair, ElGamalPubkey, ElGamalSecretKey},
            grouped_elgamal::GroupedElGamal,
            pedersen::{Pedersen, PedersenOpening},
        },
        zk_elgamal_proof_program::*,
    },
    std::mem::size_of,
};

fn process_instruction(
    instruction: Instruction,
    mut accounts: Vec<(Pubkey, Account)>,
    expected_result: Result<(), InstructionError>,
) -> Vec<(Pubkey, Account)> {
    let required_accounts = [
        (
            sysvar::clock::id(),
            Account::new_data(1, &Clock::default(), &sysvar::id()).unwrap(),
        ),
        (
            sysvar::rent::id(),
            Account::new_data(1, &Rent::default(), &sysvar::id()).unwrap(),
        ),
        keyed_account_for_builtin_pubkey(&instruction.program_id).unwrap(),
    ];
    for (address, account) in required_accounts {
        if !accounts.iter().any(|(key, _)| *key == address) {
            accounts.push((address, account));
        }
    }

    let context = InstrContext {
        feature_set: SVMFeatureSet::all_enabled(),
        accounts,
        instruction,
        // the u256 range proof costs more than the default instruction budget
        cu_avail: MAX_COMPUTE_UNIT_LIMIT as u64,
    };
    let effects = execute_instr(&context);
    assert_eq!(effects.result, expected_result.err());

    effects.resulting_accounts
}

const VERIFY_INSTRUCTION_TYPES: [ProofInstruction; 12] = [
    ProofInstruction::VerifyZeroCiphertext,
    ProofInstruction::VerifyCiphertextCiphertextEquality,
    ProofInstruction::VerifyPubkeyValidity,
    ProofInstruction::VerifyBatchedRangeProofU64,
    ProofInstruction::VerifyBatchedRangeProofU128,
    ProofInstruction::VerifyBatchedRangeProofU256,
    ProofInstruction::VerifyCiphertextCommitmentEquality,
    ProofInstruction::VerifyGroupedCiphertext2HandlesValidity,
    ProofInstruction::VerifyBatchedGroupedCiphertext2HandlesValidity,
    ProofInstruction::VerifyPercentageWithCap,
    ProofInstruction::VerifyGroupedCiphertext3HandlesValidity,
    ProofInstruction::VerifyBatchedGroupedCiphertext3HandlesValidity,
];

#[test]
fn test_zero_balance() {
    let elgamal_keypair = ElGamalKeypair::new_rand();

    let zero_ciphertext = elgamal_keypair.pubkey().encrypt(0_u64);
    let success_proof_data =
        build_zero_ciphertext_proof_data(&elgamal_keypair, &zero_ciphertext).unwrap();

    let mut fail_proof_context = success_proof_data.context;
    fail_proof_context.pubkey = ElGamalPubkey::default().into();
    let fail_proof_data = ZeroCiphertextProofData {
        context: fail_proof_context,
        proof: success_proof_data.proof,
    };

    test_verify_proof_without_context(
        ProofInstruction::VerifyZeroCiphertext,
        &success_proof_data,
        &fail_proof_data,
    );

    test_verify_proof_from_account_with_context(
        ProofInstruction::VerifyZeroCiphertext,
        size_of::<ProofContextState<ZeroCiphertextProofContext>>(),
        &success_proof_data,
        &fail_proof_data,
    );

    test_verify_proof_with_context(
        ProofInstruction::VerifyZeroCiphertext,
        size_of::<ProofContextState<ZeroCiphertextProofContext>>(),
        &success_proof_data,
        &fail_proof_data,
    );

    test_close_context_state(
        ProofInstruction::VerifyZeroCiphertext,
        size_of::<ProofContextState<ZeroCiphertextProofContext>>(),
        &success_proof_data,
    );
}

#[test]
fn test_ciphertext_ciphertext_equality() {
    let source_keypair = ElGamalKeypair::new_rand();
    let destination_keypair = ElGamalKeypair::new_rand();

    let amount: u64 = 0;
    let source_ciphertext = source_keypair.pubkey().encrypt(amount);

    let destination_opening = PedersenOpening::new_rand();
    let destination_ciphertext = destination_keypair
        .pubkey()
        .encrypt_with(amount, &destination_opening);

    let success_proof_data = build_ciphertext_ciphertext_equality_proof_data(
        &source_keypair,
        destination_keypair.pubkey(),
        &source_ciphertext,
        &destination_ciphertext,
        &destination_opening,
        amount,
    )
    .unwrap();

    let mut fail_proof_context = success_proof_data.context;
    fail_proof_context.first_pubkey = ElGamalPubkey::default().into();
    let fail_proof_data = CiphertextCiphertextEqualityProofData {
        context: fail_proof_context,
        proof: success_proof_data.proof,
    };

    test_verify_proof_without_context(
        ProofInstruction::VerifyCiphertextCiphertextEquality,
        &success_proof_data,
        &fail_proof_data,
    );

    test_verify_proof_with_context(
        ProofInstruction::VerifyCiphertextCiphertextEquality,
        size_of::<ProofContextState<CiphertextCiphertextEqualityProofContext>>(),
        &success_proof_data,
        &fail_proof_data,
    );

    test_verify_proof_from_account_with_context(
        ProofInstruction::VerifyCiphertextCiphertextEquality,
        size_of::<ProofContextState<CiphertextCiphertextEqualityProofContext>>(),
        &success_proof_data,
        &fail_proof_data,
    );
    test_close_context_state(
        ProofInstruction::VerifyCiphertextCiphertextEquality,
        size_of::<ProofContextState<CiphertextCiphertextEqualityProofContext>>(),
        &success_proof_data,
    );
}

#[test]
fn test_pubkey_validity() {
    let elgamal_keypair = ElGamalKeypair::new_rand();

    let success_proof_data = build_pubkey_validity_proof_data(&elgamal_keypair).unwrap();

    let incorrect_pubkey = elgamal_keypair.pubkey();
    let incorrect_secret = ElGamalSecretKey::new_rand();
    let incorrect_keypair = ElGamalKeypair::new_for_tests(*incorrect_pubkey, incorrect_secret);

    let fail_proof_data = build_pubkey_validity_proof_data(&incorrect_keypair).unwrap();

    test_verify_proof_without_context(
        ProofInstruction::VerifyPubkeyValidity,
        &success_proof_data,
        &fail_proof_data,
    );

    test_verify_proof_with_context(
        ProofInstruction::VerifyPubkeyValidity,
        size_of::<ProofContextState<PubkeyValidityProofContext>>(),
        &success_proof_data,
        &fail_proof_data,
    );

    test_verify_proof_from_account_with_context(
        ProofInstruction::VerifyPubkeyValidity,
        size_of::<ProofContextState<PubkeyValidityProofContext>>(),
        &success_proof_data,
        &fail_proof_data,
    );

    test_close_context_state(
        ProofInstruction::VerifyPubkeyValidity,
        size_of::<ProofContextState<PubkeyValidityProofContext>>(),
        &success_proof_data,
    );
}

#[test]
fn test_batched_range_proof_u64() {
    let amount_1 = 23_u64;
    let amount_2 = 24_u64;

    let (commitment_1, opening_1) = Pedersen::new(amount_1);
    let (commitment_2, opening_2) = Pedersen::new(amount_2);

    let success_proof_data = build_batched_range_proof_u64_data(
        vec![&commitment_1, &commitment_2],
        vec![amount_1, amount_2],
        vec![32, 32],
        vec![&opening_1, &opening_2],
    )
    .unwrap();

    let incorrect_opening = PedersenOpening::new_rand();
    let fail_proof_data = build_batched_range_proof_u64_data(
        vec![&commitment_1, &commitment_2],
        vec![amount_1, amount_2],
        vec![32, 32],
        vec![&opening_1, &incorrect_opening],
    )
    .unwrap();

    test_verify_proof_without_context(
        ProofInstruction::VerifyBatchedRangeProofU64,
        &success_proof_data,
        &fail_proof_data,
    );

    test_verify_proof_with_context(
        ProofInstruction::VerifyBatchedRangeProofU64,
        size_of::<ProofContextState<BatchedRangeProofContext>>(),
        &success_proof_data,
        &fail_proof_data,
    );

    test_verify_proof_from_account_with_context(
        ProofInstruction::VerifyBatchedRangeProofU64,
        size_of::<ProofContextState<BatchedRangeProofContext>>(),
        &success_proof_data,
        &fail_proof_data,
    );

    test_close_context_state(
        ProofInstruction::VerifyBatchedRangeProofU64,
        size_of::<ProofContextState<BatchedRangeProofContext>>(),
        &success_proof_data,
    );
}

#[test]
fn test_batched_range_proof_u128() {
    let amount_1 = 23_u64;
    let amount_2 = 24_u64;

    let (commitment_1, opening_1) = Pedersen::new(amount_1);
    let (commitment_2, opening_2) = Pedersen::new(amount_2);

    let success_proof_data = build_batched_range_proof_u128_data(
        vec![&commitment_1, &commitment_2],
        vec![amount_1, amount_2],
        vec![64, 64],
        vec![&opening_1, &opening_2],
    )
    .unwrap();

    let incorrect_opening = PedersenOpening::new_rand();
    let fail_proof_data = build_batched_range_proof_u128_data(
        vec![&commitment_1, &commitment_2],
        vec![amount_1, amount_2],
        vec![64, 64],
        vec![&opening_1, &incorrect_opening],
    )
    .unwrap();

    test_verify_proof_without_context(
        ProofInstruction::VerifyBatchedRangeProofU128,
        &success_proof_data,
        &fail_proof_data,
    );

    test_verify_proof_with_context(
        ProofInstruction::VerifyBatchedRangeProofU128,
        size_of::<ProofContextState<BatchedRangeProofContext>>(),
        &success_proof_data,
        &fail_proof_data,
    );

    test_verify_proof_from_account_with_context(
        ProofInstruction::VerifyBatchedRangeProofU128,
        size_of::<ProofContextState<BatchedRangeProofContext>>(),
        &success_proof_data,
        &fail_proof_data,
    );

    test_close_context_state(
        ProofInstruction::VerifyBatchedRangeProofU128,
        size_of::<ProofContextState<BatchedRangeProofContext>>(),
        &success_proof_data,
    );
}

#[test]
fn test_batched_range_proof_u256() {
    let amount_1 = 23_u64;
    let amount_2 = 24_u64;
    let amount_3 = 25_u64;
    let amount_4 = 26_u64;

    let (commitment_1, opening_1) = Pedersen::new(amount_1);
    let (commitment_2, opening_2) = Pedersen::new(amount_2);
    let (commitment_3, opening_3) = Pedersen::new(amount_3);
    let (commitment_4, opening_4) = Pedersen::new(amount_4);

    let success_proof_data = build_batched_range_proof_u256_data(
        vec![&commitment_1, &commitment_2, &commitment_3, &commitment_4],
        vec![amount_1, amount_2, amount_3, amount_4],
        vec![64, 64, 64, 64],
        vec![&opening_1, &opening_2, &opening_3, &opening_4],
    )
    .unwrap();

    let incorrect_opening = PedersenOpening::new_rand();
    let fail_proof_data = build_batched_range_proof_u256_data(
        vec![&commitment_1, &commitment_2, &commitment_3, &commitment_4],
        vec![amount_1, amount_2, amount_3, amount_4],
        vec![64, 64, 64, 64],
        vec![&opening_1, &opening_2, &opening_3, &incorrect_opening],
    )
    .unwrap();

    test_verify_proof_without_context(
        ProofInstruction::VerifyBatchedRangeProofU256,
        &success_proof_data,
        &fail_proof_data,
    );

    test_verify_proof_with_context(
        ProofInstruction::VerifyBatchedRangeProofU256,
        size_of::<ProofContextState<BatchedRangeProofContext>>(),
        &success_proof_data,
        &fail_proof_data,
    );

    test_verify_proof_from_account_with_context(
        ProofInstruction::VerifyBatchedRangeProofU256,
        size_of::<ProofContextState<BatchedRangeProofContext>>(),
        &success_proof_data,
        &fail_proof_data,
    );

    test_close_context_state(
        ProofInstruction::VerifyBatchedRangeProofU256,
        size_of::<ProofContextState<BatchedRangeProofContext>>(),
        &success_proof_data,
    );
}

#[test]
fn test_ciphertext_commitment_equality() {
    let keypair = ElGamalKeypair::new_rand();
    let amount: u64 = 55;
    let ciphertext = keypair.pubkey().encrypt(amount);
    let (commitment, opening) = Pedersen::new(amount);

    let success_proof_data = build_ciphertext_commitment_equality_proof_data(
        &keypair,
        &ciphertext,
        &commitment,
        &opening,
        amount,
    )
    .unwrap();

    let mut fail_proof_context = success_proof_data.context;
    fail_proof_context.pubkey = ElGamalPubkey::default().into();
    let fail_proof_data = CiphertextCommitmentEqualityProofData {
        context: fail_proof_context,
        proof: success_proof_data.proof,
    };

    test_verify_proof_without_context(
        ProofInstruction::VerifyCiphertextCommitmentEquality,
        &success_proof_data,
        &fail_proof_data,
    );

    test_verify_proof_with_context(
        ProofInstruction::VerifyCiphertextCommitmentEquality,
        size_of::<ProofContextState<CiphertextCommitmentEqualityProofContext>>(),
        &success_proof_data,
        &fail_proof_data,
    );

    test_verify_proof_from_account_with_context(
        ProofInstruction::VerifyCiphertextCommitmentEquality,
        size_of::<ProofContextState<CiphertextCommitmentEqualityProofContext>>(),
        &success_proof_data,
        &fail_proof_data,
    );

    test_close_context_state(
        ProofInstruction::VerifyCiphertextCommitmentEquality,
        size_of::<ProofContextState<CiphertextCommitmentEqualityProofContext>>(),
        &success_proof_data,
    );
}

#[test]
fn test_grouped_ciphertext_2_handles_validity() {
    let destination_keypair = ElGamalKeypair::new_rand();
    let destination_pubkey = destination_keypair.pubkey();

    let auditor_keypair = ElGamalKeypair::new_rand();
    let auditor_pubkey = auditor_keypair.pubkey();

    let amount: u64 = 55;
    let opening = PedersenOpening::new_rand();
    let grouped_ciphertext =
        GroupedElGamal::encrypt_with([destination_pubkey, auditor_pubkey], amount, &opening);

    let success_proof_data = build_grouped_ciphertext_2_handles_validity_proof_data(
        destination_pubkey,
        auditor_pubkey,
        &grouped_ciphertext,
        amount,
        &opening,
    )
    .unwrap();

    let mut fail_proof_context = success_proof_data.context;
    fail_proof_context.first_pubkey = ElGamalPubkey::default().into();
    let fail_proof_data = GroupedCiphertext2HandlesValidityProofData {
        context: fail_proof_context,
        proof: success_proof_data.proof,
    };

    test_verify_proof_without_context(
        ProofInstruction::VerifyGroupedCiphertext2HandlesValidity,
        &success_proof_data,
        &fail_proof_data,
    );

    test_verify_proof_with_context(
        ProofInstruction::VerifyGroupedCiphertext2HandlesValidity,
        size_of::<ProofContextState<GroupedCiphertext2HandlesValidityProofContext>>(),
        &success_proof_data,
        &fail_proof_data,
    );

    test_verify_proof_from_account_with_context(
        ProofInstruction::VerifyGroupedCiphertext2HandlesValidity,
        size_of::<ProofContextState<GroupedCiphertext2HandlesValidityProofContext>>(),
        &success_proof_data,
        &fail_proof_data,
    );

    test_close_context_state(
        ProofInstruction::VerifyGroupedCiphertext2HandlesValidity,
        size_of::<ProofContextState<GroupedCiphertext2HandlesValidityProofContext>>(),
        &success_proof_data,
    );
}

#[test]
fn test_batched_grouped_ciphertext_2_handles_validity() {
    let destination_keypair = ElGamalKeypair::new_rand();
    let destination_pubkey = destination_keypair.pubkey();

    let auditor_keypair = ElGamalKeypair::new_rand();
    let auditor_pubkey = auditor_keypair.pubkey();

    let amount_lo: u64 = 55;
    let amount_hi: u64 = 22;

    let opening_lo = PedersenOpening::new_rand();
    let opening_hi = PedersenOpening::new_rand();

    let grouped_ciphertext_lo =
        GroupedElGamal::encrypt_with([destination_pubkey, auditor_pubkey], amount_lo, &opening_lo);
    let grouped_ciphertext_hi =
        GroupedElGamal::encrypt_with([destination_pubkey, auditor_pubkey], amount_hi, &opening_hi);

    let success_proof_data = build_batched_grouped_ciphertext_2_handles_validity_proof_data(
        destination_pubkey,
        auditor_pubkey,
        &grouped_ciphertext_lo,
        &grouped_ciphertext_hi,
        amount_lo,
        amount_hi,
        &opening_lo,
        &opening_hi,
    )
    .unwrap();

    let mut fail_proof_context = success_proof_data.context;
    fail_proof_context.first_pubkey = ElGamalPubkey::default().into();
    let fail_proof_data = BatchedGroupedCiphertext2HandlesValidityProofData {
        context: fail_proof_context,
        proof: success_proof_data.proof,
    };

    test_verify_proof_without_context(
        ProofInstruction::VerifyBatchedGroupedCiphertext2HandlesValidity,
        &success_proof_data,
        &fail_proof_data,
    );

    test_verify_proof_with_context(
        ProofInstruction::VerifyBatchedGroupedCiphertext2HandlesValidity,
        size_of::<ProofContextState<BatchedGroupedCiphertext2HandlesValidityProofContext>>(),
        &success_proof_data,
        &fail_proof_data,
    );

    test_verify_proof_from_account_with_context(
        ProofInstruction::VerifyBatchedGroupedCiphertext2HandlesValidity,
        size_of::<ProofContextState<BatchedGroupedCiphertext2HandlesValidityProofContext>>(),
        &success_proof_data,
        &fail_proof_data,
    );

    test_close_context_state(
        ProofInstruction::VerifyBatchedGroupedCiphertext2HandlesValidity,
        size_of::<ProofContextState<BatchedGroupedCiphertext2HandlesValidityProofContext>>(),
        &success_proof_data,
    );
}

#[test]
fn test_grouped_ciphertext_3_handles_validity() {
    let source_keypair = ElGamalKeypair::new_rand();
    let source_pubkey = source_keypair.pubkey();

    let destination_keypair = ElGamalKeypair::new_rand();
    let destination_pubkey = destination_keypair.pubkey();

    let auditor_keypair = ElGamalKeypair::new_rand();
    let auditor_pubkey = auditor_keypair.pubkey();

    let amount: u64 = 55;
    let opening = PedersenOpening::new_rand();
    let grouped_ciphertext = GroupedElGamal::encrypt_with(
        [source_pubkey, destination_pubkey, auditor_pubkey],
        amount,
        &opening,
    );

    let success_proof_data = build_grouped_ciphertext_3_handles_validity_proof_data(
        source_pubkey,
        destination_pubkey,
        auditor_pubkey,
        &grouped_ciphertext,
        amount,
        &opening,
    )
    .unwrap();

    let mut fail_proof_context = success_proof_data.context;
    fail_proof_context.first_pubkey = ElGamalPubkey::default().into();
    let fail_proof_data = GroupedCiphertext3HandlesValidityProofData {
        context: fail_proof_context,
        proof: success_proof_data.proof,
    };

    test_verify_proof_without_context(
        ProofInstruction::VerifyGroupedCiphertext3HandlesValidity,
        &success_proof_data,
        &fail_proof_data,
    );

    test_verify_proof_with_context(
        ProofInstruction::VerifyGroupedCiphertext3HandlesValidity,
        size_of::<ProofContextState<GroupedCiphertext3HandlesValidityProofContext>>(),
        &success_proof_data,
        &fail_proof_data,
    );

    test_close_context_state(
        ProofInstruction::VerifyGroupedCiphertext3HandlesValidity,
        size_of::<ProofContextState<GroupedCiphertext3HandlesValidityProofContext>>(),
        &success_proof_data,
    );
}

#[test]
fn test_batched_grouped_ciphertext_3_handles_validity() {
    let source_keypair = ElGamalKeypair::new_rand();
    let source_pubkey = source_keypair.pubkey();

    let destination_keypair = ElGamalKeypair::new_rand();
    let destination_pubkey = destination_keypair.pubkey();

    let auditor_keypair = ElGamalKeypair::new_rand();
    let auditor_pubkey = auditor_keypair.pubkey();

    let amount_lo: u64 = 55;
    let amount_hi: u64 = 22;

    let opening_lo = PedersenOpening::new_rand();
    let opening_hi = PedersenOpening::new_rand();

    let grouped_ciphertext_lo = GroupedElGamal::encrypt_with(
        [source_pubkey, destination_pubkey, auditor_pubkey],
        amount_lo,
        &opening_lo,
    );
    let grouped_ciphertext_hi = GroupedElGamal::encrypt_with(
        [source_pubkey, destination_pubkey, auditor_pubkey],
        amount_hi,
        &opening_hi,
    );

    let success_proof_data = build_batched_grouped_ciphertext_3_handles_validity_proof_data(
        source_pubkey,
        destination_pubkey,
        auditor_pubkey,
        &grouped_ciphertext_lo,
        &grouped_ciphertext_hi,
        amount_lo,
        amount_hi,
        &opening_lo,
        &opening_hi,
    )
    .unwrap();

    let mut fail_proof_context = success_proof_data.context;
    fail_proof_context.first_pubkey = ElGamalPubkey::default().into();
    let fail_proof_data = BatchedGroupedCiphertext3HandlesValidityProofData {
        context: fail_proof_context,
        proof: success_proof_data.proof,
    };

    test_verify_proof_without_context(
        ProofInstruction::VerifyBatchedGroupedCiphertext3HandlesValidity,
        &success_proof_data,
        &fail_proof_data,
    );

    test_verify_proof_with_context(
        ProofInstruction::VerifyBatchedGroupedCiphertext3HandlesValidity,
        size_of::<ProofContextState<BatchedGroupedCiphertext3HandlesValidityProofContext>>(),
        &success_proof_data,
        &fail_proof_data,
    );

    test_close_context_state(
        ProofInstruction::VerifyBatchedGroupedCiphertext3HandlesValidity,
        size_of::<ProofContextState<BatchedGroupedCiphertext3HandlesValidityProofContext>>(),
        &success_proof_data,
    );
}

fn test_verify_proof_without_context<T, U>(
    proof_instruction: ProofInstruction,
    success_proof_data: &T,
    fail_proof_data: &T,
) where
    T: Pod + ZkProofData<U>,
    U: Pod,
{
    let success_proof_account = Pubkey::new_unique();
    let fail_proof_account = Pubkey::new_unique();
    let accounts = vec![
        (
            success_proof_account,
            Account {
                lamports: 1_000_000_000,
                data: bytes_of(success_proof_data).to_vec(),
                owner: Pubkey::new_unique(),
                ..Account::default()
            },
        ),
        (
            fail_proof_account,
            Account {
                lamports: 1_000_000_000,
                data: bytes_of(fail_proof_data).to_vec(),
                owner: Pubkey::new_unique(),
                ..Account::default()
            },
        ),
    ];

    // verify a valid proof (wihtout creating a context account)
    process_instruction(
        proof_instruction.encode_verify_proof(None, success_proof_data),
        vec![],
        Ok(()),
    );

    // try to verify an invalid proof (without creating a context account)
    process_instruction(
        proof_instruction.encode_verify_proof(None, fail_proof_data),
        vec![],
        Err(InstructionError::InvalidInstructionData),
    );

    // try to verify a valid proof, but with a wrong proof type
    for wrong_instruction_type in VERIFY_INSTRUCTION_TYPES {
        if proof_instruction == wrong_instruction_type {
            continue;
        }

        process_instruction(
            wrong_instruction_type.encode_verify_proof(None, success_proof_data),
            vec![],
            Err(InstructionError::InvalidInstructionData),
        );
    }

    // verify a valid proof from an account
    process_instruction(
        proof_instruction.encode_verify_proof_from_account(None, &success_proof_account, 0),
        accounts.clone(),
        Ok(()),
    );

    // try to verify an invalid proof from an account
    process_instruction(
        proof_instruction.encode_verify_proof_from_account(None, &fail_proof_account, 0),
        accounts,
        Err(InstructionError::InvalidInstructionData),
    );
}

fn test_verify_proof_with_context<T, U>(
    instruction_type: ProofInstruction,
    space: usize,
    success_proof_data: &T,
    fail_proof_data: &T,
) where
    T: Pod + ZkProofData<U>,
    U: Pod,
{
    let rent = Rent::default();

    let context_state_account = Pubkey::new_unique();
    let context_state_authority = Pubkey::new_unique();

    let context_state_info = ContextStateInfo {
        context_state_account: &context_state_account,
        context_state_authority: &context_state_authority,
    };

    let accounts = vec![(
        context_state_account,
        Account::new_with_data(
            rent.minimum_balance(space),
            vec![0; space],
            &solana_zk_elgamal_proof_interface::id(),
        ),
    )];

    // try to create proof context state with an invalid proof
    process_instruction(
        instruction_type.encode_verify_proof(Some(context_state_info), fail_proof_data),
        accounts.clone(),
        Err(InstructionError::InvalidInstructionData),
    );

    // try to create proof context state with incorrect account data length
    process_instruction(
        instruction_type.encode_verify_proof(Some(context_state_info), success_proof_data),
        vec![(
            context_state_account,
            Account::new_with_data(
                rent.minimum_balance(space),
                vec![0; space.checked_sub(1).unwrap()],
                &solana_zk_elgamal_proof_interface::id(),
            ),
        )],
        Err(InstructionError::InvalidAccountData),
    );

    // try to create proof context state with an invalid `ProofType`
    for wrong_instruction_type in VERIFY_INSTRUCTION_TYPES {
        if instruction_type == wrong_instruction_type {
            continue;
        }

        process_instruction(
            wrong_instruction_type
                .encode_verify_proof(Some(context_state_info), success_proof_data),
            accounts.clone(),
            Err(InstructionError::InvalidInstructionData),
        );
    }

    // successfully create a proof context state
    let accounts = process_instruction(
        instruction_type.encode_verify_proof(Some(context_state_info), success_proof_data),
        accounts,
        Ok(()),
    );

    // try overwriting the context state
    process_instruction(
        instruction_type.encode_verify_proof(Some(context_state_info), success_proof_data),
        accounts,
        Err(InstructionError::AccountAlreadyInitialized),
    );

    // self-owned context state account
    let context_state_account_and_authority = Pubkey::new_unique();
    let context_state_info = ContextStateInfo {
        context_state_account: &context_state_account_and_authority,
        context_state_authority: &context_state_account_and_authority,
    };

    process_instruction(
        instruction_type.encode_verify_proof(Some(context_state_info), success_proof_data),
        vec![(
            context_state_account_and_authority,
            Account::new_with_data(
                rent.minimum_balance(space),
                vec![0; space],
                &solana_zk_elgamal_proof_interface::id(),
            ),
        )],
        Ok(()),
    );
}

fn test_verify_proof_from_account_with_context<T, U>(
    instruction_type: ProofInstruction,
    space: usize,
    success_proof_data: &T,
    fail_proof_data: &T,
) where
    T: Pod + ZkProofData<U>,
    U: Pod,
{
    let rent = Rent::default();

    let success_proof_account = Pubkey::new_unique();
    let fail_proof_account = Pubkey::new_unique();

    let context_state_account = Pubkey::new_unique();
    let context_state_authority = Pubkey::new_unique();

    let context_state_info = ContextStateInfo {
        context_state_account: &context_state_account,
        context_state_authority: &context_state_authority,
    };

    let accounts = vec![
        (
            success_proof_account,
            Account {
                lamports: 1_000_000_000,
                data: bytes_of(success_proof_data).to_vec(),
                owner: Pubkey::new_unique(),
                ..Account::default()
            },
        ),
        (
            fail_proof_account,
            Account {
                lamports: 1_000_000_000,
                data: bytes_of(fail_proof_data).to_vec(),
                owner: Pubkey::new_unique(),
                ..Account::default()
            },
        ),
        (
            context_state_account,
            Account::new_with_data(
                rent.minimum_balance(space),
                vec![0; space],
                &solana_zk_elgamal_proof_interface::id(),
            ),
        ),
    ];

    // try to create proof context state with an invalid proof
    process_instruction(
        instruction_type.encode_verify_proof_from_account(
            Some(context_state_info),
            &fail_proof_account,
            0,
        ),
        accounts.clone(),
        Err(InstructionError::InvalidInstructionData),
    );

    // successfully create a proof context state
    let mut accounts = process_instruction(
        instruction_type.encode_verify_proof_from_account(
            Some(context_state_info),
            &success_proof_account,
            0,
        ),
        accounts,
        Ok(()),
    );

    // try overwriting the context state
    process_instruction(
        instruction_type.encode_verify_proof_from_account(
            Some(context_state_info),
            &success_proof_account,
            0,
        ),
        accounts.clone(),
        Err(InstructionError::AccountAlreadyInitialized),
    );

    // self-owned context state account
    let context_state_account_and_authority = Pubkey::new_unique();
    let context_state_info = ContextStateInfo {
        context_state_account: &context_state_account_and_authority,
        context_state_authority: &context_state_account_and_authority,
    };

    accounts.push((
        context_state_account_and_authority,
        Account::new_with_data(
            rent.minimum_balance(space),
            vec![0; space],
            &solana_zk_elgamal_proof_interface::id(),
        ),
    ));
    process_instruction(
        instruction_type.encode_verify_proof_from_account(
            Some(context_state_info),
            &success_proof_account,
            0,
        ),
        accounts,
        Ok(()),
    );
}

fn test_close_context_state<T, U>(
    instruction_type: ProofInstruction,
    space: usize,
    success_proof_data: &T,
) where
    T: Pod + ZkProofData<U>,
    U: Pod,
{
    let rent = Rent::default();

    let context_state_account = Pubkey::new_unique();
    let context_state_authority = Pubkey::new_unique();

    let context_state_info = ContextStateInfo {
        context_state_account: &context_state_account,
        context_state_authority: &context_state_authority,
    };

    let destination_account = Pubkey::new_unique();

    // create a proof context state
    let accounts = process_instruction(
        instruction_type.encode_verify_proof(Some(context_state_info), success_proof_data),
        vec![(
            context_state_account,
            Account::new_with_data(
                rent.minimum_balance(space),
                vec![0; space],
                &solana_zk_elgamal_proof_interface::id(),
            ),
        )],
        Ok(()),
    );

    // try to close context state with incorrect authority
    let incorrect_authority = Pubkey::new_unique();
    process_instruction(
        close_context_state(
            ContextStateInfo {
                context_state_account: &context_state_account,
                context_state_authority: &incorrect_authority,
            },
            &destination_account,
        ),
        accounts.clone(),
        Err(InstructionError::InvalidAccountOwner),
    );

    // successfully close proof context state
    let accounts = process_instruction(
        close_context_state(
            ContextStateInfo {
                context_state_account: &context_state_account,
                context_state_authority: &context_state_authority,
            },
            &destination_account,
        ),
        accounts,
        Ok(()),
    );
    let (_, closed_account) = accounts
        .iter()
        .find(|(address, _)| *address == context_state_account)
        .unwrap();
    assert_eq!(closed_account.lamports, 0);

    // create a proof context state without depositing rent
    let accounts = process_instruction(
        instruction_type.encode_verify_proof(Some(context_state_info), success_proof_data),
        vec![(
            context_state_account,
            Account::new_with_data(0, vec![0; space], &solana_zk_elgamal_proof_interface::id()),
        )],
        Ok(()),
    );

    // close proof context state that holds no lamports
    process_instruction(
        close_context_state(
            ContextStateInfo {
                context_state_account: &context_state_account,
                context_state_authority: &context_state_authority,
            },
            &destination_account,
        ),
        accounts.clone(),
        Ok(()),
    );

    // close proof context state with owner as destination
    process_instruction(
        close_context_state(
            ContextStateInfo {
                context_state_account: &context_state_account,
                context_state_authority: &context_state_authority,
            },
            &context_state_authority,
        ),
        accounts.clone(),
        Ok(()),
    );

    // try close account with itself as destination
    process_instruction(
        close_context_state(
            ContextStateInfo {
                context_state_account: &context_state_account,
                context_state_authority: &context_state_authority,
            },
            &context_state_account,
        ),
        accounts,
        Err(InstructionError::InvalidInstructionData),
    );

    // close self-owned proof context accounts
    let context_state_account_and_authority = Pubkey::new_unique();
    let context_state_info = ContextStateInfo {
        context_state_account: &context_state_account_and_authority,
        context_state_authority: &context_state_account_and_authority,
    };

    let accounts = process_instruction(
        instruction_type.encode_verify_proof(Some(context_state_info), success_proof_data),
        vec![(
            context_state_account_and_authority,
            Account::new_with_data(0, vec![0; space], &solana_zk_elgamal_proof_interface::id()),
        )],
        Ok(()),
    );
    process_instruction(
        close_context_state(context_state_info, &context_state_account),
        accounts,
        Ok(()),
    );
}
