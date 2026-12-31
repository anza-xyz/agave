#[cfg(feature = "stable-abi")]
use solana_frozen_abi_macro::{StableAbi, StableAbiSample, frozen_abi};
#[expect(deprecated)]
use solana_stake_interface::config::Config as StakeConfig;
use {
    crate::{
        bank::DEFAULT_VAT_TO_BURN_PER_EPOCH,
        block_component_processor::vote_reward::epoch_inflation_account_state::{
            EpochInflationAccountState, VOTE_REWARD_ACCOUNT_ADDR,
        },
        stake_utils,
    },
    agave_feature_set::{FEATURE_NAMES, FeatureSet},
    agave_votor_messages::{
        self,
        consensus_message::{BLS_KEYPAIR_DERIVE_SEED, Block, BlockId},
        migration::GENESIS_CERTIFICATE_ACCOUNT,
        wire::{WireBlockCertMessage, WireCertSignature},
    },
    bitvec::vec::BitVec,
    log::*,
    ml_dsa::{Keypair as _, MlDsa44, SigningKey},
    solana_account::{Account, AccountSharedData, state_traits::StateMutWincode as _},
    solana_bls_signatures::{
        BLS_SIGNATURE_AFFINE_SIZE, Pubkey as BLSPubkey, Signature as BLSSignature,
        keypair::Keypair as BLSKeypair, pubkey::PubkeyCompressed as BLSPubkeyCompressed,
    },
    solana_clock::Epoch,
    solana_cluster_type::ClusterType,
    solana_config_interface::state::ConfigKeys,
    solana_feature_gate_interface::{self as feature, Feature},
    solana_fee_calculator::FeeRateGovernor,
    solana_genesis_config::GenesisConfig,
    solana_keypair::Keypair,
    solana_native_token::LAMPORTS_PER_SOL,
    solana_pubkey::Pubkey,
    solana_rent::Rent,
    solana_sdk_ids::{stake as stake_program, sysvar},
    solana_seed_derivable::SeedDerivable,
    solana_signer::Signer,
    solana_signer_store::encode_base2,
    solana_stake_interface::state::{Authorized, Lockup, Meta, StakeStateV2},
    solana_system_interface::program as system_program,
    solana_sysvar::epoch_rewards,
    solana_vote_interface::{
        instruction::derive_ml_dsa_44_pubkey_address,
        state::{BLS_PUBLIC_KEY_COMPRESSED_SIZE, ML_DSA_44_REGISTRATION_TAG, VoteStateV4},
    },
    solana_vote_program::vote_state,
    std::borrow::Borrow,
    wincode::{SchemaRead, SchemaWrite},
};

// Default amount received by the validator
const VALIDATOR_LAMPORTS: u64 = 890_880;
const MINT_KEYPAIR_SEED: [u8; 32] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25,
    26, 27, 28, 29, 30, 31,
];
const VALIDATOR_STAKE_KEYPAIR_SEED: [u8; 32] = [
    64, 65, 66, 67, 68, 69, 70, 71, 72, 73, 74, 75, 76, 77, 78, 79, 80, 81, 82, 83, 84, 85, 86, 87,
    88, 89, 90, 91, 92, 93, 94, 95,
];

// Default minimum vote account balance used by tests/genesis helpers. This is
// conservative once shorter slot-time regimes lower the live bank VAT burn.
pub fn minimum_vote_account_balance_for_vat(num_epochs: Epoch) -> u64 {
    DEFAULT_VAT_TO_BURN_PER_EPOCH * num_epochs
        + Rent::default().minimum_balance(VoteStateV4::size_of())
}

// Minimum stake lamports required for a valid stake account with non-zero stake.
// This is rent_exempt_reserve + 1 lamport of actual stake.
pub fn minimum_stake_lamports_for_vat(rent: &Rent) -> u64 {
    rent.minimum_balance(StakeStateV2::size_of()) + 1
}

pub fn bootstrap_validator_stake_lamports() -> u64 {
    minimum_stake_lamports_for_vat(&Rent::default())
}

