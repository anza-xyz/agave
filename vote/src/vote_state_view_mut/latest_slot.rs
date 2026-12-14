use {
    crate::{
        vote_state_view::{VoteStateViewError, frame_v4::VoteStateFrameV4},
        vote_state_view_mut::VoteStateViewMut,
    },
    solana_clock::Slot,
};

const SIZE_OF_ENTRY: usize = size_of::<u8>() + size_of::<Slot>() + size_of::<u32>();

impl<'account> VoteStateViewMut<'account> {
    /// This consumes self because it changes the layout so self.frame will no longer be valid.
    pub(super) fn latest_vote_handle_empty_list(
        mut self,
        frame: &VoteStateFrameV4,
        slot: Slot,
    ) -> Result<(), VoteStateViewError> {
        let num_landed_votes = frame.votes_len();
        debug_assert_eq!(num_landed_votes, 0);

        let votes_offset = frame.votes_offset();
        let list_start = votes_offset + size_of::<u64>();

        // first check if there is enough room.
        let current_size = frame.serialized_size();
        let new_size = current_size + SIZE_OF_ENTRY;
        if new_size > self.data.len() {
            return Err(VoteStateViewError::AccountDataTooSmall);
        }

        // make room for the single entry.
        let first_entry_start_offset = list_start;
        let first_entry_end_offset = first_entry_start_offset + SIZE_OF_ENTRY;
        let current_size = frame.serialized_size();
        self.data.copy_within(
            first_entry_start_offset..current_size,
            first_entry_end_offset,
        );

        self.set_length(frame);
        self.set_entry(frame, slot);
        Ok(())
    }

    pub(super) fn latest_vote_handle_single_entry(
        &mut self,
        frame: &VoteStateFrameV4,
        slot: Slot,
    ) -> Result<(), VoteStateViewError> {
        let num_landed_votes = frame.votes_len();
        debug_assert_eq!(num_landed_votes, 1);
        self.set_entry(frame, slot);
        Ok(())
    }

    /// This consumes self because it changes the layout so self.frame will no longer be valid.
    pub(super) fn latest_vote_handle_multiple_entries(
        mut self,
        frame: &VoteStateFrameV4,
        slot: Slot,
    ) -> Result<(), VoteStateViewError> {
        let num_landed_votes = frame.votes_len();
        debug_assert!(num_landed_votes > 1);
        let votes_offset = frame.votes_offset();
        let len_start_offset = votes_offset;
        let len_end_offset = len_start_offset + size_of::<usize>();

        // First shrink the list to a single item.
        let last_entry_start_offset = len_end_offset + (num_landed_votes - 1) * SIZE_OF_ENTRY;
        let tail_end = frame.serialized_size();
        let first_entry_start_offset = len_end_offset;
        self.data
            .as_mut()
            .copy_within(last_entry_start_offset..tail_end, first_entry_start_offset);

        // Zero the unused tail.
        let shrink_by = (num_landed_votes - 1) * SIZE_OF_ENTRY;
        let new_tail_end = tail_end - shrink_by;
        self.data[new_tail_end..tail_end].fill(0);

        self.set_length(frame);
        self.set_entry(frame, slot);
        Ok(())
    }

    fn set_length(&mut self, frame: &VoteStateFrameV4) {
        let votes_offset = frame.votes_offset();
        let len_start_offset = votes_offset;
        let len_end_offset = len_start_offset + size_of::<usize>();
        self.data[len_start_offset..len_end_offset].copy_from_slice(&1usize.to_le_bytes());
    }

    fn set_entry(&mut self, frame: &VoteStateFrameV4, slot: Slot) {
        let votes_offset = frame.votes_offset();
        let list_start = votes_offset + size_of::<u64>();
        let latency_start_offset = list_start;
        let latency_end_offset = latency_start_offset + 1;
        self.data[latency_start_offset] = 0;

        let slot_start_offset = latency_end_offset;
        let slot_end_offset = slot_start_offset + size_of::<Slot>();

        self.data[slot_start_offset..slot_end_offset].copy_from_slice(&slot.to_le_bytes());

        // Confirmation is set to 1.
        let confirmation_start_offset = slot_end_offset;
        let confirmation_end_offset = confirmation_start_offset + size_of::<u32>();
        self.data[confirmation_start_offset..confirmation_end_offset]
            .copy_from_slice(&1u32.to_le_bytes());
    }

    pub(super) fn latest_vote_slot(&self, frame: &VoteStateFrameV4) -> Option<Slot> {
        let num_entries = frame.votes_len();
        if num_entries == 0 {
            return None;
        }
        let votes_offset = frame.votes_offset();
        let list_start = votes_offset + size_of::<u64>();
        let latency_start_offset = list_start + (num_entries - 1) * SIZE_OF_ENTRY;
        let slot_start_offset = latency_start_offset + 1;
        let slot_end_offset = slot_start_offset + size_of::<Slot>();
        let slot_bytes = self.data[slot_start_offset..slot_end_offset]
            .try_into()
            .expect("should be 8 bytes");
        let slot = Slot::from_le_bytes(slot_bytes);
        Some(slot)
    }
}
