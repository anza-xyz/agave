use {
    crate::{
        vote_state_view::{VoteStateViewError, frame_v4::VoteStateFrameV4},
        vote_state_view_mut::VoteStateViewMut,
    },
    solana_clock::Epoch,
    solana_vote_interface::state::MAX_EPOCH_CREDITS_HISTORY,
    std::cmp::Ordering,
};

const SIZE_OF_ENTRY: usize = size_of::<(Epoch, u64, u64)>();

impl<'account> VoteStateViewMut<'account> {
    /// Adds a new epoch credits entry.  Since, it may have to change the layout,
    /// self.frame might be invalidated.  Hence it consumes self.
    pub(super) fn epoch_credits_push_entry(
        mut self,
        frame: &VoteStateFrameV4,
        entry: (Epoch, u64, u64),
    ) -> Result<(), VoteStateViewError> {
        let num_entries = self.get_num_entries(frame);
        match num_entries.cmp(&MAX_EPOCH_CREDITS_HISTORY) {
            Ordering::Less => self.add_entry(frame, entry),
            Ordering::Equal => {
                self.drop_oldest_entry_and_add_entry(frame, entry);
                Ok(())
            }
            Ordering::Greater => {
                unreachable!("should never be larger")
            }
        }
    }

    /// Returns the epoch credits entry at the given index.
    pub(super) fn epoch_credits_read_entry(
        &self,
        frame: &VoteStateFrameV4,
        index: usize,
    ) -> (Epoch, u64, u64) {
        let num_entries = self.get_num_entries(frame);
        debug_assert!(index < num_entries);
        let first_entry_start_offset = frame.epoch_credits_offset() + size_of::<usize>();

        let epoch_start_offset = first_entry_start_offset + index * SIZE_OF_ENTRY;
        let epoch_end_offset = epoch_start_offset + size_of::<Epoch>();
        let epoch_bytes = self.data[epoch_start_offset..epoch_end_offset]
            .try_into()
            .expect("must be 8 bytes");
        let epoch = Epoch::from_le_bytes(epoch_bytes);

        let credits_start_offset = epoch_end_offset;
        let credits_end_offset = credits_start_offset + size_of::<u64>();
        let credits_bytes = self.data[credits_start_offset..credits_end_offset]
            .try_into()
            .expect("must be 8 bytes");
        let credits = u64::from_le_bytes(credits_bytes);

        let prev_credits_start_offset = credits_end_offset;
        let prev_credits_end_offset = prev_credits_start_offset + size_of::<u64>();
        let prev_credits_bytes = self.data[prev_credits_start_offset..prev_credits_end_offset]
            .try_into()
            .expect("must be 8 bytes");
        let prev_credits = u64::from_le_bytes(prev_credits_bytes);

        (epoch, credits, prev_credits)
    }

    /// Sets the epoch credits entry at the given entry.
    pub(crate) fn epoch_credits_set_entry(
        &mut self,
        frame: &VoteStateFrameV4,
        index: usize,
        (epoch, credits, prev_credits): (Epoch, u64, u64),
    ) {
        let first_entry_start_offset = frame.epoch_credits_offset() + size_of::<usize>();
        let last_entry_start_offset = first_entry_start_offset + index * SIZE_OF_ENTRY;
        let offset = last_entry_start_offset;
        for (i, value) in [epoch, credits, prev_credits].into_iter().enumerate() {
            let start = offset + i * size_of::<u64>();
            let end = start + size_of::<u64>();
            self.data[start..end].copy_from_slice(&value.to_le_bytes());
        }
    }

    fn get_num_entries(&self, frame: &VoteStateFrameV4) -> usize {
        let num_entries_start_offset = frame.epoch_credits_offset();
        let num_entries_end_offset = num_entries_start_offset + size_of::<usize>();
        let num_entries_bytes = self.data[num_entries_start_offset..num_entries_end_offset]
            .try_into()
            .expect("must be 8 bytes");
        usize::from_le_bytes(num_entries_bytes)
    }

    fn set_num_entries(self, frame: &VoteStateFrameV4, num_entries: usize) {
        let num_entries_start_offset = frame.epoch_credits_offset();
        let num_entries_end_offset = num_entries_start_offset + size_of::<usize>();
        self.data[num_entries_start_offset..num_entries_end_offset]
            .copy_from_slice(&num_entries.to_le_bytes());
    }

    fn drop_oldest_entry_and_add_entry(
        &mut self,
        frame: &VoteStateFrameV4,
        entry: (Epoch, u64, u64),
    ) {
        let num_entries = self.get_num_entries(frame);
        debug_assert_eq!(num_entries, MAX_EPOCH_CREDITS_HISTORY);
        let first_entry_start_offset = frame.epoch_credits_offset() + size_of::<usize>();
        let second_entry_start_offset = first_entry_start_offset + SIZE_OF_ENTRY;
        let last_entry_end_offset = first_entry_start_offset + num_entries * SIZE_OF_ENTRY;
        self.data.copy_within(
            second_entry_start_offset..last_entry_end_offset,
            first_entry_start_offset,
        );
        self.epoch_credits_set_entry(frame, MAX_EPOCH_CREDITS_HISTORY - 1, entry);
    }

    fn add_entry(
        mut self,
        frame: &VoteStateFrameV4,
        entry: (Epoch, u64, u64),
    ) -> Result<(), VoteStateViewError> {
        let num_entries = self.get_num_entries(frame);
        debug_assert!(num_entries < MAX_EPOCH_CREDITS_HISTORY);

        // check if there is enough room.
        let current_size = frame.serialized_size();
        let new_size = current_size + SIZE_OF_ENTRY;
        if new_size > self.data.len() {
            return Err(VoteStateViewError::AccountDataTooSmall);
        }

        // make room for the entry
        let first_entry_start_offset = frame.epoch_credits_offset() + size_of::<usize>();
        let last_entry_end_offset = first_entry_start_offset + num_entries * SIZE_OF_ENTRY;
        let new_last_entry_end_offset = last_entry_end_offset + SIZE_OF_ENTRY;
        self.data.copy_within(
            last_entry_end_offset..current_size,
            new_last_entry_end_offset,
        );

        self.epoch_credits_set_entry(frame, num_entries, entry);
        self.set_num_entries(frame, num_entries + 1);
        Ok(())
    }
}
