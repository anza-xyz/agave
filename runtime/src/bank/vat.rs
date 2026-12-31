//! Validator Admission Ticket selection (SIMD-0357 and SIMD-0772).
use {
    super::{Bank, MAX_ALPENGLOW_VOTE_ACCOUNTS, rewards_calculation_thread_pool},
    crate::{
        epoch_stakes::{EpochMlDsa44Pubkeys, MlDsa44Pubkey, VersionedEpochStakes},
        stakes::{SerdeStakesToStakeFormat, Stakes},
    },
    ahash::AHashMap,
    rayon::{ThreadPool, prelude::*},
    solana_account::ReadableAccount,
    solana_clock::{Epoch, Slot},
    solana_measure::measure_us,
    solana_pubkey::Pubkey,
    solana_vote::vote_account::{VatCandidates, VoteAccounts},
    solana_vote_interface::{
        instruction::derive_ml_dsa_44_pubkey_address, state::ML_DSA_44_REGISTRATION_TAG,
    },
    std::sync::Arc,
};

#[derive(Clone)]
pub(super) struct VatSelection {
    pub(super) vote_accounts: VoteAccounts,
    ml_dsa_44_pubkeys: Option<EpochMlDsa44Pubkeys>,
}

impl VatSelection {
    pub(super) fn into_epoch_stakes(
        self,
        epoch: Epoch,
        leader_schedule_epoch: Epoch,
    ) -> VersionedEpochStakes {
        let stakes = SerdeStakesToStakeFormat::Account(Stakes::new(self.vote_accounts, epoch));
        match self.ml_dsa_44_pubkeys {
            Some(keys) => VersionedEpochStakes::new_with_ml_dsa_44_pubkeys(
                stakes,
                leader_schedule_epoch,
                keys,
            ),
            None => VersionedEpochStakes::new(stakes, leader_schedule_epoch),
        }
    }
}

impl Bank {
    /// First slot eligible for SIMD-0772 voting. A live VAT transition needs two
    /// epoch boundaries. Genesis initializes both admitted sets immediately.
    pub fn pq_finalization_activation_slot(&self) -> Option<Slot> {
        let features = &self.feature_set;
        if !features.snapshot().enable_pq_finalization_votes {
            return None;
        }
        let activation =
            features.activated_slot(&agave_feature_set::enable_pq_finalization_votes::ID)?;
        let vat =
            features.activated_slot(&agave_feature_set::require_pq_finalization_key_for_vat::ID)?;
        if vat == 0 {
            return Some(activation);
        }
        let schedule = self.epoch_schedule();
        let first_epoch = schedule.get_epoch(vat).saturating_add(2);
        Some(activation.max(schedule.get_first_slot_in_epoch(first_epoch)))
    }

    pub(super) fn select_vote_accounts_for_vat(
        &self,
        vote_accounts: &VoteAccounts,
        thread_pool: &ThreadPool,
    ) -> VatSelection {
        let features = self.feature_set.snapshot();
        let candidates = vote_accounts.vat_candidates(
            MAX_ALPENGLOW_VOTE_ACCOUNTS,
            self.minimum_vote_account_balance_for_vat(),
            features.block_revenue_sharing,
        );
        if features.require_pq_finalization_key_for_vat {
            let num_lookups = candidates.entries().len();
            let (selection, elapsed_us) = measure_us!(thread_pool.install(|| {
                select_with_unique_registrations(candidates, |vote| {
                    self.load_ml_dsa_44_pubkey(vote)
                })
            }));
            datapoint_info!(
                "bank-vat-selection",
                ("slot", self.slot(), i64),
                ("registration_lookups", num_lookups, i64),
                ("admitted", selection.vote_accounts.len(), i64),
                ("registration_and_ranking_us", elapsed_us, i64),
            );
            selection
        } else {
            VatSelection {
                vote_accounts: candidates.select(),
                ml_dsa_44_pubkeys: None,
            }
        }
    }

