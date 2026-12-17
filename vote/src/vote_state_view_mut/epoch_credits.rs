use {
    crate::vote_state_view::{VoteStateViewError, frame_v4::VoteStateFrameV4},
    solana_clock::Epoch,
    solana_vote_interface::state::MAX_EPOCH_CREDITS_HISTORY,
    std::cmp::Ordering,
};

const SIZE_OF_ENTRY: usize = size_of::<(Epoch, u64, u64)>();

pub(super) fn epoch_credits_push_entry(
    data: &mut [u8],
    frame: &VoteStateFrameV4,
    entry: (Epoch, u64, u64),
) -> Result<(), VoteStateViewError> {
    let num_entries = get_num_entries(data, frame);
    match num_entries.cmp(&MAX_EPOCH_CREDITS_HISTORY) {
        Ordering::Less => add_entry(data, frame, entry),
        Ordering::Equal => {
            drop_oldest_entry_and_add_entry(data, frame, entry);
            Ok(())
        }
        Ordering::Greater => {
            unreachable!("should never be larger")
        }
    }
}

pub(super) fn epoch_credits_read_entry(
    data: &[u8],
    frame: &VoteStateFrameV4,
    index: usize,
) -> (Epoch, u64, u64) {
    let num_entries = get_num_entries(data, frame);
    debug_assert!(index < num_entries);
    let first_entry_start_offset = frame.epoch_credits_offset() + size_of::<usize>();

    let epoch_start_offset = first_entry_start_offset + index * SIZE_OF_ENTRY;
    let epoch_end_offset = epoch_start_offset + size_of::<Epoch>();
    let epoch_bytes = data[epoch_start_offset..epoch_end_offset]
        .try_into()
        .expect("must be 8 bytes");
    let epoch = Epoch::from_le_bytes(epoch_bytes);

    let credits_start_offset = epoch_end_offset;
    let credits_end_offset = credits_start_offset + size_of::<u64>();
    let credits_bytes = data[credits_start_offset..credits_end_offset]
        .try_into()
        .expect("must be 8 bytes");
    let credits = u64::from_le_bytes(credits_bytes);

    let prev_credits_start_offset = credits_end_offset;
    let prev_credits_end_offset = prev_credits_start_offset + size_of::<u64>();
    let prev_credits_bytes = data[prev_credits_start_offset..prev_credits_end_offset]
        .try_into()
        .expect("must be 8 bytes");
    let prev_credits = u64::from_le_bytes(prev_credits_bytes);

    (epoch, credits, prev_credits)
}

/// Sets the epoch credits entry at the given entry.
pub(crate) fn epoch_credits_set_entry(
    data: &mut [u8],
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
        data[start..end].copy_from_slice(&value.to_le_bytes());
    }
}

fn get_num_entries(data: &[u8], frame: &VoteStateFrameV4) -> usize {
    let num_entries_start_offset = frame.epoch_credits_offset();
    let num_entries_end_offset = num_entries_start_offset + size_of::<usize>();
    let num_entries_bytes = data[num_entries_start_offset..num_entries_end_offset]
        .try_into()
        .expect("must be 8 bytes");
    usize::from_le_bytes(num_entries_bytes)
}

fn set_num_entries(data: &mut [u8], frame: &VoteStateFrameV4, num_entries: usize) {
    let num_entries_start_offset = frame.epoch_credits_offset();
    let num_entries_end_offset = num_entries_start_offset + size_of::<usize>();
    data[num_entries_start_offset..num_entries_end_offset]
        .copy_from_slice(&num_entries.to_le_bytes());
}

fn drop_oldest_entry_and_add_entry(
    data: &mut [u8],
    frame: &VoteStateFrameV4,
    entry: (Epoch, u64, u64),
) {
    let num_entries = get_num_entries(data, frame);
    debug_assert_eq!(num_entries, MAX_EPOCH_CREDITS_HISTORY);
    let first_entry_start_offset = frame.epoch_credits_offset() + size_of::<usize>();
    let second_entry_start_offset = first_entry_start_offset + SIZE_OF_ENTRY;
    let last_entry_end_offset = first_entry_start_offset + num_entries * SIZE_OF_ENTRY;
    data.copy_within(
        second_entry_start_offset..last_entry_end_offset,
        first_entry_start_offset,
    );
    epoch_credits_set_entry(data, frame, MAX_EPOCH_CREDITS_HISTORY - 1, entry);
}

fn add_entry(
    data: &mut [u8],
    frame: &VoteStateFrameV4,
    entry: (Epoch, u64, u64),
) -> Result<(), VoteStateViewError> {
    let num_entries = get_num_entries(data, frame);
    debug_assert!(num_entries < MAX_EPOCH_CREDITS_HISTORY);

    // check if there is enough room.
    let current_size = frame.serialized_size();
    let new_size = current_size + SIZE_OF_ENTRY;
    if new_size > data.len() {
        return Err(VoteStateViewError::AccountDataTooSmall);
    }

    // make room for the entry
    let first_entry_start_offset = frame.epoch_credits_offset() + size_of::<usize>();
    let last_entry_end_offset = first_entry_start_offset + num_entries * SIZE_OF_ENTRY;
    let new_last_entry_end_offset = last_entry_end_offset + SIZE_OF_ENTRY;
    data.copy_within(
        last_entry_end_offset..current_size,
        new_last_entry_end_offset,
    );

    epoch_credits_set_entry(data, frame, num_entries, entry);
    set_num_entries(data, frame, num_entries + 1);
    Ok(())
}
