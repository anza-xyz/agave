//! Stakes serve as a cache of stake and vote accounts to derive
//! node stakes
use {
    crate::{
        bank::rewards_calculation_thread_pool,
        reward_epoch_delegated_stakes::RewardEpochDelegatedStakes, stake_account,
        stake_history::StakeHistory,
    },
    imbl::HashMap as ImblHashMap,
    num_derive::ToPrimitive,
    rayon::{ThreadPool, prelude::*},
    solana_account::{AccountSharedData, ReadableAccount},
    solana_accounts_db::utils::create_account_shared_data,
    solana_clock::Epoch,
    solana_leader_schedule::SlotLeader,
    solana_pubkey::Pubkey,
    solana_stake_history::StakeHistoryGetEntry,
    solana_stake_interface::{
        program as stake_program,
        state::{Delegation, StakeActivationStatus},
    },
    solana_vote::vote_account::{VoteAccount, VoteAccounts, VoteAccountsHashMap},
    solana_vote_interface::state::VoteStateVersions,
    std::{
        collections::HashMap,
        sync::{Arc, RwLock, RwLockReadGuard},
    },
};
#[cfg(feature = "dev-context-only-utils")]
use {
    qualifier_attr::{field_qualifiers, qualifiers},
    solana_stake_interface::state::Stake,
};

mod serde_stakes;
pub use serde_stakes::SerdeStakesToStakeFormat;
#[derive(Debug, Clone, PartialEq, Eq, ToPrimitive)]
pub enum InvalidCacheEntryReason {
    Missing,
    BadState,
    WrongOwner,
}

type StakeAccount = stake_account::StakeAccount<Delegation>;
pub(crate) type DelegatedStakes = ImblHashMap<Pubkey, u64>;

/// Maximum number of inert delegations evicted from StakesCache at epoch
/// boundaries. This number is chosen to cover normal deactivation pressure
/// while not imposing undue cost in event of a backlog.
const MAX_INERT_STAKES_REMOVED_PER_EPOCH: usize = 10_000;

/// StakeStateV2::Stake, a stake with a delegation.
const STAKE_STATE_STAKE_TAG: [u8; 4] = 2u32.to_le_bytes();

fn stakes_cache_account_shared_data(account: &AccountSharedData) -> AccountSharedData {
    if account.capacity() > account.data().len() {
        create_account_shared_data(account)
    } else {
        account.clone()
    }
}

/// Results of [`Stakes::calculate_activated_stake`] at the epoch boundary.
#[cfg_attr(test, derive(Debug, PartialEq))]
pub(crate) struct EpochBoundaryStakes {
    pub(crate) stake_history: StakeHistory,
    pub(crate) vote_accounts: VoteAccounts,
    pub(crate) delegated_stakes: DelegatedStakes,
    pub(crate) reward_epoch_delegated_stakes: RewardEpochDelegatedStakes,
    pub(crate) inert_stake_delegations: Vec<Pubkey>,
}

#[derive(Default, Debug)]
pub(crate) struct StakesCache(RwLock<Stakes<StakeAccount>>);

impl StakesCache {
    pub(crate) fn new(stakes: Stakes<StakeAccount>) -> Self {
        Self(RwLock::new(stakes))
    }

    #[cfg_attr(feature = "dev-context-only-utils", qualifiers(pub))]
    pub(crate) fn stakes(&self) -> RwLockReadGuard<'_, Stakes<StakeAccount>> {
        self.0.read().unwrap()
    }

    pub(crate) fn check_and_store(
        &self,
        pubkey: &Pubkey,
        account: &AccountSharedData,
        new_rate_activation_epoch: Option<Epoch>,
        in_epoch_rewards_period: bool,
        remove_inactive_stakes: bool,
    ) {
        // TODO: If the account is already cached as a vote or stake account
        // but the owner changes, then this needs to evict the account from
        // the cache. see:
        // https://github.com/solana-labs/solana/pull/24200#discussion_r849935444
        let owner = account.owner();
        // Zero lamport accounts are not stored in accounts-db
        // and so should be removed from cache as well.
        if account.lamports() == 0 {
            if solana_vote_program::check_id(owner) {
                let _old_vote_account = {
                    let mut stakes = self.0.write().unwrap();
                    stakes.remove_vote_account(pubkey)
                };
            } else if stake_program::check_id(owner) {
                let mut stakes = self.0.write().unwrap();
                stakes.remove_stake_delegation(pubkey, new_rate_activation_epoch);
            }
            return;
        }
        debug_assert_ne!(account.lamports(), 0u64);
        if solana_vote_program::check_id(owner) {
            if VoteStateVersions::is_correct_size_and_initialized(account.data()) {
                match VoteAccount::try_from(stakes_cache_account_shared_data(account)) {
                    Ok(vote_account) => {
                        // drop the old account after releasing the lock
                        let _old_vote_account = {
                            let mut stakes = self.0.write().unwrap();
                            stakes.upsert_vote_account(pubkey, vote_account)
                        };
                    }
                    Err(_) => {
                        // drop the old account after releasing the lock
                        let _old_vote_account = {
                            let mut stakes = self.0.write().unwrap();
                            stakes.remove_vote_account(pubkey)
                        };
                    }
                }
            } else {
                // drop the old account after releasing the lock
                let _old_vote_account = {
                    let mut stakes = self.0.write().unwrap();
                    stakes.remove_vote_account(pubkey)
                };
            };
        } else if stake_program::check_id(owner) {
            if account.data().starts_with(&STAKE_STATE_STAKE_TAG)
                && let Ok(stake_account) =
                    StakeAccount::try_from(stakes_cache_account_shared_data(account))
            {
                let mut stakes = self.0.write().unwrap();
                stakes.upsert_stake_delegation(
                    *pubkey,
                    stake_account,
                    new_rate_activation_epoch,
                    in_epoch_rewards_period,
                    remove_inactive_stakes,
                );
            } else {
                let mut stakes = self.0.write().unwrap();
                stakes.remove_stake_delegation(pubkey, new_rate_activation_epoch);
            }
        }
    }

    pub(crate) fn activate_epoch(
        &self,
        next_epoch: Epoch,
        stake_history: StakeHistory,
        vote_accounts: VoteAccounts,
        delegated_stakes: DelegatedStakes,
        inert_stake_delegations: &[Pubkey],
    ) {
        let mut stakes = self.0.write().unwrap();
        stakes.activate_epoch(
            next_epoch,
            stake_history,
            vote_accounts,
            delegated_stakes,
            inert_stake_delegations,
        )
    }

    pub(crate) fn remove_inert_stake_delegations(
        &self,
        new_rate_activation_epoch: Option<Epoch>,
        in_epoch_rewards_period: bool,
    ) {
        let mut stakes = self.0.write().unwrap();
        stakes.remove_inert_stake_delegations(new_rate_activation_epoch, in_epoch_rewards_period);
    }
}

/// The generic type T is either Stake or StakeAccount.
/// Banks cache [`Stakes<StakeAccount>`] which includes the entire stake
/// account and StakeStateV2 deserialized from the account. Doing so, will remove
/// the need to load the stake account from accounts-db when working with
/// stake-delegations.
#[derive(Default, Clone, PartialEq, Debug)]
#[cfg_attr(
    feature = "dev-context-only-utils",
    field_qualifiers(
        vote_accounts(pub),
        stake_delegations(pub),
        delegated_stakes(pub),
        unused(pub),
        epoch(pub),
        stake_history(pub),
    )
)]
pub struct Stakes<T: Clone> {
    /// vote accounts
    vote_accounts: VoteAccounts,

    /// stake_delegations
    stake_delegations: ImblHashMap<Pubkey, T>,

    /// current effective stake delegated to each vote account pubkey
    delegated_stakes: DelegatedStakes,

    /// unused
    unused: u64,

    /// current epoch, used to calculate current stake
    epoch: Epoch,

    /// history of staking levels
    stake_history: StakeHistory,
}

impl<T: Clone> Stakes<T> {
    pub fn new(vote_accounts: VoteAccounts, epoch: Epoch) -> Stakes<T> {
        Stakes {
            vote_accounts,
            epoch,
            stake_delegations: ImblHashMap::new(),
            delegated_stakes: DelegatedStakes::default(),
            unused: 0,
            stake_history: StakeHistory::default(),
        }
    }

