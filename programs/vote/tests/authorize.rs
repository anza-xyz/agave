use {
    common::{
        VoteProgramFeatures, create_default_clock_account, create_sysvar_account,
        create_test_account, deserialize_vote_state_for_test,
        process_instruction_with_conformance_harness,
        process_instruction_with_conformance_harness_and_cu_check,
    },
    solana_account::{Account, ReadableAccount, state_traits::StateMutWincode as _},
    solana_clock::{Clock, Epoch},
    solana_instruction::{AccountMeta, Instruction},
    solana_instruction_error::InstructionError,
    solana_pubkey::Pubkey,
    solana_rent::Rent,
    solana_sdk_ids::sysvar,
    solana_vote_interface::state::{
        BLS_PROOF_OF_POSSESSION_COMPRESSED_SIZE, BLS_PUBLIC_KEY_COMPRESSED_SIZE, VoterWithBLSArgs,
    },
    solana_vote_program::{
        id,
        vote_error::VoteError,
        vote_instruction::{VoteInstruction, authorize_checked},
        vote_processor::{
            BLS_PROOF_OF_POSSESSION_VERIFICATION_COMPUTE_UNITS, DEFAULT_COMPUTE_UNITS,
        },
        vote_state::{
            VoteAuthorize, VoteInit, VoteStateV4, VoteStateVersions,
            create_bls_pubkey_and_proof_of_possession,
        },
    },
};

mod common;

fn create_default_account() -> Account {
    Account::empty(0, &Pubkey::new_unique())
}

/// Create a V4 vote account with `bls_pubkey_compressed: None`, mirroring
/// what an account looks like after `InitializeAccount` (the v1
/// instruction) but before any BLS pubkey has been registered.
fn create_test_account_no_bls_key() -> (Pubkey, Account) {
    let vote_pubkey = solana_pubkey::new_rand();
    let account =
        create_test_account_no_bls_key_with_authorized(&vote_pubkey, &vote_pubkey, &vote_pubkey);
    (vote_pubkey, account)
}

/// Like `create_test_account_no_bls_key`, with the given authorities.
fn create_test_account_no_bls_key_with_authorized(
    vote_pubkey: &Pubkey,
    authorized_voter: &Pubkey,
    authorized_withdrawer: &Pubkey,
) -> Account {
    let rent = Rent::default();
    let node_pubkey = solana_pubkey::new_rand();
    let balance = rent.minimum_balance(VoteStateV4::size_of());

    let vote_state = VoteStateV4::new_with_defaults(
        vote_pubkey,
        &VoteInit {
            node_pubkey,
            authorized_voter: *authorized_voter,
            authorized_withdrawer: *authorized_withdrawer,
            commission: 0,
        },
        &Clock::default(),
    );
    Account::new_data_with_space(
        balance,
        &VoteStateVersions::V4(Box::new(vote_state)),
        VoteStateV4::size_of(),
        &id(),
    )
    .unwrap()
}

/// The authorized voters stored in a vote account, by epoch.
fn get_authorized_voters(vote_pubkey: &Pubkey, vote_account: &Account) -> Vec<(Epoch, Pubkey)> {
    deserialize_vote_state_for_test(vote_account.data(), vote_pubkey)
        .as_ref_v4()
        .authorized_voters
        .iter()
        .map(|(epoch, voter)| (*epoch, *voter))
        .collect()
}

/// Authorize `new_voter` from `current_epoch`. `signer` may be the vote
/// account itself, another key (passed as an extra signing account), or no
/// one. `Authorize` targets `leader_schedule_epoch + 1`, so the clock is set
/// to reach `target_epoch`.
fn process_authorize_voter(
    vote_pubkey: Pubkey,
    vote_account: Account,
    signer: Option<Pubkey>,
    new_voter: Pubkey,
    current_epoch: Epoch,
    target_epoch: Epoch,
    expected_result: Result<(), InstructionError>,
) -> Account {
    let clock = Clock {
        epoch: current_epoch,
        leader_schedule_epoch: target_epoch.checked_sub(1).unwrap(),
        ..Clock::default()
    };
    let mut instruction_accounts = vec![
        AccountMeta::new(vote_pubkey, signer == Some(vote_pubkey)),
        AccountMeta::new_readonly(sysvar::clock::id(), false),
    ];
    let mut transaction_accounts = vec![
        (vote_pubkey, vote_account),
        (sysvar::clock::id(), create_sysvar_account(&clock)),
    ];
    if let Some(signer) = signer.filter(|signer| *signer != vote_pubkey) {
        instruction_accounts.push(AccountMeta::new_readonly(signer, true));
        transaction_accounts.push((signer, Account::default()));
    }
    let accounts = process_instruction_with_conformance_harness(
        VoteProgramFeatures::default(),
        Instruction::new_with_bytes(
            id(),
            &wincode::serialize(&VoteInstruction::Authorize(new_voter, VoteAuthorize::Voter))
                .unwrap(),
            instruction_accounts,
        ),
        transaction_accounts,
        expected_result,
    );
    accounts[0].1.clone()
}

