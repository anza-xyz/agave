//! A rotation submitted in mini-epoch M is sampled before executing the first
//! block of M+1. The root can then verify votes for M+2 before M+2 starts.
//! Only the compressed keys are persisted. EpochStakes supplies the immutable
//! roster, identity, stake and rank order for each target mini-epoch.

use {
    super::{Bank, MAX_ALPENGLOW_VOTE_ACCOUNTS},
    crate::epoch_stakes::BLSPubkeyToRankMap,
    solana_account::{AccountSharedData, ReadableAccount},
    solana_clock::{Epoch, Slot},
    solana_pubkey::Pubkey,
    solana_sdk_ids::system_program,
    solana_vote_interface::state::BLS_PUBLIC_KEY_COMPRESSED_SIZE,
    std::{
        collections::{HashMap, HashSet},
        sync::{Arc, LazyLock, OnceLock},
    },
    wincode::{SchemaRead, SchemaWrite},
};

const MINI_EPOCH_SLOTS: Slot = 72_000;
type Key = [u8; BLS_PUBLIC_KEY_COMPRESSED_SIZE];

pub(crate) static BLS_KEY_SCHEDULE_ACCOUNT: LazyLock<Pubkey> = LazyLock::new(|| {
    Pubkey::find_program_address(&[b"bls_key_schedule"], &agave_feature_set::alpenglow::ID).0
});

#[derive(Debug, SchemaRead, SchemaWrite)]
struct KeySet {
    start: Slot,
    keys: Vec<Key>,
    #[wincode(skip)]
    map: OnceLock<Arc<BLSPubkeyToRankMap>>,
}

#[derive(Clone, Debug, Default, SchemaRead, SchemaWrite)]
pub(super) struct BlsKeySchedule {
    // Previous (late rewards/finalization), current, and next (root lookahead).
    sets: Vec<Arc<KeySet>>,
}

static MAX_SIZE: LazyLock<usize> = LazyLock::new(|| {
    let set = Arc::new(KeySet {
        start: Slot::MAX,
        keys: vec![[0; BLS_PUBLIC_KEY_COMPRESSED_SIZE]; MAX_ALPENGLOW_VOTE_ACCOUNTS],
        map: OnceLock::new(),
    });
    wincode::serialized_size(&BlsKeySchedule { sets: vec![set; 3] }).unwrap() as usize
});

impl KeySet {
    fn capture(bank: &Bank, start: Slot, previous: Option<&KeySet>) -> Self {
        let mut keys = Vec::new();
        if let Some(map) = bank
            .epoch_stakes_from_slot(start)
            .and_then(|stakes| stakes.try_bls_pubkey_to_rank_map())
        {
            assert!(map.len() <= MAX_ALPENGLOW_VOTE_ACCOUNTS);
            let votes = bank.vote_accounts();
            keys = match previous {
                Some(set)
                    if bank.epoch_schedule.get_epoch(set.start)
                        == bank.epoch_schedule.get_epoch(start) =>
                {
                    set.keys.clone()
                }
                _ => {
                    let mut initial: Vec<_> = map
                        .iter()
                        .map(|(_, entry)| entry.bls_pubkey.to_bytes_compressed())
                        .collect();
                    // Ranks can change across stake epochs. Carry forward keys
                    // by vote address, including when a live account was closed.
                    if let Some(set) = previous
                        && let Some(old_map) = bank
                            .epoch_stakes_from_slot(set.start)
                            .and_then(|stakes| stakes.try_bls_pubkey_to_rank_map())
                    {
                        let incumbents = map
                            .iter()
                            .map(|(_, entry)| {
                                let rank =
                                    old_map.get_rank_for_vote_pubkey(&entry.vote_account_pubkey)?;
                                Some(set.keys[usize::from(*rank)])
                            })
                            .collect();
                        apply_rotations(&mut initial, incumbents);
                    }
                    initial
                }
            };
            let proposed = map
                .iter()
                .map(|(_, entry)| {
                    votes
                        .get(&entry.vote_account_pubkey)?
                        .1
                        .vote_state_view()
                        .bls_pubkey_compressed()
                })
                .collect();
            apply_rotations(&mut keys, proposed);
        }
        Self {
            start,
            keys,
            map: OnceLock::new(),
        }
    }
}