// Number of lamports automatically used for genesis accounts
pub const fn genesis_sysvar_and_builtin_program_lamports() -> u64 {
    const NUM_BUILTIN_PROGRAMS: u64 = 6;
    const NUM_PRECOMPILES: u64 = 3;
    const STAKE_HISTORY_MIN_BALANCE: u64 = 114_979_200;
    const CLOCK_SYSVAR_MIN_BALANCE: u64 = 1_169_280;
    const RENT_SYSVAR_MIN_BALANCE: u64 = 1_009_200;
    const EPOCH_SCHEDULE_SYSVAR_MIN_BALANCE: u64 = 1_120_560;
    const RECENT_BLOCKHASHES_SYSVAR_MIN_BALANCE: u64 = 42_706_560;
    const LAST_RESTART_SLOT_SYSVAR_MIN_BALANCE: u64 = 946_560;

    STAKE_HISTORY_MIN_BALANCE
        + CLOCK_SYSVAR_MIN_BALANCE
        + RENT_SYSVAR_MIN_BALANCE
        + EPOCH_SCHEDULE_SYSVAR_MIN_BALANCE
        + RECENT_BLOCKHASHES_SYSVAR_MIN_BALANCE
        + LAST_RESTART_SLOT_SYSVAR_MIN_BALANCE
        + NUM_BUILTIN_PROGRAMS
        + NUM_PRECOMPILES
}

#[derive(Debug)]
pub struct ValidatorVoteKeypairs {
    pub node_keypair: Keypair,
    pub vote_keypair: Keypair,
    pub stake_keypair: Keypair,
    pub bls_keypair: BLSKeypair,
}

impl ValidatorVoteKeypairs {
    pub fn new(node_keypair: Keypair, vote_keypair: Keypair, stake_keypair: Keypair) -> Self {
        let bls_keypair =
            BLSKeypair::derive_from_signer(&vote_keypair, BLS_KEYPAIR_DERIVE_SEED).unwrap();
        Self {
            node_keypair,
            vote_keypair,
            stake_keypair,
            bls_keypair,
        }
    }

    pub fn new_rand() -> Self {
        let node_keypair = Keypair::new();
        let vote_keypair = Keypair::new();
        let stake_keypair = Keypair::new();
        Self::new(node_keypair, vote_keypair, stake_keypair)
    }
}

pub struct GenesisConfigInfo {
    pub genesis_config: GenesisConfig,
    pub mint_keypair: Keypair,
    pub voting_keypair: Keypair,
    pub validator_pubkey: Pubkey,
}

pub fn create_genesis_config(mint_lamports: u64) -> GenesisConfigInfo {
    // Note that zero lamports for validator stake will result in stake account
    // not being stored in accounts-db but still cached in bank stakes. This
    // causes discrepancy between cached stakes accounts in bank and
    // accounts-db which in particular will break snapshots test.
    create_genesis_config_with_leader(
        mint_lamports,
        &solana_pubkey::new_rand(), // validator_pubkey
        0,                          // validator_stake_lamports
    )
}

#[cfg(feature = "dev-context-only-utils")]
pub fn create_genesis_config_with_default_rent(mint_lamports: u64) -> GenesisConfigInfo {
    create_genesis_config_with_leader_with_mint_keypair_and_feature_set(
        Keypair::from_seed(&MINT_KEYPAIR_SEED).unwrap(),
        mint_lamports,
        &solana_pubkey::new_rand(), // validator_pubkey
        0,                          // validator_stake_lamports
        &FeatureSet::all_enabled(),
        Rent::default(),
    )
}

pub fn create_genesis_config_with_vote_accounts(
    mint_lamports: u64,
    voting_keypairs: &[impl Borrow<ValidatorVoteKeypairs>],
    stakes: Vec<u64>,
) -> GenesisConfigInfo {
    create_genesis_config_with_vote_accounts_and_cluster_type(
        mint_lamports,
        voting_keypairs,
        stakes,
        ClusterType::Development,
        FeatureSet::all_enabled(),
    )
}

#[cfg(feature = "dev-context-only-utils")]
pub fn create_genesis_config_with_tower_vote_accounts(
    mint_lamports: u64,
    voting_keypairs: &[impl Borrow<ValidatorVoteKeypairs>],
    stakes: Vec<u64>,
) -> GenesisConfigInfo {
    let mut feature_set = FeatureSet::all_enabled();
    feature_set.deactivate(&agave_feature_set::alpenglow::id());
    create_genesis_config_with_vote_accounts_and_cluster_type(
        mint_lamports,
        voting_keypairs,
        stakes,
        ClusterType::Development,
        feature_set,
    )
}

