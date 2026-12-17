//! Cross-domain conformance harnesses for Agave.

pub mod block;
pub mod cost;
pub mod elf_loader;
pub mod exec;
pub mod features;
pub mod gossip;
pub mod instr;
pub mod serialization;
pub mod shred;
pub mod svm_txn;
pub mod syscall;
pub mod txn;

/// Pins Rayon pools to one threadNo-op; required by Firedancer's conformance
/// tooling.
///
/// # Safety
///
/// Must not be called while other threads may access the process environment.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sol_compat_init(_log_level: i32) {
    // Safety: The caller guarantees exclusive access to the environment.
    unsafe {
        std::env::set_var("SOLANA_RAYON_THREADS", "1");
        std::env::set_var("RAYON_NUM_THREADS", "1");
    }
}

/// No-op; required by Firedancer's conformance tooling.
#[unsafe(no_mangle)]
pub extern "C" fn sol_compat_fini() {}
