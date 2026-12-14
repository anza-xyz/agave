use {
    agave_feature_set as feature_set,
    solana_account::{Account, AccountSharedData, state_traits::StateMutWincode as _},
    solana_feature_gate_interface::{self as feature, Feature},
    solana_genesis_config::GenesisConfig,
    solana_instruction::Instruction,
    solana_instruction_error::InstructionError,
    solana_keypair::Keypair,
    solana_leader_schedule::SlotLeader,
    solana_loader_v3_interface::state::UpgradeableLoaderState,
    solana_message::Message,
    solana_native_token::LAMPORTS_PER_SOL,
    solana_program_runtime::program_cache::{
        entry::ProgramCacheEntryType, env::ProgramRuntimeEnvironment, global::ProgramToLoad,
        owner::ProgramCacheEntryOwner, tx_batch::ProgramCacheForTxBatch,
    },
    solana_pubkey::Pubkey,
    solana_rent::Rent,
    solana_runtime::{
        bank::{Bank, test_utils::goto_end_of_slot},
        bank_forks::BankForks,
        genesis_utils::{activate_feature, add_genesis_vote_reward_account},
        loader_utils::{create_buffer_with_elf, create_program_with_elf},
        program_cache_utils::{EntryType, ExpectedEntry, assert_cache_contents, current_env},
    },
    solana_runtime_transaction::runtime_transaction::RuntimeTransaction,
    solana_sdk_ids::{bpf_loader, bpf_loader_upgradeable},
    solana_signer::Signer,
    solana_svm::{
        program_loader::load_program_with_pubkey,
        transaction_error_metrics::TransactionErrorMetrics,
        transaction_processor::{ExecutionRecordingConfig, TransactionProcessingConfig},
    },
    solana_svm_timings::ExecuteTimings,
    solana_transaction::Transaction,
    solana_transaction_error::TransactionError,
    std::{
        fs::File,
        io::Read,
        sync::{
            Arc, RwLock,
            atomic::{AtomicBool, Ordering::Relaxed},
        },
        time::Duration,
    },
    test_case::test_case,
};

fn create_genesis_config(lamports: u64) -> (GenesisConfig, Keypair) {
    let (mut genesis_config, mint_keypair) = solana_genesis_config::create_genesis_config(lamports);
    add_genesis_vote_reward_account(&mut genesis_config);
    (genesis_config, mint_keypair)
}

#[test]
fn test_bank_load_program() {
    agave_logger::setup();

    let (genesis_config, mint_keypair) = create_genesis_config(1_000_000_000);
    let bank = Bank::new_for_tests(&genesis_config);
    let (bank, bank_forks) = bank.wrap_with_bank_forks_for_tests();
    goto_end_of_slot(bank.clone());
    let bank = Bank::new_from_parent_with_bank_forks(&bank_forks, bank, SlotLeader::default(), 42);
    let bank = Bank::new_from_parent_with_bank_forks(&bank_forks, bank, SlotLeader::default(), 50);

    let program_key = solana_pubkey::new_rand();
    let programdata_key = solana_pubkey::new_rand();

    let mut file = File::open("../programs/bpf_loader/test_elfs/out/noop_aligned.so").unwrap();
    let mut elf = Vec::new();
    file.read_to_end(&mut elf).unwrap();
    let mut program_account = Account::new_data(
        40,
        &UpgradeableLoaderState::Program {
            programdata_address: programdata_key,
        },
        &bpf_loader_upgradeable::id(),
    )
    .unwrap();
    program_account.executable = true;
    let program_account = AccountSharedData::from(program_account);
    let programdata_data_offset = UpgradeableLoaderState::size_of_programdata_metadata();
    let mut programdata_account = Account::new_data_with_space(
        40,
        &UpgradeableLoaderState::ProgramData {
            slot: 42,
            upgrade_authority_address: None,
        },
        programdata_data_offset + elf.len(),
        &bpf_loader_upgradeable::id(),
    )
    .unwrap();
    programdata_account.data[programdata_data_offset..].copy_from_slice(&elf);
    let programdata_account = AccountSharedData::from(programdata_account);
    bank.store_account(&program_key, &program_account);
    bank.store_account(&programdata_key, &programdata_account);

    let instruction = Instruction::new_with_bytes(program_key, &[], Vec::new());
    let invocation_message = Message::new(&[instruction], Some(&mint_keypair.pubkey()));
    let binding = mint_keypair.insecure_clone();
    let transaction = Transaction::new(&[&binding], invocation_message, bank.last_blockhash());
    assert!(bank.process_transaction(&transaction).is_ok());

    assert_cache_contents(
        &bank,
        &program_key,
        &[ExpectedEntry {
            entry_type: EntryType::Loaded,
            deployment_slot: 42,
            environment: &current_env(&bank),
        }],
    );
}