    pub fn clone_and_filter_for_vat(
        &self,
        max_vote_accounts: usize,
        minimum_vote_account_balance: u64,
        block_revenue_sharing: bool,
    ) -> Stakes<T> {
        Self::new(
            self.vote_accounts.clone_and_filter_for_vat(
                max_vote_accounts,
                minimum_vote_account_balance,
                block_revenue_sharing,
            ),
            self.epoch,
        )
    }

    pub fn vote_accounts(&self) -> &VoteAccounts {
        &self.vote_accounts
    }

    pub(crate) fn staked_nodes(&self) -> Arc<HashMap<Pubkey, u64>> {
        self.vote_accounts.staked_nodes()
    }

    /// Destructure self and return the fields needed by EpochStakes
    pub(crate) fn into_epoch_stakes_fields(self) -> (Epoch, VoteAccounts, StakeHistory) {
        let Self {
            vote_accounts,
            stake_delegations: _,
            delegated_stakes: _,
            unused: _,
            epoch,
            stake_history,
        } = self;
        (epoch, vote_accounts, stake_history)
    }
}

impl Stakes<StakeAccount> {
    pub(crate) fn new_from_accounts_for_genesis<'a, T: ReadableAccount + 'a>(
        new_rate_activation_epoch: Option<Epoch>,
        accounts: impl IntoIterator<Item = (&'a Pubkey, &'a T)>,
    ) -> Self {
        let stake_history = StakeHistory::default();
        let mut vote_accounts = VoteAccountsHashMap::default();
        let mut delegated_stakes = DelegatedStakes::default();
        let mut stake_delegations = ImblHashMap::new();
        let epoch = 0;

        for (pubkey, account) in accounts {
            if account.lamports() == 0 {
                continue;
            }

            if solana_vote_program::check_id(account.owner()) {
                if VoteStateVersions::is_correct_size_and_initialized(account.data())
                    && let Ok(vote_account) =
                        VoteAccount::try_from(create_account_shared_data(account))
                {
                    vote_accounts.insert(*pubkey, (0, vote_account));
                }
            } else if stake_program::check_id(account.owner())
                && let Ok(stake_account) =
                    StakeAccount::try_from(create_account_shared_data(account))
            {
                let delegation = stake_account.delegation();
                let stake = delegation.stake_v2(epoch, &stake_history, new_rate_activation_epoch);
                if stake != 0 {
                    *delegated_stakes.entry(delegation.voter_pubkey).or_default() += stake;
                }
                stake_delegations.insert(*pubkey, stake_account);
            }
        }

        let mut vote_accounts = VoteAccounts::from(Arc::new(vote_accounts));
        for (vote_pubkey, stake) in &delegated_stakes {
            vote_accounts.add_stake(vote_pubkey, *stake);
        }

        Self {
            vote_accounts,
            stake_delegations,
            delegated_stakes,
            unused: 0,
            epoch,
            stake_history,
        }
    }

    /// Builds the stakes cache from accounts-db. `pubkeys_by_owner` holds
    /// the stake and vote program accounts, keyed by owner. Accounts that
    /// are gone, not delegated, or not valid vote accounts are skipped,
    /// just as `check_and_store` skips them. `get_account` must load
    /// accounts at the snapshot slot.
    #[cfg_attr(feature = "dev-context-only-utils", qualifiers(pub))]
    pub(crate) fn load_from_accounts<F>(
        epoch: Epoch,
        stake_history: StakeHistory,
        new_rate_activation_epoch: Option<Epoch>,
        mut pubkeys_by_owner: ahash::HashMap<Pubkey, Vec<Pubkey>>,
        get_account: F,
    ) -> Self
    where
        F: Fn(&Pubkey) -> Option<AccountSharedData> + Sync,
    {
        let thread_pool = rewards_calculation_thread_pool();
        let stake_pubkeys = pubkeys_by_owner
            .remove(&stake_program::id())
            .unwrap_or_default();
        let vote_pubkeys = pubkeys_by_owner
            .remove(&solana_vote_program::id())
            .unwrap_or_default();
        let stake_delegations = thread_pool.install(|| {
            stake_pubkeys
                .into_par_iter()
                // We use fold/reduce to aggregate the results, which does a bit more work than calling
                // collect()/collect_vec_list() and then imbl::HashMap::from_iter(collected.into_iter()),
                // but it does it in background threads, so effectively it's faster.
                .fold(ImblHashMap::new, |mut map, pubkey| {
                    if let Some(stake_account) = get_account(&pubkey)
                        .and_then(|account| StakeAccount::try_from(account).ok())
                    {
                        map.insert(pubkey, stake_account);
                    }
                    map
                })
                .reduce(ImblHashMap::new, |a, b| a.union(b))
        });

        let vote_accounts = vote_pubkeys
            .into_iter()
            .filter_map(|pubkey| {
                let account = get_account(&pubkey)?;
                if !VoteStateVersions::is_correct_size_and_initialized(account.data()) {
                    return None;
                }
                let vote_account = VoteAccount::try_from(account).ok()?;
                Some((pubkey, (0, vote_account)))
            })
            .collect();
        let (vote_accounts, delegated_stakes) = refresh_vote_accounts(
            Some(thread_pool),
            epoch,
            &vote_accounts,
            &stake_delegations.iter().collect::<Vec<_>>(),
            &stake_history,
            new_rate_activation_epoch,
        );
        Self {
            vote_accounts,
            stake_delegations,
            delegated_stakes,
            unused: 0,
            epoch,
            stake_history,
        }
    }

    #[cfg(feature = "dev-context-only-utils")]
    pub fn new_for_tests(
        epoch: Epoch,
        vote_accounts: VoteAccounts,
        stake_delegations: ImblHashMap<Pubkey, StakeAccount>,
    ) -> Self {
        let stake_history = StakeHistory::default();
        let delegated_stakes =
            Self::calculate_delegated_stakes(&stake_delegations, epoch, &stake_history, None);
        Self {
            vote_accounts,
            stake_delegations,
            delegated_stakes,
            unused: 0,
            epoch,
            stake_history,
        }
    }

    pub(crate) fn history(&self) -> &StakeHistory {
        &self.stake_history
    }

    /// With no pool, both stake activation and vote account refresh run on the caller.
    pub(crate) fn calculate_activated_stake(
        &self,
        next_epoch: Epoch,
        thread_pool: Option<&ThreadPool>,
        new_rate_activation_epoch: Option<Epoch>,
        stake_delegations: &[(&Pubkey, &StakeAccount)],
        remove_inactive_stakes: bool,
    ) -> EpochBoundaryStakes {
        type Activation = (StakeActivationStatus, HashMap<Pubkey, u64>, Vec<Pubkey>);
        let activate =
            |(stake_history_entry, mut delegated_stakes, mut inert_stake_delegations): Activation,
             (stake_pubkey, stake_account): &(&Pubkey, &StakeAccount)| {
                let delegation = stake_account.delegation();
                let activation_status = delegation.stake_activating_and_deactivating_v2(
                    self.epoch,
                    &self.stake_history,
                    new_rate_activation_epoch,
                );
                // A delegation with neither effective nor activating
                // stake can never contribute stake again, so it can
                // be dropped from the cache.
                if remove_inactive_stakes
                    && activation_status.effective == 0
                    && activation_status.activating == 0
                {
                    inert_stake_delegations.push(**stake_pubkey);
                }
                *delegated_stakes.entry(delegation.voter_pubkey).or_default() +=
                    activation_status.effective;
                (
                    stake_history_entry + activation_status,
                    delegated_stakes,
                    inert_stake_delegations,
                )
            };
        let (stake_history_entry, effective_delegated_stakes, inert_stake_delegations) =
            if let Some(thread_pool) = thread_pool {
                let merge =
                    |(status_a, stakes_a, inert_a): Activation,
                     (status_b, stakes_b, inert_b): Activation| {
                        (
                            status_a + status_b,
                            merge_delegated_stakes(stakes_a, stakes_b),
                            merge_inert_stake_delegations(inert_a, inert_b),
                        )
                    };
                thread_pool.install(|| {
                    stake_delegations
                        .par_iter()
                        .fold(Activation::default, activate)
                        .reduce(Activation::default, merge)
                })
            } else {
                stake_delegations
                    .iter()
                    .fold(Activation::default(), activate)
            };
        // Finish the previous epoch's stake history before refreshing vote accounts.
        let mut stake_history = self.stake_history.clone();
        stake_history.add(self.epoch, stake_history_entry);
        let (vote_accounts, delegated_stakes) = refresh_vote_accounts(
            thread_pool,
            next_epoch,
            &self.vote_accounts,
            stake_delegations,
            &stake_history,
            new_rate_activation_epoch,
        );
        let reward_epoch_delegated_stakes = RewardEpochDelegatedStakes {
            epoch: self.epoch,
            delegated_stakes: effective_delegated_stakes,
        };
        EpochBoundaryStakes {
            stake_history,
            vote_accounts,
            delegated_stakes,
            reward_epoch_delegated_stakes,
            inert_stake_delegations,
        }
    }