#[test]
fn test_authorize_voter() {
    let (vote_pubkey, vote_account) = create_test_account_no_bls_key();
    let authorized_voter_pubkey = Pubkey::new_unique();

    // Fail - unsigned.
    process_authorize_voter(
        vote_pubkey,
        vote_account.clone(),
        None,
        authorized_voter_pubkey,
        1,
        3,
        Err(InstructionError::MissingRequiredSignature),
    );

    // Success.
    let vote_account = process_authorize_voter(
        vote_pubkey,
        vote_account,
        Some(vote_pubkey),
        authorized_voter_pubkey,
        1,
        3,
        Ok(()),
    );

    // Fail - voter already set for the target epoch.
    process_authorize_voter(
        vote_pubkey,
        vote_account.clone(),
        Some(vote_pubkey),
        authorized_voter_pubkey,
        1,
        3,
        Err(VoteError::TooSoonToReauthorize.into()),
    );

    // Success - the new voter takes effect at epoch 3 and can authorize
    // itself.
    process_authorize_voter(
        vote_pubkey,
        vote_account,
        Some(authorized_voter_pubkey),
        authorized_voter_pubkey,
        3,
        5,
        Ok(()),
    );
}

#[test]
fn test_authorize_voter_rotation() {
    let (vote_pubkey, vote_account) = create_test_account_no_bls_key();
    let original_voter = vote_pubkey;
    let epoch_offset = 15;

    let new_voter = Pubkey::new_unique();
    let vote_account = process_authorize_voter(
        vote_pubkey,
        vote_account,
        Some(vote_pubkey),
        new_voter,
        0,
        epoch_offset,
        Ok(()),
    );

    // Fail - voter already set for the target epoch.
    process_authorize_voter(
        vote_pubkey,
        vote_account.clone(),
        Some(vote_pubkey),
        new_voter,
        0,
        epoch_offset,
        Err(VoteError::TooSoonToReauthorize.into()),
    );

    // Setting the same voter again for a later epoch succeeds.
    let vote_account = process_authorize_voter(
        vote_pubkey,
        vote_account,
        Some(vote_pubkey),
        new_voter,
        2,
        2 + epoch_offset,
        Ok(()),
    );

    let new_voter2 = Pubkey::new_unique();
    let vote_account = process_authorize_voter(
        vote_pubkey,
        vote_account,
        Some(vote_pubkey),
        new_voter2,
        3,
        3 + epoch_offset,
        Ok(()),
    );

    let new_voter3 = Pubkey::new_unique();
    let vote_account = process_authorize_voter(
        vote_pubkey,
        vote_account,
        Some(vote_pubkey),
        new_voter3,
        6,
        6 + epoch_offset,
        Ok(()),
    );

    // Rotate back to the original voter.
    let vote_account = process_authorize_voter(
        vote_pubkey,
        vote_account,
        Some(vote_pubkey),
        original_voter,
        9,
        9 + epoch_offset,
        Ok(()),
    );

    let vote_state = deserialize_vote_state_for_test(vote_account.data(), &vote_pubkey);
    let authorized_voters = &vote_state.as_ref_v4().authorized_voters;
    for epoch in 9..epoch_offset {
        assert_eq!(
            authorized_voters.get_authorized_voter(epoch),
            Some(original_voter)
        );
    }
    for epoch in epoch_offset..3 + epoch_offset {
        assert_eq!(
            authorized_voters.get_authorized_voter(epoch),
            Some(new_voter)
        );
    }
    for epoch in 3 + epoch_offset..6 + epoch_offset {
        assert_eq!(
            authorized_voters.get_authorized_voter(epoch),
            Some(new_voter2)
        );
    }
    for epoch in 6 + epoch_offset..9 + epoch_offset {
        assert_eq!(
            authorized_voters.get_authorized_voter(epoch),
            Some(new_voter3)
        );
    }
    for epoch in 9 + epoch_offset..=10 + epoch_offset {
        assert_eq!(
            authorized_voters.get_authorized_voter(epoch),
            Some(original_voter)
        );
    }

    // A voter may be scheduled for an epoch earlier than an existing one.
    {
        let (vote_pubkey, vote_account) = create_test_account_no_bls_key();
        let voter_a = Pubkey::new_unique();
        let voter_b = Pubkey::new_unique();

        let vote_account = process_authorize_voter(
            vote_pubkey,
            vote_account,
            Some(vote_pubkey),
            voter_a,
            0,
            10,
            Ok(()),
        );
        let vote_account = process_authorize_voter(
            vote_pubkey,
            vote_account,
            Some(vote_pubkey),
            voter_b,
            0,
            5,
            Ok(()),
        );

        let vote_state = deserialize_vote_state_for_test(vote_account.data(), &vote_pubkey);
        let authorized_voters = &vote_state.as_ref_v4().authorized_voters;
        assert_eq!(authorized_voters.get_authorized_voter(5), Some(voter_b));
        assert_eq!(authorized_voters.get_authorized_voter(10), Some(voter_a));
    }
}

