use {
    crate::{
        vote_state_view::{VoteStateViewError, frame_v4::VoteStateFrameV4},
        vote_state_view_mut::VoteStateViewMut,
    },
    solana_clock::Epoch,
    solana_vote_interface::state::MAX_EPOCH_CREDITS_HISTORY,
    std::cmp::Ordering,
};

impl<'account> VoteStateViewMut<'account> {
    pub(super) fn epoch_credits_push_entry(
        mut self,
        frame: &VoteStateFrameV4,
        entry: (Epoch, u64, u64),
    ) -> Result<(), VoteStateViewError> {
        let num_entries = self.get_num_entries(frame)?;
        match num_entries.cmp(&MAX_EPOCH_CREDITS_HISTORY) {
            Ordering::Less => self.add_entry(frame, entry),
            Ordering::Equal => {
                self.drop_oldest_entry_and_add_entry(frame, entry)?;
                Ok(())
            }
            Ordering::Greater => {
                // This should never happen in practice but defense in depth.
                if cfg!(debug_assertions) {
                    panic!(
                        "num_entries {num_entries} should never be larger than \
                         MAX_EPOCH_CREDITS_HISTORY {MAX_EPOCH_CREDITS_HISTORY}"
                    );
                }
                Err(VoteStateViewError::InvalidEpochCreditsLength)
            }
        }
    }

    /// Returns the epoch credits entry at the given index.
    pub(super) fn epoch_credits_read_entry(
        &self,
        frame: &VoteStateFrameV4,
        index: usize,
    ) -> Result<(Epoch, u64, u64), VoteStateViewError> {
        let entry_size = wincode::serialized_size(&(0u64, 0u64, 0u64))? as usize;
        let usize_size = wincode::serialized_size(&0usize)? as usize;
        let start = frame.epoch_credits_offset() + usize_size + index * entry_size;
        Ok(wincode::deserialize(&self.data[start..])?)
    }

    /// Sets the epoch credits entry at the given entry.
    pub(crate) fn epoch_credits_set_entry(
        &mut self,
        frame: &VoteStateFrameV4,
        index: usize,
        entry: (Epoch, u64, u64),
    ) -> Result<(), VoteStateViewError> {
        let entry_size = wincode::serialized_size(&(0u64, 0u64, 0u64))? as usize;
        let usize_size = wincode::serialized_size(&0usize)? as usize;
        let start = frame.epoch_credits_offset() + usize_size + index * entry_size;
        Ok(wincode::serialize_into(&mut self.data[start..], &entry)?)
    }

    fn get_num_entries(&self, frame: &VoteStateFrameV4) -> Result<usize, VoteStateViewError> {
        let start = frame.epoch_credits_offset();
        Ok(wincode::deserialize(&self.data[start..])?)
    }

    fn set_num_entries(
        self,
        frame: &VoteStateFrameV4,
        num_entries: usize,
    ) -> Result<(), VoteStateViewError> {
        let start = frame.epoch_credits_offset();
        Ok(wincode::serialize_into(
            &mut self.data[start..],
            &num_entries,
        )?)
    }

    fn drop_oldest_entry_and_add_entry(
        &mut self,
        frame: &VoteStateFrameV4,
        entry: (Epoch, u64, u64),
    ) -> Result<(), VoteStateViewError> {
        let entry_size = wincode::serialized_size(&(0u64, 0u64, 0u64))? as usize;
        let usize_size = wincode::serialized_size(&0usize)? as usize;

        let num_entries = self.get_num_entries(frame)?;

        let first_entry_start_offset = frame.epoch_credits_offset() + usize_size;
        let second_entry_start_offset = first_entry_start_offset + entry_size;
        let last_entry_end_offset = first_entry_start_offset + num_entries * entry_size;
        self.data.copy_within(
            second_entry_start_offset..last_entry_end_offset,
            first_entry_start_offset,
        );
        self.epoch_credits_set_entry(frame, MAX_EPOCH_CREDITS_HISTORY - 1, entry)
    }

    fn add_entry(
        mut self,
        frame: &VoteStateFrameV4,
        entry: (Epoch, u64, u64),
    ) -> Result<(), VoteStateViewError> {
        let entry_size = wincode::serialized_size(&(0u64, 0u64, 0u64))? as usize;
        let usize_size = wincode::serialized_size(&0usize)? as usize;

        let num_entries = self.get_num_entries(frame)?;

        // check if there is enough room.
        let current_size = frame.serialized_size();
        let new_size = current_size + entry_size;
        if new_size > self.data.len() {
            return Err(VoteStateViewError::AccountDataTooSmall);
        }

        // make room for the entry
        let first_entry_start_offset = frame.epoch_credits_offset() + usize_size;
        let last_entry_end_offset = first_entry_start_offset + num_entries * entry_size;
        let new_last_entry_end_offset = last_entry_end_offset + entry_size;
        self.data.copy_within(
            last_entry_end_offset..current_size,
            new_last_entry_end_offset,
        );

        self.epoch_credits_set_entry(frame, num_entries, entry)?;
        self.set_num_entries(frame, num_entries + 1)
    }
}