    pub(crate) fn activate_epoch(
        &mut self,
        next_epoch: Epoch,
        stake_history: StakeHistory,
        vote_accounts: VoteAccounts,
        delegated_stakes: DelegatedStakes,
        inert_stake_delegations: &[Pubkey],
    ) {
        self.epoch = next_epoch;
        self.stake_history = stake_history;
        self.vote_accounts = vote_accounts;
        self.delegated_stakes = delegated_stakes;
        // With SIMD-0599, inert delegations contribute no stake or points and
        // earn no rewards, so we can drop them here with no consensus effect.
        // We bound the number of removals for performance reasons. If we have
        // more inactives than MAX_INERT_STAKES_REMOVED_PER_EPOCH, this will
        // remove a random subset on each validator due to how imbl is seeded,
        // again with no consensus effect.
        //
        // Before SIMD-0599, inert_stake_delegations is empty, so this is a no-op.
        for stake_pubkey in inert_stake_delegations
            .iter()
            .take(MAX_INERT_STAKES_REMOVED_PER_EPOCH)
        {
            self.stake_delegations.remove(stake_pubkey);
        }
    }

    #[cfg(feature = "dev-context-only-utils")]
    fn calculate_delegated_stakes(
        stake_delegations: &ImblHashMap<Pubkey, StakeAccount>,
        epoch: Epoch,
        stake_history: &StakeHistory,
        new_rate_activation_epoch: Option<Epoch>,
    ) -> DelegatedStakes {
        let mut delegated_stakes = DelegatedStakes::new();
        for stake_account in stake_delegations.values() {
            let delegation = stake_account.delegation();
            let stake = delegation.stake_v2(epoch, stake_history, new_rate_activation_epoch);
            if stake != 0 {
                *delegated_stakes.entry(delegation.voter_pubkey).or_default() += stake;
            }
        }
        delegated_stakes
    }

    /// Removes inactive delegations, used when restoring from snapshot. As in
    /// `upsert_stake_delegation`, during the rewards period we keep stakes that
    /// were active last epoch in case they are owed rewards.
    fn remove_inert_stake_delegations(
        &mut self,
        new_rate_activation_epoch: Option<Epoch>,
        in_epoch_rewards_period: bool,
    ) {
        let inert_stake_delegations: Vec<Pubkey> = self
            .stake_delegations
            .iter()
            .filter(|(_stake_pubkey, stake_account)| {
                let delegation = stake_account.delegation();

                // Inactive this epoch.
                let is_inactive_now = is_delegation_inert(
                    delegation,
                    self.epoch,
                    &self.stake_history,
                    new_rate_activation_epoch,
                );

                // Either we are out of rewards (and prior epoch doesn't
                // matter), or it was also inactive last epoch.
                is_inactive_now
                    && (!in_epoch_rewards_period
                        || is_delegation_inert(
                            delegation,
                            self.epoch.saturating_sub(1),
                            &self.stake_history,
                            new_rate_activation_epoch,
                        ))
            })
            .map(|(stake_pubkey, _stake_account)| *stake_pubkey)
            .collect();
        // Inert delegations contribute no stake to `delegated_stakes` or
        // `vote_accounts`, so no further bookkeeping is needed.
        for stake_pubkey in &inert_stake_delegations {
            self.stake_delegations.remove(stake_pubkey);
        }
    }

    fn add_delegated_stake(&mut self, voter_pubkey: Pubkey, stake: u64) {
        if stake == 0 {
            return;
        }
        *self.delegated_stakes.entry(voter_pubkey).or_default() += stake;
    }

    fn sub_delegated_stake(&mut self, voter_pubkey: &Pubkey, stake: u64) {
        if stake == 0 {
            return;
        }
        let current_stake = self
            .delegated_stakes
            .get_mut(voter_pubkey)
            .expect("subtraction from missing delegated stake");
        *current_stake = current_stake
            .checked_sub(stake)
            .expect("subtraction value exceeds delegated stake");
        if *current_stake == 0 {
            self.delegated_stakes.remove(voter_pubkey);
        }
    }

    fn remove_vote_account(&mut self, vote_pubkey: &Pubkey) -> Option<VoteAccount> {
        self.vote_accounts.remove(vote_pubkey).map(|(_, a)| a)
    }

    fn remove_stake_delegation(
        &mut self,
        stake_pubkey: &Pubkey,
        new_rate_activation_epoch: Option<Epoch>,
    ) {
        if let Some(stake_account) = self.stake_delegations.remove(stake_pubkey) {
            let removed_delegation = stake_account.delegation();
            let removed_stake = removed_delegation.stake_v2(
                self.epoch,
                &self.stake_history,
                new_rate_activation_epoch,
            );
            self.sub_delegated_stake(&removed_delegation.voter_pubkey, removed_stake);
            self.vote_accounts
                .sub_stake(&removed_delegation.voter_pubkey, removed_stake);
        }
    }

    fn upsert_vote_account(
        &mut self,
        vote_pubkey: &Pubkey,
        vote_account: VoteAccount,
    ) -> Option<VoteAccount> {
        debug_assert_ne!(vote_account.lamports(), 0u64);

        let calculate_delegated_stake = || {
            self.delegated_stakes
                .get(vote_pubkey)
                .copied()
                .unwrap_or_default()
        };
        self.vote_accounts
            .insert(*vote_pubkey, vote_account, calculate_delegated_stake)
    }

    fn upsert_stake_delegation(
        &mut self,
        stake_pubkey: Pubkey,
        stake_account: StakeAccount,
        new_rate_activation_epoch: Option<Epoch>,
        in_epoch_rewards_period: bool,
        remove_inactive_stakes: bool,
    ) {
        debug_assert_ne!(stake_account.lamports(), 0u64);
        let delegation = stake_account.delegation();
        let voter_pubkey = delegation.voter_pubkey;
        let activation_status = delegation.stake_activating_and_deactivating_v2(
            self.epoch,
            &self.stake_history,
            new_rate_activation_epoch,
        );

        // An inactive delegation contributes no stake, so it can generally be
        // excluded from cache. However, if we are in the rewards period, we
        // must also check that it was not active in the previous epoch.
        if remove_inactive_stakes
            && activation_status.effective == 0
            && activation_status.activating == 0
        {
            let may_be_awaiting_rewards = in_epoch_rewards_period
                && !is_delegation_inert(
                    delegation,
                    self.epoch.saturating_sub(1),
                    &self.stake_history,
                    new_rate_activation_epoch,
                );
            if !may_be_awaiting_rewards {
                self.remove_stake_delegation(&stake_pubkey, new_rate_activation_epoch);
                return;
            }
        }
        let stake = activation_status.effective;
        match self.stake_delegations.insert(stake_pubkey, stake_account) {
            None => {
                self.add_delegated_stake(voter_pubkey, stake);
                self.vote_accounts.add_stake(&voter_pubkey, stake);
            }
            Some(old_stake_account) => {
                let old_delegation = old_stake_account.delegation();
                let old_voter_pubkey = old_delegation.voter_pubkey;
                let old_stake = old_delegation.stake_v2(
                    self.epoch,
                    &self.stake_history,
                    new_rate_activation_epoch,
                );
                if voter_pubkey != old_voter_pubkey || stake != old_stake {
                    self.sub_delegated_stake(&old_voter_pubkey, old_stake);
                    self.add_delegated_stake(voter_pubkey, stake);
                    self.vote_accounts.sub_stake(&old_voter_pubkey, old_stake);
                    self.vote_accounts.add_stake(&voter_pubkey, stake);
                }
            }
        }
    }