#[test]
fn test_authorized_voter_is_locked_within_epoch() {
    let (vote_pubkey, vote_account) = create_test_account_no_bls_key();
    let original_voter = vote_pubkey;
    let new_voter = Pubkey::new_unique();

    // Fail - the current epoch's voter is locked, even if none has been
    // explicitly set for it.
    let failed_vote_account = process_authorize_voter(
        vote_pubkey,
        vote_account.clone(),
        Some(vote_pubkey),
        new_voter,
        1,
        1,
        Err(VoteError::TooSoonToReauthorize.into()),
    );
    let vote_state = deserialize_vote_state_for_test(failed_vote_account.data(), &vote_pubkey);
    assert_eq!(
        vote_state
            .as_ref_v4()
            .authorized_voters
            .get_authorized_voter(1),
        Some(original_voter)
    );

    // Success - a future epoch is not locked.
    let vote_account = process_authorize_voter(
        vote_pubkey,
        vote_account,
        Some(vote_pubkey),
        new_voter,
        1,
        2,
        Ok(()),
    );

    // Fail - the current epoch's voter is locked, even if it was only
    // carried forward from an earlier epoch.
    let failed_vote_account = process_authorize_voter(
        vote_pubkey,
        vote_account,
        Some(vote_pubkey),
        original_voter,
        3,
        3,
        Err(VoteError::TooSoonToReauthorize.into()),
    );
    let vote_state = deserialize_vote_state_for_test(failed_vote_account.data(), &vote_pubkey);
    assert_eq!(
        vote_state
            .as_ref_v4()
            .authorized_voters
            .get_authorized_voter(3),
        Some(new_voter)
    );
}

#[test]
fn test_authorize_voter_carry_forward_and_purge_v4() {
    let vote_pubkey = Pubkey::new_unique();
    let original_voter = Pubkey::new_unique();
    let new_voter = Pubkey::new_unique();
    let vote_account = create_test_account_no_bls_key_with_authorized(
        &vote_pubkey,
        &original_voter,
        &Pubkey::new_unique(),
    );
    assert_eq!(
        get_authorized_voters(&vote_pubkey, &vote_account),
        vec![(0, original_voter)]
    );

    // Fail - not signed by the epoch's authorized voter.
    process_authorize_voter(
        vote_pubkey,
        vote_account.clone(),
        Some(Pubkey::new_unique()),
        original_voter,
        5,
        7,
        Err(InstructionError::MissingRequiredSignature),
    );

    // Success - the original voter carries forward into epoch 5 and is
    // cached there, and entries before epoch 4 are purged.
    let vote_account = process_authorize_voter(
        vote_pubkey,
        vote_account,
        Some(original_voter),
        original_voter,
        5,
        7,
        Ok(()),
    );
    assert_eq!(
        get_authorized_voters(&vote_pubkey, &vote_account),
        vec![(5, original_voter), (7, original_voter)]
    );

    // Success - SIMD-0185: the previous epoch's entry is retained.
    let vote_account = process_authorize_voter(
        vote_pubkey,
        vote_account,
        Some(original_voter),
        original_voter,
        6,
        8,
        Ok(()),
    );
    assert_eq!(
        get_authorized_voters(&vote_pubkey, &vote_account),
        vec![
            (5, original_voter),
            (6, original_voter),
            (7, original_voter),
            (8, original_voter),
        ]
    );

    // Success - schedule a new voter for epoch 9.
    let vote_account = process_authorize_voter(
        vote_pubkey,
        vote_account,
        Some(original_voter),
        new_voter,
        7,
        9,
        Ok(()),
    );
    assert_eq!(
        get_authorized_voters(&vote_pubkey, &vote_account),
        vec![
            (6, original_voter),
            (7, original_voter),
            (8, original_voter),
            (9, new_voter),
        ]
    );

    // Fail - the original voter is no longer authorized in epoch 9.
    process_authorize_voter(
        vote_pubkey,
        vote_account.clone(),
        Some(original_voter),
        new_voter,
        9,
        11,
        Err(InstructionError::MissingRequiredSignature),
    );

    // Success - the new voter is authorized in epoch 9.
    let vote_account = process_authorize_voter(
        vote_pubkey,
        vote_account,
        Some(new_voter),
        new_voter,
        9,
        11,
        Ok(()),
    );
    assert_eq!(
        get_authorized_voters(&vote_pubkey, &vote_account),
        vec![(8, original_voter), (9, new_voter), (11, new_voter)]
    );

    // Success - skipping ahead retains only the current epoch's entry and
    // the newly scheduled one.
    let vote_account = process_authorize_voter(
        vote_pubkey,
        vote_account,
        Some(new_voter),
        new_voter,
        15,
        17,
        Ok(()),
    );
    assert_eq!(
        get_authorized_voters(&vote_pubkey, &vote_account),
        vec![(15, new_voter), (17, new_voter)]
    );
}

#[test]
fn test_authorize_voter_purge_boundary_v4() {
    let vote_pubkey = Pubkey::new_unique();
    let original_voter = Pubkey::new_unique();
    let voter_10 = Pubkey::new_unique();
    let voter_15 = Pubkey::new_unique();
    let vote_account = create_test_account_no_bls_key_with_authorized(
        &vote_pubkey,
        &original_voter,
        &Pubkey::new_unique(),
    );

    let vote_account = process_authorize_voter(
        vote_pubkey,
        vote_account,
        Some(original_voter),
        voter_10,
        0,
        10,
        Ok(()),
    );
    let vote_account = process_authorize_voter(
        vote_pubkey,
        vote_account,
        Some(original_voter),
        voter_15,
        0,
        15,
        Ok(()),
    );
    assert_eq!(
        get_authorized_voters(&vote_pubkey, &vote_account),
        vec![(0, original_voter), (10, voter_10), (15, voter_15)]
    );

    // Fail - the epoch 15 voter is not yet authorized in epoch 11.
    process_authorize_voter(
        vote_pubkey,
        vote_account.clone(),
        Some(voter_15),
        original_voter,
        11,
        13,
        Err(InstructionError::MissingRequiredSignature),
    );

    // Success - SIMD-0185: at epoch 11, entries before epoch 10 are purged
    // and the epoch 10 entry is retained.
    let vote_account = process_authorize_voter(
        vote_pubkey,
        vote_account,
        Some(voter_10),
        original_voter,
        11,
        13,
        Ok(()),
    );
    assert_eq!(
        get_authorized_voters(&vote_pubkey, &vote_account),
        vec![
            (10, voter_10),
            (11, voter_10),
            (13, original_voter),
            (15, voter_15),
        ]
    );
}

