//! Example Rust-based SBF program that performs operations
//! on floating point values. The test fails if floating point
//! emulation functions were not linked to the module.

#![allow(clippy::arithmetic_side_effects)]

use {
    solana_account_info::AccountInfo, solana_program_error::ProgramResult, solana_pubkey::Pubkey,
};

solana_program_entrypoint::entrypoint_no_alloc!(process_instruction);
fn process_instruction(
    _program_id: &Pubkey,
    _accounts: &[AccountInfo],
    _instruction_data: &[u8],
) -> ProgramResult {
    /* test float conversion to int compiles and works */
    let mut data: u32 = 0;
    let new_data = data + 1;
    data = (data as f64 + 1.5) as u32;
    assert_eq!(data, new_data);

    /* test signed division works for FP values */
    let mut value = new_data as f64 + 1.0;
    value /= -2.0;
    assert!(value < 0.0);

    /* test that standard math functions are available */
    value = data as f64 + 1.0;
    // black_box prevents LLVM from constant-folding the log2 call, so the
    // float emulation is actually exercised at runtime (as in the C original,
    // where log2 is an opaque extern call).
    let value = std::hint::black_box(value);
    assert_eq!(f64::log2(value), 1.0);

    Ok(())
}