    /// Returns a reference to the map of stake delegations.
    ///
    /// # Performance
    ///
    /// `[imbl::HashMap]` is a [hash array mapped trie (HAMT)][hamt], which means
    /// that inserts, deletions and lookups are average-case O(1) and
    /// worst-case O(log n). However, the performance of iterations is poor due
    /// to depth-first traversal and jumps. Currently it's also impossible to
    /// iterate over it with [`rayon`].
    ///
    /// [hamt]: https://en.wikipedia.org/wiki/Hash_array_mapped_trie
    pub(crate) fn stake_delegations(&self) -> &ImblHashMap<Pubkey, StakeAccount> {
        &self.stake_delegations
    }

    /// Collects stake delegations into a vector, which then can be used for
    /// parallel iteration with [`rayon`].
    ///
    /// # Performance
    ///
    /// The execution of this method takes ~200ms and it collects elements of
    /// the [`imbl::HashMap`], which is a [hash array mapped trie (HAMT)][hamt],
    /// so that operation involves a depth-first traversal with jumps. However,
    /// it's still a reasonable tradeoff if the caller iterates over these
    /// elements.
    ///
    /// [hamt]: https://en.wikipedia.org/wiki/Hash_array_mapped_trie
    #[cfg_attr(feature = "dev-context-only-utils", qualifiers(pub))]
    pub(crate) fn stake_delegations_vec(&self) -> Vec<(&Pubkey, &StakeAccount)> {
        self.stake_delegations.iter().collect()
    }

    pub(crate) fn highest_staked_node(&self) -> Option<SlotLeader> {
        let (vote_address, vote_account) = self.vote_accounts.find_max_by_delegated_stake()?;
        Some(SlotLeader {
            id: *vote_account.node_pubkey(),
            vote_address: *vote_address,
        })
    }
}

/// Macro to generate `From<Stakes<From>> for Stakes<To>` impls.
#[cfg(feature = "dev-context-only-utils")]
macro_rules! impl_stake_format_conversion {
    ($from:ty, $to:ty, |$binding:ident| $expr:expr) => {
        /// This conversion is memory intensive so should only be used in development contexts.
        impl From<Stakes<$from>> for Stakes<$to> {
            fn from(stakes: Stakes<$from>) -> Self {
                let Stakes {
                    vote_accounts,
                    stake_delegations,
                    delegated_stakes: _,
                    unused,
                    epoch,
                    stake_history,
                } = stakes;
                let stake_delegations = stake_delegations
                    .into_iter()
                    .map(|(pubkey, $binding)| (pubkey, $expr))
                    .collect();
                Self {
                    vote_accounts,
                    stake_delegations,
                    delegated_stakes: DelegatedStakes::default(),
                    unused,
                    epoch,
                    stake_history,
                }
            }
        }
    };
}

#[cfg(feature = "dev-context-only-utils")]
impl_stake_format_conversion!(StakeAccount, Delegation, |sa| *sa.delegation());

#[cfg(feature = "dev-context-only-utils")]
impl_stake_format_conversion!(StakeAccount, Stake, |sa| *sa.stake());

#[cfg(feature = "dev-context-only-utils")]
impl_stake_format_conversion!(Stake, Delegation, |stake| stake.delegation);

pub(crate) fn is_delegation_inert<T: StakeHistoryGetEntry>(
    delegation: &Delegation,
    epoch: Epoch,
    stake_history: &T,
    new_rate_activation_epoch: Option<Epoch>,
) -> bool {
    let activation_status = delegation.stake_activating_and_deactivating_v2(
        epoch,
        stake_history,
        new_rate_activation_epoch,
    );
    activation_status.effective == 0 && activation_status.activating == 0
}

fn merge_delegated_stakes(
    mut stakes: HashMap</*voter:*/ Pubkey, /*stake:*/ u64>,
    other: HashMap</*voter:*/ Pubkey, /*stake:*/ u64>,
) -> HashMap</*voter:*/ Pubkey, /*stake:*/ u64> {
    if stakes.len() < other.len() {
        return merge_delegated_stakes(other, stakes);
    }
    for (pubkey, stake) in other {
        *stakes.entry(pubkey).or_default() += stake;
    }
    stakes
}

fn merge_inert_stake_delegations(mut inert: Vec<Pubkey>, other: Vec<Pubkey>) -> Vec<Pubkey> {
    if inert.len() < other.len() {
        return merge_inert_stake_delegations(other, inert);
    }
    inert.extend(other);
    inert
}

fn refresh_vote_accounts(
    thread_pool: Option<&ThreadPool>,
    epoch: Epoch,
    vote_accounts: &VoteAccounts,
    stake_delegations: &[(&Pubkey, &StakeAccount)],
    stake_history: &StakeHistory,
    new_rate_activation_epoch: Option<Epoch>,
) -> (VoteAccounts, DelegatedStakes) {
    let add_delegation = |mut delegated_stakes: DelegatedStakes,
                          (_, stake_account): &(&Pubkey, &StakeAccount)| {
        let delegation = stake_account.delegation();
        let stake = delegation.stake_v2(epoch, stake_history, new_rate_activation_epoch);
        if stake != 0 {
            *delegated_stakes.entry(delegation.voter_pubkey).or_default() += stake;
        }
        delegated_stakes
    };
    let delegated_stakes = if let Some(thread_pool) = thread_pool {
        fn merge(mut stakes: DelegatedStakes, other: DelegatedStakes) -> DelegatedStakes {
            if stakes.len() < other.len() {
                return merge(other, stakes);
            }
            for (pubkey, stake) in other {
                *stakes.entry(pubkey).or_default() += stake;
            }
            stakes
        }
        thread_pool.install(|| {
            stake_delegations
                .par_iter()
                .fold(DelegatedStakes::default, add_delegation)
                .reduce(DelegatedStakes::default, merge)
        })
    } else {
        stake_delegations
            .iter()
            .fold(DelegatedStakes::default(), add_delegation)
    };
    let vote_accounts = vote_accounts
        .iter()
        .map(|(&vote_pubkey, vote_account)| {
            let delegated_stake = delegated_stakes
                .get(&vote_pubkey)
                .copied()
                .unwrap_or_default();
            (vote_pubkey, (delegated_stake, vote_account.clone()))
        })
        .collect();
    (vote_accounts, delegated_stakes)
}

#[cfg(test)]
pub(crate) mod tests {
    use {
        super::*,
        crate::stake_utils,
        rayon::ThreadPoolBuilder,
        solana_account::{WritableAccount, state_traits::StateMutWincode as _},
        solana_pubkey::Pubkey,
        solana_rent::Rent,
        solana_stake_history::StakeHistoryEntry,
        solana_stake_interface::{self as stake, state::StakeStateV2},
        solana_vote_interface::state::{BLS_PUBLIC_KEY_COMPRESSED_SIZE, VoteStateV4},
        solana_vote_program::vote_state,
        test_case::test_matrix,
    };

    //  set up some dummies for a staked node
    pub(crate) fn create_staked_node_accounts_with_activation_and_deactivation_epochs(
        stake: u64,
        rent: &Rent,
        activation_epoch: Epoch,
        deactivation_epoch: Epoch,
    ) -> ((Pubkey, AccountSharedData), (Pubkey, AccountSharedData)) {
        let vote_pubkey = solana_pubkey::new_rand();
        let node_pubkey = solana_pubkey::new_rand();
        let vote_account = vote_state::create_v4_account_with_authorized(
            &node_pubkey,
            &vote_pubkey,
            [0u8; BLS_PUBLIC_KEY_COMPRESSED_SIZE],
            &vote_pubkey,
            0,
            &vote_pubkey,
            0,
            &node_pubkey,
            rent.minimum_balance(VoteStateV4::size_of()),
        );
        let stake_pubkey = solana_pubkey::new_rand();
        (
            (vote_pubkey, vote_account),
            (
                stake_pubkey,
                create_stake_account_with_activation_and_deactivation_epochs(
                    stake,
                    &vote_pubkey,
                    &stake_pubkey,
                    rent,
                    activation_epoch,
                    deactivation_epoch,
                ),
            ),
        )
    }