#[test]
fn test_ebpp_feature_activation() {
    agave_logger::setup();

    // Bank Setup
    let (mut genesis_config, mint_keypair) = create_genesis_config(1_000_000 * LAMPORTS_PER_SOL);
    genesis_config
        .accounts
        .remove(&feature_set::disable_sbpf_v0_execution::id());
    genesis_config
        .accounts
        .remove(&feature_set::reenable_sbpf_v0_execution::id());
    let (root_bank, bank_forks) = Bank::new_with_bank_forks_for_tests(&genesis_config);

    // Program Setup
    let program_keypair = Keypair::new();
    let program_data = include_bytes!("../../programs/bpf_loader/test_elfs/out/noop_aligned.so");
    let program_account = AccountSharedData::from(Account {
        lamports: Rent::default().minimum_balance(program_data.len()).min(1),
        data: program_data.to_vec(),
        owner: bpf_loader::id(),
        executable: true,
        ..Account::default()
    });
    root_bank.store_account(&program_keypair.pubkey(), &program_account);

    // Compose message using the desired program.
    let instruction = Instruction::new_with_bytes(program_keypair.pubkey(), &[], Vec::new());
    let message = Message::new(&[instruction], Some(&mint_keypair.pubkey()));
    let binding = mint_keypair.insecure_clone();
    let signers = vec![&binding];

    // Advance the bank so that the program becomes effective.
    goto_end_of_slot(root_bank.clone());
    let bank = Bank::new_from_parent_with_bank_forks(
        bank_forks.as_ref(),
        root_bank.clone(),
        SlotLeader::default(),
        root_bank.slot() + 1,
    );

    // Load the program with the old environment.
    let transaction = Transaction::new(&signers, message.clone(), bank.last_blockhash());
    let result_without_feature_enabled = bank.process_transaction(&transaction);
    assert_eq!(result_without_feature_enabled, Ok(()));

    // Schedule feature activation to trigger a change of environment at the epoch boundary.
    let feature_account_balance =
        std::cmp::max(genesis_config.rent.minimum_balance(Feature::size_of()), 1);
    bank.store_account(
        &feature_set::disable_sbpf_v0_execution::id(),
        &feature::create_account(&Feature { activated_at: None }, feature_account_balance),
    );

    // Before the recompilation phase, only the original program is cached.
    goto_end_of_slot(bank.clone());
    assert_cache_contents(
        &bank,
        &program_keypair.pubkey(),
        &[ExpectedEntry {
            entry_type: EntryType::Loaded,
            deployment_slot: 0,
            environment: &current_env(&bank),
        }],
    );

    // Advance the bank to middle of epoch and root it, latching EBPP. The next
    // slot starts the recompilation phase.
    let bank = Bank::new_from_parent_with_bank_forks(&bank_forks, bank, SlotLeader::default(), 16);
    bank.root_program_cache(&bank_forks.read().unwrap());
    goto_end_of_slot(bank.clone());
    let bank = Bank::new_from_parent_with_bank_forks(&bank_forks, bank, SlotLeader::default(), 17);
    let current_env = bank
        .get_transaction_processor()
        .program_runtime_environment_for_epoch(0);
    let upcoming_env = bank
        .get_transaction_processor()
        .program_runtime_environment_for_epoch(1);
    let ebpp_env = bank
        .get_transaction_processor()
        .epoch_boundary_preparation
        .read()
        .unwrap()
        .upcoming_environment
        .clone()
        .unwrap();
    assert!(*upcoming_env == *ebpp_env);
    assert_eq!(upcoming_env, ebpp_env); // `Arc::ptr_eq`
    assert_cache_contents(
        &bank,
        &program_keypair.pubkey(),
        &[
            ExpectedEntry {
                entry_type: EntryType::Loaded,
                deployment_slot: 0,
                environment: &current_env,
            },
            ExpectedEntry {
                entry_type: EntryType::FailedVerification,
                deployment_slot: 0,
                environment: &upcoming_env,
            },
        ],
    );

    // Advance the bank to cross the epoch boundary and activate the feature.
    goto_end_of_slot(bank.clone());
    let bank = Bank::new_from_parent_with_bank_forks(&bank_forks, bank, SlotLeader::default(), 33);
    let new_processor_env = bank
        .get_transaction_processor()
        .program_runtime_environment
        .clone();
    assert!(*upcoming_env == *new_processor_env);
    assert_eq!(upcoming_env, new_processor_env);

    // The processor's new environment is equal to the EBPP-prepared one in
    // both value and `Arc::ptr_eq`. We assert below that this reflects the
    // new-epoch bank's feature set, but we can only compare by value.
    let computed_env = bank.create_program_runtime_environment(&bank.feature_set);
    assert!(*computed_env == *new_processor_env);
    assert_ne!(computed_env, new_processor_env);
    assert_ne!(computed_env, upcoming_env);

    // Load the program with the new environment.
    let transaction = Transaction::new(&signers, message, bank.last_blockhash());
    let result_with_feature_enabled = bank.process_transaction(&transaction);
    assert_eq!(
        result_with_feature_enabled,
        Err(TransactionError::InstructionError(
            0,
            InstructionError::UnsupportedProgramId
        ))
    );
}

