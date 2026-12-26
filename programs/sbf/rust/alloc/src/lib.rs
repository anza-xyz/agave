//! Example Rust-based SBF program that test dynamic memory allocation

#![allow(clippy::arithmetic_side_effects)]

#[macro_use]
extern crate alloc;
use {
    solana_msg::msg,
    solana_program::log::sol_log_64,
    solana_program_entrypoint::{SUCCESS, custom_heap_default, custom_panic_default},
    std::{alloc::Layout, mem},
};

#[unsafe(no_mangle)]
pub extern "C" fn entrypoint(_input: *mut u8) -> u64 {
    unsafe {
        // Large allocation must fail
        let layout = Layout::from_size_align(u32::MAX as usize, mem::align_of::<u8>()).unwrap();
        let ptr = alloc::alloc::alloc(layout);
        core::hint::black_box(ptr);
        assert!(ptr.is_null(), "large allocation must fail");
    }

    unsafe {
        // Test modest allocation and de-allocation

        let layout = Layout::from_size_align(100, mem::align_of::<u8>()).unwrap();
        let ptr = alloc::alloc::alloc(layout);
        if ptr.is_null() {
            msg!("Error: Alloc of 100 bytes failed");
            alloc::alloc::handle_alloc_error(layout);
        }
        core::hint::black_box(ptr);
        alloc::alloc::dealloc(ptr, layout);
    }

    unsafe {
        // Test allocated memory read and write

        const ITERS: usize = 100;
        let layout = Layout::from_size_align(ITERS, mem::align_of::<u8>()).unwrap();
        let ptr = alloc::alloc::alloc(layout);
        if ptr.is_null() {
            msg!("Error: Alloc failed");
            alloc::alloc::handle_alloc_error(layout);
        }
        for i in 0..ITERS {
            *ptr.add(i) = i as u8;
        }
        for i in 0..ITERS {
            assert_eq!(*ptr.add(i), i as u8);
        }
        sol_log_64(0x3, 0, 0, 0, u64::from(*ptr.add(42)));
        assert_eq!(*ptr.add(42), 42);
        alloc::alloc::dealloc(ptr, layout);
    }

    {
        // Test allocated vector

        const ITERS: usize = 100;
        let ones = vec![1_usize; ITERS];
        let mut sum: usize = 0;

        for v in ones.iter() {
            sum += ones[*v];
        }
        sol_log_64(0x0, 0, 0, 0, sum as u64);
        assert_eq!(sum, ITERS);
    }

    {
        // test Vec::new()

        const ITERS: usize = 100;
        let mut v = Vec::new();

        for i in 0..ITERS {
            v.push(i);
        }
        sol_log_64(0x4, 0, 0, 0, v.len() as u64);
        assert_eq!(v.len(), ITERS);
    }

    // Alloc to exhaustion - test that we can allocate multiple blocks
    // In the SBF runtime, this would eventually exhaust memory
    unsafe {
        // Test large allocations
        for _ in 0..28 {
            let layout = Layout::from_size_align(1024, mem::align_of::<u8>()).unwrap();
            let ptr = alloc::alloc::alloc(layout);
            assert!(!ptr.is_null(), "large alloc failed");
            core::hint::black_box(ptr);
        }

        // Test small allocations (1 byte each)
        for _ in 0..1072 {
            let layout = Layout::from_size_align(1, mem::align_of::<u8>()).unwrap();
            let ptr = alloc::alloc::alloc(layout);
            assert!(!ptr.is_null(), "small alloc failed");
            core::hint::black_box(ptr);
        }

        // The final byte must fail
        let layout = Layout::from_size_align(1, mem::align_of::<u8>()).unwrap();
        let ptr = alloc::alloc::alloc(layout);
        assert!(ptr.is_null(), "allocation should have failed");
        core::hint::black_box(ptr);
    }

    SUCCESS
}

custom_heap_default!();
custom_panic_default!();

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn test_entrypoint() {
        assert_eq!(SUCCESS, entrypoint(std::ptr::null_mut()));
    }
}