    //  set up some dummies for a staked node     ((     vote      )  (     stake     ))
    pub(crate) fn create_staked_node_accounts(
        stake: u64,
        rent: &Rent,
    ) -> ((Pubkey, AccountSharedData), (Pubkey, AccountSharedData)) {
        create_staked_node_accounts_with_activation_and_deactivation_epochs(
            stake,
            rent,
            Epoch::MAX,
            Epoch::MAX,
        )
    }

    //   add stake to a vote_pubkey
    pub(crate) fn create_stake_account_with_activation_and_deactivation_epochs(
        stake: u64,
        vote_pubkey: &Pubkey,
        stake_pubkey: &Pubkey,
        rent: &Rent,
        activation_epoch: Epoch,
        deactivation_epoch: Epoch,
    ) -> AccountSharedData {
        let node_pubkey = solana_pubkey::new_rand();
        let lamports = rent.minimum_balance(StakeStateV2::size_of()) + stake;
        stake_utils::create_stake_account_with_activation_and_deactivation_epochs(
            stake_pubkey,
            vote_pubkey,
            &vote_state::create_v4_account_with_authorized(
                &node_pubkey,
                vote_pubkey,
                [0u8; BLS_PUBLIC_KEY_COMPRESSED_SIZE],
                vote_pubkey,
                0,
                vote_pubkey,
                0,
                &node_pubkey,
                1,
            ),
            rent,
            lamports,
            activation_epoch,
            deactivation_epoch,
        )
    }

    //   add stake to a vote_pubkey                               (   stake    )
    pub(crate) fn create_stake_account(
        stake: u64,
        vote_pubkey: &Pubkey,
        stake_pubkey: &Pubkey,
        rent: &Rent,
    ) -> AccountSharedData {
        let node_pubkey = solana_pubkey::new_rand();
        let lamports = rent.minimum_balance(StakeStateV2::size_of()) + stake;
        stake_utils::create_stake_account(
            stake_pubkey,
            vote_pubkey,
            &vote_state::create_v4_account_with_authorized(
                &node_pubkey,
                vote_pubkey,
                [0u8; BLS_PUBLIC_KEY_COMPRESSED_SIZE],
                vote_pubkey,
                0,
                vote_pubkey,
                0,
                &node_pubkey,
                1,
            ),
            rent,
            lamports,
        )
    }

    #[test]
    fn test_stakes_basic() {
        for i in 0..4 {
            let stakes_cache = StakesCache::new(Stakes {
                epoch: i,
                ..Stakes::default()
            });
            let rent = Rent::default();

            let ((vote_pubkey, vote_account), (stake_pubkey, mut stake_account)) =
                create_staked_node_accounts(10, &rent);

            stakes_cache.check_and_store(&vote_pubkey, &vote_account, None, false, false);
            stakes_cache.check_and_store(&stake_pubkey, &stake_account, None, false, false);
            let stake_state: StakeStateV2 = stake_account.state().unwrap();
            let stake = stake_state.stake().unwrap();
            {
                let stakes = stakes_cache.stakes();
                let vote_accounts = stakes.vote_accounts();
                assert!(vote_accounts.get(&vote_pubkey).is_some());
                let expected_stake = stake.stake_v2(i, &StakeHistory::default(), None);
                assert_eq!(
                    vote_accounts.get_delegated_stake(&vote_pubkey),
                    expected_stake
                );
            }

            stake_account.set_lamports(42);
            stakes_cache.check_and_store(&stake_pubkey, &stake_account, None, false, false);
            {
                let stakes = stakes_cache.stakes();
                let vote_accounts = stakes.vote_accounts();
                assert!(vote_accounts.get(&vote_pubkey).is_some());
                let expected_stake = stake.stake_v2(i, &StakeHistory::default(), None);
                assert_eq!(
                    vote_accounts.get_delegated_stake(&vote_pubkey),
                    expected_stake
                ); // stays old stake, because only 10 is activated
            }

            // activate more
            let mut stake_account =
                create_stake_account(42, &vote_pubkey, &solana_pubkey::new_rand(), &rent);
            stakes_cache.check_and_store(&stake_pubkey, &stake_account, None, false, false);
            let stake_state: StakeStateV2 = stake_account.state().unwrap();
            let stake = stake_state.stake().unwrap();
            {
                let stakes = stakes_cache.stakes();
                let vote_accounts = stakes.vote_accounts();
                assert!(vote_accounts.get(&vote_pubkey).is_some());
                let expected_stake = stake.stake_v2(i, &StakeHistory::default(), None);
                assert_eq!(
                    vote_accounts.get_delegated_stake(&vote_pubkey),
                    expected_stake
                ); // now stake of 42 is activated
            }

            stake_account.set_lamports(0);
            stakes_cache.check_and_store(&stake_pubkey, &stake_account, None, false, false);
            {
                let stakes = stakes_cache.stakes();
                let vote_accounts = stakes.vote_accounts();
                assert!(vote_accounts.get(&vote_pubkey).is_some());
                assert_eq!(vote_accounts.get_delegated_stake(&vote_pubkey), 0);
            }
        }
    }

    #[test]
    fn test_stakes_highest() {
        let stakes_cache = StakesCache::default();
        let rent = Rent::default();

        assert_eq!(stakes_cache.stakes().highest_staked_node(), None);

        let ((vote_pubkey, vote_account), (stake_pubkey, stake_account)) =
            create_staked_node_accounts(10, &rent);

        stakes_cache.check_and_store(&vote_pubkey, &vote_account, None, false, false);
        stakes_cache.check_and_store(&stake_pubkey, &stake_account, None, false, false);

        let ((vote11_pubkey, vote11_account), (stake11_pubkey, stake11_account)) =
            create_staked_node_accounts(20, &rent);

        stakes_cache.check_and_store(&vote11_pubkey, &vote11_account, None, false, false);
        stakes_cache.check_and_store(&stake11_pubkey, &stake11_account, None, false, false);

        let vote11_node_pubkey = VoteStateV4::deserialize(vote11_account.data(), &vote11_pubkey)
            .unwrap()
            .node_pubkey;

        let highest_staked_node = stakes_cache.stakes().highest_staked_node();
        assert_eq!(
            highest_staked_node,
            Some(SlotLeader {
                id: vote11_node_pubkey,
                vote_address: vote11_pubkey,
            })
        );
    }