#[test_case(false; "legacy")]
#[test_case(true; "SIMD-0688")]
fn test_ebpp_epoch_transition(single_program_runtime_environment: bool) {
    agave_logger::setup();

    // Bank Setup
    let (mut genesis_config, mint_keypair) = create_genesis_config(1_000_000 * LAMPORTS_PER_SOL);
    genesis_config
        .accounts
        .remove(&feature_set::disable_fees_sysvar::id());
    genesis_config
        .accounts
        .remove(&feature_set::reenable_sbpf_v0_execution::id());
    if single_program_runtime_environment {
        activate_feature(
            &mut genesis_config,
            feature_set::single_program_runtime_environment::id(),
        );
    }
    let (root_bank, bank_forks) = Bank::new_with_bank_forks_for_tests(&genesis_config);
    assert_eq!(
        root_bank
            .feature_set
            .is_active(&feature_set::single_program_runtime_environment::id()),
        single_program_runtime_environment,
    );

    // Program Setup
    let program_keypair = Keypair::new();
    let program_data = include_bytes!("../../programs/bpf_loader/test_elfs/out/noop_aligned.so");
    let program_account = AccountSharedData::from(Account {
        lamports: Rent::default().minimum_balance(program_data.len()).min(1),
        data: program_data.to_vec(),
        owner: bpf_loader::id(),
        executable: true,
        ..Account::default()
    });
    root_bank.store_account(&program_keypair.pubkey(), &program_account);

    // Compose message using the desired program.
    let instruction = Instruction::new_with_bytes(program_keypair.pubkey(), &[], Vec::new());
    let message = Message::new(&[instruction], Some(&mint_keypair.pubkey()));
    let binding = mint_keypair.insecure_clone();
    let signers = vec![&binding];

    // Advance the bank so that the program becomes effective.
    goto_end_of_slot(root_bank.clone());
    let bank = Bank::new_from_parent_with_bank_forks(
        bank_forks.as_ref(),
        root_bank.clone(),
        SlotLeader::default(),
        root_bank.slot().saturating_add(1),
    );

    // Load the program with the old environment.
    let transaction = Transaction::new(&signers, message.clone(), bank.last_blockhash());
    assert!(bank.process_transaction(&transaction).is_ok());

    // Schedule feature activation to trigger a change of environment at the epoch boundary.
    let feature_account_balance =
        std::cmp::max(genesis_config.rent.minimum_balance(Feature::size_of()), 1);
    bank.store_account(
        &feature_set::disable_fees_sysvar::id(),
        &feature::create_account(&Feature { activated_at: None }, feature_account_balance),
    );

    // Advance the bank into the window and root it, latching EBPP.
    goto_end_of_slot(bank.clone());
    let bank = Bank::new_from_parent_with_bank_forks(&bank_forks, bank, SlotLeader::default(), 16);
    bank.root_program_cache(&bank_forks.read().unwrap());

    // Advance the bank to the end of the epoch.
    goto_end_of_slot(bank.clone());
    let bank = Bank::new_from_parent_with_bank_forks(&bank_forks, bank, SlotLeader::default(), 31);
    let current_env = bank
        .get_transaction_processor()
        .program_runtime_environment_for_epoch(0);
    let upcoming_env = bank
        .get_transaction_processor()
        .program_runtime_environment_for_epoch(1);
    let ebpp_env = bank
        .get_transaction_processor()
        .epoch_boundary_preparation
        .read()
        .unwrap()
        .upcoming_environment
        .clone()
        .unwrap();
    assert!(*current_env != *upcoming_env);
    assert!(*upcoming_env == *ebpp_env);
    assert_eq!(upcoming_env, ebpp_env); // `Arc::ptr_eq`

    let deployment_env_override = bank
        .get_transaction_processor()
        .deployment_env_override()
        .cloned();
    if single_program_runtime_environment {
        assert!(deployment_env_override.is_none());
    } else {
        // Here we see our guard kick in, for the final slot only.
        let guard_env = deployment_env_override.unwrap();
        assert!(*guard_env == *ebpp_env);
        assert_eq!(guard_env, ebpp_env);
        assert!(*guard_env == *upcoming_env);
        assert_eq!(guard_env, upcoming_env);
    }

    // Advance the bank to cross the epoch boundary and activate the feature.
    goto_end_of_slot(bank.clone());
    let bank = Bank::new_from_parent_with_bank_forks(&bank_forks, bank, SlotLeader::default(), 32);
    let new_processor_env = bank
        .get_transaction_processor()
        .program_runtime_environment
        .clone();
    assert!(*upcoming_env == *new_processor_env);
    assert_eq!(upcoming_env, new_processor_env);
    let computed_env = bank.create_program_runtime_environment(&bank.feature_set);
    assert!(*computed_env == *new_processor_env);
    assert_ne!(computed_env, new_processor_env);
    assert_ne!(computed_env, upcoming_env);

    // The guard is lifted now that the epoch has rolled over.
    assert!(
        bank.get_transaction_processor()
            .deployment_env_override()
            .is_none()
    );
    assert!(*bank.get_transaction_processor().program_runtime_environment == *upcoming_env);

    // Load the program with the new environment.
    let transaction = Transaction::new(&signers, message.clone(), bank.last_blockhash());
    assert!(bank.process_transaction(&transaction).is_ok());

    {
        // Prune for rerooting and thus finishing the recompilation phase.
        assert!(
            bank.get_transaction_processor()
                .epoch_boundary_preparation
                .write()
                .unwrap()
                .reroot(bank.epoch())
        );
        let mut program_cache = bank
            .get_transaction_processor()
            .global_program_cache
            .write()
            .unwrap();
        program_cache.prune(
            bank.slot(),
            Some(
                bank.get_transaction_processor()
                    .program_runtime_environment
                    .clone(),
            ),
            &bank_forks.read().unwrap(),
        );

        // Unload all (which is only the entry with the new environment)
        program_cache.sort_and_unload(0);
    }

    // Reload the unloaded program with the new environment.
    goto_end_of_slot(bank.clone());
    let bank = Bank::new_from_parent_with_bank_forks(
        bank_forks.as_ref(),
        bank.clone(),
        SlotLeader::default(),
        bank.slot().saturating_add(1),
    );
    let transaction = Transaction::new(&signers, message, bank.last_blockhash());
    assert!(bank.process_transaction(&transaction).is_ok());
}

