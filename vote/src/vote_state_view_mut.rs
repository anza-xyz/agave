use {
    crate::{
        vote_state_view::VoteStateViewError,
        vote_state_view_mut::{v4_view::V4View, v5_view::V5View},
    },
    core::fmt::Debug,
    solana_clock::{Epoch, Slot},
    solana_nullable::MaybeNull,
    solana_pubkey::Pubkey,
    solana_vote_interface::state::{
        BlockTimestamp, VoteStateV4,
        vote_state_v5::{Commission, NullableSlot, VOTE_STATE_V5_DISCRIMINANT},
    },
};

mod v4_view;
mod v5_view;

#[derive(Debug)]
enum VersionedView<'account> {
    V4(V4View<'account>),
    V5(V5View<'account>),
}

/// A view into a serialized VoteState.
///
/// This struct provides access to the VoteState data without
/// deserializing it. This is done by parsing and caching metadata
/// about the layout of the serialized VoteState.
#[derive(Debug)]
pub struct VoteStateViewMut<'account> {
    inner: VersionedView<'account>,
}

const VOTE_STATE_V4_DISCRIMINANT: u32 = 3;
const AG_MIGRATION_EPOCH_CREDIT: (Epoch, u64, u64) = (Epoch::MAX, u64::MAX, u64::MAX);

// Just to make sure the size check will always work in the constructor
const _: () = assert!(VoteStateV4::size_of() > core::mem::size_of::<u32>());

impl<'account> VoteStateViewMut<'account> {
    pub fn try_new(data: &'account mut [u8]) -> Result<Self, VoteStateViewError> {
        let Some(version_bytes) = data.first_chunk::<4>() else {
            return Err(VoteStateViewError::AccountDataTooSmall);
        };
        let version = u32::from_le_bytes(*version_bytes);
        match version {
            VOTE_STATE_V4_DISCRIMINANT => Ok(Self {
                inner: VersionedView::V4(V4View::try_new(data)?),
            }),
            VOTE_STATE_V5_DISCRIMINANT => Ok(Self {
                inner: VersionedView::V5(V5View::try_new(data)?),
            }),
            _ => Err(VoteStateViewError::UnsupportedVersion),
        }
    }

    #[inline]
    pub fn zero_pad(&mut self) -> Result<(), VoteStateViewError> {
        match &mut self.inner {
            VersionedView::V4(view) => view.zero_pad(),
            VersionedView::V5(_) => Ok(()),
        }
    }

    #[inline]
    pub fn set_inflation_rewards_commission_bps(
        &mut self,
        commission: u16,
    ) -> Result<(), VoteStateViewError> {
        match &mut self.inner {
            VersionedView::V4(view) => view.set_inflation_rewards_commission_bps(commission),
            VersionedView::V5(view) => {
                view.update(|state| {
                    state.inflation_rewards_commission_bps = Commission::new(commission)
                });
                Ok(())
            }
        }
    }

    #[inline]
    pub fn inflation_rewards_commission_bps(&self) -> Result<u16, VoteStateViewError> {
        match &self.inner {
            VersionedView::V4(view) => view.inflation_rewards_commission_bps(),
            VersionedView::V5(view) => Ok(view
                .state()
                .inflation_rewards_commission_bps
                .get_unclamped()),
        }
    }

    /// Increment pending delegator rewards, used during block reward deposit
    #[inline]
    pub fn increment_pending_delegator_rewards_checked(
        &mut self,
        lamports: u64,
    ) -> Result<(), VoteStateViewError> {
        match &mut self.inner {
            VersionedView::V4(view) => view.increment_pending_delegator_rewards_checked(lamports),
            VersionedView::V5(view) => view.update(|state| {
                state.pending_delegator_rewards = state
                    .pending_delegator_rewards
                    .checked_add(lamports)
                    .ok_or(VoteStateViewError::ArithmeticError)?;
                Ok(())
            }),
        }
    }

