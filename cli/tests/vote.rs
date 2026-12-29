#![allow(clippy::arithmetic_side_effects)]
use {
    ml_dsa::{Keypair as _, MlDsa44, SigningKey},
    solana_account::{AccountSharedData, ReadableAccount, state_traits::StateMutWincode as _},
    solana_clap_utils::keypair::DefaultSigner,
    solana_cli::{
        check_balance,
        clap_app::get_clap_app,
        cli::{CliCommand, CliConfig, parse_command, process_command, request_and_confirm_airdrop},
        spend_utils::SpendAmount,
    },
    solana_cli_output::{OutputFormat, parse_sign_only_reply_string},
    solana_client::nonblocking::blockhash_query::Source,
    solana_commitment_config::CommitmentConfig,
    solana_faucet::faucet::run_local_faucet_with_unique_port_for_tests,
    solana_keypair::{Keypair, write_keypair_file},
    solana_native_token::LAMPORTS_PER_SOL,
    solana_net_utils::SocketAddrSpace,
    solana_pubkey::Pubkey,
    solana_rent::Rent,
    solana_rpc_client::nonblocking::rpc_client::RpcClient,
    solana_rpc_client_nonce_utils::nonblocking::blockhash_query::BlockhashQuery,
    solana_sdk_ids::{system_program, vote},
    solana_signer::{Signer, null_signer::NullSigner},
    solana_test_validator::{TestValidator, TestValidatorGenesis},
    solana_vote_interface::{
        instruction::derive_ml_dsa_44_pubkey_address,
        state::{
            ML_DSA_44_PUBLIC_KEY_SIZE, ML_DSA_44_REGISTRATION_TAG, VoteAuthorize, VoteStateV4,
            VoteStateVersions,
        },
    },
    tempfile::tempdir,
    test_case::test_case,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_vote_ml_dsa_44_registration() {
    let withdrawer = Keypair::new();
    let vote_address = Pubkey::new_unique();
    let vote_account = AccountSharedData::new_data_with_space(
        Rent::default().minimum_balance(VoteStateV4::size_of()),
        &VoteStateVersions::new_v4(VoteStateV4 {
            authorized_withdrawer: withdrawer.pubkey(),
            ..VoteStateV4::default()
        }),
        VoteStateV4::size_of(),
        &vote::id(),
    )
    .unwrap();
    let (validator, payer) = TestValidatorGenesis::default_for_tests()
        .add_account(vote_address, vote_account)
        .add_account(
            withdrawer.pubkey(),
            AccountSharedData::empty(LAMPORTS_PER_SOL, &system_program::id()),
        )
        .start_async()
        .await;
    let rpc_client = validator.get_async_rpc_client();
    let dir = tempdir().unwrap();
    let payer_path = dir.path().join("payer.json");
    let withdrawer_path = dir.path().join("withdrawer.json");
    write_keypair_file(&payer, &payer_path).unwrap();
    write_keypair_file(&withdrawer, &withdrawer_path).unwrap();
    let default_signer = DefaultSigner::new("keypair", payer_path.to_str().unwrap());
    let run = async |command: &str, argument: &str| {
        let matches = get_clap_app("solana", "test", "version")
            .get_matches_from_safe([
                "solana",
                command,
                &vote_address.to_string(),
                argument,
                "--authorized-withdrawer",
                withdrawer_path.to_str().unwrap(),
                "--with-compute-unit-price",
                "1",
            ])
            .unwrap();
        let info = parse_command(&matches, &default_signer, &mut None).unwrap();
        process_command(&CliConfig {
            command: info.command,
            signers: info.signers.iter().map(|s| s.as_ref()).collect(),
            json_rpc_url: validator.rpc_url(),
            ..CliConfig::recent_for_tests()
        })
        .await
        .unwrap();
    };

    let (registration, _) = derive_ml_dsa_44_pubkey_address(&vote_address);
    let rent = rpc_client
        .get_minimum_balance_for_rent_exemption(
            ML_DSA_44_REGISTRATION_TAG.len() + ML_DSA_44_PUBLIC_KEY_SIZE,
        )
        .await
        .unwrap();
    let key_path = dir.path().join("ml-dsa-44.json");
    for seed in [[1u8; 32], [2u8; 32]] {
        std::fs::write(&key_path, serde_json::to_vec(&seed).unwrap()).unwrap();
        run("vote-register-ml-dsa-44", key_path.to_str().unwrap()).await;
        let account = rpc_client.get_account(&registration).await.unwrap();
        assert_eq!(account.owner, vote::id());
        assert_eq!(account.lamports, rent);
        let key = SigningKey::<MlDsa44>::from_seed(&seed.into());
        let (tag, public_key) = account.data.split_at(ML_DSA_44_REGISTRATION_TAG.len());
        assert_eq!(tag, ML_DSA_44_REGISTRATION_TAG);
        assert_eq!(public_key, key.verifying_key().encode().as_slice());
    }

    let recipient = Pubkey::new_unique();
    run("vote-unregister-ml-dsa-44", &recipient.to_string()).await;
    assert_eq!(rpc_client.get_balance(&registration).await.unwrap(), 0);
    assert_eq!(rpc_client.get_balance(&recipient).await.unwrap(), rent);
}

#[test_case(None; "base")]
#[test_case(Some(1_000_000); "with_compute_unit_price")]
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_vote_authorize_and_withdraw(compute_unit_price: Option<u64>) {
    let mint_keypair = Keypair::new();
    let faucet_addr = run_local_faucet_with_unique_port_for_tests(mint_keypair.insecure_clone());
    let test_validator = TestValidator::async_start_with_config(
        &mint_keypair,
        Some(faucet_addr),
        SocketAddrSpace::Unspecified,
    )
    .await;

    let rpc_client =
        RpcClient::new_with_commitment(test_validator.rpc_url(), CommitmentConfig::processed());
    let default_signer = Keypair::new();

    let mut config = CliConfig::recent_for_tests();
    config.json_rpc_url = test_validator.rpc_url();
    config.signers = vec![&default_signer];

    request_and_confirm_airdrop(
        &rpc_client,
        &config,
        &config.signers[0].pubkey(),
        1_000_000_000,
    )
    .await
    .unwrap();

    // Create vote account
    let vote_account_keypair = Keypair::new();
    let vote_account_pubkey = vote_account_keypair.pubkey();
    config.signers = vec![&default_signer, &vote_account_keypair];
    config.command = CliCommand::CreateVoteAccount {
        vote_account: 1,
        seed: None,
        identity_account: 0,
        authorized_voter: None,
        authorized_withdrawer: config.signers[0].pubkey(),
        commission: Some(0),
        use_v2_instruction: false,

        inflation_rewards_commission_bps: None,
        inflation_rewards_collector: None,
        block_revenue_commission_bps: None,
        block_revenue_collector: None,
        sign_only: false,
        dump_transaction_message: false,
        blockhash_query: BlockhashQuery::Rpc(Source::Cluster),
        nonce_account: None,
        nonce_authority: 0,
        memo: None,
        fee_payer: 0,
        compute_unit_price,
    };
    process_command(&config).await.unwrap();
    let vote_account = rpc_client
        .get_account(&vote_account_keypair.pubkey())
        .await
        .unwrap();
    let vote_state =
        VoteStateV4::deserialize(vote_account.data(), &vote_account_keypair.pubkey()).unwrap();
    let authorized_withdrawer = vote_state.authorized_withdrawer;
    assert_eq!(authorized_withdrawer, config.signers[0].pubkey());
    let expected_balance = rpc_client
        .get_minimum_balance_for_rent_exemption(VoteStateV4::size_of())
        .await
        .unwrap()
        .max(1);
    check_balance!(expected_balance, &rpc_client, &vote_account_pubkey);

    // Transfer in some more SOL
    config.signers = vec![&default_signer];
    config.command = CliCommand::Transfer {
        amount: SpendAmount::Some(10_000),
        to: vote_account_pubkey,
        from: 0,
        sign_only: false,
        dump_transaction_message: false,
        allow_unfunded_recipient: true,
        no_wait: false,
        blockhash_query: BlockhashQuery::Rpc(Source::Cluster),
        nonce_account: None,
        nonce_authority: 0,
        memo: None,
        fee_payer: 0,
        derived_address_seed: None,
        derived_address_program_id: None,
        compute_unit_price,
    };
    process_command(&config).await.unwrap();
    let expected_balance = expected_balance + 10_000;
    check_balance!(expected_balance, &rpc_client, &vote_account_pubkey);

    // Authorize vote account withdrawal to another signer
    let first_withdraw_authority = Keypair::new();
    config.signers = vec![&default_signer];
    config.command = CliCommand::VoteAuthorize {
        vote_account_pubkey,
        new_authorized_pubkey: first_withdraw_authority.pubkey(),
        vote_authorize: VoteAuthorize::Withdrawer,
        use_v2_instruction: false,
        sign_only: false,
        dump_transaction_message: false,
        blockhash_query: BlockhashQuery::Rpc(Source::Cluster),
        nonce_account: None,
        nonce_authority: 0,
        memo: None,
        fee_payer: 0,
        authorized: 0,
        new_authorized: None,
        compute_unit_price,
    };
    process_command(&config).await.unwrap();
    let vote_account = rpc_client
        .get_account(&vote_account_keypair.pubkey())
        .await
        .unwrap();
    let vote_state =
        VoteStateV4::deserialize(vote_account.data(), &vote_account_keypair.pubkey()).unwrap();
    let authorized_withdrawer = vote_state.authorized_withdrawer;
    assert_eq!(authorized_withdrawer, first_withdraw_authority.pubkey());

    // Authorize vote account withdrawal to another signer with checked instruction
    let withdraw_authority = Keypair::new();
    config.signers = vec![&default_signer, &first_withdraw_authority];
    config.command = CliCommand::VoteAuthorize {
        vote_account_pubkey,
        new_authorized_pubkey: withdraw_authority.pubkey(),
        vote_authorize: VoteAuthorize::Withdrawer,
        use_v2_instruction: false,
        sign_only: false,
        dump_transaction_message: false,
        blockhash_query: BlockhashQuery::Rpc(Source::Cluster),
        nonce_account: None,
        nonce_authority: 0,
        memo: None,
        fee_payer: 0,
        authorized: 1,
        new_authorized: Some(1),
        compute_unit_price,
    };
    process_command(&config).await.unwrap_err(); // unsigned by new authority should fail
    config.signers = vec![
        &default_signer,
        &first_withdraw_authority,
        &withdraw_authority,
    ];
    config.command = CliCommand::VoteAuthorize {
        vote_account_pubkey,
        new_authorized_pubkey: withdraw_authority.pubkey(),
        vote_authorize: VoteAuthorize::Withdrawer,
        use_v2_instruction: false,
        sign_only: false,
        dump_transaction_message: false,
        blockhash_query: BlockhashQuery::Rpc(Source::Cluster),
        nonce_account: None,
        nonce_authority: 0,
        memo: None,
        fee_payer: 0,
        authorized: 1,
        new_authorized: Some(2),
        compute_unit_price,
    };
    process_command(&config).await.unwrap();
    let vote_account = rpc_client
        .get_account(&vote_account_keypair.pubkey())
        .await
        .unwrap();
    let vote_state =
        VoteStateV4::deserialize(vote_account.data(), &vote_account_keypair.pubkey()).unwrap();
    let authorized_withdrawer = vote_state.authorized_withdrawer;
    assert_eq!(authorized_withdrawer, withdraw_authority.pubkey());

    // Withdraw from vote account
    let destination_account = solana_pubkey::new_rand(); // Send withdrawal to new account to make balance check easy
    config.signers = vec![&default_signer, &withdraw_authority];
    config.command = CliCommand::WithdrawFromVoteAccount {
        vote_account_pubkey,
        withdraw_authority: 1,
        withdraw_amount: SpendAmount::Some(1_000),
        allow_vat_withdrawal: false,
        destination_account_pubkey: destination_account,
        sign_only: false,
        dump_transaction_message: false,
        blockhash_query: BlockhashQuery::Rpc(Source::Cluster),
        nonce_account: None,
        nonce_authority: 0,
        memo: None,
        fee_payer: 0,
        compute_unit_price,
    };
    let error = process_command(&config).await.unwrap_err();
    assert!(error.to_string().contains("Validator Admission Ticket"));
    check_balance!(expected_balance, &rpc_client, &vote_account_pubkey);
    check_balance!(0, &rpc_client, &destination_account);

    let CliCommand::WithdrawFromVoteAccount {
        allow_vat_withdrawal,
        ..
    } = &mut config.command
    else {
        unreachable!();
    };
    *allow_vat_withdrawal = true;
    process_command(&config).await.unwrap();
    let expected_balance = expected_balance - 1_000;
    check_balance!(expected_balance, &rpc_client, &vote_account_pubkey);
    check_balance!(1_000, &rpc_client, &destination_account);

    // Re-assign validator identity
    let new_identity_keypair = Keypair::new();
    config.signers.push(&new_identity_keypair);
    config.command = CliCommand::VoteUpdateValidator {
        vote_account_pubkey,
        new_identity_account: 2,
        withdraw_authority: 1,
        sign_only: false,
        dump_transaction_message: false,
        blockhash_query: BlockhashQuery::Rpc(Source::Cluster),
        nonce_account: None,
        nonce_authority: 0,
        memo: None,
        fee_payer: 0,
        compute_unit_price,
    };
    process_command(&config).await.unwrap();

    // Close vote account
    let destination_account = solana_pubkey::new_rand(); // Send withdrawal to new account to make balance check easy
    config.signers = vec![&default_signer, &withdraw_authority];
    config.command = CliCommand::CloseVoteAccount {
        vote_account_pubkey,
        withdraw_authority: 1,
        destination_account_pubkey: destination_account,
        memo: None,
        fee_payer: 0,
        compute_unit_price,
    };
    process_command(&config).await.unwrap();
    check_balance!(0, &rpc_client, &vote_account_pubkey);
    check_balance!(expected_balance, &rpc_client, &destination_account);
}

#[test_case(None; "base")]
#[test_case(Some(1_000_000); "with_compute_unit_price")]
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn test_offline_vote_authorize_and_withdraw(compute_unit_price: Option<u64>) {
    let mint_keypair = Keypair::new();
    let faucet_addr = run_local_faucet_with_unique_port_for_tests(mint_keypair.insecure_clone());
    let test_validator = TestValidator::async_start_with_config(
        &mint_keypair,
        Some(faucet_addr),
        SocketAddrSpace::Unspecified,
    )
    .await;

    let rpc_client =
        RpcClient::new_with_commitment(test_validator.rpc_url(), CommitmentConfig::processed());
    let default_signer = Keypair::new();

    let mut config_payer = CliConfig::recent_for_tests();
    config_payer.json_rpc_url = test_validator.rpc_url();
    config_payer.signers = vec![&default_signer];

    let mut config_offline = CliConfig::recent_for_tests();
    config_offline.json_rpc_url = String::default();
    config_offline.command = CliCommand::ClusterVersion;
    let offline_keypair = Keypair::new();
    config_offline.signers = vec![&offline_keypair];
    // Verify that we cannot reach the cluster
    process_command(&config_offline).await.unwrap_err();

    request_and_confirm_airdrop(
        &rpc_client,
        &config_payer,
        &config_payer.signers[0].pubkey(),
        100_000,
    )
    .await
    .unwrap();
    check_balance!(100_000, &rpc_client, &config_payer.signers[0].pubkey());

    request_and_confirm_airdrop(
        &rpc_client,
        &config_offline,
        &config_offline.signers[0].pubkey(),
        100_000,
    )
    .await
    .unwrap();
    check_balance!(100_000, &rpc_client, &config_offline.signers[0].pubkey());

    // Create vote account with specific withdrawer
    let vote_account_keypair = Keypair::new();
    let vote_account_pubkey = vote_account_keypair.pubkey();
    config_payer.signers = vec![&default_signer, &vote_account_keypair];
    config_payer.command = CliCommand::CreateVoteAccount {
        vote_account: 1,
        seed: None,
        identity_account: 0,
        authorized_voter: None,
        authorized_withdrawer: offline_keypair.pubkey(),
        commission: Some(0),
        use_v2_instruction: false,

        inflation_rewards_commission_bps: None,
        inflation_rewards_collector: None,
        block_revenue_commission_bps: None,
        block_revenue_collector: None,
        sign_only: false,
        dump_transaction_message: false,
        blockhash_query: BlockhashQuery::Rpc(Source::Cluster),
        nonce_account: None,
        nonce_authority: 0,
        memo: None,
        fee_payer: 0,
        compute_unit_price,
    };
    process_command(&config_payer).await.unwrap();
    let vote_account = rpc_client
        .get_account(&vote_account_keypair.pubkey())
        .await
        .unwrap();
    let vote_state =
        VoteStateV4::deserialize(vote_account.data(), &vote_account_keypair.pubkey()).unwrap();
    let authorized_withdrawer = vote_state.authorized_withdrawer;
    assert_eq!(authorized_withdrawer, offline_keypair.pubkey());
    let expected_balance = rpc_client
        .get_minimum_balance_for_rent_exemption(VoteStateV4::size_of())
        .await
        .unwrap()
        .max(1);
    check_balance!(expected_balance, &rpc_client, &vote_account_pubkey);

    // Transfer in some more SOL
    config_payer.signers = vec![&default_signer];
    config_payer.command = CliCommand::Transfer {
        amount: SpendAmount::Some(10_000),
        to: vote_account_pubkey,
        from: 0,
        sign_only: false,
        dump_transaction_message: false,
        allow_unfunded_recipient: true,
        no_wait: false,
        blockhash_query: BlockhashQuery::Rpc(Source::Cluster),
        nonce_account: None,
        nonce_authority: 0,
        memo: None,
        fee_payer: 0,
        derived_address_seed: None,
        derived_address_program_id: None,
        compute_unit_price,
    };
    process_command(&config_payer).await.unwrap();
    let expected_balance = expected_balance + 10_000;
    check_balance!(expected_balance, &rpc_client, &vote_account_pubkey);

    // Authorize vote account withdrawal to another signer, offline
    let withdraw_authority = Keypair::new();
    let blockhash = rpc_client.get_latest_blockhash().await.unwrap();
    config_offline.command = CliCommand::VoteAuthorize {
        vote_account_pubkey,
        new_authorized_pubkey: withdraw_authority.pubkey(),
        vote_authorize: VoteAuthorize::Withdrawer,
        use_v2_instruction: false,
        sign_only: true,
        dump_transaction_message: false,
        blockhash_query: BlockhashQuery::Static(blockhash),
        nonce_account: None,
        nonce_authority: 0,
        memo: None,
        fee_payer: 0,
        authorized: 0,
        new_authorized: None,
        compute_unit_price,
    };
    config_offline.output_format = OutputFormat::JsonCompact;
    let sig_response = process_command(&config_offline).await.unwrap();
    let sign_only = parse_sign_only_reply_string(&sig_response);
    assert!(sign_only.has_all_signers());
    let offline_presigner = sign_only
        .presigner_of(&config_offline.signers[0].pubkey())
        .unwrap();
    config_payer.signers = vec![&offline_presigner];
    config_payer.command = CliCommand::VoteAuthorize {
        vote_account_pubkey,
        new_authorized_pubkey: withdraw_authority.pubkey(),
        vote_authorize: VoteAuthorize::Withdrawer,
        use_v2_instruction: false,
        sign_only: false,
        dump_transaction_message: false,
        blockhash_query: BlockhashQuery::Validated(Source::Cluster, blockhash),
        nonce_account: None,
        nonce_authority: 0,
        memo: None,
        fee_payer: 0,
        authorized: 0,
        new_authorized: None,
        compute_unit_price,
    };
    process_command(&config_payer).await.unwrap();
    let vote_account = rpc_client
        .get_account(&vote_account_keypair.pubkey())
        .await
        .unwrap();
    let vote_state =
        VoteStateV4::deserialize(vote_account.data(), &vote_account_keypair.pubkey()).unwrap();
    let authorized_withdrawer = vote_state.authorized_withdrawer;
    assert_eq!(authorized_withdrawer, withdraw_authority.pubkey());

    // Withdraw from vote account offline
    let destination_account = solana_pubkey::new_rand(); // Send withdrawal to new account to make balance check easy
    let blockhash = rpc_client.get_latest_blockhash().await.unwrap();
    let fee_payer_null_signer = NullSigner::new(&default_signer.pubkey());
    config_offline.signers = vec![&fee_payer_null_signer, &withdraw_authority];
    config_offline.command = CliCommand::WithdrawFromVoteAccount {
        vote_account_pubkey,
        withdraw_authority: 1,
        withdraw_amount: SpendAmount::Some(1_000),
        allow_vat_withdrawal: true,
        destination_account_pubkey: destination_account,
        sign_only: true,
        dump_transaction_message: false,
        blockhash_query: BlockhashQuery::Static(blockhash),
        nonce_account: None,
        nonce_authority: 0,
        memo: None,
        fee_payer: 0,
        compute_unit_price,
    };
    config_offline.output_format = OutputFormat::JsonCompact;
    let sig_response = process_command(&config_offline).await.unwrap();
    let sign_only = parse_sign_only_reply_string(&sig_response);
    let offline_presigner = sign_only
        .presigner_of(&config_offline.signers[1].pubkey())
        .unwrap();
    config_payer.signers = vec![&default_signer, &offline_presigner];
    config_payer.command = CliCommand::WithdrawFromVoteAccount {
        vote_account_pubkey,
        withdraw_authority: 1,
        withdraw_amount: SpendAmount::Some(1_000),
        allow_vat_withdrawal: true,
        destination_account_pubkey: destination_account,
        sign_only: false,
        dump_transaction_message: false,
        blockhash_query: BlockhashQuery::Validated(Source::Cluster, blockhash),
        nonce_account: None,
        nonce_authority: 0,
        memo: None,
        fee_payer: 0,
        compute_unit_price,
    };
    process_command(&config_payer).await.unwrap();
    let expected_balance = expected_balance - 1_000;
    check_balance!(expected_balance, &rpc_client, &vote_account_pubkey);
    check_balance!(1_000, &rpc_client, &destination_account);

    // Re-assign validator identity offline
    let blockhash = rpc_client.get_latest_blockhash().await.unwrap();
    let new_identity_keypair = Keypair::new();
    let new_identity_null_signer = NullSigner::new(&new_identity_keypair.pubkey());
    config_offline.signers = vec![
        &fee_payer_null_signer,
        &withdraw_authority,
        &new_identity_null_signer,
    ];
    config_offline.command = CliCommand::VoteUpdateValidator {
        vote_account_pubkey,
        new_identity_account: 2,
        withdraw_authority: 1,
        sign_only: true,
        dump_transaction_message: false,
        blockhash_query: BlockhashQuery::Static(blockhash),
        nonce_account: None,
        nonce_authority: 0,
        memo: None,
        fee_payer: 0,
        compute_unit_price,
    };
    process_command(&config_offline).await.unwrap();
    config_offline.output_format = OutputFormat::JsonCompact;
    let sig_response = process_command(&config_offline).await.unwrap();
    let sign_only = parse_sign_only_reply_string(&sig_response);
    let offline_presigner = sign_only
        .presigner_of(&config_offline.signers[1].pubkey())
        .unwrap();
    config_payer.signers = vec![&default_signer, &offline_presigner, &new_identity_keypair];
    config_payer.command = CliCommand::VoteUpdateValidator {
        vote_account_pubkey,
        new_identity_account: 2,
        withdraw_authority: 1,
        sign_only: false,
        dump_transaction_message: false,
        blockhash_query: BlockhashQuery::Validated(Source::Cluster, blockhash),
        nonce_account: None,
        nonce_authority: 0,
        memo: None,
        fee_payer: 0,
        compute_unit_price,
    };
    process_command(&config_payer).await.unwrap();

    // Close vote account offline. Must use WithdrawFromVoteAccount and specify amount, since
    // CloseVoteAccount requires RpcClient
    let destination_account = solana_pubkey::new_rand(); // Send withdrawal to new account to make balance check easy
    config_offline.signers = vec![&fee_payer_null_signer, &withdraw_authority];
    config_offline.command = CliCommand::WithdrawFromVoteAccount {
        vote_account_pubkey,
        withdraw_authority: 1,
        withdraw_amount: SpendAmount::Some(expected_balance),
        allow_vat_withdrawal: true,
        destination_account_pubkey: destination_account,
        sign_only: true,
        dump_transaction_message: false,
        blockhash_query: BlockhashQuery::Static(blockhash),
        nonce_account: None,
        nonce_authority: 0,
        memo: None,
        fee_payer: 0,
        compute_unit_price,
    };
    process_command(&config_offline).await.unwrap();
    config_offline.output_format = OutputFormat::JsonCompact;
    let sig_response = process_command(&config_offline).await.unwrap();
    let sign_only = parse_sign_only_reply_string(&sig_response);
    let offline_presigner = sign_only
        .presigner_of(&config_offline.signers[1].pubkey())
        .unwrap();
    config_payer.signers = vec![&default_signer, &offline_presigner];
    config_payer.command = CliCommand::WithdrawFromVoteAccount {
        vote_account_pubkey,
        withdraw_authority: 1,
        withdraw_amount: SpendAmount::Some(expected_balance),
        allow_vat_withdrawal: true,
        destination_account_pubkey: destination_account,
        sign_only: false,
        dump_transaction_message: false,
        blockhash_query: BlockhashQuery::Validated(Source::Cluster, blockhash),
        nonce_account: None,
        nonce_authority: 0,
        memo: None,
        fee_payer: 0,
        compute_unit_price,
    };
    process_command(&config_payer).await.unwrap();
    check_balance!(0, &rpc_client, &vote_account_pubkey);
    check_balance!(expected_balance, &rpc_client, &destination_account);
}