#[test]
fn test_ebpp_late_activation() {
    agave_logger::setup();

    // Bank Setup
    let (mut genesis_config, mint_keypair) = create_genesis_config(1_000_000 * LAMPORTS_PER_SOL);
    genesis_config
        .accounts
        .remove(&feature_set::disable_sbpf_v0_execution::id());
    genesis_config
        .accounts
        .remove(&feature_set::reenable_sbpf_v0_execution::id());
    let (root_bank, bank_forks) = Bank::new_with_bank_forks_for_tests(&genesis_config);

    // Program Setup
    let program_keypair = Keypair::new();
    let program_data = include_bytes!("../../programs/bpf_loader/test_elfs/out/noop_aligned.so");
    let program_account = AccountSharedData::from(Account {
        lamports: Rent::default().minimum_balance(program_data.len()).min(1),
        data: program_data.to_vec(),
        owner: bpf_loader::id(),
        executable: true,
        ..Account::default()
    });
    root_bank.store_account(&program_keypair.pubkey(), &program_account);

    // Compose message using the desired program.
    let instruction = Instruction::new_with_bytes(program_keypair.pubkey(), &[], Vec::new());
    let message = Message::new(&[instruction], Some(&mint_keypair.pubkey()));
    let binding = mint_keypair.insecure_clone();
    let signers = vec![&binding];

    // Advance the bank so that the program becomes effective.
    goto_end_of_slot(root_bank.clone());
    let bank = Bank::new_from_parent_with_bank_forks(
        bank_forks.as_ref(),
        root_bank.clone(),
        SlotLeader::default(),
        root_bank.slot() + 1,
    );

    // Load the program with the old environment.
    let transaction = Transaction::new(&signers, message.clone(), bank.last_blockhash());
    let result_without_feature_enabled = bank.process_transaction(&transaction);
    assert_eq!(result_without_feature_enabled, Ok(()));

    // Before the recompilation phase, only the original program is cached.
    goto_end_of_slot(bank.clone());
    assert_cache_contents(
        &bank,
        &program_keypair.pubkey(),
        &[ExpectedEntry {
            entry_type: EntryType::Loaded,
            deployment_slot: 0,
            environment: &current_env(&bank),
        }],
    );

    // Advance the bank to the middle of the epoch to start the recompilation
    // phase. We've seen no feature yet, so environments should match and cache
    // contents should be unchanged. Also, EBPP should not have latched yet,
    // since the root hasn't seen a changed environment yet.
    let bank = Bank::new_from_parent_with_bank_forks(&bank_forks, bank, SlotLeader::default(), 16);
    bank.root_program_cache(&bank_forks.read().unwrap());
    let current_env = bank
        .get_transaction_processor()
        .program_runtime_environment_for_epoch(0);
    let upcoming_env = bank
        .get_transaction_processor()
        .program_runtime_environment_for_epoch(1);
    let ebpp = bank
        .get_transaction_processor()
        .epoch_boundary_preparation
        .read()
        .unwrap();
    assert!(*current_env == *upcoming_env);
    assert_eq!(current_env, upcoming_env);
    assert_cache_contents(
        &bank,
        &program_keypair.pubkey(),
        &[ExpectedEntry {
            entry_type: EntryType::Loaded,
            deployment_slot: 0,
            environment: &current_env,
        }],
    );
    assert!(ebpp.upcoming_environment.is_none());
    assert!(ebpp.programs_to_recompile.is_empty());
    drop(ebpp);

    // Now move forward a few more slots, mid-way into EBPP, and activate the
    // feature.
    goto_end_of_slot(bank.clone());
    let bank = Bank::new_from_parent_with_bank_forks(&bank_forks, bank, SlotLeader::default(), 24);
    let feature_account_balance =
        std::cmp::max(genesis_config.rent.minimum_balance(Feature::size_of()), 1);
    bank.store_account(
        &feature_set::disable_sbpf_v0_execution::id(),
        &feature::create_account(&Feature { activated_at: None }, feature_account_balance),
    );

    // Root the bank. See that EBPP does in fact latch, now that the root
    // observes a changed upcoming environment. Go a few more slots, and we
    // also recompile our first few programs.
    bank.root_program_cache(&bank_forks.read().unwrap());
    goto_end_of_slot(bank.clone());
    let bank = Bank::new_from_parent_with_bank_forks(&bank_forks, bank, SlotLeader::default(), 30);
    let current_env = bank
        .get_transaction_processor()
        .program_runtime_environment_for_epoch(0);
    let upcoming_env = bank
        .get_transaction_processor()
        .program_runtime_environment_for_epoch(1);
    let ebpp_env = bank
        .get_transaction_processor()
        .epoch_boundary_preparation
        .read()
        .unwrap()
        .upcoming_environment
        .clone()
        .unwrap();
    assert!(*current_env != *upcoming_env);
    assert_ne!(current_env, upcoming_env);
    assert!(*ebpp_env == *upcoming_env);
    assert_eq!(ebpp_env, upcoming_env);
    assert_cache_contents(
        &bank,
        &program_keypair.pubkey(),
        &[
            ExpectedEntry {
                entry_type: EntryType::Loaded,
                deployment_slot: 0,
                environment: &current_env,
            },
            ExpectedEntry {
                entry_type: EntryType::FailedVerification,
                deployment_slot: 0,
                environment: &upcoming_env,
            },
        ],
    );

    // Now cross the epoch boundary and activate the feature.
    goto_end_of_slot(bank.clone());
    let bank = Bank::new_from_parent_with_bank_forks(&bank_forks, bank, SlotLeader::default(), 33);

    // The processor's new environment is now exactly equal to what EBPP was
    // preparing for.
    let computed_env = bank.create_program_runtime_environment(&bank.feature_set);
    let new_processor_env = bank
        .get_transaction_processor()
        .program_runtime_environment
        .clone();
    assert!(*new_processor_env == *computed_env);
    assert!(*new_processor_env == *upcoming_env);
    assert_eq!(new_processor_env, upcoming_env); // `Arc::ptr_eq`

    // Cache contents should be unchanged. The program should have the new
    // environment.
    assert_cache_contents(
        &bank,
        &program_keypair.pubkey(),
        &[
            ExpectedEntry {
                entry_type: EntryType::Loaded,
                deployment_slot: 0,
                environment: &current_env,
            },
            ExpectedEntry {
                entry_type: EntryType::FailedVerification,
                deployment_slot: 0,
                environment: &new_processor_env,
            },
        ],
    );
}

#[test]
fn test_ebpp_revoked_activation() {
    agave_logger::setup();

    // Bank Setup
    let (mut genesis_config, mint_keypair) = create_genesis_config(1_000_000 * LAMPORTS_PER_SOL);
    genesis_config
        .accounts
        .remove(&feature_set::disable_sbpf_v0_execution::id());
    genesis_config
        .accounts
        .remove(&feature_set::reenable_sbpf_v0_execution::id());
    let (root_bank, bank_forks) = Bank::new_with_bank_forks_for_tests(&genesis_config);

    // Program Setup
    let program_keypair = Keypair::new();
    let program_data = include_bytes!("../../programs/bpf_loader/test_elfs/out/noop_aligned.so");
    let program_account = AccountSharedData::from(Account {
        lamports: Rent::default().minimum_balance(program_data.len()).min(1),
        data: program_data.to_vec(),
        owner: bpf_loader::id(),
        executable: true,
        ..Account::default()
    });
    root_bank.store_account(&program_keypair.pubkey(), &program_account);

    // Compose message using the desired program.
    let instruction = Instruction::new_with_bytes(program_keypair.pubkey(), &[], Vec::new());
    let message = Message::new(&[instruction], Some(&mint_keypair.pubkey()));
    let binding = mint_keypair.insecure_clone();
    let signers = vec![&binding];

    // Advance the bank so that the program becomes effective.
    goto_end_of_slot(root_bank.clone());
    let bank = Bank::new_from_parent_with_bank_forks(
        bank_forks.as_ref(),
        root_bank.clone(),
        SlotLeader::default(),
        root_bank.slot() + 1,
    );

    // Load the program with the old environment.
    let transaction = Transaction::new(&signers, message.clone(), bank.last_blockhash());
    assert_eq!(bank.process_transaction(&transaction), Ok(()));
    let current_env = current_env(&bank);

    // Advance the bank to the middle of the epoch, stage the feature, and root
    // the bank. EBPP latches onto the upcoming environment.
    goto_end_of_slot(bank.clone());
    let bank = Bank::new_from_parent_with_bank_forks(&bank_forks, bank, SlotLeader::default(), 16);
    let feature_account_balance =
        std::cmp::max(genesis_config.rent.minimum_balance(Feature::size_of()), 1);
    bank.store_account(
        &feature_set::disable_sbpf_v0_execution::id(),
        &feature::create_account(&Feature { activated_at: None }, feature_account_balance),
    );
    bank.root_program_cache(&bank_forks.read().unwrap());
    let upcoming_env = bank
        .get_transaction_processor()
        .program_runtime_environment_for_epoch(1);
    assert_ne!(*current_env, *upcoming_env);

    // Go a few more slots, recompiling the program for the upcoming
    // environment.
    goto_end_of_slot(bank.clone());
    let bank = Bank::new_from_parent_with_bank_forks(&bank_forks, bank, SlotLeader::default(), 20);
    assert_cache_contents(
        &bank,
        &program_keypair.pubkey(),
        &[
            ExpectedEntry {
                entry_type: EntryType::Loaded,
                deployment_slot: 0,
                environment: &current_env,
            },
            ExpectedEntry {
                entry_type: EntryType::FailedVerification,
                deployment_slot: 0,
                environment: &upcoming_env,
            },
        ],
    );

    // Revoke the pending activation and root the bank. EBPP unlatches, and the
    // entry recompiled for the abandoned environment is purged.
    goto_end_of_slot(bank.clone());
    let bank = Bank::new_from_parent_with_bank_forks(&bank_forks, bank, SlotLeader::default(), 24);
    bank.store_account(
        &feature_set::disable_sbpf_v0_execution::id(),
        &AccountSharedData::default(),
    );
    bank.root_program_cache(&bank_forks.read().unwrap());
    let ebpp = bank
        .get_transaction_processor()
        .epoch_boundary_preparation
        .read()
        .unwrap();
    assert!(ebpp.upcoming_environment.is_none());
    assert!(ebpp.programs_to_recompile.is_empty());
    drop(ebpp);
    assert_eq!(
        bank.get_transaction_processor()
            .program_runtime_environment_for_epoch(1),
        current_env
    );
    assert_cache_contents(
        &bank,
        &program_keypair.pubkey(),
        &[ExpectedEntry {
            entry_type: EntryType::Loaded,
            deployment_slot: 0,
            environment: &current_env,
        }],
    );

    // Cross the epoch boundary. The feature never activates, so the
    // environment is unchanged and the program still runs.
    goto_end_of_slot(bank.clone());
    let bank = Bank::new_from_parent_with_bank_forks(&bank_forks, bank, SlotLeader::default(), 33);
    assert!(
        !bank
            .feature_set
            .is_active(&feature_set::disable_sbpf_v0_execution::id())
    );
    assert_eq!(
        bank.get_transaction_processor()
            .program_runtime_environment
            .clone(),
        current_env
    ); // `Arc::ptr_eq`
    let transaction = Transaction::new(&signers, message, bank.last_blockhash());
    assert_eq!(bank.process_transaction(&transaction), Ok(()));
}