    /// Reset pending delegator rewards, used during vote account sweep at epoch
    /// rollover
    #[inline]
    pub fn reset_pending_delegator_rewards(&mut self) -> Result<u64, VoteStateViewError> {
        match &mut self.inner {
            VersionedView::V4(view) => view.reset_pending_delegator_rewards(),
            VersionedView::V5(view) => {
                Ok(view.update(|state| core::mem::take(&mut state.pending_delegator_rewards)))
            }
        }
    }

    /// Set the account that receives the validator's inflation rewards
    /// commission
    #[inline]
    pub fn set_inflation_rewards_collector(
        &mut self,
        collector: &Pubkey,
    ) -> Result<(), VoteStateViewError> {
        match &mut self.inner {
            VersionedView::V4(view) => view.set_inflation_rewards_collector(collector),
            VersionedView::V5(view) => {
                view.update(|state| state.inflation_rewards_collector = *collector);
                Ok(())
            }
        }
    }

    #[inline]
    pub fn last_timestamp(&self) -> Result<BlockTimestamp, VoteStateViewError> {
        match &self.inner {
            VersionedView::V4(view) => view.last_timestamp(),
            VersionedView::V5(view) => Ok(view.state().last_timestamp.clone()),
        }
    }

    #[inline]
    pub fn set_last_timestamp(
        &mut self,
        timestamp: BlockTimestamp,
    ) -> Result<(), VoteStateViewError> {
        match &mut self.inner {
            VersionedView::V4(view) => view.set_last_timestamp(timestamp),
            VersionedView::V5(view) => {
                view.update(|state| state.last_timestamp = timestamp);
                Ok(())
            }
        }
    }

    #[inline]
    pub fn latest_vote_slot(&self) -> Result<Option<Slot>, VoteStateViewError> {
        match &self.inner {
            VersionedView::V4(view) => view.latest_vote_slot(),
            VersionedView::V5(view) => Ok(view.state().latest_vote.get().map(|s| s.0)),
        }
    }

    #[inline]
    pub fn set_latest_vote_slot(&mut self, slot: Slot) -> Result<(), VoteStateViewError> {
        match &mut self.inner {
            VersionedView::V4(view) => view.set_latest_vote_slot(slot),
            VersionedView::V5(view) => {
                view.update(|state| state.latest_vote = MaybeNull::from(NullableSlot(slot)));
                Ok(())
            }
        }
    }

    #[inline]
    pub fn root_slot(&self) -> Result<Option<Slot>, VoteStateViewError> {
        match &self.inner {
            VersionedView::V4(view) => view.root_slot(),
            VersionedView::V5(view) => Ok(view.state().root_slot.get().map(|s| s.0)),
        }
    }

    #[inline]
    pub fn set_root_slot(&mut self, new_root: Slot) -> Result<(), VoteStateViewError> {
        match &mut self.inner {
            VersionedView::V4(view) => view.set_root_slot(new_root),
            VersionedView::V5(view) => {
                view.update(|state| state.root_slot = MaybeNull::from(NullableSlot(new_root)));
                Ok(())
            }
        }
    }