pub fn create_genesis_config_with_vote_accounts_and_cluster_type(
    mint_lamports: u64,
    voting_keypairs: &[impl Borrow<ValidatorVoteKeypairs>],
    stakes: Vec<u64>,
    cluster_type: ClusterType,
    feature_set: FeatureSet,
) -> GenesisConfigInfo {
    assert!(!voting_keypairs.is_empty());
    assert_eq!(voting_keypairs.len(), stakes.len());

    // Use deterministic keypair so we don't get confused by randomness in tests
    let mint_keypair = Keypair::from_seed(&MINT_KEYPAIR_SEED).unwrap();
    let voting_keypair = voting_keypairs[0].borrow().vote_keypair.insecure_clone();

    let validator_pubkey = voting_keypairs[0].borrow().node_keypair.pubkey();
    let validator_bls_pubkey = Some(
        voting_keypairs[0]
            .borrow()
            .bls_keypair
            .public
            .to_bytes_compressed(),
    );

    let genesis_config = create_genesis_config_with_leader_ex(
        mint_lamports,
        &mint_keypair.pubkey(),
        &validator_pubkey,
        &voting_keypairs[0].borrow().vote_keypair.pubkey(),
        &voting_keypairs[0].borrow().stake_keypair.pubkey(),
        validator_bls_pubkey,
        stakes[0],
        VALIDATOR_LAMPORTS,
        FeeRateGovernor::new(0, 0), // most tests can't handle transaction fees
        Rent::free(),               // most tests don't expect rent
        cluster_type,
        &feature_set,
        vec![],
    );

    let mut genesis_config_info = GenesisConfigInfo {
        genesis_config,
        mint_keypair,
        voting_keypair,
        validator_pubkey,
    };

    for (validator_voting_keypairs, &stake) in voting_keypairs[1..].iter().zip(&stakes[1..]) {
        let node_pubkey = validator_voting_keypairs.borrow().node_keypair.pubkey();
        let vote_pubkey = validator_voting_keypairs.borrow().vote_keypair.pubkey();
        let stake_pubkey = validator_voting_keypairs.borrow().stake_keypair.pubkey();
        let bls_pubkey = validator_voting_keypairs
            .borrow()
            .bls_keypair
            .public
            .to_bytes_compressed();

        // Ensure minimum lamports for VAT filtering, but only when stake > 0.
        // When stake is explicitly 0, respect that (e.g., for testing unstaked validator filtering).
        let rent = &genesis_config_info.genesis_config.rent;
        let (vote_account_lamports, stake_lamports) = if stake > 0 {
            (
                stake.max(minimum_vote_account_balance_for_vat(100)),
                stake.max(minimum_stake_lamports_for_vat(rent)),
            )
        } else {
            // Zero stake - just need rent exemption, no VAT minimums
            (
                rent.minimum_balance(VoteStateV4::size_of()),
                rent.minimum_balance(StakeStateV2::size_of()),
            )
        };

        let accounts = create_validator(
            rent,
            node_pubkey,
            VALIDATOR_LAMPORTS,
            vote_pubkey,
            vote_account_lamports,
            stake_pubkey,
            stake_lamports,
            Some(bls_pubkey),
        )
        .into_iter()
        .map(|(pubkey, account)| (pubkey, Account::from(account)));
        genesis_config_info.genesis_config.accounts.extend(accounts);
        add_ml_dsa_44_registration(&mut genesis_config_info.genesis_config, &vote_pubkey);
    }

    genesis_config_info
}

pub fn create_genesis_config_with_leader(
    mint_lamports: u64,
    validator_pubkey: &Pubkey,
    validator_stake_lamports: u64,
) -> GenesisConfigInfo {
    // Use deterministic keypair so we don't get confused by randomness in tests
    let mint_keypair = Keypair::from_seed(&MINT_KEYPAIR_SEED).unwrap();

    create_genesis_config_with_leader_with_mint_keypair(
        mint_keypair,
        mint_lamports,
        validator_pubkey,
        validator_stake_lamports,
    )
}

#[cfg(feature = "dev-context-only-utils")]
pub fn create_genesis_config_with_tower_leader(
    mint_lamports: u64,
    validator_pubkey: &Pubkey,
    validator_stake_lamports: u64,
) -> GenesisConfigInfo {
    let mint_keypair = Keypair::from_seed(&MINT_KEYPAIR_SEED).unwrap();
    let mut feature_set = FeatureSet::all_enabled();
    feature_set.deactivate(&agave_feature_set::alpenglow::id());
    create_genesis_config_with_leader_with_mint_keypair_and_feature_set(
        mint_keypair,
        mint_lamports,
        validator_pubkey,
        validator_stake_lamports,
        &feature_set,
        Rent::free(),
    )
}