#[test]
fn test_authorize_voter_with_bls() {
    agave_logger::setup();
    let (vote_pubkey, vote_account) = create_test_account();
    let authorized_voter_pubkey = solana_pubkey::new_rand();
    let clock = Clock {
        epoch: 1,
        leader_schedule_epoch: 2,
        ..Clock::default()
    };
    let clock_account = create_sysvar_account(&clock);
    let (bls_pubkey, bls_proof_of_possession) =
        create_bls_pubkey_and_proof_of_possession(&vote_pubkey);
    let instruction_data = wincode::serialize(&VoteInstruction::Authorize(
        authorized_voter_pubkey,
        VoteAuthorize::VoterWithBLS(VoterWithBLSArgs {
            bls_pubkey,
            bls_proof_of_possession,
        }),
    ))
    .unwrap();

    let mut transaction_accounts = vec![
        (vote_pubkey, vote_account.clone()),
        (sysvar::clock::id(), clock_account.clone()),
        (authorized_voter_pubkey, Account::default()),
    ];
    let mut instruction_accounts = vec![
        AccountMeta {
            pubkey: vote_pubkey,
            is_signer: true,
            is_writable: true,
        },
        AccountMeta {
            pubkey: sysvar::clock::id(),
            is_signer: false,
            is_writable: false,
        },
    ];

    let features = VoteProgramFeatures::default();

    // Legacy authorization is accepted when the account has no BLS key.
    let (new_vote_pubkey, vote_account_no_bls_key) = create_test_account_no_bls_key();
    let new_authorized_voter_pubkey = solana_pubkey::new_rand();
    let old_instruction_data = wincode::serialize(&VoteInstruction::Authorize(
        new_authorized_voter_pubkey,
        VoteAuthorize::Voter,
    ))
    .unwrap();
    process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(
            id(),
            &old_instruction_data,
            vec![
                AccountMeta {
                    pubkey: new_vote_pubkey,
                    is_signer: true,
                    is_writable: true,
                },
                AccountMeta {
                    pubkey: sysvar::clock::id(),
                    is_signer: false,
                    is_writable: false,
                },
            ],
        ),
        vec![
            (new_vote_pubkey, vote_account_no_bls_key),
            (sysvar::clock::id(), clock_account.clone()),
            (new_authorized_voter_pubkey, Account::default()),
        ],
        Ok(()),
    );
    // However, once the BLS key is set, the old instruction should be rejected
    let (new_vote_pubkey, vote_account_with_bls_key) = create_test_account();
    let new_authorized_voter_pubkey = solana_pubkey::new_rand();
    let old_instruction_data = wincode::serialize(&VoteInstruction::Authorize(
        new_authorized_voter_pubkey,
        VoteAuthorize::Voter,
    ))
    .unwrap();
    process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(
            id(),
            &old_instruction_data,
            vec![
                AccountMeta {
                    pubkey: new_vote_pubkey,
                    is_signer: true,
                    is_writable: true,
                },
                AccountMeta {
                    pubkey: sysvar::clock::id(),
                    is_signer: false,
                    is_writable: false,
                },
            ],
        ),
        vec![
            (new_vote_pubkey, vote_account_with_bls_key),
            (sysvar::clock::id(), clock_account),
            (new_authorized_voter_pubkey, Account::default()),
        ],
        Err(InstructionError::InvalidInstructionData),
    );

    // should fail, unsigned
    instruction_accounts[0].is_signer = false;
    process_instruction_with_conformance_harness_and_cu_check(
        features,
        Instruction::new_with_bytes(id(), &instruction_data, instruction_accounts.clone()),
        transaction_accounts.clone(),
        Err(InstructionError::MissingRequiredSignature),
        DEFAULT_COMPUTE_UNITS + BLS_PROOF_OF_POSSESSION_VERIFICATION_COMPUTE_UNITS,
    );
    instruction_accounts[0].is_signer = true;

    // should pass
    let accounts = process_instruction_with_conformance_harness_and_cu_check(
        features,
        Instruction::new_with_bytes(id(), &instruction_data, instruction_accounts.clone()),
        transaction_accounts.clone(),
        Ok(()),
        DEFAULT_COMPUTE_UNITS + BLS_PROOF_OF_POSSESSION_VERIFICATION_COMPUTE_UNITS,
    );
    let vote_state = deserialize_vote_state_for_test(accounts[0].1.data(), &vote_pubkey);
    assert_eq!(
        vote_state.as_ref_v4().bls_pubkey_compressed,
        Some(bls_pubkey)
    );

    // should fail, already set an authorized voter earlier for leader_schedule_epoch == 2
    transaction_accounts[0] = (vote_pubkey, accounts[0].1.clone());
    process_instruction_with_conformance_harness_and_cu_check(
        features,
        Instruction::new_with_bytes(id(), &instruction_data, instruction_accounts.clone()),
        transaction_accounts.clone(),
        Err(VoteError::TooSoonToReauthorize.into()),
        DEFAULT_COMPUTE_UNITS + BLS_PROOF_OF_POSSESSION_VERIFICATION_COMPUTE_UNITS,
    );

    // should pass, verify authorized_voter_pubkey can authorize authorized_voter_pubkey
    // while rotating to a new BLS pubkey
    let (new_bls_pubkey, new_bls_proof_of_possession) =
        create_bls_pubkey_and_proof_of_possession(&vote_pubkey);
    let instruction_data = wincode::serialize(&VoteInstruction::Authorize(
        authorized_voter_pubkey,
        VoteAuthorize::VoterWithBLS(VoterWithBLSArgs {
            bls_pubkey: new_bls_pubkey,
            bls_proof_of_possession: new_bls_proof_of_possession,
        }),
    ))
    .unwrap();
    instruction_accounts[0].is_signer = false;
    instruction_accounts.push(AccountMeta {
        pubkey: authorized_voter_pubkey,
        is_signer: true,
        is_writable: false,
    });
    let clock = Clock {
        // The authorized voter was set when leader_schedule_epoch == 2, so will
        // take effect when epoch == 3
        epoch: 3,
        leader_schedule_epoch: 4,
        ..Clock::default()
    };
    let clock_account = create_sysvar_account(&clock);
    transaction_accounts[1] = (sysvar::clock::id(), clock_account);
    let accounts = process_instruction_with_conformance_harness_and_cu_check(
        features,
        Instruction::new_with_bytes(id(), &instruction_data, instruction_accounts.clone()),
        transaction_accounts.clone(),
        Ok(()),
        DEFAULT_COMPUTE_UNITS + BLS_PROOF_OF_POSSESSION_VERIFICATION_COMPUTE_UNITS,
    );
    let vote_state = deserialize_vote_state_for_test(accounts[0].1.data(), &vote_pubkey);
    assert_eq!(
        vote_state.as_ref_v4().bls_pubkey_compressed,
        Some(new_bls_pubkey)
    );
    instruction_accounts[0].is_signer = true;
    instruction_accounts.pop();
}