    #[test]
    fn test_stakes_vote_account_disappear_reappear() {
        let stakes_cache = StakesCache::new(Stakes {
            epoch: 4,
            ..Stakes::default()
        });
        let rent = Rent::default();

        let ((vote_pubkey, mut vote_account), (stake_pubkey, stake_account)) =
            create_staked_node_accounts(10, &rent);

        stakes_cache.check_and_store(&vote_pubkey, &vote_account, None, false, false);
        stakes_cache.check_and_store(&stake_pubkey, &stake_account, None, false, false);

        {
            let stakes = stakes_cache.stakes();
            let vote_accounts = stakes.vote_accounts();
            assert!(vote_accounts.get(&vote_pubkey).is_some());
            assert_eq!(vote_accounts.get_delegated_stake(&vote_pubkey), 10);
        }

        vote_account.set_lamports(0);
        stakes_cache.check_and_store(&vote_pubkey, &vote_account, None, false, false);

        {
            let stakes = stakes_cache.stakes();
            let vote_accounts = stakes.vote_accounts();
            assert!(vote_accounts.get(&vote_pubkey).is_none());
            assert_eq!(vote_accounts.get_delegated_stake(&vote_pubkey), 0);
        }

        vote_account.set_lamports(1);
        stakes_cache.check_and_store(&vote_pubkey, &vote_account, None, false, false);

        {
            let stakes = stakes_cache.stakes();
            let vote_accounts = stakes.vote_accounts();
            assert!(vote_accounts.get(&vote_pubkey).is_some());
            assert_eq!(vote_accounts.get_delegated_stake(&vote_pubkey), 10);
        }

        // Vote account too big
        let cache_data = vote_account.data().to_vec();
        let mut pushed = vote_account.data().to_vec();
        pushed.push(0);
        vote_account.set_data_from_slice(&pushed);
        stakes_cache.check_and_store(&vote_pubkey, &vote_account, None, false, false);

        {
            let stakes = stakes_cache.stakes();
            let vote_accounts = stakes.vote_accounts();
            assert!(vote_accounts.get(&vote_pubkey).is_none());
            assert_eq!(vote_accounts.get_delegated_stake(&vote_pubkey), 0);
        }

        // Vote account uninitialized
        vote_account.set_data_from_slice(&vec![0; VoteStateV4::size_of()]);
        stakes_cache.check_and_store(&vote_pubkey, &vote_account, None, false, false);

        {
            let stakes = stakes_cache.stakes();
            let vote_accounts = stakes.vote_accounts();
            assert!(vote_accounts.get(&vote_pubkey).is_none());
            assert_eq!(vote_accounts.get_delegated_stake(&vote_pubkey), 0);
        }

        vote_account.set_data_from_slice(&cache_data);
        stakes_cache.check_and_store(&vote_pubkey, &vote_account, None, false, false);

        {
            let stakes = stakes_cache.stakes();
            let vote_accounts = stakes.vote_accounts();
            assert!(vote_accounts.get(&vote_pubkey).is_some());
            assert_eq!(vote_accounts.get_delegated_stake(&vote_pubkey), 10);
        }
    }

    #[test]
    fn test_stakes_change_delegate() {
        let stakes_cache = StakesCache::new(Stakes {
            epoch: 4,
            ..Stakes::default()
        });
        let rent = Rent::default();

        let ((vote_pubkey, vote_account), (stake_pubkey, stake_account)) =
            create_staked_node_accounts(10, &rent);

        let ((vote_pubkey2, vote_account2), (_stake_pubkey2, stake_account2)) =
            create_staked_node_accounts(10, &rent);

        stakes_cache.check_and_store(&vote_pubkey, &vote_account, None, false, false);
        stakes_cache.check_and_store(&vote_pubkey2, &vote_account2, None, false, false);

        // delegates to vote_pubkey
        stakes_cache.check_and_store(&stake_pubkey, &stake_account, None, false, false);

        let stake_state: StakeStateV2 = stake_account.state().unwrap();
        let stake = stake_state.stake().unwrap();

        {
            let stakes = stakes_cache.stakes();
            let vote_accounts = stakes.vote_accounts();
            assert!(vote_accounts.get(&vote_pubkey).is_some());
            let expected_stake = stake.stake_v2(stakes.epoch, &stakes.stake_history, None);
            assert_eq!(
                vote_accounts.get_delegated_stake(&vote_pubkey),
                expected_stake
            );
            assert!(vote_accounts.get(&vote_pubkey2).is_some());
            assert_eq!(vote_accounts.get_delegated_stake(&vote_pubkey2), 0);
        }

        // delegates to vote_pubkey2
        stakes_cache.check_and_store(&stake_pubkey, &stake_account2, None, false, false);

        {
            let stakes = stakes_cache.stakes();
            let vote_accounts = stakes.vote_accounts();
            assert!(vote_accounts.get(&vote_pubkey).is_some());
            assert_eq!(vote_accounts.get_delegated_stake(&vote_pubkey), 0);
            assert!(vote_accounts.get(&vote_pubkey2).is_some());
            let expected_stake = stake.stake_v2(stakes.epoch, &stakes.stake_history, None);
            assert_eq!(
                vote_accounts.get_delegated_stake(&vote_pubkey2),
                expected_stake
            );
        }
    }
    #[test]
    fn test_stakes_multiple_stakers() {
        let stakes_cache = StakesCache::new(Stakes {
            epoch: 4,
            ..Stakes::default()
        });
        let rent = Rent::default();

        let ((vote_pubkey, vote_account), (stake_pubkey, stake_account)) =
            create_staked_node_accounts(10, &rent);

        let stake_pubkey2 = solana_pubkey::new_rand();
        let stake_account2 = create_stake_account(10, &vote_pubkey, &stake_pubkey2, &rent);

        stakes_cache.check_and_store(&vote_pubkey, &vote_account, None, false, false);

        // delegates to vote_pubkey
        stakes_cache.check_and_store(&stake_pubkey, &stake_account, None, false, false);
        stakes_cache.check_and_store(&stake_pubkey2, &stake_account2, None, false, false);

        {
            let stakes = stakes_cache.stakes();
            let vote_accounts = stakes.vote_accounts();
            assert!(vote_accounts.get(&vote_pubkey).is_some());
            assert_eq!(vote_accounts.get_delegated_stake(&vote_pubkey), 20);
        }
    }

    #[test]
    fn test_activate_epoch() {
        let stakes_cache = StakesCache::default();
        let rent = Rent::default();

        let ((vote_pubkey, vote_account), (stake_pubkey, stake_account)) =
            create_staked_node_accounts(10, &rent);

        stakes_cache.check_and_store(&vote_pubkey, &vote_account, None, false, false);
        stakes_cache.check_and_store(&stake_pubkey, &stake_account, None, false, false);
        let stake_state: StakeStateV2 = stake_account.state().unwrap();
        let stake = stake_state.stake().unwrap();

        let initial_expected_stake = {
            let stakes = stakes_cache.stakes();
            stake.stake_v2(stakes.epoch, &stakes.stake_history, None)
        };
        {
            let stakes = stakes_cache.stakes();
            let vote_accounts = stakes.vote_accounts();
            assert_eq!(
                vote_accounts.get_delegated_stake(&vote_pubkey),
                initial_expected_stake
            );
        }
        let thread_pool = ThreadPoolBuilder::new().num_threads(1).build().unwrap();
        let next_epoch = 3;
        let EpochBoundaryStakes {
            stake_history,
            vote_accounts,
            delegated_stakes,
            reward_epoch_delegated_stakes: effective_delegated_stakes,
            inert_stake_delegations,
        } = {
            let stakes = stakes_cache.stakes();
            let stake_delegations = stakes.stake_delegations_vec();
            stakes.calculate_activated_stake(
                next_epoch,
                Some(&thread_pool),
                None,
                &stake_delegations,
                true,
            )
        };
        assert_eq!(
            effective_delegated_stakes
                .delegated_stakes
                .get(&vote_pubkey)
                .copied(),
            Some(initial_expected_stake)
        );
        stakes_cache.activate_epoch(
            next_epoch,
            stake_history,
            vote_accounts,
            delegated_stakes,
            &inert_stake_delegations,
        );
        {
            let stakes = stakes_cache.stakes();
            let vote_accounts = stakes.vote_accounts();
            let expected_stake = stake.stake_v2(stakes.epoch, &stakes.stake_history, None);
            assert_eq!(
                vote_accounts.get_delegated_stake(&vote_pubkey),
                expected_stake
            );
        }
    }