pub fn create_genesis_config_with_leader_with_mint_keypair(
    mint_keypair: Keypair,
    mint_lamports: u64,
    validator_pubkey: &Pubkey,
    validator_stake_lamports: u64,
) -> GenesisConfigInfo {
    create_genesis_config_with_leader_with_mint_keypair_and_feature_set(
        mint_keypair,
        mint_lamports,
        validator_pubkey,
        validator_stake_lamports,
        &FeatureSet::all_enabled(),
        Rent::free(),
    )
}

fn create_genesis_config_with_leader_with_mint_keypair_and_feature_set(
    mint_keypair: Keypair,
    mint_lamports: u64,
    validator_pubkey: &Pubkey,
    validator_stake_lamports: u64,
    feature_set: &FeatureSet,
    rent: Rent,
) -> GenesisConfigInfo {
    // Use deterministic keypair so we don't get confused by randomness in tests
    let voting_keypair = Keypair::from_seed(&[
        32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 43, 44, 45, 46, 47, 48, 49, 50, 51, 52, 53, 54,
        55, 56, 57, 58, 59, 60, 61, 62, 63,
    ])
    .unwrap();

    let bls_keypair =
        BLSKeypair::derive_from_signer(&voting_keypair, BLS_KEYPAIR_DERIVE_SEED).unwrap();
    let validator_bls_pubkey = Some(bls_keypair.public.to_bytes_compressed());
    let stake_pubkey = Keypair::from_seed(&VALIDATOR_STAKE_KEYPAIR_SEED)
        .unwrap()
        .pubkey();

    let genesis_config = create_genesis_config_with_leader_ex(
        mint_lamports,
        &mint_keypair.pubkey(),
        validator_pubkey,
        &voting_keypair.pubkey(),
        &stake_pubkey,
        validator_bls_pubkey,
        validator_stake_lamports,
        VALIDATOR_LAMPORTS,
        FeeRateGovernor::new(0, 0), // most tests can't handle transaction fees
        rent,
        ClusterType::Development,
        feature_set,
        vec![],
    );

    GenesisConfigInfo {
        genesis_config,
        mint_keypair,
        voting_keypair,
        validator_pubkey: *validator_pubkey,
    }
}

pub fn activate_all_features(genesis_config: &mut GenesisConfig) {
    do_activate_all_features::<true>(genesis_config);
    configure_alpenglow_at_genesis(genesis_config);
}

pub fn activate_alpenglow_at_genesis(genesis_config: &mut GenesisConfig) {
    activate_feature(genesis_config, agave_feature_set::alpenglow::id());
    configure_alpenglow_at_genesis(genesis_config);
}

/// Builds the epoch-zero inflation account for test fixtures that start after genesis.
#[cfg(feature = "dev-context-only-utils")]
pub fn genesis_vote_reward_account(slots_per_epoch: u64, rent: &Rent) -> (Pubkey, Account) {
    (
        *VOTE_REWARD_ACCOUNT_ADDR,
        EpochInflationAccountState::genesis_account(slots_per_epoch, rent),
    )
}

fn configure_alpenglow_at_genesis(genesis_config: &mut GenesisConfig) {
    // PoH is in low power mode
    genesis_config.poh_config.hashes_per_tick = None;

    // This is a dev cluster with alpenglow enabled at genesis. We don't want to test the migration pathway
    // so we add a fake genesis certificate.
    let cert = WireBlockCertMessage {
        block: Block {
            slot: 0,
            block_id: BlockId::default(),
        },
        signature: WireCertSignature {
            signature: BLSSignature([0; BLS_SIGNATURE_AFFINE_SIZE]),
            bitmap: encode_base2(&BitVec::new()).unwrap(),
        },
    };
    let cert_size = wincode::serialized_size(&cert).unwrap();
    let lamports = Rent::default().minimum_balance(cert_size as usize);
    let certificate_account = Account::new_data(lamports, &cert, &system_program::ID).unwrap();

    genesis_config
        .accounts
        .insert(*GENESIS_CERTIFICATE_ACCOUNT, certificate_account);
    EpochInflationAccountState::insert_into_genesis_config(genesis_config);
}

pub fn activate_all_features_tower(genesis_config: &mut GenesisConfig) {
    do_activate_all_features::<false>(genesis_config);
    add_genesis_vote_reward_account(genesis_config);
}