// Vote program state contains only PoP-verified keys. Reserve every incumbent
// key for this transition so a conflicting proposal can't displace another
// validator, even if that validator's own rotation fails.
fn apply_rotations(keys: &mut [Key], proposed: Vec<Option<Key>>) {
    let reserved: HashSet<_> = keys.iter().copied().collect();
    let mut counts = HashMap::new();
    for &key in proposed.iter().flatten() {
        *counts.entry(key).or_insert(0) += 1;
    }
    for (current, proposal) in keys.iter_mut().zip(proposed) {
        if let Some(key) = proposal
            && !reserved.contains(&key)
            && counts[&key] == 1
        {
            *current = key;
        }
    }
}

impl Bank {
    // Align mini-epochs with normal stake epochs, including on warmup networks.
    // A fixed rank vector requires the target roster to be known at the cutoff
    // and to remain constant throughout the window.
    fn bls_window_start(&self, slot: Slot) -> Option<Slot> {
        let schedule = self.epoch_schedule();
        if !self.feature_set.snapshot().bls_key_rotation
            || !schedule.slots_per_epoch.is_multiple_of(MINI_EPOCH_SLOTS)
            || schedule.leader_schedule_slot_offset < MINI_EPOCH_SLOTS
        {
            return None;
        }
        let offset = slot.checked_sub(schedule.first_normal_slot)?;
        Some(slot - offset % MINI_EPOCH_SLOTS)
    }

    fn first_bls_rotation(&self) -> Slot {
        let activation = self
            .feature_set
            .activated_slot(&agave_feature_set::bls_key_rotation::ID)
            .expect("BLS key rotation is active");
        self.bls_window_start(activation)
            .unwrap_or(self.epoch_schedule().first_normal_slot)
            .saturating_add(2 * MINI_EPOCH_SLOTS)
    }

    pub(super) fn update_bls_key_schedule(&mut self, parent_slot: Slot) {
        let Some(current) = self.bls_window_start(self.slot()) else {
            return;
        };
        if parent_slot >= current {
            return;
        }
        let next = current.saturating_add(MINI_EPOCH_SLOTS);
        let first = self.first_bls_rotation();
        if next < first {
            return;
        }

        let mut schedule = (*self.bls_key_schedule).clone();
        let oldest = current.saturating_sub(MINI_EPOCH_SLOTS).max(first);
        schedule.sets.retain(|set| set.start >= oldest);
        // Usually just 'next'. Bound work for warps and skipped slots, which
        // have no intervening transactions to change the sampled vote state.
        for start in (oldest..=next).step_by(MINI_EPOCH_SLOTS as usize) {
            if schedule.sets.iter().any(|set| set.start == start) {
                continue;
            }
            let set = KeySet::capture(self, start, schedule.sets.last().map(Arc::as_ref));
            schedule.sets.push(Arc::new(set));
        }

        let data = wincode::serialize(&schedule).unwrap();
        assert!(data.len() <= *MAX_SIZE);
        let lamports = self.get_minimum_balance_for_rent_exemption(*MAX_SIZE);
        let account = AccountSharedData::new_with_data(lamports, data, &system_program::ID);
        self.store_account_and_update_capitalization(&BLS_KEY_SCHEDULE_ACCOUNT, &account);
        self.bls_key_schedule = Arc::new(schedule);
    }

    pub(super) fn restore_bls_key_schedule(&mut self, slot: Slot) {
        let Some(current) = self.bls_window_start(slot) else {
            return;
        };
        let next = current.saturating_add(MINI_EPOCH_SLOTS);
        let oldest = current
            .saturating_sub(MINI_EPOCH_SLOTS)
            .max(self.first_bls_rotation());
        if next < oldest {
            return;
        }
        let account = self
            .get_account(&BLS_KEY_SCHEDULE_ACCOUNT)
            .expect("missing BLS key schedule after first cutoff");
        assert_eq!(account.owner(), &system_program::ID);
        assert!(account.data().len() <= *MAX_SIZE);
        let schedule: BlsKeySchedule =
            wincode::deserialize(account.data()).expect("malformed BLS key schedule");
        assert!(
            schedule
                .sets
                .iter()
                .map(|set| set.start)
                .eq((oldest..=next).step_by(MINI_EPOCH_SLOTS as usize))
        );
        for set in &schedule.sets {
            let len = self
                .epoch_stakes_from_slot(set.start)
                .and_then(|stakes| stakes.try_bls_pubkey_to_rank_map())
                .map_or(0, |map| map.len());
            assert_eq!(set.keys.len(), len);
            assert!(len <= MAX_ALPENGLOW_VOTE_ACCOUNTS);
        }
        self.bls_key_schedule = Arc::new(schedule);
    }