#[test]
fn test_ebpp_late_deployment() {
    // Fork graph created for the test
    //
    //     0 - 1 ... 16 - 17 ... 30 - 31 - 32 - 33 - 34
    //     ^   ^      ^    ^      ^    ^    ^    ^    ^
    //     |   |      |    |      |    |    |    |    invokes
    //     |   |      |    |      |    |    |    cache is rooted
    //     |   |      |    |      |    |    epoch rolls over, invokes
    //     |   |      |    |      |    invokes, loads the redeployment
    //     |   |      |    |      redeployed, late in the epoch
    //     |   |      |    program recompiled for the upcoming environment
    //     |   |      rooted, latching the epoch boundary preparation
    //     |   invokes, feature staged
    //     deployed
    //
    // The redeployment lands after EBPP has already recompiled the original
    // deployment for the upcoming environment, so before the epoch boundary it
    // is only loaded on the environment being retired. Across the boundary,
    // the cache holds the original deployment on the new environment, but
    // invoking the program must still run the redeployed bytes.
    agave_logger::setup();

    let (mut genesis_config, mint_keypair) = create_genesis_config(1_000_000 * LAMPORTS_PER_SOL);
    genesis_config
        .accounts
        .remove(&feature_set::enable_sha512_syscall::id());
    let (root_bank, bank_forks) = Bank::new_with_bank_forks_for_tests(&genesis_config);

    let return_ok_elf =
        include_bytes!("../../programs/bpf_loader/test_elfs/out/sbpfv3_return_ok.so");
    let return_err_elf =
        include_bytes!("../../programs/bpf_loader/test_elfs/out/sbpfv3_return_err.so");
    let return_err_result = Err(TransactionError::InstructionError(
        0,
        InstructionError::Custom(1),
    ));

    // Start off with the `Ok` ELF.
    let program_id = create_program_with_elf(
        &root_bank,
        &bpf_loader_upgradeable::id(),
        &mint_keypair.pubkey(),
        return_ok_elf,
    );
    let invoke = |bank: &Bank| {
        let instruction = Instruction::new_with_bytes(program_id, &[], Vec::new());
        let message = Message::new(&[instruction], Some(&mint_keypair.pubkey()));
        bank.process_transaction(&Transaction::new(
            &[&mint_keypair],
            message,
            bank.last_blockhash(),
        ))
    };
    let advance = |bank: Arc<Bank>, slot| {
        goto_end_of_slot(bank.clone());
        Bank::new_from_parent_with_bank_forks(
            bank_forks.as_ref(),
            bank,
            SlotLeader::default(),
            slot,
        )
    };

    // Load the original deployment by invoking.
    let bank = advance(root_bank, 1);
    assert_eq!(invoke(&bank), Ok(()));
    let env = current_env(&bank);
    assert_cache_contents(
        &bank,
        &program_id,
        &[ExpectedEntry {
            entry_type: EntryType::Loaded,
            deployment_slot: 0,
            environment: &env,
        }],
    );

    // Stage the feature for activation at the epoch boundary.
    bank.store_account(
        &feature_set::enable_sha512_syscall::id(),
        &feature::create_account(
            &Feature { activated_at: None },
            genesis_config.rent.minimum_balance(Feature::size_of()),
        ),
    );

    // Move to the middle of the epoch and root, latching EBPP. This recompiles
    // the original deployment for the upcoming environment.
    let bank = advance(bank, 16);
    bank.root_program_cache(&bank_forks.read().unwrap());
    let bank = advance(bank, 17);
    let upcoming_env = bank
        .get_transaction_processor()
        .program_runtime_environment_for_epoch(1);
    assert_ne!(env, upcoming_env);
    assert_cache_contents(
        &bank,
        &program_id,
        &[
            ExpectedEntry {
                entry_type: EntryType::Loaded,
                deployment_slot: 0,
                environment: &env,
            },
            // Here's our EBPP entry.
            ExpectedEntry {
                entry_type: EntryType::Loaded,
                deployment_slot: 0,
                environment: &upcoming_env,
            },
        ],
    );

    // Redeploy late in the epoch, this time with the `Err` ELF.
    let bank = advance(bank, 30);
    let buffer_address = create_buffer_with_elf(&bank, &mint_keypair.pubkey(), return_err_elf);
    let message = Message::new(
        &[solana_loader_v3_interface::instruction::upgrade(
            &program_id,
            &buffer_address,
            &mint_keypair.pubkey(),
            &mint_keypair.pubkey(),
        )],
        Some(&mint_keypair.pubkey()),
    );
    assert_eq!(
        bank.process_transaction(&Transaction::new(
            &[&mint_keypair],
            message,
            bank.last_blockhash(),
        )),
        Ok(())
    );

    // Try invoking, assert we get the error.
    let bank = advance(bank, 31);
    assert_eq!(bank.epoch(), 0);
    assert_eq!(invoke(&bank), return_err_result);
    assert_cache_contents(
        &bank,
        &program_id,
        &[
            ExpectedEntry {
                entry_type: EntryType::Loaded,
                deployment_slot: 0,
                environment: &env,
            },
            ExpectedEntry {
                entry_type: EntryType::Loaded,
                deployment_slot: 0,
                environment: &upcoming_env,
            },
            // We get a new, loaded entry for the current env, but the new
            // deployment slot.
            ExpectedEntry {
                entry_type: EntryType::Loaded,
                deployment_slot: 30,
                environment: &env,
            },
        ],
    );

    // Cross the epoch boundary, and invoke before rooting. The program is
    // reloaded for the new env.
    let bank = advance(bank, 32);
    assert_eq!(bank.epoch(), 1);
    assert_eq!(current_env(&bank), upcoming_env);
    assert_eq!(invoke(&bank), return_err_result);
    assert_cache_contents(
        &bank,
        &program_id,
        &[
            ExpectedEntry {
                entry_type: EntryType::Loaded,
                deployment_slot: 0,
                environment: &env,
            },
            ExpectedEntry {
                entry_type: EntryType::Loaded,
                deployment_slot: 0,
                environment: &upcoming_env,
            },
            ExpectedEntry {
                entry_type: EntryType::Loaded,
                deployment_slot: 30,
                environment: &env,
            },
            // We get a new, loaded entry for the _new_ (now-current) env, and
            // the new deployment slot.
            ExpectedEntry {
                entry_type: EntryType::Loaded,
                deployment_slot: 30,
                environment: &upcoming_env,
            },
        ],
    );

    // Root. Everything on the retired environment is swept, and the original
    // deployment is superseded by the redeployment.
    let bank = advance(bank, 33);
    bank.root_program_cache(&bank_forks.read().unwrap());
    assert_cache_contents(
        &bank,
        &program_id,
        &[ExpectedEntry {
            entry_type: EntryType::Loaded,
            deployment_slot: 30,
            environment: &upcoming_env,
        }],
    );

    // The redeployment on the new environment is served from here on.
    let bank = advance(bank, 34);
    assert_eq!(invoke(&bank), return_err_result);
    assert_cache_contents(
        &bank,
        &program_id,
        &[ExpectedEntry {
            entry_type: EntryType::Loaded,
            deployment_slot: 30,
            environment: &upcoming_env,
        }],
    );
}