fn do_activate_all_features<const IS_ALPENGLOW: bool>(genesis_config: &mut GenesisConfig) {
    // Activate all features at genesis in development mode
    for feature_id in FeatureSet::default().inactive() {
        if IS_ALPENGLOW || *feature_id != agave_feature_set::alpenglow::id() {
            activate_feature(genesis_config, *feature_id);
        }
    }
}

pub fn deactivate_features(
    genesis_config: &mut GenesisConfig,
    features_to_deactivate: &Vec<Pubkey>,
) {
    // Remove all features in `features_to_skip` from genesis
    for deactivate_feature_pk in features_to_deactivate {
        if FEATURE_NAMES.contains_key(deactivate_feature_pk) {
            genesis_config.accounts.remove(deactivate_feature_pk);
        } else {
            warn!(
                "Feature {deactivate_feature_pk:?} set for deactivation is not a known Feature \
                 public key"
            );
        }
    }
}

pub fn activate_feature(genesis_config: &mut GenesisConfig, feature_id: Pubkey) {
    genesis_config.accounts.insert(
        feature_id,
        Account::from(feature::create_account(
            &Feature {
                activated_at: Some(0),
            },
            std::cmp::max(genesis_config.rent.minimum_balance(Feature::size_of()), 1),
        )),
    );
}

pub fn bls_pubkey_to_compressed_bytes(
    bls_pubkey: &BLSPubkey,
) -> [u8; BLS_PUBLIC_KEY_COMPRESSED_SIZE] {
    let key = BLSPubkeyCompressed::try_from(bls_pubkey).unwrap();
    wincode::serialize(&key).unwrap().try_into().unwrap()
}

/// The deterministic key used for development registrations. Its seed is public,
/// so only use it in local clusters and tests.
pub fn create_test_ml_dsa_44_signing_key(vote_pubkey: &Pubkey) -> SigningKey<MlDsa44> {
    SigningKey::from_seed(&vote_pubkey.to_bytes().into())
}

/// Build a deterministic ML-DSA-44 registration for development and tests only.
pub fn create_ml_dsa_44_registration(
    vote_pubkey: &Pubkey,
    rent: &Rent,
) -> (Pubkey, AccountSharedData) {
    let (pda, _) = derive_ml_dsa_44_pubkey_address(vote_pubkey);
    let key = create_test_ml_dsa_44_signing_key(vote_pubkey);
    let mut data = ML_DSA_44_REGISTRATION_TAG.to_vec();
    data.extend_from_slice(&key.verifying_key().encode());
    let account = AccountSharedData::new_with_data(
        rent.minimum_balance(data.len()).max(1),
        data,
        &solana_vote_program::id(),
    );
    (pda, account)
}

/// Supply a development validator's registration when required by VAT, preserving
/// any registration explicitly provided in the genesis accounts.
pub fn add_ml_dsa_44_registration(genesis_config: &mut GenesisConfig, vote_pubkey: &Pubkey) {
    if genesis_config
        .accounts
        .contains_key(&agave_feature_set::require_pq_finalization_key_for_vat::id())
    {
        let (pda, account) = create_ml_dsa_44_registration(vote_pubkey, &genesis_config.rent);
        genesis_config
            .accounts
            .entry(pda)
            .or_insert_with(|| account.into());
    }
}

pub(crate) fn create_validator(
    rent: &Rent,
    node_pubkey: Pubkey,
    node_lamports: u64,
    vote_pubkey: Pubkey,
    vote_lamports: u64,
    stake_pubkey: Pubkey,
    stake_lamports: u64,
    bls_pubkey: Option<[u8; BLS_PUBLIC_KEY_COMPRESSED_SIZE]>,
) -> Vec<(Pubkey, AccountSharedData)> {
    let vote_account = vote_state::create_v4_account_with_authorized(
        &node_pubkey,
        &vote_pubkey,
        bls_pubkey.unwrap_or([0u8; BLS_PUBLIC_KEY_COMPRESSED_SIZE]),
        &vote_pubkey,
        0,
        &vote_pubkey,
        10_000,
        &node_pubkey,
        vote_lamports,
    );

    let stake_account = stake_utils::create_stake_account(
        &stake_pubkey,
        &vote_pubkey,
        &vote_account,
        rent,
        stake_lamports,
    );

    let node_account = AccountSharedData::empty(node_lamports, &system_program::id());

    vec![
        (vote_pubkey, vote_account),
        (stake_pubkey, stake_account),
        (node_pubkey, node_account),
    ]
}