#[test]
fn test_authorize_voter_with_bls_bad_proof_of_possession() {
    let (vote_pubkey, vote_account) = create_test_account();
    let authorized_voter_pubkey = solana_pubkey::new_rand();
    let clock = Clock {
        epoch: 1,
        leader_schedule_epoch: 2,
        ..Clock::default()
    };
    let clock_account = create_sysvar_account(&clock);
    let transaction_accounts = vec![
        (vote_pubkey, vote_account),
        (sysvar::clock::id(), clock_account),
        (authorized_voter_pubkey, Account::default()),
    ];
    let instruction_accounts = vec![
        AccountMeta {
            pubkey: vote_pubkey,
            is_signer: true,
            is_writable: true,
        },
        AccountMeta {
            pubkey: sysvar::clock::id(),
            is_signer: false,
            is_writable: false,
        },
    ];

    // Proof of possession verification CUs are charged even on failure.
    let fail_with_bls_args = |bls_pubkey, bls_proof_of_possession| {
        let instruction_data = wincode::serialize(&VoteInstruction::Authorize(
            authorized_voter_pubkey,
            VoteAuthorize::VoterWithBLS(VoterWithBLSArgs {
                bls_pubkey,
                bls_proof_of_possession,
            }),
        ))
        .unwrap();
        process_instruction_with_conformance_harness_and_cu_check(
            VoteProgramFeatures::default(),
            Instruction::new_with_bytes(id(), &instruction_data, instruction_accounts.clone()),
            transaction_accounts.clone(),
            Err(InstructionError::InvalidArgument),
            DEFAULT_COMPUTE_UNITS + BLS_PROOF_OF_POSSESSION_VERIFICATION_COMPUTE_UNITS,
        );
    };

    // Should fail - all-zero BLS pubkey and proof of possession.
    fail_with_bls_args(
        [0u8; BLS_PUBLIC_KEY_COMPRESSED_SIZE],
        [0u8; BLS_PROOF_OF_POSSESSION_COMPRESSED_SIZE],
    );

    // Should fail - garbage BLS pubkey and proof of possession.
    fail_with_bls_args(
        [1u8; BLS_PUBLIC_KEY_COMPRESSED_SIZE],
        [2u8; BLS_PROOF_OF_POSSESSION_COMPRESSED_SIZE],
    );

    // Should fail - random garbage BLS pubkey and proof of possession.
    fail_with_bls_args(
        [0xAB; BLS_PUBLIC_KEY_COMPRESSED_SIZE],
        [0xCD; BLS_PROOF_OF_POSSESSION_COMPRESSED_SIZE],
    );

    // Should fail - valid BLS pubkey but proof of possession for the wrong
    // vote account (replay).
    let other_vote_pubkey = Pubkey::new_unique();
    let (other_bls_pubkey, other_bls_proof_of_possession) =
        create_bls_pubkey_and_proof_of_possession(&other_vote_pubkey);
    fail_with_bls_args(other_bls_pubkey, other_bls_proof_of_possession);
}

