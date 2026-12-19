use {
    crate::{
        vote_state_view::{
            VoteStateViewError::{self},
            frame_v4::VoteStateFrameV4,
        },
        vote_state_view_mut::{
            epoch_credits::{
                epoch_credits_push_entry, epoch_credits_read_entry, epoch_credits_set_entry,
            },
            latest_slot::{
                latest_vote_handle_empty_list, latest_vote_handle_multiple_entries,
                latest_vote_handle_single_entry,
            },
        },
    },
    core::fmt::Debug,
    solana_clock::{Epoch, Slot},
    solana_nullable::MaybeNull,
    solana_vote_interface::state::{
        BlockTimestamp, LandedVote, VoteStateV4,
        vote_state_v5::{NullableSlot, VOTE_STATE_V5_DISCRIMINANT, VoteStateV5},
    },
    std::cmp::Ordering,
};

mod epoch_credits;
mod latest_slot;

/// A view into a serialized VoteState.
///
/// This struct provides access to the VoteState data without
/// deserializing it. This is done by parsing and caching metadata
/// about the layout of the serialized VoteState.
#[derive(Debug)]
pub enum VoteStateViewMut<'account> {
    V4(&'account mut [u8]),
    V5(&'account mut VoteStateV5),
}

const VOTE_STATE_V4_DISCRIMINANT: u32 = 3;
const AG_MIGRATION_EPOCH_CREDIT: (Epoch, u64, u64) = (Epoch::MAX, u64::MAX, u64::MAX);
const PENDING_DELEGATOR_REWARDS_START_OFFSET: usize =
    VoteStateFrameV4::pending_delegator_rewards_offset();
const PENDING_DELEGATOR_REWARDS_END_OFFSET: usize =
    VoteStateFrameV4::pending_delegator_rewards_offset() + core::mem::size_of::<u64>();

// Just to make sure the size check will always work in the constructor
const _: () = assert!(VoteStateV4::size_of() > core::mem::size_of::<u32>());
// Just to make sure the pending delegator rewards will always be available
const _: () = assert!(VoteStateV4::size_of() > PENDING_DELEGATOR_REWARDS_END_OFFSET);

impl<'account> VoteStateViewMut<'account> {
    /// Strict constructor that only works with the latest `VoteStateV4`
    pub fn new_v4(data: &'account mut [u8]) -> Result<Self, VoteStateViewError> {
        let Some(version_bytes) = data.first_chunk::<4>() else {
            return Err(VoteStateViewError::AccountDataSizeIncorrect);
        };
        let version = u32::from_le_bytes(*version_bytes);
        match version {
            VOTE_STATE_V4_DISCRIMINANT => {
                if data.len() < VoteStateV4::size_of() {
                    return Err(VoteStateViewError::AccountDataSizeIncorrect);
                }
                Ok(Self::V4(data))
            }
            VOTE_STATE_V5_DISCRIMINANT => {
                let state = VoteStateV5::from_account_data_mut(data).unwrap();
                Ok(Self::V5(state))
            }
            _ => Err(VoteStateViewError::UnsupportedVersion),
        }
    }

    pub fn zero_pad(&mut self) -> Result<(), VoteStateViewError> {
        match self {
            Self::V4(data) => {
                let frame = VoteStateFrameV4::try_new(data)?;
                data[frame.serialized_size()..].fill(0);
                Ok(())
            }
            Self::V5(_state) => {
                unimplemented!()
            }
        }
    }

    /// Increment pending delegator rewards, used during block reward deposit
    pub fn increment_pending_delegator_rewards_checked(&mut self, lamports: u64) -> Option<()> {
        match self {
            Self::V4(data) => {
                let current_pending_delegator_rewards = u64::from_le_bytes(
                    data[PENDING_DELEGATOR_REWARDS_START_OFFSET
                        ..PENDING_DELEGATOR_REWARDS_END_OFFSET]
                        .try_into()
                        .expect("size checked in constructor"),
                );
                let new_pending_delegator_rewards =
                    current_pending_delegator_rewards.checked_add(lamports)?;
                data[PENDING_DELEGATOR_REWARDS_START_OFFSET..PENDING_DELEGATOR_REWARDS_END_OFFSET]
                    .copy_from_slice(&new_pending_delegator_rewards.to_le_bytes());
                Some(())
            }
            Self::V5(state) => {
                let current = state.pending_delegator_rewards;
                let new = current.checked_add(lamports)?;
                state.pending_delegator_rewards = new;
                Some(())
            }
        }
    }

    /// Reset pending delegator rewards, used during vote account sweep at epoch
    /// rollover
    pub fn reset_pending_delegator_rewards(&mut self) -> u64 {
        match self {
            Self::V4(data) => {
                let pending_delegator_rewards = u64::from_le_bytes(
                    data[PENDING_DELEGATOR_REWARDS_START_OFFSET
                        ..PENDING_DELEGATOR_REWARDS_END_OFFSET]
                        .try_into()
                        .expect("size checked in constructor"),
                );
                data[PENDING_DELEGATOR_REWARDS_START_OFFSET..PENDING_DELEGATOR_REWARDS_END_OFFSET]
                    .copy_from_slice(&0u64.to_le_bytes());
                pending_delegator_rewards
            }
            Self::V5(state) => {
                let ret = state.pending_delegator_rewards;
                state.pending_delegator_rewards = 0;
                ret
            }
        }
    }

    pub fn last_timestamp(&self) -> Result<BlockTimestamp, VoteStateViewError> {
        match self {
            Self::V4(data) => {
                let frame = VoteStateFrameV4::try_new(data)?;
                let start = frame.last_timestamp_offset();
                Ok(wincode::deserialize(&data[start..])?)
            }
            Self::V5(state) => Ok(state.last_timestamp.clone()),
        }
    }

    pub fn set_last_timestamp(
        &mut self,
        timestamp: BlockTimestamp,
    ) -> Result<(), VoteStateViewError> {
        match self {
            Self::V4(data) => {
                let frame = VoteStateFrameV4::try_new(data)?;
                let start = frame.last_timestamp_offset();
                Ok(wincode::serialize_into(&mut data[start..], &timestamp)?)
            }
            Self::V5(state) => {
                state.last_timestamp = timestamp;
                Ok(())
            }
        }
    }

    pub fn latest_vote_slot(&self) -> Result<Option<Slot>, VoteStateViewError> {
        match self {
            Self::V4(data) => {
                let frame = VoteStateFrameV4::try_new(data)?;
                let num_entries = frame.votes_len();
                let Some(index) = num_entries.checked_sub(1) else {
                    return Ok(None);
                };
                let entry_size = wincode::serialized_size(&LandedVote::default())? as usize;
                let start = frame.votes_offset()
                    + wincode::serialized_size(&num_entries)? as usize
                    + index * entry_size;
                let vote: LandedVote = wincode::deserialize(&data[start..])?;
                Ok(Some(vote.slot()))
            }
            Self::V5(state) => Ok(state.latest_vote.get().map(|s| s.0)),
        }
    }

    pub fn set_latest_vote_slot(&mut self, slot: Slot) -> Result<(), VoteStateViewError> {
        match self {
            Self::V4(data) => {
                let frame = VoteStateFrameV4::try_new(data)?;
                let num_entries = frame.votes_len();
                match num_entries.cmp(&1) {
                    Ordering::Less => latest_vote_handle_empty_list(&frame, data, slot),
                    Ordering::Equal => latest_vote_handle_single_entry(&frame, data, slot),
                    Ordering::Greater => latest_vote_handle_multiple_entries(&frame, data, slot),
                }
            }
            Self::V5(state) => {
                state.latest_vote = MaybeNull::from(NullableSlot(slot));
                Ok(())
            }
        }
    }

    pub fn root_slot(&self) -> Result<Option<Slot>, VoteStateViewError> {
        match self {
            Self::V4(data) => {
                let frame = VoteStateFrameV4::try_new(data)?;
                let start = frame.root_slot_offset();
                Ok(wincode::deserialize(&data[start..])?)
            }
            Self::V5(state) => Ok(state.root_slot.get().map(|s| s.0)),
        }
    }

    pub fn set_root_slot(&mut self, new_root: Slot) -> Result<(), VoteStateViewError> {
        match self {
            Self::V4(data) => {
                let frame = VoteStateFrameV4::try_new(data)?;
                let start = frame.root_slot_offset();
                let current_root: Option<Slot> = wincode::deserialize(&data[start..])?;
                match current_root {
                    None => {
                        // make room after enum tag for the slot.
                        let tail_start = start + 1;
                        let tail_end = frame.serialized_size();
                        if tail_end + size_of::<Slot>() > data.len() {
                            return Err(VoteStateViewError::AccountDataTooSmall);
                        }
                        data.as_mut()
                            .copy_within(tail_start..tail_end, tail_start + size_of::<Slot>());

                        // now write the root slot.
                        wincode::serialize_into(&mut data[start..], &Some(new_root))
                            .map_err(VoteStateViewError::WincodeWriteError)?;
                    }
                    Some(current_root) => {
                        if current_root < new_root {
                            wincode::serialize_into(&mut data[start..], &Some(new_root))
                                .map_err(VoteStateViewError::WincodeWriteError)?;
                        }
                    }
                }
                Ok(())
            }
            Self::V5(state) => {
                state.root_slot = MaybeNull::from(NullableSlot(new_root));
                Ok(())
            }
        }
    }

    pub fn increment_credits(
        mut self,
        epoch: Epoch,
        new_credits: u64,
    ) -> Result<(), VoteStateViewError> {
        match &mut self {
            Self::V4(data) => {
                let frame = VoteStateFrameV4::try_new(data)?;
                let len = frame.epoch_credits_len();
                let Some(last_entry_index) = len.checked_sub(1) else {
                    return epoch_credits_push_entry(&frame, data, (epoch, new_credits, 0));
                };

                let last_entry = epoch_credits_read_entry(&frame, data, last_entry_index)?;
                if last_entry == AG_MIGRATION_EPOCH_CREDIT {
                    let final_tower_credits = match last_entry_index.checked_sub(1) {
                        Some(prev_index) => {
                            let prev_entry = epoch_credits_read_entry(&frame, data, prev_index)?;
                            assert_ne!(prev_entry, AG_MIGRATION_EPOCH_CREDIT);
                            prev_entry.1
                        }
                        None => 0,
                    };
                    return epoch_credits_push_entry(
                        &frame,
                        data,
                        (
                            epoch,
                            new_credits.saturating_add(final_tower_credits),
                            final_tower_credits,
                        ),
                    );
                }

                let (entry_epoch, final_credits, initial_credits) = last_entry;
                if entry_epoch == epoch {
                    // Same epoch, simply increment final credits.
                    epoch_credits_set_entry(
                        &frame,
                        data,
                        last_entry_index,
                        (
                            entry_epoch,
                            final_credits.saturating_add(new_credits),
                            initial_credits,
                        ),
                    )
                } else if final_credits == initial_credits {
                    // Latest epoch didn't earn any credits, reuse the entry.
                    epoch_credits_set_entry(
                        &frame,
                        data,
                        last_entry_index,
                        (
                            epoch,
                            final_credits.saturating_add(new_credits),
                            initial_credits,
                        ),
                    )
                } else {
                    epoch_credits_push_entry(
                        &frame,
                        data,
                        (
                            epoch,
                            new_credits.saturating_add(final_credits),
                            final_credits,
                        ),
                    )
                }
            }
            Self::V5(state) => {
                let mut accumulated_lamports = state.accumulated_lamports_mut().unwrap();
                accumulated_lamports.update(epoch, new_credits).unwrap();
                Ok(())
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
            let mut view = VoteStateViewMut::new_v4(&mut bytes).unwrap();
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
            let view = VoteStateViewMut::new_v4(&mut bytes).unwrap();
            view.increment_credits(epoch, credits).unwrap();
            let mut view = VoteStateViewMut::new_v4(&mut bytes).unwrap();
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
        let mut view = VoteStateViewMut::new_v4(&mut bytes).unwrap();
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
            let mut view = VoteStateViewMut::new_v4(&mut bytes).unwrap();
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
        VoteStateViewMut::new_v4(&mut bytes).unwrap();

        // Too big still works
        bytes.resize(VoteStateV4::size_of() + 1, 0);
        VoteStateViewMut::new_v4(&mut bytes).unwrap();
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
            VoteStateViewMut::new_v4(&mut bytes).unwrap_err(),
            VoteStateViewError::UnsupportedVersion,
        ));
        // restore discriminant
        bytes[0] = VOTE_STATE_V4_DISCRIMINANT as u8;

        // Too small
        bytes.resize(VoteStateV4::size_of() - 1, 0);
        assert!(matches!(
            VoteStateViewMut::new_v4(&mut bytes).unwrap_err(),
            VoteStateViewError::AccountDataSizeIncorrect,
        ));
    }

    #[test]
    fn increment_pending_delegator_rewards() {
        let target_vote_state = VoteStateV4::default();
        let versioned = VoteStateVersions::new_v4(target_vote_state);
        let mut bytes = vec![0; VoteStateV4::size_of()];
        VoteStateV4::serialize(&versioned, &mut bytes).unwrap();

        let mut view = VoteStateViewMut::new_v4(&mut bytes).unwrap();
        view.increment_pending_delegator_rewards_checked(1).unwrap();

        let vote_state = VoteStateVersions::deserialize(&bytes).unwrap();
        let VoteStateVersions::V4(v4) = vote_state else {
            panic!("Not vote state v4");
        };
        assert_eq!(v4.pending_delegator_rewards, 1);

        let mut view = VoteStateViewMut::new_v4(&mut bytes).unwrap();
        view.increment_pending_delegator_rewards_checked(u64::MAX - 1)
            .unwrap();

        let vote_state = VoteStateVersions::deserialize(&bytes).unwrap();
        let VoteStateVersions::V4(v4) = vote_state else {
            panic!("Not vote state v4");
        };
        assert_eq!(v4.pending_delegator_rewards, u64::MAX);

        let mut view = VoteStateViewMut::new_v4(&mut bytes).unwrap();
        assert!(
            view.increment_pending_delegator_rewards_checked(1)
                .is_none()
        );
    }

    #[test]
    fn reset_pending_delegator_rewards() {
        let target_vote_state = VoteStateV4::default();
        let versioned = VoteStateVersions::new_v4(target_vote_state);
        let mut bytes = vec![0; VoteStateV4::size_of()];
        VoteStateV4::serialize(&versioned, &mut bytes).unwrap();

        let expected_pending_delegator_rewards = u64::MAX;
        let mut view = VoteStateViewMut::new_v4(&mut bytes).unwrap();
        view.increment_pending_delegator_rewards_checked(expected_pending_delegator_rewards)
            .unwrap();

        let pending_delegator_rewards = view.reset_pending_delegator_rewards();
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
}