#[expect(clippy::too_many_arguments)]
pub fn create_genesis_config_with_leader_ex_no_features(
    mint_lamports: u64,
    mint_pubkey: &Pubkey,
    validator_pubkey: &Pubkey,
    validator_vote_account_pubkey: &Pubkey,
    validator_stake_account_pubkey: &Pubkey,
    validator_bls_pubkey: Option<[u8; BLS_PUBLIC_KEY_COMPRESSED_SIZE]>,
    validator_stake_lamports: u64,
    validator_lamports: u64,
    fee_rate_governor: FeeRateGovernor,
    rent: Rent,
    cluster_type: ClusterType,
    mut initial_accounts: Vec<(Pubkey, AccountSharedData)>,
) -> GenesisConfig {
    // Ensure minimum lamports for VAT filtering, but only when stake > 0.
    // VAT requires non-zero stake, a BLS pubkey, and lamports >= the bank's
    // current VAT burn plus rent-exempt minimum. This helper funds with the
    // conservative default burn amount.
    let (vote_account_lamports, stake_lamports) = if validator_stake_lamports > 0 {
        (
            validator_stake_lamports.max(minimum_vote_account_balance_for_vat(100)),
            validator_stake_lamports.max(minimum_stake_lamports_for_vat(&rent)),
        )
    } else {
        // Zero stake - just need rent exemption, no VAT minimums
        (
            rent.minimum_balance(VoteStateV4::size_of()),
            rent.minimum_balance(StakeStateV2::size_of()),
        )
    };

    initial_accounts.push((
        *mint_pubkey,
        AccountSharedData::empty(mint_lamports, &system_program::id()),
    ));
    let mut validator_accounts = create_validator(
        &rent,
        *validator_pubkey,
        validator_lamports,
        *validator_vote_account_pubkey,
        vote_account_lamports,
        *validator_stake_account_pubkey,
        stake_lamports,
        validator_bls_pubkey,
    );
    initial_accounts.append(&mut validator_accounts);

    let native_mint_account = AccountSharedData::new_with_data(
        LAMPORTS_PER_SOL,
        spl_generic_token::token::native_mint::ACCOUNT_DATA.to_vec(),
        &spl_generic_token::token::id(),
    );
    initial_accounts.push((
        spl_generic_token::token::native_mint::id(),
        native_mint_account,
    ));

    let mut genesis_config = GenesisConfig {
        accounts: initial_accounts
            .iter()
            .cloned()
            .map(|(key, account)| (key, Account::from(account)))
            .collect(),
        fee_rate_governor,
        rent,
        cluster_type,
        ..GenesisConfig::default()
    };

    add_genesis_stake_config_account(&mut genesis_config);
    add_genesis_epoch_rewards_account(&mut genesis_config);
    add_genesis_vote_reward_account(&mut genesis_config);

    genesis_config
}

#[expect(clippy::too_many_arguments)]
pub fn create_genesis_config_with_leader_ex(
    mint_lamports: u64,
    mint_pubkey: &Pubkey,
    validator_pubkey: &Pubkey,
    validator_vote_account_pubkey: &Pubkey,
    validator_stake_account_pubkey: &Pubkey,
    validator_bls_pubkey: Option<[u8; BLS_PUBLIC_KEY_COMPRESSED_SIZE]>,
    validator_stake_lamports: u64,
    validator_lamports: u64,
    fee_rate_governor: FeeRateGovernor,
    rent: Rent,
    cluster_type: ClusterType,
    feature_set: &FeatureSet,
    initial_accounts: Vec<(Pubkey, AccountSharedData)>,
) -> GenesisConfig {
    let mut genesis_config = create_genesis_config_with_leader_ex_no_features(
        mint_lamports,
        mint_pubkey,
        validator_pubkey,
        validator_vote_account_pubkey,
        validator_stake_account_pubkey,
        validator_bls_pubkey,
        validator_stake_lamports,
        validator_lamports,
        fee_rate_governor,
        rent,
        cluster_type,
        initial_accounts,
    );

    for feature_id in feature_set.active().keys() {
        activate_feature(&mut genesis_config, *feature_id);
    }
    add_ml_dsa_44_registration(&mut genesis_config, validator_vote_account_pubkey);
    if feature_set.is_active(&agave_feature_set::alpenglow::id()) {
        configure_alpenglow_at_genesis(&mut genesis_config);
    }

    genesis_config
}