#[test_case(false; "legacy")]
#[test_case(true; "SIMD-0688")]
fn test_sbpf_v0_deploy_in_last_slot_before_feature_activation(
    single_program_runtime_environment: bool,
) {
    // TODO: This test is only required while we continue to maintain two
    // program runtime environments at the end of a feature activation window.
    // Once these are consolidated, programs in the final slot of the epoch
    // will be verified against the *current* slot's environment, and we'll
    // have no need for this test anymore.
    //
    // In the final slot of an epoch where a program runtime feature was
    // activated, deployments are verified against the *upcoming* feature set,
    // or against the *current* one under SIMD-0688.
    let (mut genesis_config, mint_keypair) = create_genesis_config(1_000_000 * LAMPORTS_PER_SOL);
    for feature_id in [
        feature_set::disable_sbpf_v0_execution::id(),
        feature_set::reenable_sbpf_v0_execution::id(),
        feature_set::disable_sbpf_v0_v1_v2_deployment::id(),
    ] {
        genesis_config.accounts.remove(&feature_id);
    }
    if single_program_runtime_environment {
        activate_feature(
            &mut genesis_config,
            feature_set::single_program_runtime_environment::id(),
        );
    }
    let (root_bank, bank_forks) = Bank::new_with_bank_forks_for_tests(&genesis_config);
    assert_eq!(
        root_bank
            .feature_set
            .is_active(&feature_set::single_program_runtime_environment::id()),
        single_program_runtime_environment,
    );

    let elf = include_bytes!("../../programs/bpf_loader/test_elfs/out/noop_aligned.so");
    let authority_keypair = Keypair::new();
    let payer = mint_keypair.insecure_clone();

    // Stand the SBPFv0 program up before the feature is submitted.
    let program_id = create_program_with_elf(
        &root_bank,
        &bpf_loader_upgradeable::id(),
        &authority_keypair.pubkey(),
        elf,
    );

    // Advance the bank so that the program becomes effective, then load it
    // with the old environment.
    goto_end_of_slot(root_bank.clone());
    let bank = Bank::new_from_parent_with_bank_forks(
        bank_forks.as_ref(),
        root_bank.clone(),
        SlotLeader::default(),
        root_bank.slot().saturating_add(1),
    );
    let instruction = Instruction::new_with_bytes(program_id, &[], Vec::new());
    let message = Message::new(&[instruction], Some(&mint_keypair.pubkey()));
    let transaction = Transaction::new(&[&mint_keypair], message.clone(), bank.last_blockhash());
    assert_eq!(bank.process_transaction(&transaction), Ok(()));

    let upgrade_with_sbpf_v0_elf = |bank: &Arc<Bank>| {
        let buffer_address = create_buffer_with_elf(bank, &authority_keypair.pubkey(), elf);
        let message = Message::new(
            &[solana_loader_v3_interface::instruction::upgrade(
                &program_id,
                &buffer_address,
                &authority_keypair.pubkey(),
                &payer.pubkey(),
            )],
            Some(&payer.pubkey()),
        );
        bank.process_transaction(&Transaction::new(
            &[&payer, &authority_keypair],
            message,
            bank.last_blockhash(),
        ))
    };

    goto_end_of_slot(bank.clone());
    // Activate the feature before the EBPP window opens.
    let bank = Bank::new_from_parent_with_bank_forks(&bank_forks, bank, SlotLeader::default(), 12);

    // Submit `disable_sbpf_v0_execution` for activation at the next epoch boundary.
    let feature_account_balance =
        std::cmp::max(genesis_config.rent.minimum_balance(Feature::size_of()), 1);
    bank.store_account(
        &feature_set::disable_sbpf_v0_execution::id(),
        &feature::create_account(&Feature { activated_at: None }, feature_account_balance),
    );

    // Enter the window and root the bank, latching EBPP.
    goto_end_of_slot(bank.clone());
    let bank = Bank::new_from_parent_with_bank_forks(&bank_forks, bank, SlotLeader::default(), 16);
    bank.root_program_cache(&bank_forks.read().unwrap());

    // Check on our environments.
    goto_end_of_slot(bank.clone());
    let bank = Bank::new_from_parent_with_bank_forks(&bank_forks, bank, SlotLeader::default(), 24);
    let current_env = bank
        .get_transaction_processor()
        .program_runtime_environment_for_epoch(0);
    let upcoming_env = bank
        .get_transaction_processor()
        .program_runtime_environment_for_epoch(1);
    let (ebpp_env, queued) = {
        let epoch_boundary_preparation = bank
            .get_transaction_processor()
            .epoch_boundary_preparation
            .read()
            .unwrap();
        (
            epoch_boundary_preparation
                .upcoming_environment
                .clone()
                .unwrap(),
            epoch_boundary_preparation.programs_to_recompile.len(),
        )
    };
    // We should see a proper EBPP preparing for the upcoming environment. The
    // queue is drained, since recompilation started in the slot after EBPP
    // latched.
    assert!(*current_env != *upcoming_env);
    assert!(*upcoming_env == *ebpp_env);
    assert_eq!(upcoming_env, ebpp_env);
    assert_eq!(queued, 0);

    // Advance to the last slot of the epoch.
    let last_slot_in_epoch = bank.epoch_schedule().get_last_slot_in_epoch(bank.epoch());
    goto_end_of_slot(bank.clone());
    let bank = Bank::new_from_parent_with_bank_forks(
        &bank_forks,
        bank,
        SlotLeader::default(),
        last_slot_in_epoch,
    );

    let deployment_env_override = bank
        .get_transaction_processor()
        .deployment_env_override()
        .cloned();
    if single_program_runtime_environment {
        // No guard. Deployments in the final slot are verified against the
        // current environment, which still permits SBPFv0.
        assert!(deployment_env_override.is_none());
        assert_eq!(upgrade_with_sbpf_v0_elf(&bank), Ok(()));
    } else {
        // Here we see our guard kick in, for the final slot only.
        let deployment_env = deployment_env_override.unwrap();
        assert!(*deployment_env != *current_env);
        assert!(*deployment_env == *ebpp_env);
        assert_eq!(deployment_env, ebpp_env);

        // New deployments in the final slot are verified against the upcoming
        // environment. Therefore, deployment of SBPFv0 should be blocked.
        assert_eq!(
            upgrade_with_sbpf_v0_elf(&bank),
            Err(TransactionError::InstructionError(
                0,
                InstructionError::InvalidAccountData
            ))
        );
    }

    // Cross the epoch boundary; same deal.
    goto_end_of_slot(bank.clone());
    let bank = Bank::new_from_parent_with_bank_forks(
        bank_forks.as_ref(),
        bank.clone(),
        SlotLeader::default(),
        bank.slot().saturating_add(1),
    );
    assert_eq!(bank.epoch(), 1);

    // Regardless of which environment verified the final slot's deployment,
    // the program can't execute under the new environment.
    let transaction = Transaction::new(&[&mint_keypair], message, bank.last_blockhash());
    assert_eq!(
        bank.process_transaction(&transaction),
        Err(TransactionError::InstructionError(
            0,
            InstructionError::UnsupportedProgramId
        ))
    );

    // The guard is lifted now that the epoch has rolled over.
    assert!(
        bank.get_transaction_processor()
            .deployment_env_override()
            .is_none()
    );
    assert!(*bank.get_transaction_processor().program_runtime_environment == *ebpp_env);

    assert_eq!(
        upgrade_with_sbpf_v0_elf(&bank),
        Err(TransactionError::InstructionError(
            0,
            InstructionError::InvalidAccountData
        ))
    );
}

