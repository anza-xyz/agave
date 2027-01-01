use {
    super::AG_MIGRATION_EPOCH_CREDIT,
    crate::vote_state_view::{VoteStateViewError, frame_v4::VoteStateFrameV4},
    solana_clock::{Epoch, Slot},
    solana_pubkey::Pubkey,
    solana_vote_interface::state::{BlockTimestamp, LandedVote, VoteStateV4},
    std::cmp::Ordering,
};

mod epoch_credits;
mod latest_slot;

/// Mutable view into a serialized `VoteStateV4` along with its cached frame.
#[derive(Debug)]
pub(super) struct V4View<'account> {
    data: &'account mut [u8],
    frame: VoteStateFrameV4,
}

impl<'account> V4View<'account> {
    pub(super) fn try_new(data: &'account mut [u8]) -> Result<Self, VoteStateViewError> {
        if data.len() < VoteStateV4::size_of() {
            return Err(VoteStateViewError::AccountDataTooSmall);
        }
        let frame = VoteStateFrameV4::try_new(data)?;
        Ok(Self { data, frame })
    }

    pub(super) fn zero_pad(&mut self) -> Result<(), VoteStateViewError> {
        self.data[self.frame.serialized_size()..].fill(0);
        Ok(())
    }

    pub(super) fn set_inflation_rewards_commission_bps(
        &mut self,
        commission: u16,
    ) -> Result<(), VoteStateViewError> {
        let start = VoteStateFrameV4::inflation_rewards_commission_offset();
        wincode::serialize_into(&mut self.data[start..], &commission)?;
        Ok(())
    }

    pub(super) fn inflation_rewards_commission_bps(&self) -> Result<u16, VoteStateViewError> {
        let start = VoteStateFrameV4::inflation_rewards_commission_offset();
        Ok(wincode::deserialize(&self.data[start..])?)
    }

    pub(super) fn increment_pending_delegator_rewards_checked(
        &mut self,
        lamports: u64,
    ) -> Result<(), VoteStateViewError> {
        let start = VoteStateFrameV4::pending_delegator_rewards_offset();
        let current_pending_delegator_rewards: u64 = wincode::deserialize(&self.data[start..])?;
        let new_pending_delegator_rewards = current_pending_delegator_rewards
            .checked_add(lamports)
            .ok_or(VoteStateViewError::ArithmeticError)?;
        wincode::serialize_into(&mut self.data[start..], &new_pending_delegator_rewards)?;
        Ok(())
    }

    pub(super) fn reset_pending_delegator_rewards(&mut self) -> Result<u64, VoteStateViewError> {
        let start = VoteStateFrameV4::pending_delegator_rewards_offset();
        let current_pending_delegator_rewards: u64 = wincode::deserialize(&self.data[start..])?;
        wincode::serialize_into(&mut self.data[start..], &0u64)?;
        Ok(current_pending_delegator_rewards)
    }

    pub(super) fn set_inflation_rewards_collector(
        &mut self,
        collector: &Pubkey,
    ) -> Result<(), VoteStateViewError> {
        let start = VoteStateFrameV4::inflation_rewards_collector_offset();
        Ok(wincode::serialize_into(&mut self.data[start..], collector)?)
    }

    pub(super) fn last_timestamp(&self) -> Result<BlockTimestamp, VoteStateViewError> {
        let start = self.frame.last_timestamp_offset();
        Ok(wincode::deserialize(&self.data[start..])?)
    }

    pub(super) fn set_last_timestamp(
        &mut self,
        timestamp: BlockTimestamp,
    ) -> Result<(), VoteStateViewError> {
        let start = self.frame.last_timestamp_offset();
        Ok(wincode::serialize_into(
            &mut self.data[start..],
            &timestamp,
        )?)
    }

    pub(super) fn latest_vote_slot(&self) -> Result<Option<Slot>, VoteStateViewError> {
        let num_entries = self.frame.votes_len();
        let Some(index) = num_entries.checked_sub(1) else {
            return Ok(None);
        };
        let entry_size = wincode::serialized_size(&LandedVote::default())? as usize;
        let start = self.frame.votes_offset()
            + wincode::serialized_size(&num_entries)? as usize
            + index * entry_size;
        let vote: LandedVote = wincode::deserialize(&self.data[start..])?;
        Ok(Some(vote.slot()))
    }

