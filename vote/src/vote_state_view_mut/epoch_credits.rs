use {
    crate::vote_state_view::{VoteStateViewError, frame_v4::VoteStateFrameV4},
    solana_clock::Epoch,
    solana_vote_interface::state::MAX_EPOCH_CREDITS_HISTORY,
    std::cmp::Ordering,
};

pub(super) fn epoch_credits_push_entry(
    frame: &VoteStateFrameV4,
    data: &mut [u8],
    entry: (Epoch, u64, u64),
) -> Result<(), VoteStateViewError> {
    let num_entries = get_num_entries(frame, data)?;
    match num_entries.cmp(&MAX_EPOCH_CREDITS_HISTORY) {
        Ordering::Less => add_entry(frame, data, entry),
        Ordering::Equal => {
            drop_oldest_entry_and_add_entry(frame, data, entry)?;
            Ok(())
        }
        Ordering::Greater => {
            unreachable!("should never be larger")
        }
    }
}

/// Returns the epoch credits entry at the given index.
pub(super) fn epoch_credits_read_entry(
    frame: &VoteStateFrameV4,
    data: &[u8],
    index: usize,
) -> Result<(Epoch, u64, u64), VoteStateViewError> {
    let entry_size = wincode::serialized_size(&(0u64, 0u64, 0u64))? as usize;
    let usize_size = wincode::serialized_size(&0usize)? as usize;
    let start = frame.epoch_credits_offset() + usize_size + index * entry_size;
    Ok(wincode::deserialize(&data[start..])?)
}

/// Sets the epoch credits entry at the given entry.
pub(crate) fn epoch_credits_set_entry(
    frame: &VoteStateFrameV4,
    data: &mut [u8],
    index: usize,
    entry: (Epoch, u64, u64),
) -> Result<(), VoteStateViewError> {
    let entry_size = wincode::serialized_size(&(0u64, 0u64, 0u64))? as usize;
    let usize_size = wincode::serialized_size(&0usize)? as usize;
    let start = frame.epoch_credits_offset() + usize_size + index * entry_size;
    Ok(wincode::serialize_into(&mut data[start..], &entry)?)
}

fn get_num_entries(frame: &VoteStateFrameV4, data: &[u8]) -> Result<usize, VoteStateViewError> {
    let start = frame.epoch_credits_offset();
    Ok(wincode::deserialize(&data[start..])?)
}

fn set_num_entries(
    frame: &VoteStateFrameV4,
    data: &mut [u8],
    num_entries: usize,
) -> Result<(), VoteStateViewError> {
    let start = frame.epoch_credits_offset();
    Ok(wincode::serialize_into(&mut data[start..], &num_entries)?)
}

fn drop_oldest_entry_and_add_entry(
    frame: &VoteStateFrameV4,
    data: &mut [u8],
    entry: (Epoch, u64, u64),
) -> Result<(), VoteStateViewError> {
    let entry_size = wincode::serialized_size(&(0u64, 0u64, 0u64))? as usize;
    let usize_size = wincode::serialized_size(&0usize)? as usize;

    let num_entries = get_num_entries(frame, data)?;

    let first_entry_start_offset = frame.epoch_credits_offset() + usize_size;
    let second_entry_start_offset = first_entry_start_offset + entry_size;
    let last_entry_end_offset = first_entry_start_offset + num_entries * entry_size;
    data.copy_within(
        second_entry_start_offset..last_entry_end_offset,
        first_entry_start_offset,
    );
    epoch_credits_set_entry(frame, data, MAX_EPOCH_CREDITS_HISTORY - 1, entry)
}

fn add_entry(
    frame: &VoteStateFrameV4,
    data: &mut [u8],
    entry: (Epoch, u64, u64),
) -> Result<(), VoteStateViewError> {
    let entry_size = wincode::serialized_size(&(0u64, 0u64, 0u64))? as usize;
    let usize_size = wincode::serialized_size(&0usize)? as usize;

    let num_entries = get_num_entries(frame, data)?;

    // check if there is enough room.
    let current_size = frame.serialized_size();
    let new_size = current_size + entry_size;
    if new_size > data.len() {
        return Err(VoteStateViewError::AccountDataTooSmall);
    }

    // make room for the entry
    let first_entry_start_offset = frame.epoch_credits_offset() + usize_size;
    let last_entry_end_offset = first_entry_start_offset + num_entries * entry_size;
    let new_last_entry_end_offset = last_entry_end_offset + entry_size;
    data.copy_within(
        last_entry_end_offset..current_size,
        new_last_entry_end_offset,
    );

    epoch_credits_set_entry(frame, data, num_entries, entry)?;
    set_num_entries(frame, data, num_entries + 1)
}