    pub(super) fn current_vat_selection(&self) -> VatSelection {
        self.select_vote_accounts_for_vat(
            self.stakes_cache.stakes().vote_accounts(),
            rewards_calculation_thread_pool(),
        )
    }

    pub(super) fn load_ml_dsa_44_pubkey(&self, vote: &Pubkey) -> Option<Arc<MlDsa44Pubkey>> {
        let (pda, _) = derive_ml_dsa_44_pubkey_address(vote);
        let account = self.get_account_do_not_populate_read_cache(&pda)?;
        if !solana_vote_program::check_id(account.owner()) {
            return None;
        }
        let key = account.data().strip_prefix(ML_DSA_44_REGISTRATION_TAG)?;
        Some(Arc::new(key.try_into().ok()?))
    }
}

// SIMD-0772 counts duplicates before ranking. Even a candidate below the stake
// cutoff can disqualify a higher-staked one. Read each surviving PDA only once.
fn select_with_unique_registrations(
    mut candidates: VatCandidates<'_>,
    load: impl Fn(&Pubkey) -> Option<Arc<MlDsa44Pubkey>> + Sync,
) -> VatSelection {
    // Bound the temporary parallel load buffer. Only one copy of each distinct
    // key survives a batch, even when many accounts register the same key.
    let mut unique = AHashMap::new();
    let mut registrations = Vec::new();
    for batch in candidates.entries().chunks(MAX_ALPENGLOW_VOTE_ACCOUNTS) {
        batch
            .par_iter()
            .map(|(vote, _, _)| load(vote).map(|key| (**vote, key)))
            .collect_into_vec(&mut registrations);
        for (vote, key) in registrations.drain(..).flatten() {
            unique
                .entry(key)
                .and_modify(|owner| *owner = None)
                .or_insert(Some(vote));
        }
    }
    let mut keys: EpochMlDsa44Pubkeys = unique
        .into_iter()
        .filter_map(|(key, vote)| Some((vote?, key)))
        .collect();
    candidates.retain(|vote| keys.contains_key(vote));
    let vote_accounts = candidates.select();
    // Don't carry an allocation sized for all candidates into every epoch snapshot.
    if keys.len() != vote_accounts.len() {
        keys = vote_accounts
            .iter()
            .map(|(vote, _)| (*vote, keys.remove(vote).unwrap()))
            .collect();
    }
    VatSelection {
        vote_accounts,
        ml_dsa_44_pubkeys: Some(keys),
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            bank::tests::new_from_parent_next_epoch,
            genesis_utils::{
                ValidatorVoteKeypairs, create_genesis_config_with_vote_accounts_and_cluster_type,
            },
        },
        agave_feature_set::FeatureSet,
        solana_account::{AccountSharedData, WritableAccount},
        solana_cluster_type::ClusterType,
        solana_feature_gate_interface::{self as feature, Feature},
        solana_rent::Rent,
        solana_sdk_ids::system_program,
        solana_signer::Signer,
        solana_vote::vote_account::VoteAccount,
        solana_vote_interface::state::ML_DSA_44_PUBLIC_KEY_SIZE,
        std::sync::atomic::{AtomicUsize, Ordering},
    };

    fn registration(value: u8) -> AccountSharedData {
        let mut data = ML_DSA_44_REGISTRATION_TAG.to_vec();
        data.extend([value; ML_DSA_44_PUBLIC_KEY_SIZE]);
        AccountSharedData::new_with_data(
            Rent::default().minimum_balance(data.len()),
            data,
            &solana_vote_program::id(),
        )
    }

    #[test]
    fn test_vat_registration_format() {
        let (bank, _forks) = Bank::new_with_bank_forks_for_tests(
            &crate::genesis_utils::create_genesis_config(100).genesis_config,
        );
        let vote = Pubkey::new_unique();
        let (pda, _) = derive_ml_dsa_44_pubkey_address(&vote);
        let valid = registration(7);
        bank.store_account(&Pubkey::new_unique(), &valid);
        assert!(bank.load_ml_dsa_44_pubkey(&vote).is_none());
        let mut wrong_owner = valid.clone();
        wrong_owner.set_owner(system_program::id());
        let mut wrong_tag = valid.clone();
        wrong_tag.data_as_mut_slice()[0] ^= 1;
        let mut short = valid.clone();
        short.set_data_from_slice(&valid.data()[..valid.data().len() - 1]);
        let mut long = valid.clone();
        long.extend_from_slice(&[0]);
        for invalid in [wrong_owner, wrong_tag, short, long] {
            bank.store_account(&pda, &invalid);
            assert!(bank.load_ml_dsa_44_pubkey(&vote).is_none());
        }
        bank.store_account(&pda, &valid);
        assert_eq!(
            bank.load_ml_dsa_44_pubkey(&vote).as_deref(),
            Some(&[7; ML_DSA_44_PUBLIC_KEY_SIZE])
        );
    }

    #[test]
    fn test_vat_checks_duplicates_below_cutoff_and_only_loads_candidates_once() {
        let account = VoteAccount::new_random();
        let mut unfunded = account.account().clone();
        unfunded.set_lamports(0);
        let unfunded = VoteAccount::try_from(unfunded).unwrap();
        let votes = std::array::from_fn::<_, 8, _>(|_| Pubkey::new_unique());
        let mut accounts = VoteAccounts::default();
        for (&vote, stake) in votes.iter().zip([100, 90, 80, 70, 60, 1, 0, 50]) {
            let account = if vote == votes[7] {
                &unfunded
            } else {
                &account
            };
            accounts.insert(vote, account.clone(), || stake);
        }
        let calls = [const { AtomicUsize::new(0) }; 8];
        let selection =
            select_with_unique_registrations(accounts.vat_candidates(2, 1, false), |vote| {
                let i = votes.iter().position(|v| v == vote).unwrap();
                calls[i].fetch_add(1, Ordering::Relaxed);
                // The highest and lowest staked candidates share a key. The second
                // candidate is unregistered. Other keys differ only in the last byte.
                let value = match i {
                    0 | 5 => 0,
                    1 => return None,
                    2..=4 => i as u8,
                    _ => panic!("ineligible account reached the PDA loader"),
                };
                let mut key = [0; ML_DSA_44_PUBLIC_KEY_SIZE];
                *key.last_mut().unwrap() = value;
                Some(Arc::new(key))
            });
        assert_eq!(calls.map(AtomicUsize::into_inner), [1, 1, 1, 1, 1, 1, 0, 0]);
        let keys = selection.ml_dsa_44_pubkeys.unwrap();
        assert_eq!(keys.len(), 2);
        assert_eq!(selection.vote_accounts.len(), 2);
        for vote in &votes[2..4] {
            assert!(keys.contains_key(vote));
            assert!(selection.vote_accounts.get(vote).is_some());
        }
    }

    #[test]
    fn test_vat_duplicate_across_load_batches() {
        let limit = MAX_ALPENGLOW_VOTE_ACCOUNTS;
        let account = VoteAccount::new_random();
        let accounts: VoteAccounts = (0..limit + 2)
            .map(|_| (Pubkey::new_unique(), (1, account.clone())))
            .collect();
        let candidates = accounts.vat_candidates(limit, 0, false);
        // With all stakes equal, a premature cutoff would exclude every account.
        // The duplicate straddles the batch boundary and leaves exactly 2,000.
        let first = *candidates.entries()[0].0;
        let second = *candidates.entries()[limit].0;
        let selection = select_with_unique_registrations(candidates, |vote| {
            let mut key = [0; ML_DSA_44_PUBLIC_KEY_SIZE];
            let id = if *vote == second { &first } else { vote };
            key[..size_of::<Pubkey>()].copy_from_slice(id.as_ref());
            Some(Arc::new(key))
        });
        assert_eq!(selection.vote_accounts.len(), limit);
        assert!(selection.vote_accounts.get(&first).is_none());
        assert!(selection.vote_accounts.get(&second).is_none());
        assert_eq!(selection.ml_dsa_44_pubkeys.unwrap().len(), limit);
    }

    #[test]
    fn test_vat_activation_and_epoch_key_rotation() {
        let validators = std::array::from_fn::<_, 4, _>(|_| ValidatorVoteKeypairs::new_rand());
        let votes = validators.each_ref().map(|v| v.vote_keypair.pubkey());
        let pdas = votes.map(|vote| derive_ml_dsa_44_pubkey_address(&vote).0);
        let gate = agave_feature_set::require_pq_finalization_key_for_vat::id();
        let mut features = FeatureSet::all_enabled();
        features.deactivate(&gate);
        let genesis = create_genesis_config_with_vote_accounts_and_cluster_type(
            100,
            &validators,
            vec![100, 90, 80, 1],
            ClusterType::Development,
            features,
        );
        let (bank, forks) = Bank::new_with_bank_forks_for_tests(&genesis.genesis_config);
        assert_eq!(bank.pq_finalization_activation_slot(), None);
        for (pda, value) in pdas.iter().zip([1, 2, 1]) {
            bank.store_account_and_update_capitalization(pda, &registration(value));
        }
        assert_eq!(bank.get_top_epoch_stakes().vote_accounts().len(), 4);
        assert!(bank.get_vat_health_for_next_epoch(&votes[3]).is_ok());
        bank.store_account_and_update_capitalization(
            &gate,
            &feature::create_account(&Feature::default(), 1),
        );
        let balances = votes.map(|vote| bank.get_balance(&vote));
        let bank = new_from_parent_next_epoch(bank, &forks, 1);
        assert!(
            bank.feature_set
                .snapshot()
                .require_pq_finalization_key_for_vat
        );
        assert!(matches!(
            bank.get_vat_health_for_next_epoch(&votes[3]),
            Err(crate::bank::VATHealthError::InvalidMlDsa44Registration)
        ));
        assert!(bank.get_vat_health_for_next_epoch(&votes[1]).is_ok());
        assert_eq!(
            bank.pq_finalization_activation_slot(),
            Some(bank.epoch_schedule().get_first_slot_in_epoch(3)),
        );
        let previous = bank.epoch_stakes(1).unwrap().bls_pubkey_to_rank_map();
        assert_eq!(previous.len(), 4);
        assert!(
            previous
                .iter()
                .all(|(_, entry)| entry.ml_dsa_44_pubkey.is_none())
        );
        // Only the unique registration is admitted and charged.
        let selected = bank.epoch_vote_accounts(2).unwrap();
        assert_eq!(selected.len(), 1);
        assert!(selected.contains_key(&votes[1]));
        for (i, vote) in votes.iter().enumerate() {
            let burn = if i == 1 {
                bank.vat_to_burn_per_epoch()
            } else {
                0
            };
            assert_eq!(bank.get_balance(vote), balances[i] - burn);
        }

        bank.store_account(&pdas[0], &registration(3));
        bank.store_account(&pdas[1], &registration(4));
        let bank = new_from_parent_next_epoch(bank, &forks, 1);
        bank.store_account_and_update_capitalization(&pdas[1], &AccountSharedData::default());
        let bank = new_from_parent_next_epoch(bank, &forks, 1);
        // Build the rank maps lazily after rotating and then closing the PDA.
        for (epoch, expected) in [(2, vec![2]), (3, vec![3, 4, 1]), (4, vec![3, 1])] {
            let map = bank.epoch_stakes(epoch).unwrap().bls_pubkey_to_rank_map();
            let actual: Vec<_> = map
                .iter()
                .map(|(_, entry)| entry.ml_dsa_44_pubkey.as_ref().unwrap()[0])
                .collect();
            assert_eq!(actual, expected);
        }
    }
}