    #[inline]
    pub fn increment_credits(
        &mut self,
        epoch: Epoch,
        new_credits: u64,
    ) -> Result<(), VoteStateViewError> {
        match &mut self.inner {
            VersionedView::V4(view) => view.increment_credits(epoch, new_credits),
            VersionedView::V5(view) => {
                Ok(view
                    .update(|state| state.accumulated_lamports_mut()?.update(epoch, new_credits))?)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        solana_vote_interface::state::{
            LandedVote, Lockout, MAX_EPOCH_CREDITS_HISTORY, VoteStateVersions,
            vote_state_v5::{VOTE_STATE_V5_SIZE, VoteStateV5},
        },
        std::collections::VecDeque,
    };

    fn serialize_v4(vote_state: VoteStateV4) -> Vec<u8> {
        let mut bytes = vec![0; VoteStateV4::size_of()];
        VoteStateV4::serialize(&VoteStateVersions::new_v4(vote_state), &mut bytes).unwrap();
        bytes
    }

    fn landed_votes(slots: &[Slot]) -> VecDeque<LandedVote> {
        slots
            .iter()
            .map(|slot| LandedVote {
                latency: 7,
                lockout: Lockout::new_with_confirmation_count(*slot, 3),
            })
            .collect()
    }

    fn test_vote_state(votes: &[Slot], root_slot: Option<Slot>) -> VoteStateV4 {
        VoteStateV4 {
            votes: landed_votes(votes),
            root_slot,
            epoch_credits: vec![(1, 10, 5), (2, 20, 10)],
            last_timestamp: BlockTimestamp {
                slot: 42,
                timestamp: 1_000,
            },
            ..VoteStateV4::default()
        }
    }

    #[test]
    fn set_latest_vote_slot() {
        // (existing votes, root slot, slot passed in)
        //
        // `set_latest_vote_slot` replaces the votes with a single entry for
        // the given slot, regardless of the existing votes or root slot.
        let cases: &[(&[Slot], Option<Slot>, Slot)] = &[
            (&[], None, 100),
            (&[], Some(200), 100),
            (&[50], None, 100),
            (&[150], None, 100),
            (&[10, 20, 30], None, 100),
            (&[10, 20, 300], Some(5), 100),
            (&[10, 20, 30], Some(500), 100),
            (&(0..31).collect::<Vec<_>>(), Some(0), 100),
        ];
        for (votes, root_slot, slot) in cases {
            let mut bytes = serialize_v4(test_vote_state(votes, *root_slot));
            let mut view = VoteStateViewMut::try_new(&mut bytes).unwrap();
            assert_eq!(view.latest_vote_slot().unwrap(), votes.last().copied());
            view.set_latest_vote_slot(*slot).unwrap();
            assert_eq!(view.latest_vote_slot().unwrap(), Some(*slot));
            assert_eq!(view.root_slot().unwrap(), *root_slot);

            let mut expected = test_vote_state(votes, *root_slot);
            expected.votes = VecDeque::from([LandedVote {
                latency: 0,
                lockout: Lockout::new(*slot),
            }]);
            assert_eq!(
                bytes,
                serialize_v4(expected),
                "votes={votes:?} root_slot={root_slot:?} slot={slot}"
            );
        }
    }

    #[test]
    fn increment_credits() {
        const M: (Epoch, u64, u64) = AG_MIGRATION_EPOCH_CREDIT;
        let full: Vec<_> = (0..MAX_EPOCH_CREDITS_HISTORY as u64)
            .map(|i| (i, (i + 1) * 10, i * 10))
            .collect();
        let full_then_new = {
            let mut v = full[1..].to_vec();
            v.push((100, 645, 640));
            v
        };
        let full_with_marker = {
            let mut v = full[..MAX_EPOCH_CREDITS_HISTORY - 1].to_vec();
            v.push(M);
            v
        };
        let full_with_marker_then_new = {
            let mut v = full_with_marker[1..].to_vec();
            v.push((100, 635, 630));
            v
        };

        // (initial epoch_credits, epoch, new credits, expected epoch_credits)
        type EpochCredits = Vec<(Epoch, u64, u64)>;
        let cases: Vec<(EpochCredits, Epoch, u64, EpochCredits)> = vec![
            // empty: new entry
            (vec![], 5, 10, vec![(5, 10, 0)]),
            // same epoch: increment
            (vec![(5, 10, 0)], 5, 3, vec![(5, 13, 0)]),
            (vec![(5, u64::MAX - 1, 0)], 5, 3, vec![(5, u64::MAX, 0)]),
            // new epoch, last entry earned nothing: reuse
            (
                vec![(1, 4, 0), (5, 7, 7)],
                6,
                3,
                vec![(1, 4, 0), (6, 10, 7)],
            ),
            // new epoch, last entry earned credits: append
            (vec![(5, 10, 0)], 6, 3, vec![(5, 10, 0), (6, 13, 10)]),
            // migration marker only
            (vec![M], 6, 3, vec![M, (6, 3, 0)]),
            // migration marker after a tower entry
            (vec![(4, 20, 0), M], 6, 3, vec![(4, 20, 0), M, (6, 23, 20)]),
            // full history: oldest entry dropped
            (full.clone(), 100, 5, full_then_new),
            // full history ending in the marker: oldest entry dropped
            (full_with_marker, 100, 5, full_with_marker_then_new),
            // full history, same epoch: no size change
            (full.clone(), 63, 1, {
                let mut v = full.clone();
                v[63].1 += 1;
                v
            }),
        ];

        for (initial, epoch, credits, expected) in cases {
            let make_state = |epoch_credits| VoteStateV4 {
                epoch_credits,
                ..test_vote_state(&[10, 20], Some(5))
            };
            let mut bytes = serialize_v4(make_state(initial.clone()));
            let mut view = VoteStateViewMut::try_new(&mut bytes).unwrap();
            view.increment_credits(epoch, credits).unwrap();
            let mut view = VoteStateViewMut::try_new(&mut bytes).unwrap();
            // the frame must remain in sync for subsequent updates
            view.set_last_timestamp(BlockTimestamp {
                slot: 99,
                timestamp: 9_999,
            })
            .unwrap();

            let mut expected = make_state(expected);
            expected.last_timestamp = BlockTimestamp {
                slot: 99,
                timestamp: 9_999,
            };
            assert_eq!(
                bytes,
                serialize_v4(expected),
                "initial={initial:?} epoch={epoch} credits={credits}"
            );
        }
    }

    #[test]
    fn set_root_slot_does_not_lower_root() {
        let mut bytes = serialize_v4(test_vote_state(&[10, 20], Some(50)));
        let mut view = VoteStateViewMut::try_new(&mut bytes).unwrap();
        view.set_root_slot(40).unwrap();
        assert_eq!(view.root_slot().unwrap(), Some(50));
        assert_eq!(bytes, serialize_v4(test_vote_state(&[10, 20], Some(50))));
    }

    #[test]
    fn set_root_then_latest_vote_slot() {
        // Each setter re-derives the frame, so it must stay in sync after the
        // root slot is inserted and the votes list is resized.
        for (votes, root_slot) in [
            (&[][..], None),
            (&[10, 20][..], None),
            (&[10, 20][..], Some(5)),
        ] {
            let mut bytes = serialize_v4(test_vote_state(votes, root_slot));
            let mut view = VoteStateViewMut::try_new(&mut bytes).unwrap();
            view.set_root_slot(100).unwrap();
            view.set_latest_vote_slot(100).unwrap();
            view.set_last_timestamp(BlockTimestamp {
                slot: 100,
                timestamp: 2_000,
            })
            .unwrap();
            assert_eq!(view.root_slot().unwrap(), Some(100));
            assert_eq!(view.latest_vote_slot().unwrap(), Some(100));
            assert_eq!(
                view.last_timestamp().unwrap(),
                BlockTimestamp {
                    slot: 100,
                    timestamp: 2_000,
                }
            );

            let mut expected = test_vote_state(votes, Some(100));
            expected.votes = VecDeque::from([LandedVote {
                latency: 0,
                lockout: Lockout::new(100),
            }]);
            expected.last_timestamp = BlockTimestamp {
                slot: 100,
                timestamp: 2_000,
            };
            assert_eq!(
                bytes,
                serialize_v4(expected),
                "votes={votes:?} root_slot={root_slot:?}"
            );
        }
    }

    #[test]
    fn match_vote_state_v4_discriminant() {
        let target_vote_state = VoteStateV4::default();
        let versioned = VoteStateVersions::new_v4(target_vote_state);
        let mut bytes = vec![0; VoteStateV4::size_of()];
        VoteStateV4::serialize(&versioned, &mut bytes).unwrap();
        assert_eq!(bytes[0..4], VOTE_STATE_V4_DISCRIMINANT.to_le_bytes());
    }

    #[test]
    fn success_new_v4() {
        let target_vote_state = VoteStateV4::default();
        let versioned = VoteStateVersions::new_v4(target_vote_state);
        let mut bytes = vec![0; VoteStateV4::size_of()];
        VoteStateV4::serialize(&versioned, &mut bytes).unwrap();
        VoteStateViewMut::try_new(&mut bytes).unwrap();

        // Too big still works
        bytes.resize(VoteStateV4::size_of() + 1, 0);
        VoteStateViewMut::try_new(&mut bytes).unwrap();
    }

    #[test]
    fn fail_new_v4() {
        let target_vote_state = VoteStateV4::default();
        let versioned = VoteStateVersions::new_v4(target_vote_state);
        let mut bytes = vec![0; VoteStateV4::size_of()];
        VoteStateV4::serialize(&versioned, &mut bytes).unwrap();

        // Wrong discriminant
        bytes[0] = 0;
        assert!(matches!(
            VoteStateViewMut::try_new(&mut bytes).unwrap_err(),
            VoteStateViewError::UnsupportedVersion,
        ));
        // restore discriminant
        bytes[0] = VOTE_STATE_V4_DISCRIMINANT as u8;

        // Too small
        bytes.resize(VoteStateV4::size_of() - 1, 0);
        assert!(matches!(
            VoteStateViewMut::try_new(&mut bytes).unwrap_err(),
            VoteStateViewError::AccountDataTooSmall,
        ));
    }

    #[test]
    fn increment_pending_delegator_rewards() {
        let target_vote_state = VoteStateV4::default();
        let versioned = VoteStateVersions::new_v4(target_vote_state);
        let mut bytes = vec![0; VoteStateV4::size_of()];
        VoteStateV4::serialize(&versioned, &mut bytes).unwrap();

        let mut view = VoteStateViewMut::try_new(&mut bytes).unwrap();
        view.increment_pending_delegator_rewards_checked(1).unwrap();

        let vote_state = VoteStateVersions::deserialize(&bytes).unwrap();
        let VoteStateVersions::V4(v4) = vote_state else {
            panic!("Not vote state v4");
        };
        assert_eq!(v4.pending_delegator_rewards, 1);

        let mut view = VoteStateViewMut::try_new(&mut bytes).unwrap();
        view.increment_pending_delegator_rewards_checked(u64::MAX - 1)
            .unwrap();

        let vote_state = VoteStateVersions::deserialize(&bytes).unwrap();
        let VoteStateVersions::V4(v4) = vote_state else {
            panic!("Not vote state v4");
        };
        assert_eq!(v4.pending_delegator_rewards, u64::MAX);

        let mut view = VoteStateViewMut::try_new(&mut bytes).unwrap();
        assert!(matches!(
            view.increment_pending_delegator_rewards_checked(1)
                .unwrap_err(),
            VoteStateViewError::ArithmeticError
        ));
    }

    #[test]
    fn set_inflation_rewards_collector() {
        let vote_state = test_vote_state(&[10, 20], Some(5));
        let mut bytes = serialize_v4(vote_state.clone());

        let collector = Pubkey::new_unique();
        let mut view = VoteStateViewMut::try_new(&mut bytes).unwrap();
        view.set_inflation_rewards_collector(&collector).unwrap();

        let expected = VoteStateV4 {
            inflation_rewards_collector: collector,
            ..vote_state
        };
        assert_eq!(bytes, serialize_v4(expected));
    }

    #[test]
    fn reset_pending_delegator_rewards() {
        let target_vote_state = VoteStateV4::default();
        let versioned = VoteStateVersions::new_v4(target_vote_state);
        let mut bytes = vec![0; VoteStateV4::size_of()];
        VoteStateV4::serialize(&versioned, &mut bytes).unwrap();

        let expected_pending_delegator_rewards = u64::MAX;
        let mut view = VoteStateViewMut::try_new(&mut bytes).unwrap();
        view.increment_pending_delegator_rewards_checked(expected_pending_delegator_rewards)
            .unwrap();

        let pending_delegator_rewards = view.reset_pending_delegator_rewards().unwrap();
        assert_eq!(
            expected_pending_delegator_rewards,
            pending_delegator_rewards
        );

        let vote_state = VoteStateVersions::deserialize(&bytes).unwrap();
        let VoteStateVersions::V4(v4) = vote_state else {
            panic!("Not vote state v4");
        };
        assert_eq!(v4.pending_delegator_rewards, 0);
    }

    /// A zero-filled V5 account at `offset` bytes past an aligned address.
    /// Returns the backing buffer and the range of the account data in it.
    fn v5_buffer(offset: usize) -> (Vec<u8>, core::ops::Range<usize>) {
        let align = core::mem::align_of::<VoteStateV5>();
        let mut buf = vec![0u8; VOTE_STATE_V5_SIZE + align];
        let start = buf.as_ptr().align_offset(align) + offset;
        let range = start..start + VOTE_STATE_V5_SIZE;
        buf[range.clone()][..4].copy_from_slice(&VOTE_STATE_V5_DISCRIMINANT.to_le_bytes());
        (buf, range)
    }

    /// Applies every V5 mutation and returns the resulting account data.
    fn mutate_v5(data: &mut [u8], expect_owned: bool) -> Vec<u8> {
        let collector = Pubkey::new_from_array([7; 32]);
        let timestamp = BlockTimestamp {
            slot: 7,
            timestamp: 99,
        };

        let mut view = VoteStateViewMut::try_new(data).unwrap();
        let VersionedView::V5(v5) = &view.inner else {
            panic!("expected a V5 view");
        };
        assert_eq!(v5.is_owned(), expect_owned);

        view.set_inflation_rewards_commission_bps(1_234).unwrap();
        view.increment_pending_delegator_rewards_checked(40)
            .unwrap();
        view.increment_pending_delegator_rewards_checked(2).unwrap();
        assert_eq!(view.reset_pending_delegator_rewards().unwrap(), 42);
        view.increment_pending_delegator_rewards_checked(5).unwrap();
        assert!(matches!(
            view.increment_pending_delegator_rewards_checked(u64::MAX)
                .unwrap_err(),
            VoteStateViewError::ArithmeticError
        ));
        view.set_inflation_rewards_collector(&collector).unwrap();
        view.set_last_timestamp(timestamp.clone()).unwrap();
        view.set_latest_vote_slot(11).unwrap();
        view.set_root_slot(10).unwrap();
        view.increment_credits(3, 100).unwrap();

        // A fresh view must read back what the previous one wrote.
        let view = VoteStateViewMut::try_new(data).unwrap();
        assert_eq!(view.inflation_rewards_commission_bps().unwrap(), 1_234);
        assert_eq!(view.last_timestamp().unwrap(), timestamp);
        assert_eq!(view.latest_vote_slot().unwrap(), Some(11));
        assert_eq!(view.root_slot().unwrap(), Some(10));

        let state = VoteStateV5::from_account_data_unaligned(data).unwrap();
        assert_eq!(state.pending_delegator_rewards, 5);
        assert_eq!(state.inflation_rewards_collector, collector);
        let accumulated = state.accumulated_lamports_ref().unwrap();
        assert_eq!(
            accumulated
                .entries()
                .iter()
                .map(|a| (a.epoch, a.lamports))
                .collect::<Vec<_>>(),
            [(3, 100)]
        );

        data.to_vec()
    }

    #[test]
    fn v5_owned_view_writes_back_like_borrowed_view() {
        let (mut aligned, range) = v5_buffer(0);
        let borrowed = mutate_v5(&mut aligned[range], false);

        // Every misalignment takes the owned path and must produce the same bytes.
        for offset in 1..core::mem::align_of::<VoteStateV5>() {
            let (mut misaligned, range) = v5_buffer(offset);
            let owned = mutate_v5(&mut misaligned[range], true);
            assert_eq!(owned, borrowed, "offset {offset}");
        }
    }

    #[test]
    fn v5_rejects_wrong_size() {
        for len in [VOTE_STATE_V5_SIZE - 1, VOTE_STATE_V5_SIZE + 1] {
            for offset in [0, 1] {
                let (mut buf, range) = v5_buffer(offset);
                buf.resize(buf.len() + 1, 0);
                let data = &mut buf[range.start..range.start + len];
                assert!(
                    VoteStateViewMut::try_new(data).is_err(),
                    "len {len} offset {offset}"
                );
            }
        }
    }
}