    #[test]
    fn test_sequential_stake_activation_matches_parallel() {
        let epoch = 4;
        let rent = Rent::default();
        let cache = StakesCache::new(Stakes {
            epoch,
            ..Stakes::default()
        });
        let pool = ThreadPoolBuilder::new().num_threads(2).build().unwrap();
        let compare = |remove_inactive| {
            let stakes = cache.stakes();
            let delegations = stakes.stake_delegations_vec();
            let activate = |thread_pool| {
                stakes.calculate_activated_stake(
                    epoch + 1,
                    thread_pool,
                    Some(epoch),
                    &delegations,
                    remove_inactive,
                )
            };
            let mut parallel = activate(Some(&pool));
            let mut sequential = activate(None);
            // Parallel reduction can collect the same inert accounts in a different order.
            parallel.inert_stake_delegations.sort_unstable();
            sequential.inert_stake_delegations.sort_unstable();
            assert_eq!(sequential, parallel);
            sequential
        };
        assert!(compare(true).delegated_stakes.is_empty());

        let add_voter = || {
            let ((pubkey, account), _) = create_staked_node_accounts(100, &rent);
            cache.check_and_store(&pubkey, &account, None, false, false);
            pubkey
        };
        let add_stake = |voter: &Pubkey, amount, state: InertTestState| {
            let pubkey = Pubkey::new_unique();
            let (activation, deactivation) = state.delegation_epochs(epoch);
            let account = create_stake_account_with_activation_and_deactivation_epochs(
                amount,
                voter,
                &pubkey,
                &rent,
                activation,
                deactivation,
            );
            cache.check_and_store(&pubkey, &account, None, false, false);
            pubkey
        };

        let warming = add_voter();
        let cooling = add_voter();
        let inactive = add_voter();
        let unstaked = add_voter();
        let missing = Pubkey::new_unique();
        add_stake(&warming, 100, InertTestState::Active);
        add_stake(&warming, 200, InertTestState::Activating);
        add_stake(&cooling, 300, InertTestState::Deactivating);
        add_stake(&missing, 400, InertTestState::Active);
        let mut inert = [
            add_stake(&inactive, 10, InertTestState::OldDeactivated),
            add_stake(&inactive, 20, InertTestState::NewDeactivated),
            add_stake(&inactive, 30, InertTestState::ActivatedAndDeactivated),
        ];
        inert.sort_unstable();

        assert!(compare(false).inert_stake_delegations.is_empty());
        let next = compare(true);
        assert_eq!(next.inert_stake_delegations, inert);
        let entry = next.stake_history.get_entry(epoch).unwrap();
        assert_eq!(entry.effective, 800);
        assert_eq!(entry.activating, 200);
        assert_eq!(entry.deactivating, 300);
        let rewarded = &next.reward_epoch_delegated_stakes.delegated_stakes;
        assert_eq!(rewarded[&warming], 100);
        assert_eq!(rewarded[&cooling], 300);
        assert_eq!(rewarded[&inactive], 0);
        assert!(!next.delegated_stakes.contains_key(&inactive));
        assert!(next.vote_accounts.get_delegated_stake(&warming) > 100);
        assert!(next.vote_accounts.get_delegated_stake(&cooling) < 300);
        assert!(next.vote_accounts.get(&unstaked).is_some());
        assert!(next.vote_accounts.get(&missing).is_none());
        assert_eq!(next.delegated_stakes[&missing], 400);
    }

    #[test]
    fn test_stakes_not_delegate() {
        let stakes_cache = StakesCache::new(Stakes {
            epoch: 4,
            ..Stakes::default()
        });
        let rent = Rent::default();

        let ((vote_pubkey, vote_account), (stake_pubkey, stake_account)) =
            create_staked_node_accounts(10, &rent);

        stakes_cache.check_and_store(&vote_pubkey, &vote_account, None, false, false);
        stakes_cache.check_and_store(&stake_pubkey, &stake_account, None, false, false);

        {
            let stakes = stakes_cache.stakes();
            let vote_accounts = stakes.vote_accounts();
            assert!(vote_accounts.get(&vote_pubkey).is_some());
            assert_eq!(vote_accounts.get_delegated_stake(&vote_pubkey), 10);
        }

        // not a stake account, and whacks above entry
        stakes_cache.check_and_store(
            &stake_pubkey,
            &AccountSharedData::empty(1, &stake::program::id()),
            None,
            false,
            false,
        );
        {
            let stakes = stakes_cache.stakes();
            let vote_accounts = stakes.vote_accounts();
            assert!(vote_accounts.get(&vote_pubkey).is_some());
            assert_eq!(vote_accounts.get_delegated_stake(&vote_pubkey), 0);
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum InertTestState {
        Activating,
        Active,
        Deactivating,
        OldDeactivated,
        NewDeactivated,
        ActivatedAndDeactivated,
    }

    impl InertTestState {
        fn delegation_epochs(&self, current: Epoch) -> (Epoch, Epoch) {
            match self {
                InertTestState::Activating => (current, Epoch::MAX),
                InertTestState::Active => (0, Epoch::MAX),
                InertTestState::Deactivating => (0, current),
                InertTestState::OldDeactivated => (0, current - 2),
                InertTestState::NewDeactivated => (0, current - 1),
                InertTestState::ActivatedAndDeactivated => (current, current),
            }
        }

        fn is_droppable(&self, in_rewards: bool) -> bool {
            match self {
                InertTestState::Activating
                | InertTestState::Active
                | InertTestState::Deactivating => false,
                InertTestState::OldDeactivated | InertTestState::ActivatedAndDeactivated => true,
                InertTestState::NewDeactivated => !in_rewards,
            }
        }
    }

    #[test_matrix(
        [InertTestState::Activating, InertTestState::Active, InertTestState::Deactivating,
         InertTestState::OldDeactivated, InertTestState::NewDeactivated, InertTestState::ActivatedAndDeactivated],
        [false, true],
        [false, true]
    )]
    fn test_inert_delegation_is_removed_from_cache(
        case: InertTestState,
        in_epoch_rewards_period: bool,
        pre_insert_stake: bool,
    ) {
        const CURRENT_EPOCH: Epoch = 4;
        let stakes_cache = StakesCache::new(Stakes {
            epoch: CURRENT_EPOCH,
            ..Stakes::default()
        });

        let (activation_epoch, deactivation_epoch) = case.delegation_epochs(CURRENT_EPOCH);
        let ((vote_pubkey, vote_account), (stake_pubkey, mut stake_account)) =
            create_staked_node_accounts(10, &Rent::default());
        let StakeStateV2::Stake(meta, mut stake, flags) = stake_account.state().unwrap() else {
            unreachable!()
        };
        stake.delegation.activation_epoch = activation_epoch;
        stake.delegation.deactivation_epoch = deactivation_epoch;
        stake_account
            .set_state(&StakeStateV2::Stake(meta, stake, flags))
            .unwrap();

        stakes_cache.check_and_store(
            &vote_pubkey,
            &vote_account,
            None,
            in_epoch_rewards_period,
            true,
        );

        // Possibly insert, called with the feature off so the eviction check is bypassed
        if pre_insert_stake {
            stakes_cache.check_and_store(&stake_pubkey, &stake_account, None, false, false);
            assert!(
                stakes_cache
                    .stakes()
                    .stake_delegations()
                    .contains_key(&stake_pubkey)
            );
        }

        // Check and store with SIMD-0599 on. If we hold the stake, it should drop from cache,
        // and if we don't, it should fail to insert, if the stake is in a droppable state.
        // Stakes in a cacheable state should be inserted regardless.
        stakes_cache.check_and_store(
            &stake_pubkey,
            &stake_account,
            None,
            in_epoch_rewards_period,
            true,
        );

        assert_eq!(
            !stakes_cache
                .stakes()
                .stake_delegations()
                .contains_key(&stake_pubkey),
            case.is_droppable(in_epoch_rewards_period)
        );
    }