fn invoke_all_txn(bank: &Bank, payer: &Keypair, programs: &[Pubkey]) -> Transaction {
    let instructions = programs
        .iter()
        .map(|program| Instruction::new_with_bytes(*program, &[], Vec::new()))
        .collect::<Vec<_>>();
    let message = Message::new(&instructions, Some(&payer.pubkey()));
    Transaction::new(&[payer], message, bank.last_blockhash())
}

fn setup_test_quiesce() -> (
    Arc<Bank>,
    Arc<RwLock<BankForks>>,
    Keypair,
    Vec<Pubkey>,
    ProgramRuntimeEnvironment,
) {
    let (genesis_config, payer) =
        solana_genesis_config::create_genesis_config(1_000_000 * LAMPORTS_PER_SOL);
    let (bank, bank_forks) = Bank::new_with_bank_forks_for_tests(&genesis_config);

    // Deploy three programs. They aren't cached until they're loaded.
    let elf = include_bytes!("../../programs/bpf_loader/test_elfs/out/sbpfv3_return_ok.so");
    let programs = (0..3)
        .map(|_| {
            create_program_with_elf(&bank, &bpf_loader_upgradeable::id(), &payer.pubkey(), elf)
        })
        .collect::<Vec<_>>();
    let env = current_env(&bank);
    goto_end_of_slot(bank.clone());

    // Assert none of the three programs are cached.
    for program in &programs {
        assert_cache_contents(&bank, program, &[]);
    }

    let bank =
        Bank::new_from_parent_with_bank_forks(bank_forks.as_ref(), bank, SlotLeader::default(), 1);
    (bank, bank_forks, payer, programs, env)
}

