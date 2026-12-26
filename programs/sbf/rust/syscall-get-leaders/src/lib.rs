//! Example Rust-based SBF program that tests the `sol_get_leaders` syscall.

use {
    solana_account_info::AccountInfo, solana_define_syscall::define_syscall,
    solana_program::program::set_return_data, solana_program_error::ProgramResult,
    solana_pubkey::Pubkey,
};

define_syscall!(fn sol_get_leaders(result: *mut u8, max_len: u64) -> u64);

/// Size of one `LeaderInfo` entry: the identity, then the vote account.
const LEADER_INFO_SIZE: usize = 64;

/// Room for more entries than the syscall currently writes, so the test can
/// check that the rest is left alone.
const MAX_ENTRIES: usize = 2;

solana_program_entrypoint::entrypoint_no_alloc!(process_instruction);
/// The instruction data is `max_len` as a single byte. The return data is the
/// value the syscall returned, then the whole result buffer.
pub fn process_instruction(
    _program_id: &Pubkey,
    _accounts: &[AccountInfo],
    instruction_data: &[u8],
) -> ProgramResult {
    let max_len = instruction_data[0];
    assert!(usize::from(max_len) <= MAX_ENTRIES);

    let mut data = [0u8; 8 + MAX_ENTRIES * LEADER_INFO_SIZE];
    let (count, entries) = data.split_at_mut(8);
    // SAFETY: `entries` has room for `MAX_ENTRIES`, which `max_len` is within.
    let leader_count = unsafe { sol_get_leaders(entries.as_mut_ptr(), u64::from(max_len)) };
    count.copy_from_slice(&leader_count.to_le_bytes());

    set_return_data(&data);
    Ok(())
}
