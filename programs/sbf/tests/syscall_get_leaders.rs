#![cfg(feature = "sbf_rust")]

use {
    solana_instruction::Instruction,
    solana_message::Message,
    solana_runtime::{
        bank::{Bank, SlotLeader},
        bank_client::BankClient,
        genesis_utils::{
            GenesisConfigInfo, ValidatorVoteKeypairs, create_genesis_config_with_vote_accounts,
        },
        loader_utils::create_program,
    },
    solana_runtime_transaction::runtime_transaction::RuntimeTransaction,
    solana_sdk_ids::bpf_loader_upgradeable,
    solana_signer::Signer,
    solana_transaction::Transaction,
};

#[test]
fn test_syscall_get_leaders() {
    agave_logger::setup();

    let voting_keypairs = vec![ValidatorVoteKeypairs::new_rand()];
    let GenesisConfigInfo {
        genesis_config,
        mint_keypair,
        ..
    } = create_genesis_config_with_vote_accounts(
        1_000_000_000,
        &voting_keypairs,
        vec![100_000_000],
    );

    let (bank, bank_forks) = Bank::new_with_bank_forks_for_tests(&genesis_config);
    let program_id = create_program(
        &bank,
        &bpf_loader_upgradeable::id(),
        "solana_sbf_syscall_get_leaders",
    );

    let leader = SlotLeader::new_unique();
    let mut bank_client = BankClient::new_shared(bank);
    let bank = bank_client.advance_slot(1, &bank_forks, leader).unwrap();
    bank.freeze();
    assert_eq!(bank.leader(), &leader);

    // `LeaderInfo` layout (SIMD-0558): identity, then vote account.
    let mut leader_entry = [0u8; 64];
    leader_entry[..32].copy_from_slice(leader.id.as_ref());
    leader_entry[32..].copy_from_slice(leader.vote_address.as_ref());
    const UNTOUCHED: [u8; 64] = [0; 64];

    for (max_len, expected_entries) in [
        (0, [UNTOUCHED, UNTOUCHED]),
        (1, [leader_entry, UNTOUCHED]),
        (2, [leader_entry, UNTOUCHED]),
    ] {
        let message = Message::new(
            &[Instruction::new_with_bytes(program_id, &[max_len], vec![])],
            Some(&mint_keypair.pubkey()),
        );
        let transaction = Transaction::new(&[&mint_keypair], message, bank.last_blockhash());
        let sanitized_tx = RuntimeTransaction::from_transaction_for_tests(transaction);
        let result = bank.simulate_transaction(&sanitized_tx, false);
        assert!(
            result.result.is_ok(),
            "sol_get_leaders failed: {:?}",
            result.result
        );

        let data = result.return_data.unwrap().data;
        let (leader_count, entries) = data.split_at(8);
        assert_eq!(leader_count, 1u64.to_le_bytes());
        assert_eq!(entries, expected_entries.concat());
    }
}