// Tests (and essentially documents) BLS pubkey rotation characteristics
// by testing the end-to-end behavior of `Authorize::VoterWithBls` in the
// program.
//
// All rotations reuse the existing authorized voter to simulate an
// operator's desire to only change their BLS pubkey.
//
// TL;DR: Since authorized voter rotations are capped at once per epoch,
// so too are BLS pubkey rotations.
#[test]
fn test_bls_pubkey_rotation() {
    let features = VoteProgramFeatures::default();

    // Start out with no BLS pubkey set.
    // Authorized voter is already set to vote pubkey.
    let (vote_pubkey, vote_account) = create_test_account_no_bls_key();
    let new_voter = Pubkey::new_unique();
    let newer_voter = Pubkey::new_unique();

    // Two distinct BLS keypairs for rotation.
    let (bls_1, pop_1) = create_bls_pubkey_and_proof_of_possession(&vote_pubkey);
    let (bls_2, pop_2) = create_bls_pubkey_and_proof_of_possession(&vote_pubkey);

    let ix_accounts = vec![
        AccountMeta {
            pubkey: vote_pubkey,
            is_signer: true,
            is_writable: true,
        },
        AccountMeta {
            pubkey: sysvar::clock::id(),
            is_signer: false,
            is_writable: false,
        },
    ];

    // Epoch: 1
    // Leader Schedule Epoch: 2
    //   Rotation schedules for target epoch 3
    //   BLS pubkey is set immediately
    let clock_epoch_1 = create_sysvar_account(&Clock {
        epoch: 1,
        leader_schedule_epoch: 2,
        ..Clock::default()
    });
    let accounts = process_instruction_with_conformance_harness_and_cu_check(
        features,
        Instruction::new_with_bytes(
            id(),
            &wincode::serialize(&VoteInstruction::Authorize(
                new_voter,
                VoteAuthorize::VoterWithBLS(VoterWithBLSArgs {
                    bls_pubkey: bls_1,
                    bls_proof_of_possession: pop_1,
                }),
            ))
            .unwrap(),
            ix_accounts.clone(),
        ),
        vec![
            (vote_pubkey, vote_account),
            (sysvar::clock::id(), clock_epoch_1.clone()),
        ],
        Ok(()),
        DEFAULT_COMPUTE_UNITS + BLS_PROOF_OF_POSSESSION_VERIFICATION_COMPUTE_UNITS,
    );
    let v4 = deserialize_vote_state_for_test(accounts[0].1.data(), &vote_pubkey);
    assert_eq!(v4.as_ref_v4().bls_pubkey_compressed, Some(bls_1));
    assert_eq!(
        get_authorized_voters(&vote_pubkey, &accounts[0].1),
        vec![(0, vote_pubkey), (1, vote_pubkey), (3, new_voter)]
    );

    // == Same epoch again ==
    // Epoch: 1
    // Leader Schedule Epoch: 2
    //   Rotation fails with `TooSoonToReauthorize`
    //   BLS pubkey is NOT set
    //   34,500 CUs still charged
    let accounts = process_instruction_with_conformance_harness_and_cu_check(
        features,
        Instruction::new_with_bytes(
            id(),
            &wincode::serialize(&VoteInstruction::Authorize(
                newer_voter,
                VoteAuthorize::VoterWithBLS(VoterWithBLSArgs {
                    bls_pubkey: bls_2,
                    bls_proof_of_possession: pop_2,
                }),
            ))
            .unwrap(),
            ix_accounts.clone(),
        ),
        vec![
            (vote_pubkey, accounts[0].1.clone()),
            (sysvar::clock::id(), clock_epoch_1),
        ],
        Err(VoteError::TooSoonToReauthorize.into()),
        DEFAULT_COMPUTE_UNITS + BLS_PROOF_OF_POSSESSION_VERIFICATION_COMPUTE_UNITS,
    );
    let v4 = deserialize_vote_state_for_test(accounts[0].1.data(), &vote_pubkey);
    assert_eq!(v4.as_ref_v4().bls_pubkey_compressed, Some(bls_1)); // <-- Still BLS key 1
    assert_eq!(
        get_authorized_voters(&vote_pubkey, &accounts[0].1),
        vec![(0, vote_pubkey), (1, vote_pubkey), (3, new_voter)]
    );

    // == New epoch ==
    // Epoch: 2
    // Leader Schedule Epoch: 3
    //   Rotation schedules for target epoch 4
    //   BLS pubkey is set immediately
    let clock_epoch_2 = create_sysvar_account(&Clock {
        epoch: 2,
        leader_schedule_epoch: 3,
        ..Clock::default()
    });
    let accounts = process_instruction_with_conformance_harness_and_cu_check(
        features,
        Instruction::new_with_bytes(
            id(),
            &wincode::serialize(&VoteInstruction::Authorize(
                newer_voter,
                VoteAuthorize::VoterWithBLS(VoterWithBLSArgs {
                    bls_pubkey: bls_2,
                    bls_proof_of_possession: pop_2,
                }),
            ))
            .unwrap(),
            ix_accounts.clone(),
        ),
        vec![
            (vote_pubkey, accounts[0].1.clone()),
            (sysvar::clock::id(), clock_epoch_2),
        ],
        Ok(()),
        DEFAULT_COMPUTE_UNITS + BLS_PROOF_OF_POSSESSION_VERIFICATION_COMPUTE_UNITS,
    );
    let v4 = deserialize_vote_state_for_test(accounts[0].1.data(), &vote_pubkey);
    assert_eq!(v4.as_ref_v4().bls_pubkey_compressed, Some(bls_2)); // <-- Now BLS key 2
    assert_eq!(
        get_authorized_voters(&vote_pubkey, &accounts[0].1),
        vec![
            (1, vote_pubkey),
            (2, vote_pubkey),
            (3, new_voter),
            (4, newer_voter),
        ]
    );
}