#[test]
fn test_quiesce_waits_for_in_flight_cooperative_loads() {
    agave_logger::setup();

    let (bank, _bank_forks, payer, programs, env) = setup_test_quiesce();
    let transactions = vec![invoke_all_txn(&bank, &payer, &programs)];
    let loading_entries = || {
        bank.get_transaction_processor()
            .global_program_cache
            .read()
            .unwrap()
            .get_loading_entries_for_tests()
    };

    // Claim the cooperative loading task for the first program, so any batch
    // which needs it must wait on us.
    let held = programs[0];
    let claimed = bank
        .get_transaction_processor()
        .global_program_cache
        .read()
        .unwrap()
        .extract(
            &mut vec![ProgramToLoad {
                program_id: &held,
                loader: ProgramCacheEntryOwner::LoaderV3,
                deployment_slot: 0,
            }],
            &mut ProgramCacheForTxBatch::new(bank.slot()),
            &env,
            false,
            false,
        );
    assert_eq!(claimed, Some(held));
    assert_eq!(loading_entries(), vec![held]);

    let executing = Arc::new(AtomicBool::new(false));
    let landed = Arc::new(AtomicBool::new(false));

    let batch_thread = {
        // Simulate a batch processor on some thread sending this batch.
        let bank = Arc::clone(&bank);
        let executing = Arc::clone(&executing);
        let landed = Arc::clone(&landed);
        std::thread::spawn(move || {
            let guard = bank
                .try_enter_transaction_execution()
                .expect("execution is admitted");
            executing.store(true, Relaxed);

            // The batch loads the other programs itself, then blocks on our
            // claim while holding the guard.
            let transactions = transactions
                .into_iter()
                .map(RuntimeTransaction::from_transaction_for_tests)
                .collect::<Vec<_>>();
            let batch = bank.validate_batch(&transactions, transactions.iter().map(|_| Ok(())));
            guard.load_and_execute_transactions(
                &batch,
                bank.max_processing_age(),
                &mut ExecuteTimings::default(),
                &mut TransactionErrorMetrics::default(),
                TransactionProcessingConfig {
                    limit_to_load_programs: true,
                    recording_config: ExecutionRecordingConfig::new_single_setting(false),
                    ..TransactionProcessingConfig::default()
                },
            );

            landed.store(true, Relaxed);
            drop(guard);
        })
    };

    // Once the batch has loaded everything but the held program, it can only
    // be waiting on our claim.
    while !executing.load(Relaxed) {
        std::hint::spin_loop();
    }
    while programs[1..].iter().any(|program| {
        !matches!(
            bank.get_transaction_processor()
                .global_program_cache
                .read()
                .unwrap()
                .get_slot_versions_for_tests(program),
            [entry] if matches!(entry.program, ProgramCacheEntryType::Loaded(_))
        )
    }) {
        std::hint::spin_loop();
    }

    // Quiesce from another thread.
    let (quiesced_sender, quiesced_receiver) = std::sync::mpsc::channel();
    let quiesce_thread = {
        let bank = Arc::clone(&bank);
        std::thread::spawn(move || {
            bank.quiesce_transaction_execution();
            quiesced_sender.send(()).unwrap();
        })
    };

    // While the load is held, quiesce must not return.
    assert!(
        quiesced_receiver
            .recv_timeout(Duration::from_millis(100))
            .is_err(),
        "quiesce returned while a cooperative load was still in flight",
    );
    assert!(!landed.load(Relaxed));

    // Release the held load.
    let loaded = load_program_with_pubkey(
        bank.as_ref(),
        &env,
        &held,
        bank.slot(),
        &mut ExecuteTimings::default(),
    )
    .unwrap();
    bank.get_transaction_processor()
        .global_program_cache
        .write()
        .unwrap()
        .finish_cooperative_loading_task(&env, bank.slot(), held, loaded);

    // Now quiesce returns, and only once the batch has landed.
    quiesced_receiver.recv().unwrap();
    assert!(landed.load(Relaxed));
    batch_thread.join().unwrap();
    quiesce_thread.join().unwrap();

    assert!(loading_entries().is_empty());
    for program in &programs {
        assert_cache_contents(
            &bank,
            program,
            &[ExpectedEntry {
                entry_type: EntryType::Loaded,
                deployment_slot: 0,
                environment: &env,
            }],
        );
    }
}

enum Case {
    Execute,
    Simulate,
    Commit,
}

#[test_case(Case::Execute; "execute")]
#[test_case(Case::Simulate; "simulate")]
#[test_case(Case::Commit; "commit")]
fn test_quiesce_turns_away_new_work(case: Case) {
    agave_logger::setup();

    let (bank, _bank_forks, payer, programs, _env) = setup_test_quiesce();
    let transaction = invoke_all_txn(&bank, &payer, &programs);

    // Initiate quiesce.
    bank.quiesce_transaction_execution();

    let refused = match case {
        Case::Execute => {
            let output = bank.load_and_execute_transaction(
                &RuntimeTransaction::from_transaction_for_tests(transaction),
                bank.max_processing_age(),
                &mut ExecuteTimings::default(),
                &mut TransactionErrorMetrics::default(),
                TransactionProcessingConfig {
                    limit_to_load_programs: true,
                    recording_config: ExecutionRecordingConfig::new_single_setting(false),
                    ..TransactionProcessingConfig::default()
                },
            );
            output.processing_result.err()
        }
        Case::Simulate => {
            let transaction = RuntimeTransaction::from_transaction_for_tests(transaction);
            bank.simulate_transaction_unchecked(&transaction, false)
                .result
                .err()
        }
        Case::Commit => {
            let commit_result = bank.load_execute_and_commit_transaction(
                &RuntimeTransaction::from_transaction_for_tests(transaction),
                ExecutionRecordingConfig::new_single_setting(false),
                &mut ExecuteTimings::default(),
                None,
            );
            commit_result.err()
        }
    };
    assert_eq!(
        refused,
        Some(TransactionError::CommitCancelled),
        "the work should have been turned away",
    );

    // Nothing was claimed on the way out.
    assert!(
        bank.get_transaction_processor()
            .global_program_cache
            .read()
            .unwrap()
            .get_loading_entries_for_tests()
            .is_empty(),
        "refused work left a loading task behind",
    );

    // And no program was loaded into the cache for the quiesced bank.
    for program in &programs {
        assert_cache_contents(&bank, program, &[]);
    }
}