    // An absent set inside Some denotes the original epoch map. Never
    // substitute the epoch map for an expired or unscheduled rotation.
    fn rank_map_source(&self, slot: Slot) -> Option<(Epoch, Option<&KeySet>)> {
        let epoch = self.epoch_schedule.get_epoch(slot);
        let (Some(current), Some(start)) = (
            self.bls_window_start(self.slot()),
            self.bls_window_start(slot),
        ) else {
            return Some((epoch, None));
        };
        if current.abs_diff(start) > MINI_EPOCH_SLOTS {
            return None;
        }
        if let Some(set) = self
            .bls_key_schedule
            .sets
            .iter()
            .find(|set| set.start == start)
        {
            return (!set.keys.is_empty()).then_some((epoch, Some(set)));
        }
        (start < self.first_bls_rotation()).then_some((epoch, None))
    }

    /// Cache only finalized maps. Zero denotes the original epoch map.
    pub fn rank_map_cache_key(&self, slot: Slot) -> Option<(Epoch, Slot)> {
        let (epoch, set) = self.rank_map_source(slot)?;
        self.epoch_stakes(epoch)?;
        Some((epoch, set.map_or(0, |set| set.start)))
    }

    /// Resolve the keys for the signed slot, even across a mini-epoch boundary.
    pub fn get_rank_map(&self, slot: Slot) -> Option<&Arc<BLSPubkeyToRankMap>> {
        let (epoch, set) = self.rank_map_source(slot)?;
        let base = self.epoch_stakes(epoch)?.try_bls_pubkey_to_rank_map()?;
        match set {
            None => Some(base),
            Some(set) => Some(
                set.map
                    .get_or_init(|| Arc::new(base.with_bls_keys(&set.keys))),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            epoch_stakes::VersionedEpochStakes,
            genesis_utils::{ValidatorVoteKeypairs, create_genesis_config_with_vote_accounts},
        },
        solana_bls_signatures::keypair::Keypair as BlsKeypair,
        solana_epoch_schedule::EpochSchedule,
        solana_vote_program::vote_state::create_v4_account_with_authorized,
    };

    fn new_bank(enabled: bool) -> Bank {
        let validators = [
            ValidatorVoteKeypairs::new_rand(),
            ValidatorVoteKeypairs::new_rand(),
        ];
        let mut config = create_genesis_config_with_vote_accounts(
            1_000_000_000,
            &validators,
            vec![1_000_000_000; 2],
        )
        .genesis_config;
        config.epoch_schedule = EpochSchedule::without_warmup();
        if !enabled {
            config
                .accounts
                .remove(&agave_feature_set::bls_key_rotation::ID);
        }
        Bank::new_for_tests(&config)
    }

    fn change_live_key(bank: &Bank, vote: Pubkey, key: Key) {
        // Also change the live identity. Only the key should be sampled.
        let account = create_v4_account_with_authorized(
            &Pubkey::new_unique(),
            &vote,
            key,
            &vote,
            0,
            &vote,
            0,
            &vote,
            bank.get_balance(&vote),
        );
        bank.store_account(&vote, &account);
    }

    #[test]
    fn conflicting_and_missing_rotations_keep_incumbents() {
        let mut keys = [[1; 48], [2; 48], [3; 48], [4; 48], [5; 48]];
        apply_rotations(
            &mut keys,
            vec![
                Some([6; 48]),
                Some([6; 48]),
                None,
                Some([3; 48]),
                Some([7; 48]),
            ],
        );
        assert_eq!(keys, [[1; 48], [2; 48], [3; 48], [4; 48], [7; 48]]);
    }

    #[test]
    fn disabled_feature_preserves_epoch_map() {
        let bank = new_bank(false);
        let leader = *bank.leader();
        let base = Arc::clone(bank.get_rank_map(0).unwrap());
        let child = Bank::new_from_parent(Arc::new(bank), leader, MINI_EPOCH_SLOTS);
        assert_eq!(child.get_rank_map(2 * MINI_EPOCH_SLOTS), Some(&base));
        assert!(child.get_account(&BLS_KEY_SCHEDULE_ACCOUNT).is_none());
    }

    #[test]
    fn rotations_preserve_ranks_and_are_fork_local() {
        let bank = Arc::new(new_bank(true));
        let leader = *bank.leader();
        let base = bank.get_rank_map(0).unwrap();
        let a = base.get_pubkey_stake_entry(0).unwrap();
        let b = base.get_pubkey_stake_entry(1).unwrap();
        assert_eq!(a.stake, b.stake);
        let left = Bank::new_from_parent(bank.clone(), leader, 1);
        let right = Bank::new_from_parent(bank.clone(), leader, 2);
        // Reverse the compressed key sort order for equal stakes.
        let mut keys = [
            BlsKeypair::new().public.to_bytes_compressed(),
            BlsKeypair::new().public.to_bytes_compressed(),
        ];
        keys.sort_unstable();
        change_live_key(&left, a.vote_account_pubkey, keys[1]);
        change_live_key(&left, b.vote_account_pubkey, keys[0]);
        assert!(left.get_rank_map(2 * MINI_EPOCH_SLOTS).is_none());
        let left = Bank::new_from_parent(Arc::new(left), leader, MINI_EPOCH_SLOTS);
        let right = Bank::new_from_parent(Arc::new(right), leader, MINI_EPOCH_SLOTS + 1);
        assert_eq!(right.get_rank_map(2 * MINI_EPOCH_SLOTS), Some(base));
        assert_eq!(left.get_rank_map(2 * MINI_EPOCH_SLOTS - 1), Some(base));
        let rotated = left.get_rank_map(2 * MINI_EPOCH_SLOTS).unwrap();
        assert_eq!(rotated.total_stake(), base.total_stake());
        for (rank, original) in base.iter() {
            let entry = rotated.get_pubkey_stake_entry(usize::from(rank)).unwrap();
            assert_eq!(entry.vote_account_pubkey, original.vote_account_pubkey);
            assert_eq!(entry.node_pubkey, original.node_pubkey);
            assert_eq!(entry.stake, original.stake);
            assert_eq!(
                entry.bls_pubkey.to_bytes_compressed(),
                keys[1 - usize::from(rank)]
            );
        }
    }

    #[test]
    fn bounded_history_uses_the_target_epoch_roster() {
        let mut bank = new_bank(true);
        let leader = *bank.leader();
        // Only one validator is in the next epoch's VAT set.
        let vote = bank
            .get_rank_map(0)
            .unwrap()
            .get_pubkey_stake_entry(1)
            .unwrap()
            .vote_account_pubkey;
        let votes = [(vote, (42, bank.get_vote_account(&vote).unwrap()))]
            .into_iter()
            .collect();
        bank.set_epoch_stakes_for_test(1, VersionedEpochStakes::new_for_tests(votes, 1));
        let key = BlsKeypair::new().public.to_bytes_compressed();
        change_live_key(&bank, vote, key);
        for window in 1..=6 {
            bank = Bank::new_from_parent(Arc::new(bank), leader, window * MINI_EPOCH_SLOTS);
            assert_eq!(bank.bls_key_schedule.sets.len(), window.min(3) as usize);
            if window >= 2 {
                assert!(
                    bank.get_rank_map((window - 1) * MINI_EPOCH_SLOTS - 1)
                        .is_none()
                );
            }
            assert!(bank.get_rank_map((window + 2) * MINI_EPOCH_SLOTS).is_none());
        }
        let boundary = 6 * MINI_EPOCH_SLOTS;
        assert_eq!(bank.get_rank_map(boundary - 1).unwrap().len(), 2);
        let map = bank.get_rank_map(boundary).unwrap();
        assert_eq!(map.len(), 1);
        let entry = map.get_pubkey_stake_entry(0).unwrap();
        assert_eq!(entry.vote_account_pubkey, vote);
        assert_eq!(entry.stake.get().get(), 42);
        assert_eq!(entry.bls_pubkey.to_bytes_compressed(), key);
        assert!(!BLS_KEY_SCHEDULE_ACCOUNT.is_on_curve());
        assert_eq!(
            *MAX_SIZE,
            8 + 3 * (16 + MAX_ALPENGLOW_VOTE_ACCOUNTS * BLS_PUBLIC_KEY_COMPRESSED_SIZE)
        );
    }
}