#[test]
fn test_authorize_withdrawer() {
    let (vote_pubkey, vote_account) = create_test_account_no_bls_key();
    let authorized_withdrawer_pubkey = solana_pubkey::new_rand();
    let instruction_data = wincode::serialize(&VoteInstruction::Authorize(
        authorized_withdrawer_pubkey,
        VoteAuthorize::Withdrawer,
    ))
    .unwrap();
    let mut transaction_accounts = vec![
        (vote_pubkey, vote_account),
        (sysvar::clock::id(), create_default_clock_account()),
        (authorized_withdrawer_pubkey, Account::default()),
    ];
    let mut instruction_accounts = vec![
        AccountMeta {
            pubkey: vote_pubkey,
            is_signer: true,
            is_writable: true,
        },
        AccountMeta {
            pubkey: sysvar::clock::id(),
            is_signer: false,
            is_writable: false,
        },
    ];

    let features = VoteProgramFeatures {
        ..Default::default()
    };

    // should fail, unsigned
    instruction_accounts[0].is_signer = false;
    process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(id(), &instruction_data, instruction_accounts.clone()),
        transaction_accounts.clone(),
        Err(InstructionError::MissingRequiredSignature),
    );
    instruction_accounts[0].is_signer = true;

    // should pass
    let accounts = process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(id(), &instruction_data, instruction_accounts.clone()),
        transaction_accounts.clone(),
        Ok(()),
    );

    // should pass, verify authorized_withdrawer can authorize authorized_withdrawer ;)
    instruction_accounts[0].is_signer = false;
    instruction_accounts.push(AccountMeta {
        pubkey: authorized_withdrawer_pubkey,
        is_signer: true,
        is_writable: false,
    });
    transaction_accounts[0] = (vote_pubkey, accounts[0].1.clone());
    process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(id(), &instruction_data, instruction_accounts.clone()),
        transaction_accounts.clone(),
        Ok(()),
    );

    // should pass, verify authorized_withdrawer can authorize a new authorized_voter
    let authorized_voter_pubkey = solana_pubkey::new_rand();
    transaction_accounts.push((authorized_voter_pubkey, Account::default()));
    let instruction_data = wincode::serialize(&VoteInstruction::Authorize(
        authorized_voter_pubkey,
        VoteAuthorize::Voter,
    ))
    .unwrap();
    process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(id(), &instruction_data, instruction_accounts.clone()),
        transaction_accounts.clone(),
        Ok(()),
    );
}

#[test]
fn test_vote_authorize_checked() {
    let vote_pubkey = Pubkey::new_unique();
    let authorized_pubkey = Pubkey::new_unique();
    let new_authorized_pubkey = Pubkey::new_unique();

    let features = VoteProgramFeatures::default();
    let transaction_accounts = vec![
        (
            vote_pubkey,
            Account {
                owner: id(),
                ..Account::default()
            },
        ),
        (
            sysvar::clock::id(),
            create_sysvar_account(&Clock::default()),
        ),
        (authorized_pubkey, Account::default()),
        (new_authorized_pubkey, Account::default()),
    ];

    // Test with vanilla authorize accounts
    let (bls_pubkey, bls_proof_of_possession) =
        create_bls_pubkey_and_proof_of_possession(&vote_pubkey);
    let mut instruction = authorize_checked(
        &vote_pubkey,
        &authorized_pubkey,
        &new_authorized_pubkey,
        VoteAuthorize::VoterWithBLS(VoterWithBLSArgs {
            bls_pubkey,
            bls_proof_of_possession,
        }),
    );
    instruction.accounts = instruction.accounts[0..2].to_vec();
    process_instruction_with_conformance_harness(
        features,
        instruction,
        transaction_accounts.clone(),
        Err(InstructionError::MissingAccount),
    );

    let mut instruction = authorize_checked(
        &vote_pubkey,
        &authorized_pubkey,
        &new_authorized_pubkey,
        VoteAuthorize::Withdrawer,
    );
    instruction.accounts = instruction.accounts[0..2].to_vec();
    process_instruction_with_conformance_harness(
        features,
        instruction,
        transaction_accounts.clone(),
        Err(InstructionError::MissingAccount),
    );

    // Test with non-signing new_authorized_pubkey
    let mut instruction = authorize_checked(
        &vote_pubkey,
        &authorized_pubkey,
        &new_authorized_pubkey,
        VoteAuthorize::VoterWithBLS(VoterWithBLSArgs {
            bls_pubkey,
            bls_proof_of_possession,
        }),
    );
    instruction.accounts[3] = AccountMeta::new_readonly(new_authorized_pubkey, false);
    process_instruction_with_conformance_harness(
        features,
        instruction,
        transaction_accounts.clone(),
        Err(InstructionError::MissingRequiredSignature),
    );

    let mut instruction = authorize_checked(
        &vote_pubkey,
        &authorized_pubkey,
        &new_authorized_pubkey,
        VoteAuthorize::Withdrawer,
    );
    instruction.accounts[3] = AccountMeta::new_readonly(new_authorized_pubkey, false);
    process_instruction_with_conformance_harness(
        features,
        instruction,
        transaction_accounts.clone(),
        Err(InstructionError::MissingRequiredSignature),
    );

    // Test with new_authorized_pubkey signer
    let default_authorized_pubkey = Pubkey::default();
    let vote_state = VoteStateV4::new_with_defaults(
        &vote_pubkey,
        &VoteInit {
            node_pubkey: Pubkey::new_unique(),
            authorized_voter: default_authorized_pubkey,
            authorized_withdrawer: default_authorized_pubkey,
            commission: 0,
        },
        &Clock::default(),
    );
    let vote_account = Account::new_data_with_space(
        100,
        &VoteStateVersions::V4(Box::new(vote_state)),
        VoteStateV4::size_of(),
        &id(),
    )
    .unwrap();
    let clock_address = sysvar::clock::id();
    let clock_account = create_sysvar_account(&Clock::default());
    let authorized_account = create_default_account();
    let new_authorized_account = create_default_account();
    let transaction_accounts = vec![
        (vote_pubkey, vote_account),
        (clock_address, clock_account),
        (default_authorized_pubkey, authorized_account),
        (new_authorized_pubkey, new_authorized_account),
    ];
    let instruction_accounts = vec![
        AccountMeta {
            pubkey: vote_pubkey,
            is_signer: false,
            is_writable: true,
        },
        AccountMeta {
            pubkey: clock_address,
            is_signer: false,
            is_writable: false,
        },
        AccountMeta {
            pubkey: default_authorized_pubkey,
            is_signer: true,
            is_writable: false,
        },
        AccountMeta {
            pubkey: new_authorized_pubkey,
            is_signer: true,
            is_writable: false,
        },
    ];
    let (authorize_type, expected_cus) = (
        VoteAuthorize::VoterWithBLS(VoterWithBLSArgs {
            bls_pubkey,
            bls_proof_of_possession,
        }),
        DEFAULT_COMPUTE_UNITS + BLS_PROOF_OF_POSSESSION_VERIFICATION_COMPUTE_UNITS,
    );
    process_instruction_with_conformance_harness_and_cu_check(
        features,
        Instruction::new_with_bytes(
            id(),
            &wincode::serialize(&VoteInstruction::AuthorizeChecked(authorize_type)).unwrap(),
            instruction_accounts.clone(),
        ),
        transaction_accounts.clone(),
        Ok(()),
        expected_cus,
    );
    process_instruction_with_conformance_harness(
        features,
        Instruction::new_with_bytes(
            id(),
            &wincode::serialize(&VoteInstruction::AuthorizeChecked(
                VoteAuthorize::Withdrawer,
            ))
            .unwrap(),
            instruction_accounts,
        ),
        transaction_accounts,
        Ok(()),
    );
}