    pub(super) fn set_latest_vote_slot(&mut self, slot: Slot) -> Result<(), VoteStateViewError> {
        let num_entries = self.frame.votes_len();
        match num_entries.cmp(&1) {
            Ordering::Less => {
                // this function will invalidate the frame so rebuild it.
                self.latest_vote_handle_empty_list(slot)?;
                self.frame = VoteStateFrameV4::try_new(self.data)?;
                Ok(())
            }
            Ordering::Equal => self.latest_vote_handle_single_entry(slot),
            Ordering::Greater => {
                // this function will invalidate the frame so rebuild it.
                self.latest_vote_handle_multiple_entries(slot)?;
                self.frame = VoteStateFrameV4::try_new(self.data)?;
                Ok(())
            }
        }
    }

    pub(super) fn root_slot(&self) -> Result<Option<Slot>, VoteStateViewError> {
        let start = self.frame.root_slot_offset();
        Ok(wincode::deserialize(&self.data[start..])?)
    }

    pub(super) fn set_root_slot(&mut self, new_root: Slot) -> Result<(), VoteStateViewError> {
        let start = self.frame.root_slot_offset();
        let current_root: Option<Slot> = wincode::deserialize(&self.data[start..])?;
        match current_root {
            None => {
                // make room after enum tag for the slot.
                let tail_start = start + 1;
                let tail_end = self.frame.serialized_size();
                if tail_end + size_of::<Slot>() > self.data.len() {
                    return Err(VoteStateViewError::AccountDataTooSmall);
                }
                self.data
                    .copy_within(tail_start..tail_end, tail_start + size_of::<Slot>());

                // now write the root slot.
                wincode::serialize_into(&mut self.data[start..], &Some(new_root))
                    .map_err(VoteStateViewError::WincodeWriteError)?;
                // The operations above invalidated the frame so rebuild it.
                self.frame = VoteStateFrameV4::try_new(self.data)?;
            }
            Some(current_root) => {
                if current_root < new_root {
                    wincode::serialize_into(&mut self.data[start..], &Some(new_root))
                        .map_err(VoteStateViewError::WincodeWriteError)?;
                }
            }
        }
        Ok(())
    }

    pub(super) fn increment_credits(
        &mut self,
        epoch: Epoch,
        new_credits: u64,
    ) -> Result<(), VoteStateViewError> {
        let len = self.frame.epoch_credits_len();
        let Some(last_entry_index) = len.checked_sub(1) else {
            return self.epoch_credits_push_entry((epoch, new_credits, 0));
        };

        let last_entry = self.epoch_credits_read_entry(last_entry_index)?;
        if last_entry == AG_MIGRATION_EPOCH_CREDIT {
            let final_tower_credits = match last_entry_index.checked_sub(1) {
                Some(prev_index) => {
                    let prev_entry = self.epoch_credits_read_entry(prev_index)?;
                    assert_ne!(prev_entry, AG_MIGRATION_EPOCH_CREDIT);
                    prev_entry.1
                }
                None => 0,
            };
            return self.epoch_credits_push_entry((
                epoch,
                new_credits.saturating_add(final_tower_credits),
                final_tower_credits,
            ));
        }

        let (entry_epoch, final_credits, initial_credits) = last_entry;
        if entry_epoch == epoch {
            // Same epoch, simply increment final credits.
            self.epoch_credits_set_entry(
                last_entry_index,
                (
                    entry_epoch,
                    final_credits.saturating_add(new_credits),
                    initial_credits,
                ),
            )
        } else if final_credits == initial_credits {
            // Latest epoch didn't earn any credits, reuse the entry.
            self.epoch_credits_set_entry(
                last_entry_index,
                (
                    epoch,
                    final_credits.saturating_add(new_credits),
                    initial_credits,
                ),
            )
        } else {
            self.epoch_credits_push_entry((
                epoch,
                new_credits.saturating_add(final_credits),
                final_credits,
            ))
        }
    }
}