/// Wincode mirror of the deprecated [`StakeConfig`], since that type has no wincode schema.
#[cfg_attr(feature = "stable-abi", derive(StableAbi, StableAbiSample))]
#[derive(SchemaRead, SchemaWrite)]
struct SerializableStakeConfig {
    warmup_cooldown_rate: f64,
    slash_penalty: u8,
}

/// Data of the stake program's config account at genesis: a `ConfigKeys` prefix, then the
/// stake config.
///
/// The digest freezes this layout, since genesis writes it on chain.
#[cfg_attr(
    feature = "stable-abi",
    derive(StableAbi, StableAbiSample),
    frozen_abi(
        abi_digest = "FrxVmDThystn6yVz3PjV9BTxGKocrq7LcKfk4VYk5efq",
        abi_serializer = "wincode",
        test_roundtrip = "wire_only"
    )
)]
#[derive(SchemaRead, SchemaWrite)]
struct GenesisStakeConfigAccount {
    /// `ConfigKeys` has no `StableAbi` of its own, so sample the key list directly.
    #[cfg_attr(
        feature = "stable-abi",
        stable_abi_sample(with = "sample_config_keys(rng)")
    )]
    keys: ConfigKeys,
    config: SerializableStakeConfig,
}

#[cfg(feature = "stable-abi")]
fn sample_config_keys(rng: &mut (impl solana_frozen_abi::rand::RngCore + ?Sized)) -> ConfigKeys {
    use solana_frozen_abi::stable_abi::{context::SequenceLenMax, sample_collection_sized};
    ConfigKeys {
        keys: sample_collection_sized(rng, SequenceLenMax(4)),
    }
}

#[expect(deprecated)]
pub fn add_genesis_stake_config_account(genesis_config: &mut GenesisConfig) -> u64 {
    let StakeConfig {
        warmup_cooldown_rate,
        slash_penalty,
    } = StakeConfig::default();
    let data = wincode::serialize(&GenesisStakeConfigAccount {
        keys: ConfigKeys { keys: vec![] },
        config: SerializableStakeConfig {
            warmup_cooldown_rate,
            slash_penalty,
        },
    })
    .unwrap();
    let lamports = std::cmp::max(genesis_config.rent.minimum_balance(data.len()), 1);
    let account = AccountSharedData::from(Account {
        lamports,
        data,
        owner: solana_sdk_ids::config::id(),
        ..Account::default()
    });

    genesis_config.add_account(solana_stake_interface::config::id(), account);

    lamports
}

pub fn add_genesis_epoch_rewards_account(genesis_config: &mut GenesisConfig) -> u64 {
    let data = vec![0; epoch_rewards::SIZE];
    let lamports = std::cmp::max(genesis_config.rent.minimum_balance(data.len()), 1);

    let account = AccountSharedData::new_with_data(lamports, data, &sysvar::id());

    genesis_config.add_account(epoch_rewards::id(), account);

    lamports
}

/// Adds the epoch-zero reward budget needed at the first epoch boundary.
pub fn add_genesis_vote_reward_account(genesis_config: &mut GenesisConfig) {
    genesis_config
        .accounts
        .entry(*VOTE_REWARD_ACCOUNT_ADDR)
        .or_insert_with(|| {
            EpochInflationAccountState::genesis_account(
                genesis_config.epoch_schedule.slots_per_epoch,
                &genesis_config.rent,
            )
        });
}