    #[test_matrix(
        [InertTestState::Activating, InertTestState::Active, InertTestState::Deactivating,
         InertTestState::OldDeactivated, InertTestState::NewDeactivated, InertTestState::ActivatedAndDeactivated],
        [false, true]
    )]
    fn test_inert_delegation_is_pruned_on_load(
        case: InertTestState,
        in_epoch_rewards_period: bool,
    ) {
        const CURRENT_EPOCH: Epoch = 4;
        let stakes_cache = StakesCache::new(Stakes {
            epoch: CURRENT_EPOCH,
            ..Stakes::default()
        });

        let (activation_epoch, deactivation_epoch) = case.delegation_epochs(CURRENT_EPOCH);
        let ((vote_pubkey, vote_account), (stake_pubkey, mut stake_account)) =
            create_staked_node_accounts(10, &Rent::default());
        let StakeStateV2::Stake(meta, mut stake, flags) = stake_account.state().unwrap() else {
            unreachable!()
        };
        stake.delegation.activation_epoch = activation_epoch;
        stake.delegation.deactivation_epoch = deactivation_epoch;
        stake_account
            .set_state(&StakeStateV2::Stake(meta, stake, flags))
            .unwrap();

        // Insert with the feature off, as a snapshot from before activation would
        stakes_cache.check_and_store(&vote_pubkey, &vote_account, None, false, false);
        stakes_cache.check_and_store(&stake_pubkey, &stake_account, None, false, false);
        stakes_cache.remove_inert_stake_delegations(None, in_epoch_rewards_period);

        let stakes = stakes_cache.stakes();
        assert_eq!(
            !stakes.stake_delegations().contains_key(&stake_pubkey),
            case.is_droppable(in_epoch_rewards_period)
        );
    }

    #[test]
    fn test_load_from_accounts_keeps_only_delegated_stake_accounts() {
        let ((vote_pubkey, vote_account), (stake_pubkey, stake_account)) =
            create_staked_node_accounts(10, &Rent::default());
        let undelegated_pubkey = Pubkey::new_unique();
        let undelegated_account = AccountSharedData::new_with_data(
            1,
            vec![0; StakeStateV2::size_of()],
            &stake::program::id(),
        );
        let other_pubkey = Pubkey::new_unique();
        let other_account = AccountSharedData::empty(1, &Pubkey::default());
        let missing_pubkey = Pubkey::new_unique();
        let accounts = [
            (vote_pubkey, vote_account),
            (stake_pubkey, stake_account),
            (undelegated_pubkey, undelegated_account),
            (other_pubkey, other_account),
        ];
        let get_account = |pubkey: &Pubkey| {
            accounts
                .iter()
                .find(|(key, _)| key == pubkey)
                .map(|(_, account)| account.clone())
        };
        // The list may repeat a key and may include accounts that are
        // not delegations.
        let stake_pubkeys = vec![
            stake_pubkey,
            stake_pubkey,
            undelegated_pubkey,
            other_pubkey,
            missing_pubkey,
        ];
        let pubkeys_by_owner = [
            (stake::program::id(), stake_pubkeys),
            (solana_vote_program::id(), vec![vote_pubkey]),
        ]
        .into_iter()
        .collect();
        let stakes = Stakes::load_from_accounts(
            0,
            StakeHistory::default(),
            None,
            pubkeys_by_owner,
            get_account,
        );
        assert_eq!(
            stakes.stake_delegations().keys().collect::<Vec<_>>(),
            vec![&stake_pubkey]
        );
    }

    #[test]
    fn test_load_from_accounts_rebuilds_vote_accounts() {
        let ((vote_pubkey, vote_account), (stake_pubkey, stake_account)) =
            create_staked_node_accounts(10, &Rent::default());
        let uninitialized_pubkey = Pubkey::new_unique();
        let uninitialized_account = AccountSharedData::new_with_data(
            1,
            vec![0; VoteStateV4::size_of()],
            &solana_vote_program::id(),
        );
        let wrong_size_pubkey = Pubkey::new_unique();
        let wrong_size_account =
            AccountSharedData::new_with_data(1, vec![0; 1], &solana_vote_program::id());
        let other_pubkey = Pubkey::new_unique();
        let other_account = AccountSharedData::empty(1, &Pubkey::default());
        let missing_pubkey = Pubkey::new_unique();
        let accounts = [
            (vote_pubkey, vote_account),
            (stake_pubkey, stake_account),
            (uninitialized_pubkey, uninitialized_account),
            (wrong_size_pubkey, wrong_size_account),
            (other_pubkey, other_account),
        ];
        let get_account = |pubkey: &Pubkey| {
            accounts
                .iter()
                .find(|(key, _)| key == pubkey)
                .map(|(_, account)| account.clone())
        };
        let mut stake_history = StakeHistory::default();
        stake_history.add(0, StakeHistoryEntry::with_effective(10));
        // The list may repeat a key and may include accounts that are
        // not valid vote accounts.
        let vote_pubkeys = vec![
            vote_pubkey,
            vote_pubkey,
            uninitialized_pubkey,
            wrong_size_pubkey,
            other_pubkey,
            missing_pubkey,
        ];
        let pubkeys_by_owner = [
            (stake::program::id(), vec![stake_pubkey]),
            (solana_vote_program::id(), vote_pubkeys),
        ]
        .into_iter()
        .collect();
        let stakes = Stakes::load_from_accounts(
            1,
            stake_history.clone(),
            None,
            pubkeys_by_owner,
            get_account,
        );
        assert_eq!(
            stakes
                .vote_accounts()
                .iter()
                .map(|(pubkey, _)| *pubkey)
                .collect::<Vec<_>>(),
            vec![vote_pubkey]
        );
        assert_eq!(stakes.vote_accounts().get_delegated_stake(&vote_pubkey), 10);
        assert_eq!(stakes.delegated_stakes.get(&vote_pubkey), Some(&10));
        assert_eq!(stakes.epoch, 1);
        assert_eq!(stakes.history(), &stake_history);
    }

    #[test]
    fn test_load_from_accounts_keeps_vote_account_without_stake() {
        let ((vote_pubkey, vote_account), _) = create_staked_node_accounts(10, &Rent::default());
        let get_account = |pubkey: &Pubkey| (*pubkey == vote_pubkey).then(|| vote_account.clone());
        let pubkeys_by_owner = [(solana_vote_program::id(), vec![vote_pubkey])]
            .into_iter()
            .collect();
        let stakes = Stakes::load_from_accounts(
            0,
            StakeHistory::default(),
            None,
            pubkeys_by_owner,
            get_account,
        );
        assert!(stakes.vote_accounts().get(&vote_pubkey).is_some());
        assert_eq!(stakes.vote_accounts().get_delegated_stake(&vote_pubkey), 0);
        assert!(stakes.delegated_stakes.is_empty());
    }

    #[test]
    fn test_load_from_accounts_keeps_delegation_without_vote_account() {
        let ((vote_pubkey, _), (stake_pubkey, stake_account)) =
            create_staked_node_accounts(10, &Rent::default());
        let get_account =
            |pubkey: &Pubkey| (*pubkey == stake_pubkey).then(|| stake_account.clone());
        let pubkeys_by_owner = [(stake::program::id(), vec![stake_pubkey])]
            .into_iter()
            .collect();
        let stakes = Stakes::load_from_accounts(
            0,
            StakeHistory::default(),
            None,
            pubkeys_by_owner,
            get_account,
        );
        assert!(stakes.stake_delegations().contains_key(&stake_pubkey));
        assert_eq!(stakes.delegated_stakes.get(&vote_pubkey), Some(&10));
        assert!(stakes.vote_accounts().get(&vote_pubkey).is_none());
    }

    #[test]
    fn test_load_from_accounts_uses_new_rate_activation_epoch() {
        let ((vote_pubkey, vote_account), (stake_pubkey, stake_account)) =
            create_staked_node_accounts_with_activation_and_deactivation_epochs(
                100,
                &Rent::default(),
                0,
                Epoch::MAX,
            );
        let accounts = [
            (vote_pubkey, vote_account),
            (stake_pubkey, stake_account.clone()),
        ];
        let get_account = |pubkey: &Pubkey| {
            accounts
                .iter()
                .find(|(key, _)| key == pubkey)
                .map(|(_, account)| account.clone())
        };
        // A stake still warming up: the rate decides how much of it is
        // effective at epoch 1.
        let mut stake_history = StakeHistory::default();
        stake_history.add(
            0,
            StakeHistoryEntry::with_effective_and_activating(1000, 1000),
        );
        let delegation = *StakeAccount::try_from(stake_account).unwrap().delegation();
        let load = |new_rate_activation_epoch| {
            let pubkeys_by_owner = [
                (stake::program::id(), vec![stake_pubkey]),
                (solana_vote_program::id(), vec![vote_pubkey]),
            ]
            .into_iter()
            .collect();
            Stakes::load_from_accounts(
                1,
                stake_history.clone(),
                new_rate_activation_epoch,
                pubkeys_by_owner,
                get_account,
            )
            .vote_accounts()
            .get_delegated_stake(&vote_pubkey)
        };
        let old_rate = delegation.stake_v2(1, &stake_history, None);
        let new_rate = delegation.stake_v2(1, &stake_history, Some(0));
        assert_ne!(old_rate, new_rate);
        assert_eq!(load(None), old_rate);
        assert_eq!(load(Some(0)), new_rate);
    }
}