#[test]
fn test_authorize_preserves_collectors_and_pending_delegator_rewards() {
    let vote_pubkey = solana_pubkey::new_rand();
    let inflation_rewards_collector = solana_pubkey::new_rand();
    let block_revenue_collector = solana_pubkey::new_rand();
    let pending_delegator_rewards = 1_000;

    let mut vote_state = VoteStateV4::new_with_defaults(
        &vote_pubkey,
        &VoteInit {
            node_pubkey: solana_pubkey::new_rand(),
            authorized_voter: vote_pubkey,
            authorized_withdrawer: vote_pubkey,
            commission: 0,
        },
        &Clock::default(),
    );
    vote_state.inflation_rewards_collector = inflation_rewards_collector;
    vote_state.block_revenue_collector = block_revenue_collector;
    vote_state.pending_delegator_rewards = pending_delegator_rewards;
    let vote_account = Account::new_data_with_space(
        Rent::default().minimum_balance(VoteStateV4::size_of()) + pending_delegator_rewards,
        &VoteStateVersions::V4(Box::new(vote_state)),
        VoteStateV4::size_of(),
        &id(),
    )
    .unwrap();

    let (bls_pubkey, bls_proof_of_possession) =
        create_bls_pubkey_and_proof_of_possession(&vote_pubkey);

    for (vote_authorize, expected_cus) in [
        (VoteAuthorize::Voter, DEFAULT_COMPUTE_UNITS),
        (VoteAuthorize::Withdrawer, DEFAULT_COMPUTE_UNITS),
        (
            VoteAuthorize::VoterWithBLS(VoterWithBLSArgs {
                bls_pubkey,
                bls_proof_of_possession,
            }),
            DEFAULT_COMPUTE_UNITS + BLS_PROOF_OF_POSSESSION_VERIFICATION_COMPUTE_UNITS,
        ),
    ] {
        let accounts = process_instruction_with_conformance_harness_and_cu_check(
            VoteProgramFeatures::default(),
            Instruction::new_with_bytes(
                id(),
                &wincode::serialize(&VoteInstruction::Authorize(
                    solana_pubkey::new_rand(),
                    vote_authorize,
                ))
                .unwrap(),
                vec![
                    AccountMeta {
                        pubkey: vote_pubkey,
                        is_signer: true,
                        is_writable: true,
                    },
                    AccountMeta {
                        pubkey: sysvar::clock::id(),
                        is_signer: false,
                        is_writable: false,
                    },
                ],
            ),
            vec![
                (vote_pubkey, vote_account.clone()),
                (sysvar::clock::id(), create_default_clock_account()),
            ],
            Ok(()),
            expected_cus,
        );

        let vote_state = deserialize_vote_state_for_test(accounts[0].1.data(), &vote_pubkey);
        assert_eq!(
            vote_state.as_ref_v4().inflation_rewards_collector,
            inflation_rewards_collector,
        );
        assert_eq!(
            vote_state.as_ref_v4().block_revenue_collector,
            block_revenue_collector,
        );
        assert_eq!(
            vote_state.as_ref_v4().pending_delegator_rewards,
            pending_delegator_rewards,
        );
    }
}