// genesis investor accounts
pub fn create_lockup_stake_account(
    authorized: &Authorized,
    lockup: &Lockup,
    rent: &Rent,
    lamports: u64,
) -> AccountSharedData {
    let rent_exempt_reserve = rent.minimum_balance(StakeStateV2::size_of());
    assert!(
        lamports >= rent_exempt_reserve,
        "lamports: {lamports} is less than rent_exempt_reserve {rent_exempt_reserve}"
    );

    AccountSharedData::new_data_with_space(
        lamports,
        &StakeStateV2::Initialized(Meta {
            authorized: *authorized,
            lockup: *lockup,
            #[expect(deprecated)]
            rent_exempt_reserve,
        }),
        StakeStateV2::size_of(),
        &stake_program::id(),
    )
    .expect("stake state fits StakeStateV2::size_of()")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Naming the two halves as one struct must not move any bytes. The frozen digest
    /// covers their agreement with `StakeConfig`.
    #[test]
    #[expect(deprecated)]
    fn test_genesis_stake_config_account_layout() {
        let config = StakeConfig::default();
        let mut expected = wincode::serialize(&ConfigKeys { keys: vec![] }).unwrap();
        expected.extend_from_slice(
            &wincode::serialize(&SerializableStakeConfig {
                warmup_cooldown_rate: config.warmup_cooldown_rate,
                slash_penalty: config.slash_penalty,
            })
            .unwrap(),
        );

        let mut genesis_config = GenesisConfig::default();
        add_genesis_stake_config_account(&mut genesis_config);
        let account = &genesis_config.accounts[&solana_stake_interface::config::id()];
        assert_eq!(account.data, expected);
    }

    fn assert_alpenglow_genesis(genesis_config: &GenesisConfig) {
        assert!(
            genesis_config
                .accounts
                .contains_key(&agave_feature_set::alpenglow::id())
        );
        assert!(
            genesis_config
                .accounts
                .contains_key(&agave_feature_set::alpenglow_fast_leader_handover::id())
        );
        assert!(
            genesis_config
                .accounts
                .contains_key(&GENESIS_CERTIFICATE_ACCOUNT)
        );
        assert!(genesis_config.poh_config.hashes_per_tick.is_none());
    }

    fn assert_tower_genesis(genesis_config: &GenesisConfig) {
        assert!(
            !genesis_config
                .accounts
                .contains_key(&agave_feature_set::alpenglow::id())
        );
        assert!(
            genesis_config
                .accounts
                .contains_key(&agave_feature_set::alpenglow_fast_leader_handover::id())
        );
        assert!(
            !genesis_config
                .accounts
                .contains_key(&GENESIS_CERTIFICATE_ACCOUNT)
        );
    }

    #[test]
    fn test_default_genesis_is_alpenglow() {
        assert_alpenglow_genesis(&create_genesis_config(1_000_000).genesis_config);
    }

    #[test]
    fn test_default_vote_account_genesis_is_alpenglow() {
        let validator = ValidatorVoteKeypairs::new_rand();
        let genesis_config =
            create_genesis_config_with_vote_accounts(1_000_000, &[validator], vec![1])
                .genesis_config;
        assert_alpenglow_genesis(&genesis_config);
    }

    #[test]
    fn test_genesis_registers_all_vat_keys() {
        let validators = [
            ValidatorVoteKeypairs::new_rand(),
            ValidatorVoteKeypairs::new_rand(),
        ];
        let genesis = create_genesis_config_with_vote_accounts(1_000_000, &validators, vec![2, 1]);
        let bank = crate::bank::Bank::new_for_tests(&genesis.genesis_config);
        let ranks = bank.get_rank_map(0).unwrap();
        assert_eq!(ranks.len(), validators.len());
        for (_, entry) in ranks.iter() {
            let (pda, _) = derive_ml_dsa_44_pubkey_address(&entry.vote_account_pubkey);
            let account = &genesis.genesis_config.accounts[&pda];
            assert!(account.lamports > 0);
            assert_eq!(account.owner, solana_vote_program::id());
            assert_eq!(
                account
                    .data
                    .strip_prefix(ML_DSA_44_REGISTRATION_TAG)
                    .unwrap(),
                entry.ml_dsa_44_pubkey.as_deref().unwrap()
            );
        }
    }

    #[test]
    fn test_activate_all_features_includes_alpenglow() {
        let mut genesis_config = GenesisConfig::default();
        activate_all_features(&mut genesis_config);
        assert_alpenglow_genesis(&genesis_config);
    }

    #[test]
    fn test_tower_genesis_helpers_disable_alpenglow() {
        let validator = ValidatorVoteKeypairs::new_rand();
        let vote_account_genesis =
            create_genesis_config_with_tower_vote_accounts(1_000_000, &[validator], vec![1])
                .genesis_config;
        assert_tower_genesis(&vote_account_genesis);

        let leader_genesis =
            create_genesis_config_with_tower_leader(1_000_000, &Pubkey::new_unique(), 1)
                .genesis_config;
        assert_tower_genesis(&leader_genesis);
        assert!(
            leader_genesis
                .accounts
                .contains_key(&VOTE_REWARD_ACCOUNT_ADDR)
        );

        let mut activated_genesis = GenesisConfig::default();
        activate_all_features_tower(&mut activated_genesis);
        assert_tower_genesis(&activated_genesis);
    }
}
