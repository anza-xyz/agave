#![cfg(feature = "agave-unstable-api")]

//! Cross-domain conformance harnesses for Agave.
//!
//! With `ffi` enabled, the shared library exports both the Agave and SVM harnesses.

#[cfg(feature = "ffi")]
pub mod block;
#[cfg(feature = "ffi")]
pub mod cost;
#[cfg(feature = "ffi")]
pub mod gossip;
#[cfg(feature = "ffi")]
pub mod shred;
#[cfg(feature = "ffi")]
pub mod txn;

#[cfg(feature = "ffi")]
pub use agave_conformance_ffi::{sol_compat_fini, sol_compat_init};
#[cfg(feature = "ffi")]
pub use solana_svm_conformance::{
    elf_loader::sol_compat_elf_loader_v1, instr::sol_compat_instr_execute_v1,
    serialization::sol_compat_vm_serialize_execute_v1, syscall::sol_compat_vm_syscall_execute_v1,
    txn::sol_compat_svm_txn_execute_v1,
};
