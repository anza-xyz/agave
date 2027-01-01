use {
    super::V4View,
    crate::vote_state_view::VoteStateViewError,
    solana_clock::Slot,
    solana_vote_interface::state::{LandedVote, Lockout},
};

impl V4View<'_> {
    /// Invalidates the frame; the caller must rebuild it.
    pub(super) fn latest_vote_handle_empty_list(
        &mut self,
        slot: Slot,
    ) -> Result<(), VoteStateViewError> {
        let entry_size = wincode::serialized_size(&LandedVote::default())? as usize;
        let usize_size = wincode::serialized_size(&0usize)? as usize;

        let votes_offset = self.frame.votes_offset();
        let list_start = votes_offset + usize_size;

        // check if there is enough room.
        let current_size = self.frame.serialized_size();
        let new_size = current_size + entry_size;
        if new_size > self.data.len() {
            return Err(VoteStateViewError::AccountDataTooSmall);
        }

        // make room for the single entry.
        self.data
            .copy_within(list_start..current_size, list_start + entry_size);

        self.set_length()?;
        self.set_entry(slot)
    }

    pub(super) fn latest_vote_handle_single_entry(
        &mut self,
        slot: Slot,
    ) -> Result<(), VoteStateViewError> {
        self.set_entry(slot)
    }

    /// Invalidates the frame; the caller must rebuild it.
    pub(super) fn latest_vote_handle_multiple_entries(
        &mut self,
        slot: Slot,
    ) -> Result<(), VoteStateViewError> {
        let entry_size = wincode::serialized_size(&LandedVote::default())? as usize;
        let usize_size = wincode::serialized_size(&0usize)? as usize;
        let num_entries = self.frame.votes_len();

        let votes_offset = self.frame.votes_offset();
        let first_entry_start_offset = votes_offset + usize_size;
        let first_entry_end_offset = first_entry_start_offset + entry_size;
        let last_entry_end_offset = first_entry_start_offset + num_entries * entry_size;

        // Shrink the account to just one entry.
        let current_size = self.frame.serialized_size();
        self.data
            .copy_within(last_entry_end_offset..current_size, first_entry_end_offset);

        // Zero the unused tail.
        let shrink_by = (num_entries - 1) * entry_size;
        let new_tail_end = current_size - shrink_by;
        self.data[new_tail_end..current_size].fill(0);

        self.set_length()?;
        self.set_entry(slot)
    }

    fn set_length(&mut self) -> Result<(), VoteStateViewError> {
        let votes_offset = self.frame.votes_offset();
        Ok(wincode::serialize_into(
            &mut self.data[votes_offset..],
            &1usize,
        )?)
    }

    fn set_entry(&mut self, slot: Slot) -> Result<(), VoteStateViewError> {
        let votes_offset = self.frame.votes_offset();
        let usize_size = wincode::serialized_size(&0usize)? as usize;

        let start = votes_offset + usize_size;
        let entry = LandedVote {
            latency: 0,
            lockout: Lockout::new(slot),
        };
        Ok(wincode::serialize_into(&mut self.data[start..], &entry)?)
    }
}
