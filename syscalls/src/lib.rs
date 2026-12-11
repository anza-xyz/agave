#![cfg(feature = "agave-unstable-api")]
pub use self::{
    cpi::{SyscallInvokeSignedC, SyscallInvokeSignedRust, SyscallInvokeSignedV2},
    logging::{
        SyscallLog, SyscallLogBpfComputeUnits, SyscallLogData, SyscallLogPubkey, SyscallLogU64,
    },
    mem_ops::{SyscallMemcmp, SyscallMemcpy, SyscallMemmove, SyscallMemset},
    sysvar::{
        SyscallGetClockSysvar, SyscallGetEpochRewardsSysvar, SyscallGetEpochScheduleSysvar,
        SyscallGetFeesSysvar, SyscallGetLastRestartSlotSysvar, SyscallGetRentSysvar,
        SyscallGetSysvar,
    },
};
use {
    crate::mem_ops::is_nonoverlapping,
    solana_big_mod_exp::{BIG_MOD_EXP_MAX_BYTES, BigModExpParams, big_mod_exp},
    solana_blake3_hasher as blake3,
    solana_cpi::MAX_RETURN_DATA,
    solana_hash::Hash,
    solana_hash_512::Hash512,
    solana_instruction::{AccountMeta, ProcessedSiblingInstruction},
    solana_instruction_error::InstructionError,
    solana_keccak_hasher as keccak, solana_poseidon as poseidon,
    solana_program_entrypoint::SUCCESS,
    solana_program_runtime::{
        abi::ABI,
        cpi::CpiError,
        execution_budget::{SVMTransactionExecutionBudget, SVMTransactionExecutionCost},
        invoke_context::InvokeContext,
        memory::{MemoryTranslationError, translate_vm_slice},
        program_cache::env::ProgramRuntimeEnvironment,
        stable_log, translate_slice_inner, translate_type_inner,
    },
    solana_pubkey::{MAX_SEED_LEN, MAX_SEEDS, PUBKEY_BYTES, Pubkey, PubkeyError},
    solana_sbpf::{
        ebpf,
        memory_region::{AccessType, MemoryMapping, map_with_access_violation_handler},
        program::{BuiltinFunctionDefinition, BuiltinProgram, SBPFVersion},
        vm::Config,
    },
    solana_secp256k1_recover::{
        SECP256K1_PUBLIC_KEY_LENGTH, SECP256K1_SIGNATURE_LENGTH, Secp256k1RecoverError,
    },
    solana_sha256_hasher::Hasher,
    solana_sha512_hasher as sha512,
    solana_svm_feature_set::SVMFeatureSet,
    solana_svm_log_collector::{ic_logger_msg, ic_msg},
    solana_svm_type_overrides::sync::Arc,
    solana_transaction_context::vm_slice::VmSlice,
    std::{
        alloc::Layout,
        mem::{MaybeUninit, size_of},
        str::{Utf8Error, from_utf8},
    },
    thiserror::Error as ThisError,
};

mod cpi;
mod logging;
mod mem_ops;
mod sysvar;

/// Error definitions
// Note: `#[repr(u64)]` is used for `Self::discriminant`, but the actual
// memory layout of this enum's variants is not depended on by the VM.
#[derive(Debug, ThisError, PartialEq, Eq)]
#[repr(u64)]
pub enum SyscallError {
    #[error("{0}: {1:?}")]
    InvalidString(Utf8Error, Vec<u8>),
    #[error("SBF program panicked")]
    Abort,
    #[error("SBF program Panicked in {0} at {1}:{2}")]
    Panic(String, u64, u64),
    #[error("Cannot borrow invoke context")]
    InvokeContextBorrowFailed,
    #[error("Malformed signer seed: {0}: {1:?}")]
    MalformedSignerSeed(Utf8Error, Vec<u8>),
    #[error("Could not create program address with signer seeds: {0}")]
    BadSeeds(PubkeyError),
    #[error("Program {0} not supported by inner instructions")]
    ProgramNotSupported(Pubkey),
    #[error("Unaligned pointer")]
    UnalignedPointer,
    #[error("Too many signers")]
    TooManySigners,
    #[error("Instruction passed to inner instruction is too large ({0} > {1})")]
    InstructionTooLarge(usize, usize),
    #[error("Too many accounts passed to inner instruction")]
    TooManyAccounts,
    #[error("Overlapping copy")]
    CopyOverlapping,
    #[error("Return data too large ({0} > {1})")]
    ReturnDataTooLarge(u64, u64),
    #[error("Hashing too many sequences")]
    TooManySlices,
    #[error("InvalidLength")]
    InvalidLength,
    #[error("Invoked an instruction with data that is too large ({data_len} > {max_data_len})")]
    MaxInstructionDataLenExceeded { data_len: u64, max_data_len: u64 },
    #[error("Invoked an instruction with too many accounts ({num_accounts} > {max_accounts})")]
    MaxInstructionAccountsExceeded {
        num_accounts: u64,
        max_accounts: u64,
    },
    #[error(
        "Invoked an instruction with too many account info's ({num_account_infos} > \
         {max_account_infos})"
    )]
    MaxInstructionAccountInfosExceeded {
        num_account_infos: u64,
        max_account_infos: u64,
    },
    #[error("InvalidAttribute")]
    InvalidAttribute,
    #[error("Invalid pointer")]
    InvalidPointer,
    #[error("Arithmetic overflow")]
    ArithmeticOverflow,
}

impl SyscallError {
    /// Returns the enum discriminant as a `u64`.
    ///
    /// This is sound only because of the `#[repr(u64)]` attribute on the enum.
    pub fn discriminant(&self) -> u64 {
        unsafe { *std::ptr::addr_of!(*self).cast::<u64>() }
    }
}

impl From<MemoryTranslationError> for SyscallError {
    fn from(error: MemoryTranslationError) -> Self {
        match error {
            MemoryTranslationError::UnalignedPointer => SyscallError::UnalignedPointer,
            MemoryTranslationError::InvalidLength => SyscallError::InvalidLength,
        }
    }
}

impl From<CpiError> for SyscallError {
    fn from(error: CpiError) -> Self {
        match error {
            CpiError::InvalidPointer => SyscallError::InvalidPointer,
            CpiError::TooManySigners => SyscallError::TooManySigners,
            CpiError::BadSeeds(e) => SyscallError::BadSeeds(e),
            CpiError::InvalidLength => SyscallError::InvalidLength,
            CpiError::MaxInstructionAccountsExceeded {
                num_accounts,
                max_accounts,
            } => SyscallError::MaxInstructionAccountsExceeded {
                num_accounts,
                max_accounts,
            },
            CpiError::MaxInstructionDataLenExceeded {
                data_len,
                max_data_len,
            } => SyscallError::MaxInstructionDataLenExceeded {
                data_len,
                max_data_len,
            },
            CpiError::MaxInstructionAccountInfosExceeded {
                num_account_infos,
                max_account_infos,
            } => SyscallError::MaxInstructionAccountInfosExceeded {
                num_account_infos,
                max_account_infos,
            },
            CpiError::ProgramNotSupported(pubkey) => SyscallError::ProgramNotSupported(pubkey),
        }
    }
}

type Error = Box<dyn std::error::Error>;

pub trait HasherImpl {
    const NAME: &'static str;
    type Output: AsRef<[u8]>;

    fn create_hasher() -> Self;
    fn hash(&mut self, val: &[u8]);
    fn result(self) -> Self::Output;
    fn get_base_cost(compute_cost: &SVMTransactionExecutionCost) -> u64;
    fn get_byte_cost(compute_cost: &SVMTransactionExecutionCost) -> u64;
    fn get_max_slices(compute_budget: &SVMTransactionExecutionBudget) -> u64;
}

pub struct Sha256Hasher(Hasher);
pub struct Blake3Hasher(blake3::Hasher);
pub struct Keccak256Hasher(keccak::Hasher);
pub struct Sha512Hasher(sha512::Hasher);

impl HasherImpl for Sha256Hasher {
    const NAME: &'static str = "Sha256";
    type Output = Hash;

    fn create_hasher() -> Self {
        Sha256Hasher(Hasher::default())
    }

    fn hash(&mut self, val: &[u8]) {
        self.0.hash(val);
    }

    fn result(self) -> Self::Output {
        self.0.result()
    }

    fn get_base_cost(compute_cost: &SVMTransactionExecutionCost) -> u64 {
        compute_cost.sha256_base_cost
    }
    fn get_byte_cost(compute_cost: &SVMTransactionExecutionCost) -> u64 {
        compute_cost.sha256_byte_cost
    }
    fn get_max_slices(compute_budget: &SVMTransactionExecutionBudget) -> u64 {
        compute_budget.sha256_max_slices
    }
}

impl HasherImpl for Blake3Hasher {
    const NAME: &'static str = "Blake3";
    type Output = blake3::Hash;

    fn create_hasher() -> Self {
        Blake3Hasher(blake3::Hasher::default())
    }

    fn hash(&mut self, val: &[u8]) {
        self.0.hash(val);
    }

    fn result(self) -> Self::Output {
        self.0.result()
    }

    fn get_base_cost(compute_cost: &SVMTransactionExecutionCost) -> u64 {
        compute_cost.sha256_base_cost
    }
    fn get_byte_cost(compute_cost: &SVMTransactionExecutionCost) -> u64 {
        compute_cost.sha256_byte_cost
    }
    fn get_max_slices(compute_budget: &SVMTransactionExecutionBudget) -> u64 {
        compute_budget.sha256_max_slices
    }
}

impl HasherImpl for Keccak256Hasher {
    const NAME: &'static str = "Keccak256";
    type Output = keccak::Hash;

    fn create_hasher() -> Self {
        Keccak256Hasher(keccak::Hasher::default())
    }

    fn hash(&mut self, val: &[u8]) {
        self.0.hash(val);
    }

    fn result(self) -> Self::Output {
        self.0.result()
    }

    fn get_base_cost(compute_cost: &SVMTransactionExecutionCost) -> u64 {
        compute_cost.sha256_base_cost
    }
    fn get_byte_cost(compute_cost: &SVMTransactionExecutionCost) -> u64 {
        compute_cost.sha256_byte_cost
    }
    fn get_max_slices(compute_budget: &SVMTransactionExecutionBudget) -> u64 {
        compute_budget.sha256_max_slices
    }
}

impl HasherImpl for Sha512Hasher {
    const NAME: &'static str = "Sha512";
    type Output = Hash512;

    fn create_hasher() -> Self {
        Sha512Hasher(sha512::Hasher::default())
    }

    fn hash(&mut self, val: &[u8]) {
        self.0.hash(val);
    }

    fn result(self) -> Self::Output {
        self.0.result()
    }

    fn get_base_cost(compute_cost: &SVMTransactionExecutionCost) -> u64 {
        compute_cost.sha256_base_cost
    }
    fn get_byte_cost(compute_cost: &SVMTransactionExecutionCost) -> u64 {
        compute_cost.sha256_byte_cost
    }
    fn get_max_slices(compute_budget: &SVMTransactionExecutionBudget) -> u64 {
        compute_budget.sha256_max_slices
    }
}

// NOTE: This macro name is checked by gen-syscall-list to create the list of
// syscalls. If this macro name is changed, or if a new one is added, then
// gen-syscall-list/build.rs must also be updated.
macro_rules! register_feature_gated_function {
    ($result:expr, $is_feature_active:expr, $name:expr, $call:ty $(,)?) => {
        if $is_feature_active {
            <$call>::register(&mut $result, $name)
        } else {
            Ok(())
        }
    };
}

pub fn create_program_runtime_environment(
    feature_set: &SVMFeatureSet,
    compute_budget: &SVMTransactionExecutionBudget,
    reject_deployment_of_broken_elfs: bool,
    debugging_features: bool,
) -> Result<ProgramRuntimeEnvironment, Error> {
    let enable_alt_bn128_syscall = feature_set.enable_alt_bn128_syscall;
    let enable_alt_bn128_compression_syscall = feature_set.enable_alt_bn128_compression_syscall;
    let enable_big_mod_exp_syscall = feature_set.enable_big_mod_exp_syscall;
    let blake3_syscall_enabled = feature_set.blake3_syscall_enabled;
    let enable_sha512_syscall = feature_set.enable_sha512_syscall;
    let enable_keccak_p1600_syscall = feature_set.enable_keccak_p1600_syscall;
    let disable_fees_sysvar = feature_set.disable_fees_sysvar;
    let last_restart_slot_syscall_enabled = feature_set.last_restart_slot_sysvar;
    let enable_poseidon_syscall = feature_set.enable_poseidon_syscall;
    let remaining_compute_units_syscall_enabled =
        feature_set.remaining_compute_units_syscall_enabled;
    let get_sysvar_syscall_enabled = feature_set.get_sysvar_syscall_enabled;
    let enable_get_epoch_stake_syscall = feature_set.enable_get_epoch_stake_syscall;
    let invoke_signed_v2 = feature_set.invoke_signed_v2;
    let min_sbpf_version =
        if !feature_set.disable_sbpf_v0_execution || feature_set.reenable_sbpf_v0_execution {
            SBPFVersion::V0
        } else {
            SBPFVersion::V3
        };
    let max_sbpf_version = SBPFVersion::V3;
    debug_assert!(min_sbpf_version <= max_sbpf_version);

    let config = Config {
        max_call_depth: compute_budget.max_call_depth,
        stack_frame_size: compute_budget.stack_frame_size,
        instruction_meter_checkpoint_distance: 10000,
        enable_symbol_and_section_labels: debugging_features,
        reject_broken_elfs: reject_deployment_of_broken_elfs,
        noop_instruction_rate: 256,
        sanitize_user_provided_values: true,
        enabled_sbpf_versions: min_sbpf_version..=max_sbpf_version,
        aligned_memory_mapping: !feature_set.virtual_address_space_adjustments,
        aligned_region_size: ebpf::MM_REGION_SIZE as usize,
        reject_unregistered_static_syscalls: false,
        // Warning, do not use `Config::default()` so that configuration here is explicit.
    };

    // NOTE: `register` calls are checked by gen-syscall-list to create
    // the list of syscalls. If this function name is changed, or if a new one
    // is added, then gen-syscall-list/build.rs must also be updated.
    let mut result = BuiltinProgram::new_loader(config);

    // Abort
    SyscallAbort::register(&mut result, "abort")?;

    // Panic
    SyscallPanic::register(&mut result, "sol_panic_")?;

    // Logging
    SyscallLog::register(&mut result, "sol_log_")?;
    SyscallLogU64::register(&mut result, "sol_log_64_")?;
    SyscallLogPubkey::register(&mut result, "sol_log_pubkey")?;
    SyscallLogBpfComputeUnits::register(&mut result, "sol_log_compute_units_")?;

    // Program defined addresses (PDA)
    SyscallCreateProgramAddress::register(&mut result, "sol_create_program_address")?;
    SyscallTryFindProgramAddress::register(&mut result, "sol_try_find_program_address")?;

    // Sha256
    SyscallHash::<Sha256Hasher>::register(&mut result, "sol_sha256")?;

    // Keccak256
    SyscallHash::<Keccak256Hasher>::register(&mut result, "sol_keccak256")?;

    // Secp256k1 Recover
    SyscallSecp256k1Recover::register(&mut result, "sol_secp256k1_recover")?;

    // Blake3
    register_feature_gated_function!(
        result,
        blake3_syscall_enabled,
        "sol_blake3",
        SyscallHash::<Blake3Hasher>
    )?;

    // SHA512
    register_feature_gated_function!(
        result,
        enable_sha512_syscall,
        "sol_sha512",
        SyscallHash::<Sha512Hasher>
    )?;

    // Keccak-p[1600]
    register_feature_gated_function!(
        result,
        enable_keccak_p1600_syscall,
        "sol_keccak_p1600",
        SyscallKeccakP1600
    )?;

    // Elliptic Curve Operations
    SyscallCurvePointValidation::register(&mut result, "sol_curve_validate_point")?;
    SyscallCurveGroupOps::register(&mut result, "sol_curve_group_op")?;
    SyscallCurveMultiscalarMultiplication::register(&mut result, "sol_curve_multiscalar_mul")?;
    SyscallCurveDecompress::register(&mut result, "sol_curve_decompress")?;
    SyscallCurvePairingMap::register(&mut result, "sol_curve_pairing_map")?;

    // Sysvars
    SyscallGetClockSysvar::register(&mut result, "sol_get_clock_sysvar")?;
    SyscallGetEpochScheduleSysvar::register(&mut result, "sol_get_epoch_schedule_sysvar")?;
    register_feature_gated_function!(
        result,
        !disable_fees_sysvar,
        "sol_get_fees_sysvar",
        SyscallGetFeesSysvar
    )?;
    SyscallGetRentSysvar::register(&mut result, "sol_get_rent_sysvar")?;

    register_feature_gated_function!(
        result,
        last_restart_slot_syscall_enabled,
        "sol_get_last_restart_slot",
        SyscallGetLastRestartSlotSysvar
    )?;

    SyscallGetEpochRewardsSysvar::register(&mut result, "sol_get_epoch_rewards_sysvar")?;

    // Memory ops
    SyscallMemcpy::register(&mut result, "sol_memcpy_")?;
    SyscallMemmove::register(&mut result, "sol_memmove_")?;
    SyscallMemset::register(&mut result, "sol_memset_")?;
    SyscallMemcmp::register(&mut result, "sol_memcmp_")?;

    // Processed sibling instructions
    SyscallGetProcessedSiblingInstruction::register(
        &mut result,
        "sol_get_processed_sibling_instruction",
    )?;

    // Stack height
    SyscallGetStackHeight::register(&mut result, "sol_get_stack_height")?;

    // Return data
    SyscallSetReturnData::register(&mut result, "sol_set_return_data")?;
    SyscallGetReturnData::register(&mut result, "sol_get_return_data")?;

    // Cross-program invocation
    SyscallInvokeSignedC::register(&mut result, "sol_invoke_signed_c")?;
    SyscallInvokeSignedRust::register(&mut result, "sol_invoke_signed_rust")?;

    register_feature_gated_function!(
        result,
        invoke_signed_v2,
        "sol_invoke_signed_v2",
        SyscallInvokeSignedV2
    )?;

    // Memory allocator
    register_feature_gated_function!(
        result,
        !reject_deployment_of_broken_elfs,
        "sol_alloc_free_",
        SyscallAllocFree
    )?;

    // Alt_bn128
    register_feature_gated_function!(
        result,
        enable_alt_bn128_syscall,
        "sol_alt_bn128_group_op",
        SyscallAltBn128
    )?;

    // Big_mod_exp
    register_feature_gated_function!(
        result,
        enable_big_mod_exp_syscall,
        "sol_big_mod_exp",
        SyscallBigModExp
    )?;

    // Poseidon
    register_feature_gated_function!(
        result,
        enable_poseidon_syscall,
        "sol_poseidon",
        SyscallPoseidon
    )?;

    // Accessing remaining compute units
    register_feature_gated_function!(
        result,
        remaining_compute_units_syscall_enabled,
        "sol_remaining_compute_units",
        SyscallRemainingComputeUnits
    )?;

    // Alt_bn128_compression
    register_feature_gated_function!(
        result,
        enable_alt_bn128_compression_syscall,
        "sol_alt_bn128_compression",
        SyscallAltBn128Compression
    )?;

    // Sysvar getter
    register_feature_gated_function!(
        result,
        get_sysvar_syscall_enabled,
        "sol_get_sysvar",
        SyscallGetSysvar
    )?;

    // Get Epoch Stake
    register_feature_gated_function!(
        result,
        enable_get_epoch_stake_syscall,
        "sol_get_epoch_stake",
        SyscallGetEpochStake
    )?;

    // Log data
    SyscallLogData::register(&mut result, "sol_log_data")?;

    Ok(ProgramRuntimeEnvironment::from(result))
}

fn translate_type<T>(memory_mapping: &MemoryMapping, vm_addr: u64, abi: ABI) -> Result<&T, Error> {
    translate_type_inner!(memory_mapping, AccessType::Load, vm_addr, T, abi)
}
fn translate_slice<T>(
    memory_mapping: &MemoryMapping,
    vm_addr: u64,
    len: u64,
    abi: ABI,
) -> Result<&[T], Error> {
    translate_slice_inner!(memory_mapping, AccessType::Load, vm_addr, len, T, abi).map(
        |value| unsafe {
            // SAFETY: `translate_slice_inner` is guaranteed to return a dereferenceable memory region.
            // This is producing a shared/read-only slice to the memory, so the uniqueness invariants
            // aren't relevant.
            &*value
        },
    )
}

/// Take a virtual pointer to a string (points to SBF VM memory space), translate it
/// pass it to a user-defined work function
fn translate_string_and_do(
    memory_mapping: &MemoryMapping,
    addr: u64,
    len: u64,
    abi: ABI,
    work: &mut dyn FnMut(&str) -> Result<u64, Error>,
) -> Result<u64, Error> {
    let buf = translate_slice::<u8>(memory_mapping, addr, len, abi)?;
    match from_utf8(buf) {
        Ok(message) => work(message),
        Err(err) => Err(SyscallError::InvalidString(err, buf.to_vec()).into()),
    }
}

// Do not use this directly
#[expect(clippy::mut_from_ref)]
fn translate_type_mut<T>(
    memory_mapping: &MemoryMapping,
    vm_addr: u64,
    abi: ABI,
) -> Result<&mut T, Error> {
    translate_type_inner!(memory_mapping, AccessType::Store, vm_addr, T, abi)
}
// Do not use this directly
#[expect(clippy::mut_from_ref)]
fn translate_slice_mut<T>(
    memory_mapping: &MemoryMapping,
    vm_addr: u64,
    len: u64,
    abi: ABI,
) -> Result<&mut [T], Error> {
    translate_slice_inner!(memory_mapping, AccessType::Store, vm_addr, len, T, abi).map(
        |p| unsafe {
            // SAFETY: `translate_slice_inner` is guaranteed to return a dereferenceable memory region.
            // `translate_mut`, which is the only use of this function ensures that the ranges are
            // non-overlapping.
            &mut *p
        },
    )
}

fn touch_type_mut<T>(invoke_context: &mut InvokeContext, vm_addr: u64) -> Result<(), Error> {
    map_with_access_violation_handler(
        invoke_context,
        AccessType::Store,
        vm_addr,
        size_of::<T>() as u64,
    )
    .map_err(|err| err.into())
    .map(|_| ())
    .into()
}
fn touch_slice_mut<T>(
    invoke_context: &mut InvokeContext,
    vm_addr: u64,
    element_count: u64,
) -> Result<(), Error> {
    if element_count == 0 {
        return Ok(());
    }
    map_with_access_violation_handler(
        invoke_context,
        AccessType::Store,
        vm_addr,
        element_count.saturating_mul(size_of::<T>() as u64),
    )
    .map_err(|err| err.into())
    .map(|_| ())
    .into()
}

// No other translated references can be live when calling this.
// Meaning it should generally be at the beginning or end of a syscall and
// it should only be called once with all translations passed in one call.
#[macro_export]
macro_rules! translate_mut {
    (internal, $invoke_context:expr, &mut [$T:ty], $vm_addr_and_element_count:expr) => {
        touch_slice_mut::<$T>(
            $invoke_context,
            $vm_addr_and_element_count.0,
            $vm_addr_and_element_count.1,
        )?
    };
    (internal, $invoke_context:expr, &mut $T:ty, $vm_addr:expr) => {
        touch_type_mut::<$T>(
            $invoke_context,
            $vm_addr,
        )?
    };
    (internal, $memory_mapping:expr, $abi:expr, &mut [$T:ty], $vm_addr_and_element_count:expr) => {{
        let slice = translate_slice_mut::<$T>(
            $memory_mapping,
            $vm_addr_and_element_count.0,
            $vm_addr_and_element_count.1,
            $abi,
        )?;
        let host_addr = slice.as_ptr().addr();
        (slice, host_addr, std::mem::size_of::<$T>().saturating_mul($vm_addr_and_element_count.1 as usize))
    }};
    (internal, $memory_mapping:expr, $abi:expr, &mut $T:ty, $vm_addr:expr) => {{
        let reference = translate_type_mut::<$T>(
            $memory_mapping,
            $vm_addr,
            $abi,
        )?;
        let host_addr = reference as *const _ as usize;
        (reference, host_addr, std::mem::size_of::<$T>())
    }};
    ($invoke_context:expr, $abi:expr, $(let $binding:ident : (&mut $($T:tt)+) = map($vm_addr:expr $(, $element_count:expr)?) $try:tt;)+) => {
        // This ensures that all the parameters are collected first so that if they depend on previous translations
        $(let $binding = ($vm_addr $(, $element_count)?);)+
        // they are not invalidated by the following translations here:
        $(translate_mut!(internal, $invoke_context, &mut $($T)+, $binding);)+
        let memory_mapping = $invoke_context.memory_contexts.memory_mapping()?;
        $(let $binding = translate_mut!(internal, memory_mapping, $abi, &mut $($T)+, $binding);)+
        let host_ranges = [
            $(($binding.1, $binding.2),)+
        ];
        for (index, range_a) in host_ranges.get(..host_ranges.len().saturating_sub(1)).unwrap().iter().enumerate() {
            for range_b in host_ranges.get(index.saturating_add(1)..).unwrap().iter() {
                if !is_nonoverlapping(range_a.0, range_a.1, range_b.0, range_b.1) {
                    return Err(SyscallError::CopyOverlapping.into());
                }
            }
        }
        $(let $binding = $binding.0;)+
    };
}

/// Abort syscall functions, called when the SBF program calls `abort()`
/// LLVM will insert calls to `abort()` if it detects an untenable situation,
/// `abort()` is not intended to be called explicitly by the program.
/// Causes the SBF program to be halted immediately
pub struct SyscallAbort {}
impl BuiltinFunctionDefinition<InvokeContext<'_, '_>> for SyscallAbort {
    type Error = Error;
    fn rust(
        _: &mut InvokeContext<'_, '_>,
        _: u64,
        _: u64,
        _: u64,
        _: u64,
        _: u64,
    ) -> Result<u64, Self::Error> {
        Err(SyscallError::Abort.into())
    }
}

/// Panic syscall function, called when the SBF program calls 'sol_panic_()`
/// Causes the SBF program to be halted immediately
pub struct SyscallPanic {}
impl BuiltinFunctionDefinition<InvokeContext<'_, '_>> for SyscallPanic {
    type Error = Error;
    fn rust(
        invoke_context: &mut InvokeContext<'_, '_>,
        file: u64,
        len: u64,
        line: u64,
        column: u64,
        _: u64,
    ) -> Result<u64, Error> {
        invoke_context.consume_checked(len)?;

        let abi = invoke_context.abi();
        translate_string_and_do(
            invoke_context.memory_contexts.memory_mapping()?,
            file,
            len,
            abi,
            &mut |string: &str| Err(SyscallError::Panic(string.to_string(), line, column).into()),
        )
    }
}

/// Dynamic memory allocation syscall called when the SBF program calls
/// `sol_alloc_free_()`.  The allocator is expected to allocate/free
/// from/to a given chunk of memory and enforce size restrictions.  The
/// memory chunk is given to the allocator during allocator creation and
/// information about that memory (start address and size) is passed
/// to the VM to use for enforcement.
pub struct SyscallAllocFree {}
impl BuiltinFunctionDefinition<InvokeContext<'_, '_>> for SyscallAllocFree {
    type Error = Error;
    fn rust(
        invoke_context: &mut InvokeContext<'_, '_>,
        size: u64,
        free_addr: u64,
        _: u64,
        _: u64,
        _: u64,
    ) -> Result<u64, Error> {
        if invoke_context
            .get_feature_set()
            .reject_unregistered_static_syscalls
        {
            // SIMD-0706: discourage remaining users of this syscall.
            // Remove this comment when cleaning up the gate.
            let syscall_base_cost = invoke_context.get_execution_cost().syscall_base_cost;
            invoke_context.consume_checked(syscall_base_cost)?;
        }
        let align = invoke_context.abi().alignment();
        let Ok(layout) = Layout::from_size_align(size as usize, align) else {
            return Ok(0);
        };
        let allocator = &mut invoke_context
            .memory_contexts
            .memory_context_mut_abi_v1()?
            .allocator;
        if free_addr == 0 {
            match allocator.alloc(layout) {
                Ok(addr) => Ok(addr),
                Err(_) => Ok(0),
            }
        } else {
            // Unimplemented
            Ok(0)
        }
    }
}

fn translate_and_check_program_address_inputs(
    seeds_addr: u64,
    seeds_len: u64,
    program_id_addr: u64,
    memory_mapping: &mut MemoryMapping,
    abi: ABI,
) -> Result<(Vec<&[u8]>, &Pubkey), Error> {
    let untranslated_seeds =
        translate_slice::<VmSlice<u8>>(memory_mapping, seeds_addr, seeds_len, abi)?;
    if untranslated_seeds.len() > MAX_SEEDS {
        return Err(SyscallError::BadSeeds(PubkeyError::MaxSeedLengthExceeded).into());
    }
    let seeds = untranslated_seeds
        .iter()
        .map(|untranslated_seed| {
            if untranslated_seed.len() > MAX_SEED_LEN as u64 {
                return Err(SyscallError::BadSeeds(PubkeyError::MaxSeedLengthExceeded).into());
            }
            translate_vm_slice(untranslated_seed, memory_mapping, abi)
        })
        .collect::<Result<Vec<_>, Error>>()?;
    let program_id = translate_type::<Pubkey>(memory_mapping, program_id_addr, abi)?;
    Ok((seeds, program_id))
}

/// Create a program address
pub struct SyscallCreateProgramAddress {}
impl BuiltinFunctionDefinition<InvokeContext<'_, '_>> for SyscallCreateProgramAddress {
    type Error = Error;
    fn rust(
        invoke_context: &mut InvokeContext<'_, '_>,
        seeds_addr: u64,
        seeds_len: u64,
        program_id_addr: u64,
        address_addr: u64,
        _: u64,
    ) -> Result<u64, Error> {
        let cost = invoke_context
            .get_execution_cost()
            .create_program_address_units;
        invoke_context.consume_checked(cost)?;

        let abi = invoke_context.abi();
        let memory_mapping = invoke_context.memory_contexts.memory_mapping_mut()?;
        let (seeds, program_id) = translate_and_check_program_address_inputs(
            seeds_addr,
            seeds_len,
            program_id_addr,
            memory_mapping,
            abi,
        )?;

        let Ok(new_address) = Pubkey::create_program_address(&seeds, program_id) else {
            return Ok(1);
        };
        translate_mut!(
            invoke_context,
            abi,
            let address: (&mut [MaybeUninit<u8>]) = map(address_addr, std::mem::size_of::<Pubkey>() as u64)?;
        );
        address.write_copy_of_slice(new_address.as_ref());
        Ok(0)
    }
}

/// Find a program address
pub struct SyscallTryFindProgramAddress {}
impl BuiltinFunctionDefinition<InvokeContext<'_, '_>> for SyscallTryFindProgramAddress {
    type Error = Error;
    fn rust(
        invoke_context: &mut InvokeContext<'_, '_>,
        seeds_addr: u64,
        seeds_len: u64,
        program_id_addr: u64,
        address_addr: u64,
        bump_seed_addr: u64,
    ) -> Result<u64, Error> {
        let cost = invoke_context
            .get_execution_cost()
            .create_program_address_units;
        invoke_context.consume_checked(cost)?;

        let abi = invoke_context.abi();
        let memory_mapping = invoke_context.memory_contexts.memory_mapping_mut()?;
        let (seeds, program_id) = translate_and_check_program_address_inputs(
            seeds_addr,
            seeds_len,
            program_id_addr,
            memory_mapping,
            abi,
        )?;

        let mut bump_seed = [u8::MAX];
        for _ in 0..u8::MAX {
            {
                let mut seeds_with_bump = seeds.to_vec();
                seeds_with_bump.push(&bump_seed);

                if let Ok(new_address) =
                    Pubkey::create_program_address(&seeds_with_bump, program_id)
                {
                    translate_mut!(
                        invoke_context,
                        abi,
                        let bump_seed_ref: (&mut MaybeUninit<u8>) = map(bump_seed_addr)?;
                        let address: (&mut [MaybeUninit<u8>]) = map(address_addr, std::mem::size_of::<Pubkey>() as u64)?;
                    );
                    bump_seed_ref.write(bump_seed[0]);
                    address.write_copy_of_slice(new_address.as_ref());
                    return Ok(0);
                }
            }
            bump_seed[0] = bump_seed[0].saturating_sub(1);
            invoke_context
                .transaction_context
                .compute_meter
                .consume_checked(cost)?;
        }
        Ok(1)
    }
}

fn recover_secp256k1_pubkey(
    hash: &[u8],
    recovery_id_val: u64,
    signature: &[u8],
) -> Result<[u8; 65], Secp256k1RecoverError> {
    if hash.len() != keccak::HASH_BYTES {
        return Err(Secp256k1RecoverError::InvalidHash);
    }
    let adjusted_recovery_id: u8 = recovery_id_val
        .try_into()
        .map_err(|_| Secp256k1RecoverError::InvalidRecoveryId)?;
    let recovery_id = k256::ecdsa::RecoveryId::try_from(adjusted_recovery_id)
        .map_err(|_| Secp256k1RecoverError::InvalidRecoveryId)?;
    let signature = k256::ecdsa::Signature::try_from(signature)
        .map_err(|_| Secp256k1RecoverError::InvalidSignature)?;

    // Recovery only: this neither verifies the signature against the recovered
    // key nor requires a low-S signature, so malleable signatures are accepted
    // just like `libsecp256k1` did.
    let public_key = k256::ecdsa::VerifyingKey::recover_from_prehash(hash, &signature, recovery_id)
        .map_err(|_| Secp256k1RecoverError::InvalidSignature)?;
    let mut serialized = [0u8; 65];
    serialized.copy_from_slice(public_key.to_sec1_point(false).as_bytes());
    Ok(serialized)
}

/// secp256k1_recover
pub struct SyscallSecp256k1Recover {}
impl BuiltinFunctionDefinition<InvokeContext<'_, '_>> for SyscallSecp256k1Recover {
    type Error = Error;
    fn rust(
        invoke_context: &mut InvokeContext<'_, '_>,
        hash_addr: u64,
        recovery_id_val: u64,
        signature_addr: u64,
        result_addr: u64,
        _: u64,
    ) -> Result<u64, Error> {
        let cost = invoke_context.get_execution_cost().secp256k1_recover_cost;
        invoke_context.consume_checked(cost)?;

        let abi = invoke_context.abi();

        {
            // Just a check that this maps correctly for error compatibility with old code.
            translate_mut!(
                invoke_context,
                abi,
                let _result: (&mut [MaybeUninit<u8>]) =
                    map(result_addr, SECP256K1_PUBLIC_KEY_LENGTH as u64)?;
            );
        }
        let memory_mapping = invoke_context.memory_contexts.memory_mapping()?;
        let hash =
            translate_slice::<u8>(memory_mapping, hash_addr, keccak::HASH_BYTES as u64, abi)?;
        let signature = translate_slice::<u8>(
            memory_mapping,
            signature_addr,
            SECP256K1_SIGNATURE_LENGTH as u64,
            abi,
        )?;
        let public_key = match recover_secp256k1_pubkey(hash, recovery_id_val, signature) {
            Ok(public_key) => public_key,
            Err(err) => return Ok(err.into()),
        };

        translate_mut!(
            invoke_context,
            abi,
            let result: (&mut [MaybeUninit<u8>]) =
                map(result_addr, SECP256K1_PUBLIC_KEY_LENGTH as u64)?;
        );
        result.write_copy_of_slice(&public_key[1..65]);
        Ok(SUCCESS)
    }
}

/// Elliptic Curve Point Validation
///
/// Currently, the following curves are supported:
/// - Curve25519 Edwards and Ristretto representations
/// - BLS12-381
/// - secp256r1
pub struct SyscallCurvePointValidation {}
impl BuiltinFunctionDefinition<InvokeContext<'_, '_>> for SyscallCurvePointValidation {
    type Error = Error;
    fn rust(
        invoke_context: &mut InvokeContext<'_, '_>,
        curve_id: u64,
        point_addr: u64,
        _: u64,
        _: u64,
        _: u64,
    ) -> Result<u64, Error> {
        use {
            solana_curve25519::{edwards, ristretto},
            solana_define_syscall::curve_constants::*,
            solana_secp256r1::{Endianness, group::AffinePoint},
        };

        if !invoke_context.get_feature_set().secp256r1_syscall_enabled
            && matches!(curve_id, SECP256R1_LE | SECP256R1_BE)
        {
            return Err(SyscallError::InvalidAttribute.into());
        }

        let abi = invoke_context.abi();
        let memory_mapping = invoke_context.memory_contexts.memory_mapping()?;
        match curve_id {
            CURVE25519_EDWARDS => {
                let cost = invoke_context
                    .get_execution_cost()
                    .curve25519_edwards_validate_point_cost;
                invoke_context.consume_checked(cost)?;

                let point =
                    translate_type::<edwards::PodEdwardsPoint>(memory_mapping, point_addr, abi)?;

                if edwards::validate_edwards(point) {
                    Ok(0)
                } else {
                    Ok(1)
                }
            }
            CURVE25519_RISTRETTO => {
                let cost = invoke_context
                    .get_execution_cost()
                    .curve25519_ristretto_validate_point_cost;
                invoke_context.consume_checked(cost)?;

                let point = translate_type::<ristretto::PodRistrettoPoint>(
                    memory_mapping,
                    point_addr,
                    abi,
                )?;

                if ristretto::validate_ristretto(point) {
                    Ok(0)
                } else {
                    Ok(1)
                }
            }
            BLS12_381_G1_LE | BLS12_381_G1_BE => {
                let cost = invoke_context
                    .get_execution_cost()
                    .bls12_381_g1_validate_cost;
                invoke_context.consume_checked(cost)?;

                let point = translate_type::<solana_bls12_381_syscall::PodG1Point>(
                    memory_mapping,
                    point_addr,
                    abi,
                )?;

                let endianness = if curve_id == BLS12_381_G1_LE {
                    solana_bls12_381_syscall::Endianness::LE
                } else {
                    solana_bls12_381_syscall::Endianness::BE
                };

                if solana_bls12_381_syscall::bls12_381_g1_point_validation(
                    solana_bls12_381_syscall::Version::V0,
                    point,
                    endianness,
                ) {
                    Ok(SUCCESS)
                } else {
                    Ok(1)
                }
            }
            BLS12_381_G2_LE | BLS12_381_G2_BE => {
                let cost = invoke_context
                    .get_execution_cost()
                    .bls12_381_g2_validate_cost;
                invoke_context.consume_checked(cost)?;

                let point = translate_type::<solana_bls12_381_syscall::PodG2Point>(
                    memory_mapping,
                    point_addr,
                    abi,
                )?;

                let endianness = if curve_id == BLS12_381_G2_LE {
                    solana_bls12_381_syscall::Endianness::LE
                } else {
                    solana_bls12_381_syscall::Endianness::BE
                };

                if solana_bls12_381_syscall::bls12_381_g2_point_validation(
                    solana_bls12_381_syscall::Version::V0,
                    point,
                    endianness,
                ) {
                    Ok(SUCCESS)
                } else {
                    Ok(1)
                }
            }
            SECP256R1_LE | SECP256R1_BE => {
                let cost = invoke_context.get_execution_cost().secp256r1_validate_cost;
                invoke_context.consume_checked(cost)?;

                let endianness = if curve_id == SECP256R1_LE {
                    Endianness::Little
                } else {
                    Endianness::Big
                };
                let point_input = translate_type::<[u8; 64]>(memory_mapping, point_addr, abi)?;

                if AffinePoint::from_uncompressed(point_input, endianness).is_some() {
                    Ok(SUCCESS)
                } else {
                    Ok(1)
                }
            }
            _ => Err(SyscallError::InvalidAttribute.into()),
        }
    }
}

/// Elliptic Curve Point Decompression
///
/// Currently, the following curves are supported:
/// - BLS12-381
/// - secp256r1
pub struct SyscallCurveDecompress {}
impl BuiltinFunctionDefinition<InvokeContext<'_, '_>> for SyscallCurveDecompress {
    type Error = Error;
    fn rust(
        invoke_context: &mut InvokeContext<'_, '_>,
        curve_id: u64,
        point_addr: u64,
        result_addr: u64,
        _: u64,
        _: u64,
    ) -> Result<u64, Error> {
        use {
            solana_bls12_381_syscall::{
                PodG1Compressed as PodBLSG1Compressed, PodG1Point as PodBLSG1Point,
                PodG2Compressed as PodBLSG2Compressed, PodG2Point as PodBLSG2Point,
            },
            solana_define_syscall::curve_constants::*,
            solana_secp256r1::{Endianness, group::AffinePoint},
        };

        if !invoke_context.get_feature_set().secp256r1_syscall_enabled
            && matches!(curve_id, SECP256R1_LE | SECP256R1_BE)
        {
            return Err(SyscallError::InvalidAttribute.into());
        }

        let abi = invoke_context.abi();
        match curve_id {
            BLS12_381_G1_LE | BLS12_381_G1_BE => {
                let cost = invoke_context
                    .get_execution_cost()
                    .bls12_381_g1_decompress_cost;
                invoke_context.consume_checked(cost)?;

                let memory_mapping = invoke_context.memory_contexts.memory_mapping_mut()?;
                let compressed_point =
                    translate_type::<PodBLSG1Compressed>(memory_mapping, point_addr, abi)?;

                let endianness = if curve_id == BLS12_381_G1_LE {
                    solana_bls12_381_syscall::Endianness::LE
                } else {
                    solana_bls12_381_syscall::Endianness::BE
                };

                if let Some(affine_point) = solana_bls12_381_syscall::bls12_381_g1_decompress(
                    solana_bls12_381_syscall::Version::V0,
                    compressed_point,
                    endianness,
                ) {
                    translate_mut!(
                        invoke_context,
                        abi,
                        let result_ref_mut: (&mut MaybeUninit<PodBLSG1Point>) = map(result_addr)?;
                    );
                    result_ref_mut.write(affine_point);
                    Ok(SUCCESS)
                } else {
                    Ok(1)
                }
            }
            BLS12_381_G2_LE | BLS12_381_G2_BE => {
                let cost = invoke_context
                    .get_execution_cost()
                    .bls12_381_g2_decompress_cost;
                invoke_context.consume_checked(cost)?;

                let memory_mapping = invoke_context.memory_contexts.memory_mapping_mut()?;
                let compressed_point =
                    translate_type::<PodBLSG2Compressed>(memory_mapping, point_addr, abi)?;

                let endianness = if curve_id == BLS12_381_G2_LE {
                    solana_bls12_381_syscall::Endianness::LE
                } else {
                    solana_bls12_381_syscall::Endianness::BE
                };

                if let Some(affine_point) = solana_bls12_381_syscall::bls12_381_g2_decompress(
                    solana_bls12_381_syscall::Version::V0,
                    compressed_point,
                    endianness,
                ) {
                    translate_mut!(
                        invoke_context,
                        abi,
                        let result_ref_mut: (&mut MaybeUninit<PodBLSG2Point>) = map(result_addr)?;
                    );
                    result_ref_mut.write(affine_point);
                    Ok(SUCCESS)
                } else {
                    Ok(1)
                }
            }
            SECP256R1_LE | SECP256R1_BE => {
                let cost = invoke_context
                    .get_execution_cost()
                    .secp256r1_decompress_cost;
                invoke_context.consume_checked(cost)?;

                let endianness = if curve_id == SECP256R1_LE {
                    Endianness::Little
                } else {
                    Endianness::Big
                };
                let memory_mapping = invoke_context.memory_contexts.memory_mapping_mut()?;

                let compressed_input = translate_type::<[u8; 33]>(memory_mapping, point_addr, abi)?;

                if let Some(affine_point) =
                    AffinePoint::from_compressed(compressed_input, endianness)
                {
                    translate_mut!(
                        invoke_context,
                        abi,
                        let result_ref_mut: (&mut MaybeUninit<[u8; 64]>) = map(result_addr)?;
                    );
                    result_ref_mut.write(affine_point.to_uncompressed(endianness));
                    Ok(SUCCESS)
                } else {
                    Ok(1)
                }
            }
            _ => Err(SyscallError::InvalidAttribute.into()),
        }
    }
}

/// Elliptic Curve Group Operations
///
/// Currently, the following curves are supported:
/// - Curve25519 Edwards and Ristretto representations
/// - BLS12-381
/// - secp256r1
pub struct SyscallCurveGroupOps {}
impl BuiltinFunctionDefinition<InvokeContext<'_, '_>> for SyscallCurveGroupOps {
    type Error = Error;
    fn rust(
        invoke_context: &mut InvokeContext<'_, '_>,
        curve_id: u64,
        group_op: u64,
        left_input_addr: u64,
        right_input_addr: u64,
        result_point_addr: u64,
    ) -> Result<u64, Error> {
        use {
            solana_bls12_381_syscall::{
                PodG1Point as PodBLSG1Point, PodG2Point as PodBLSG2Point, PodScalar as PodBLSScalar,
            },
            solana_curve25519::{
                edwards::{self, PodEdwardsPoint},
                ristretto::{self, PodRistrettoPoint},
                scalar,
            },
            solana_define_syscall::curve_constants::*,
            solana_secp256r1::{Endianness, group::AffinePoint},
            std::ops::Neg,
        };

        if !invoke_context.get_feature_set().secp256r1_syscall_enabled
            && matches!(curve_id, SECP256R1_LE | SECP256R1_BE)
        {
            return Err(SyscallError::InvalidAttribute.into());
        }

        let abi = invoke_context.abi();
        match curve_id {
            CURVE25519_EDWARDS => match group_op {
                GROUP_OP_ADD => {
                    let cost = invoke_context
                        .get_execution_cost()
                        .curve25519_edwards_add_cost;
                    invoke_context.consume_checked(cost)?;

                    let memory_mapping = invoke_context.memory_contexts.memory_mapping_mut()?;
                    let left_point =
                        translate_type::<PodEdwardsPoint>(memory_mapping, left_input_addr, abi)?;
                    let right_point =
                        translate_type::<PodEdwardsPoint>(memory_mapping, right_input_addr, abi)?;

                    if let Some(result_point) = edwards::add_edwards(left_point, right_point) {
                        translate_mut!(
                            invoke_context,
                            abi,
                            let result_point_ref_mut: (&mut MaybeUninit<PodEdwardsPoint>) = map(result_point_addr)?;
                        );
                        result_point_ref_mut.write(result_point);
                        Ok(0)
                    } else {
                        Ok(1)
                    }
                }
                GROUP_OP_SUB => {
                    let cost = invoke_context
                        .get_execution_cost()
                        .curve25519_edwards_subtract_cost;
                    invoke_context.consume_checked(cost)?;

                    let memory_mapping = invoke_context.memory_contexts.memory_mapping_mut()?;
                    let left_point =
                        translate_type::<PodEdwardsPoint>(memory_mapping, left_input_addr, abi)?;
                    let right_point =
                        translate_type::<PodEdwardsPoint>(memory_mapping, right_input_addr, abi)?;

                    if let Some(result_point) = edwards::subtract_edwards(left_point, right_point) {
                        translate_mut!(
                            invoke_context,
                            abi,
                            let result_point_ref_mut: (&mut MaybeUninit<PodEdwardsPoint>) = map(result_point_addr)?;
                        );
                        result_point_ref_mut.write(result_point);
                        Ok(0)
                    } else {
                        Ok(1)
                    }
                }
                GROUP_OP_MUL => {
                    let cost = invoke_context
                        .get_execution_cost()
                        .curve25519_edwards_multiply_cost;
                    invoke_context.consume_checked(cost)?;

                    let memory_mapping = invoke_context.memory_contexts.memory_mapping_mut()?;
                    let scalar =
                        translate_type::<scalar::PodScalar>(memory_mapping, left_input_addr, abi)?;
                    let input_point =
                        translate_type::<PodEdwardsPoint>(memory_mapping, right_input_addr, abi)?;

                    if let Some(result_point) = edwards::multiply_edwards(scalar, input_point) {
                        translate_mut!(
                            invoke_context,
                            abi,
                            let result_point_ref_mut: (&mut MaybeUninit<PodEdwardsPoint>) = map(result_point_addr)?;
                        );
                        result_point_ref_mut.write(result_point);
                        Ok(0)
                    } else {
                        Ok(1)
                    }
                }
                _ => Err(SyscallError::InvalidAttribute.into()),
            },

            CURVE25519_RISTRETTO => match group_op {
                GROUP_OP_ADD => {
                    let cost = invoke_context
                        .get_execution_cost()
                        .curve25519_ristretto_add_cost;
                    invoke_context.consume_checked(cost)?;

                    let memory_mapping = invoke_context.memory_contexts.memory_mapping_mut()?;
                    let left_point =
                        translate_type::<PodRistrettoPoint>(memory_mapping, left_input_addr, abi)?;
                    let right_point =
                        translate_type::<PodRistrettoPoint>(memory_mapping, right_input_addr, abi)?;

                    if let Some(result_point) = ristretto::add_ristretto(left_point, right_point) {
                        translate_mut!(
                            invoke_context,
                            abi,
                            let result_point_ref_mut: (&mut MaybeUninit<PodRistrettoPoint>) = map(result_point_addr)?;
                        );
                        result_point_ref_mut.write(result_point);
                        Ok(0)
                    } else {
                        Ok(1)
                    }
                }
                GROUP_OP_SUB => {
                    let cost = invoke_context
                        .get_execution_cost()
                        .curve25519_ristretto_subtract_cost;
                    invoke_context.consume_checked(cost)?;

                    let memory_mapping = invoke_context.memory_contexts.memory_mapping_mut()?;
                    let left_point =
                        translate_type::<PodRistrettoPoint>(memory_mapping, left_input_addr, abi)?;
                    let right_point =
                        translate_type::<PodRistrettoPoint>(memory_mapping, right_input_addr, abi)?;

                    if let Some(result_point) =
                        ristretto::subtract_ristretto(left_point, right_point)
                    {
                        translate_mut!(
                            invoke_context,
                            abi,
                            let result_point_ref_mut: (&mut MaybeUninit<PodRistrettoPoint>) = map(result_point_addr)?;
                        );
                        result_point_ref_mut.write(result_point);
                        Ok(0)
                    } else {
                        Ok(1)
                    }
                }
                GROUP_OP_MUL => {
                    let cost = invoke_context
                        .get_execution_cost()
                        .curve25519_ristretto_multiply_cost;
                    invoke_context.consume_checked(cost)?;

                    let memory_mapping = invoke_context.memory_contexts.memory_mapping_mut()?;
                    let scalar =
                        translate_type::<scalar::PodScalar>(memory_mapping, left_input_addr, abi)?;
                    let input_point =
                        translate_type::<PodRistrettoPoint>(memory_mapping, right_input_addr, abi)?;

                    if let Some(result_point) = ristretto::multiply_ristretto(scalar, input_point) {
                        translate_mut!(
                            invoke_context,
                            abi,
                            let result_point_ref_mut: (&mut MaybeUninit<PodRistrettoPoint>) = map(result_point_addr)?;
                        );
                        result_point_ref_mut.write(result_point);
                        Ok(0)
                    } else {
                        Ok(1)
                    }
                }
                _ => Err(SyscallError::InvalidAttribute.into()),
            },

            BLS12_381_G1_LE | BLS12_381_G1_BE => {
                let endianness = if curve_id == BLS12_381_G1_LE {
                    solana_bls12_381_syscall::Endianness::LE
                } else {
                    solana_bls12_381_syscall::Endianness::BE
                };

                match group_op {
                    GROUP_OP_ADD => {
                        let cost = invoke_context.get_execution_cost().bls12_381_g1_add_cost;
                        invoke_context.consume_checked(cost)?;

                        let memory_mapping = invoke_context.memory_contexts.memory_mapping_mut()?;
                        let left_point =
                            translate_type::<PodBLSG1Point>(memory_mapping, left_input_addr, abi)?;
                        let right_point =
                            translate_type::<PodBLSG1Point>(memory_mapping, right_input_addr, abi)?;

                        if let Some(result_point) =
                            solana_bls12_381_syscall::bls12_381_g1_addition_unchecked(
                                solana_bls12_381_syscall::Version::V0,
                                left_point,
                                right_point,
                                endianness,
                            )
                        {
                            translate_mut!(
                                invoke_context,
                                abi,
                                let result_point_ref_mut: (&mut MaybeUninit<PodBLSG1Point>) = map(result_point_addr)?;
                            );
                            result_point_ref_mut.write(result_point);
                            Ok(SUCCESS)
                        } else {
                            Ok(1)
                        }
                    }
                    GROUP_OP_SUB => {
                        let cost = invoke_context
                            .get_execution_cost()
                            .bls12_381_g1_subtract_cost;
                        invoke_context.consume_checked(cost)?;

                        let memory_mapping = invoke_context.memory_contexts.memory_mapping_mut()?;
                        let left_point =
                            translate_type::<PodBLSG1Point>(memory_mapping, left_input_addr, abi)?;
                        let right_point =
                            translate_type::<PodBLSG1Point>(memory_mapping, right_input_addr, abi)?;

                        if let Some(result_point) =
                            solana_bls12_381_syscall::bls12_381_g1_subtraction_unchecked(
                                solana_bls12_381_syscall::Version::V0,
                                left_point,
                                right_point,
                                endianness,
                            )
                        {
                            translate_mut!(
                                invoke_context,
                                abi,
                                let result_point_ref_mut: (&mut MaybeUninit<PodBLSG1Point>) = map(result_point_addr)?;
                            );
                            result_point_ref_mut.write(result_point);
                            Ok(SUCCESS)
                        } else {
                            Ok(1)
                        }
                    }
                    GROUP_OP_MUL => {
                        let cost = invoke_context
                            .get_execution_cost()
                            .bls12_381_g1_multiply_cost;
                        invoke_context.consume_checked(cost)?;

                        let memory_mapping = invoke_context.memory_contexts.memory_mapping_mut()?;
                        let scalar =
                            translate_type::<PodBLSScalar>(memory_mapping, left_input_addr, abi)?;
                        let point =
                            translate_type::<PodBLSG1Point>(memory_mapping, right_input_addr, abi)?;

                        if let Some(result_point) =
                            solana_bls12_381_syscall::bls12_381_g1_multiplication(
                                solana_bls12_381_syscall::Version::V0,
                                point,
                                scalar,
                                endianness,
                            )
                        {
                            translate_mut!(
                                invoke_context,
                                abi,
                                let result_point_ref_mut: (&mut MaybeUninit<PodBLSG1Point>) = map(result_point_addr)?;
                            );
                            result_point_ref_mut.write(result_point);
                            Ok(SUCCESS)
                        } else {
                            Ok(1)
                        }
                    }
                    _ => Err(SyscallError::InvalidAttribute.into()),
                }
            }

            // New BLS12-381 G2 Implementation
            BLS12_381_G2_LE | BLS12_381_G2_BE => {
                let endianness = if curve_id == BLS12_381_G2_LE {
                    solana_bls12_381_syscall::Endianness::LE
                } else {
                    solana_bls12_381_syscall::Endianness::BE
                };

                match group_op {
                    GROUP_OP_ADD => {
                        let cost = invoke_context.get_execution_cost().bls12_381_g2_add_cost;
                        invoke_context.consume_checked(cost)?;

                        let memory_mapping = invoke_context.memory_contexts.memory_mapping_mut()?;
                        let left_point =
                            translate_type::<PodBLSG2Point>(memory_mapping, left_input_addr, abi)?;
                        let right_point =
                            translate_type::<PodBLSG2Point>(memory_mapping, right_input_addr, abi)?;

                        if let Some(result_point) =
                            solana_bls12_381_syscall::bls12_381_g2_addition_unchecked(
                                solana_bls12_381_syscall::Version::V0,
                                left_point,
                                right_point,
                                endianness,
                            )
                        {
                            translate_mut!(
                                invoke_context,
                                abi,
                                let result_point_ref_mut: (&mut MaybeUninit<PodBLSG2Point>) = map(result_point_addr)?;
                            );
                            result_point_ref_mut.write(result_point);
                            Ok(SUCCESS)
                        } else {
                            Ok(1)
                        }
                    }
                    GROUP_OP_SUB => {
                        let cost = invoke_context
                            .get_execution_cost()
                            .bls12_381_g2_subtract_cost;
                        invoke_context.consume_checked(cost)?;

                        let memory_mapping = invoke_context.memory_contexts.memory_mapping_mut()?;
                        let left_point =
                            translate_type::<PodBLSG2Point>(memory_mapping, left_input_addr, abi)?;
                        let right_point =
                            translate_type::<PodBLSG2Point>(memory_mapping, right_input_addr, abi)?;

                        if let Some(result_point) =
                            solana_bls12_381_syscall::bls12_381_g2_subtraction_unchecked(
                                solana_bls12_381_syscall::Version::V0,
                                left_point,
                                right_point,
                                endianness,
                            )
                        {
                            translate_mut!(
                                invoke_context,
                                abi,
                                let result_point_ref_mut: (&mut MaybeUninit<PodBLSG2Point>) = map(result_point_addr)?;
                            );
                            result_point_ref_mut.write(result_point);
                            Ok(SUCCESS)
                        } else {
                            Ok(1)
                        }
                    }
                    GROUP_OP_MUL => {
                        let cost = invoke_context
                            .get_execution_cost()
                            .bls12_381_g2_multiply_cost;
                        invoke_context.consume_checked(cost)?;

                        let memory_mapping = invoke_context.memory_contexts.memory_mapping_mut()?;
                        let scalar =
                            translate_type::<PodBLSScalar>(memory_mapping, left_input_addr, abi)?;
                        let point =
                            translate_type::<PodBLSG2Point>(memory_mapping, right_input_addr, abi)?;

                        if let Some(result_point) =
                            solana_bls12_381_syscall::bls12_381_g2_multiplication(
                                solana_bls12_381_syscall::Version::V0,
                                point,
                                scalar,
                                endianness,
                            )
                        {
                            translate_mut!(
                                invoke_context,
                                abi,
                                let result_point_ref_mut: (&mut MaybeUninit<PodBLSG2Point>) = map(result_point_addr)?;
                            );
                            result_point_ref_mut.write(result_point);
                            Ok(SUCCESS)
                        } else {
                            Ok(1)
                        }
                    }
                    _ => Err(SyscallError::InvalidAttribute.into()),
                }
            }

            SECP256R1_LE | SECP256R1_BE => {
                let endianness = if curve_id == SECP256R1_LE {
                    Endianness::Little
                } else {
                    Endianness::Big
                };
                match group_op {
                    GROUP_OP_ADD | GROUP_OP_SUB => {
                        let cost = if group_op == GROUP_OP_ADD {
                            invoke_context.get_execution_cost().secp256r1_add_cost
                        } else {
                            invoke_context.get_execution_cost().secp256r1_subtract_cost
                        };
                        invoke_context.consume_checked(cost)?;

                        let memory_mapping = invoke_context.memory_contexts.memory_mapping_mut()?;
                        let left_input =
                            translate_type::<[u8; 64]>(memory_mapping, left_input_addr, abi)?;
                        let right_input =
                            translate_type::<[u8; 64]>(memory_mapping, right_input_addr, abi)?;

                        let left_point = AffinePoint::from_uncompressed(left_input, endianness);
                        let right_point = AffinePoint::from_uncompressed(right_input, endianness);

                        if let (Some(left), Some(right)) = (left_point, right_point) {
                            let right = if group_op == GROUP_OP_SUB {
                                right.neg()
                            } else {
                                right
                            };
                            let result_point = left.to_projective().add_mixed(right);

                            translate_mut!(
                                invoke_context,
                                abi,
                                let result_point_ref_mut:
                                    (&mut MaybeUninit<[u8; 64]>) = map(result_point_addr)?;
                            );
                            result_point_ref_mut.write(result_point.to_uncompressed(endianness));
                            Ok(SUCCESS)
                        } else {
                            Ok(1)
                        }
                    }
                    GROUP_OP_MUL => {
                        let cost = invoke_context.get_execution_cost().secp256r1_multiply_cost;
                        invoke_context.consume_checked(cost)?;

                        let memory_mapping = invoke_context.memory_contexts.memory_mapping_mut()?;
                        let scalar_input =
                            translate_type::<[u8; 32]>(memory_mapping, left_input_addr, abi)?;
                        let point_input =
                            translate_type::<[u8; 64]>(memory_mapping, right_input_addr, abi)?;

                        let mut scalar = *scalar_input;
                        if endianness == Endianness::Little {
                            scalar.reverse();
                        }

                        // `mul_scalar_vartime` returns `None` for scalars >= n, which
                        // SIMD-0565 requires rejecting.
                        let result_point = AffinePoint::from_uncompressed(point_input, endianness)
                            .and_then(|point| point.to_projective().mul_scalar_vartime(scalar));

                        if let Some(result_point) = result_point {
                            translate_mut!(
                                invoke_context,
                                abi,
                                let result_point_ref_mut:
                                    (&mut MaybeUninit<[u8; 64]>) = map(result_point_addr)?;
                            );
                            result_point_ref_mut.write(result_point.to_uncompressed(endianness));
                            Ok(SUCCESS)
                        } else {
                            Ok(1)
                        }
                    }
                    _ => Err(SyscallError::InvalidAttribute.into()),
                }
            }

            _ => Err(SyscallError::InvalidAttribute.into()),
        }
    }
}

/// Elliptic Curve Multiscalar Multiplication
///
/// Currently, the following curves are supported:
/// - Curve25519 Edwards and Ristretto representations
/// - secp256r1
pub struct SyscallCurveMultiscalarMultiplication {}
impl BuiltinFunctionDefinition<InvokeContext<'_, '_>> for SyscallCurveMultiscalarMultiplication {
    type Error = Error;
    fn rust(
        invoke_context: &mut InvokeContext<'_, '_>,
        curve_id: u64,
        scalars_addr: u64,
        points_addr: u64,
        points_len: u64,
        result_point_addr: u64,
    ) -> Result<u64, Error> {
        use {
            solana_curve25519::{
                edwards::{self, PodEdwardsPoint},
                ristretto::{self, PodRistrettoPoint},
                scalar,
            },
            solana_define_syscall::curve_constants::*,
            solana_secp256r1::{
                Endianness,
                group::{AffinePoint, ProjectivePoint},
            },
        };

        if points_len > 512 {
            return Err(Box::new(SyscallError::InvalidLength));
        }

        if !invoke_context.get_feature_set().secp256r1_syscall_enabled
            && matches!(curve_id, SECP256R1_LE | SECP256R1_BE)
        {
            return Err(SyscallError::InvalidAttribute.into());
        }

        let abi = invoke_context.abi();
        match curve_id {
            CURVE25519_EDWARDS => {
                let cost = invoke_context
                    .get_execution_cost()
                    .curve25519_edwards_msm_base_cost
                    .saturating_add(
                        invoke_context
                            .get_execution_cost()
                            .curve25519_edwards_msm_incremental_cost
                            .saturating_mul(points_len.saturating_sub(1)),
                    );
                invoke_context.consume_checked(cost)?;

                let memory_mapping = invoke_context.memory_contexts.memory_mapping_mut()?;
                let scalars = translate_slice::<scalar::PodScalar>(
                    memory_mapping,
                    scalars_addr,
                    points_len,
                    abi,
                )?;

                let points = translate_slice::<PodEdwardsPoint>(
                    memory_mapping,
                    points_addr,
                    points_len,
                    abi,
                )?;

                if let Some(result_point) = edwards::multiscalar_multiply_edwards(scalars, points) {
                    translate_mut!(
                        invoke_context,
                        abi,
                        let result_point_ref_mut: (&mut MaybeUninit<PodEdwardsPoint>) = map(result_point_addr)?;
                    );
                    result_point_ref_mut.write(result_point);
                    Ok(0)
                } else {
                    Ok(1)
                }
            }

            CURVE25519_RISTRETTO => {
                let cost = invoke_context
                    .get_execution_cost()
                    .curve25519_ristretto_msm_base_cost
                    .saturating_add(
                        invoke_context
                            .get_execution_cost()
                            .curve25519_ristretto_msm_incremental_cost
                            .saturating_mul(points_len.saturating_sub(1)),
                    );
                invoke_context.consume_checked(cost)?;

                let memory_mapping = invoke_context.memory_contexts.memory_mapping_mut()?;
                let scalars = translate_slice::<scalar::PodScalar>(
                    memory_mapping,
                    scalars_addr,
                    points_len,
                    abi,
                )?;

                let points = translate_slice::<PodRistrettoPoint>(
                    memory_mapping,
                    points_addr,
                    points_len,
                    abi,
                )?;

                if let Some(result_point) =
                    ristretto::multiscalar_multiply_ristretto(scalars, points)
                {
                    translate_mut!(
                        invoke_context,
                        abi,
                        let result_point_ref_mut: (&mut MaybeUninit<PodRistrettoPoint>) = map(result_point_addr)?;
                    );
                    result_point_ref_mut.write(result_point);
                    Ok(0)
                } else {
                    Ok(1)
                }
            }

            SECP256R1_LE | SECP256R1_BE => {
                let cost = invoke_context
                    .get_execution_cost()
                    .secp256r1_msm_base_cost
                    .saturating_add(
                        invoke_context
                            .get_execution_cost()
                            .secp256r1_msm_incremental_cost
                            .saturating_mul(points_len.saturating_sub(1)),
                    );
                invoke_context.consume_checked(cost)?;

                let memory_mapping = invoke_context.memory_contexts.memory_mapping_mut()?;
                let endianness = if curve_id == SECP256R1_LE {
                    Endianness::Little
                } else {
                    Endianness::Big
                };

                let scalars_input =
                    translate_slice::<[u8; 32]>(memory_mapping, scalars_addr, points_len, abi)?;

                let points_input =
                    translate_slice::<[u8; 64]>(memory_mapping, points_addr, points_len, abi)?;

                let mut scalars = Vec::with_capacity(points_len as usize);
                let mut points = Vec::with_capacity(points_len as usize);

                for (scalar_input, point_input) in scalars_input.iter().zip(points_input) {
                    let Some(point) = AffinePoint::from_uncompressed(point_input, endianness)
                    else {
                        return Ok(1);
                    };

                    let mut scalar = *scalar_input;
                    if endianness == Endianness::Little {
                        scalar.reverse();
                    }

                    scalars.push(scalar);
                    points.push(point);
                }

                // `multi_scalar_mul_vartime` returns `None` if any scalar is >= n, which
                // SIMD-0565 requires rejecting.
                if let Some(result_point) =
                    ProjectivePoint::multi_scalar_mul_vartime(&points, &scalars)
                {
                    translate_mut!(
                        invoke_context,
                        abi,
                        let result_point_ref_mut: (&mut MaybeUninit<[u8; 64]>) = map(result_point_addr)?;
                    );
                    result_point_ref_mut.write(result_point.to_uncompressed(endianness));
                    Ok(SUCCESS)
                } else {
                    Ok(1)
                }
            }

            _ => Err(SyscallError::InvalidAttribute.into()),
        }
    }
}

/// Elliptic Curve Pairing Map
///
/// Currently, the following curves are supported:
/// - BLS12-381
pub struct SyscallCurvePairingMap {}
impl BuiltinFunctionDefinition<InvokeContext<'_, '_>> for SyscallCurvePairingMap {
    type Error = Error;
    fn rust(
        invoke_context: &mut InvokeContext<'_, '_>,
        curve_id: u64,
        num_pairs: u64,
        g1_points_addr: u64,
        g2_points_addr: u64,
        result_addr: u64,
    ) -> Result<u64, Error> {
        use {
            solana_bls12_381_syscall::{
                PodG1Point as PodBLSG1Point, PodG2Point as PodBLSG2Point,
                PodGtElement as PodBLSGtElement,
            },
            solana_define_syscall::curve_constants::*,
        };

        let abi = invoke_context.abi();
        match curve_id {
            BLS12_381_LE | BLS12_381_BE => {
                let execution_cost = invoke_context.get_execution_cost();
                let cost = execution_cost.bls12_381_one_pair_cost.saturating_add(
                    execution_cost
                        .bls12_381_additional_pair_cost
                        .saturating_mul(num_pairs.saturating_sub(1)),
                );
                invoke_context.consume_checked(cost)?;

                let memory_mapping = invoke_context.memory_contexts.memory_mapping_mut()?;
                let g1_points = translate_slice::<PodBLSG1Point>(
                    memory_mapping,
                    g1_points_addr,
                    num_pairs,
                    abi,
                )?;

                let g2_points = translate_slice::<PodBLSG2Point>(
                    memory_mapping,
                    g2_points_addr,
                    num_pairs,
                    abi,
                )?;

                let endianness = if curve_id == BLS12_381_LE {
                    solana_bls12_381_syscall::Endianness::LE
                } else {
                    solana_bls12_381_syscall::Endianness::BE
                };

                if let Some(gt_element) = solana_bls12_381_syscall::bls12_381_pairing_map(
                    solana_bls12_381_syscall::Version::V0,
                    g1_points,
                    g2_points,
                    endianness,
                ) {
                    translate_mut!(
                        invoke_context,
                        abi,
                        let result_ref_mut: (&mut MaybeUninit<PodBLSGtElement>) = map(result_addr)?;
                    );
                    result_ref_mut.write(gt_element);
                    Ok(SUCCESS)
                } else {
                    Ok(1)
                }
            }
            _ => Err(SyscallError::InvalidAttribute.into()),
        }
    }
}

/// Set return data
pub struct SyscallSetReturnData {}
impl BuiltinFunctionDefinition<InvokeContext<'_, '_>> for SyscallSetReturnData {
    type Error = Error;
    fn rust(
        invoke_context: &mut InvokeContext<'_, '_>,
        addr: u64,
        len: u64,
        _arg3: u64,
        _arg4: u64,
        _arg5: u64,
    ) -> Result<u64, Error> {
        let execution_cost = invoke_context.get_execution_cost();

        let cost = len
            .checked_div(execution_cost.cpi_bytes_per_unit)
            .unwrap_or(u64::MAX)
            .saturating_add(execution_cost.syscall_base_cost);
        invoke_context.consume_checked(cost)?;

        if len > MAX_RETURN_DATA as u64 {
            return Err(SyscallError::ReturnDataTooLarge(len, MAX_RETURN_DATA as u64).into());
        }

        let return_data = if len == 0 {
            Vec::new()
        } else {
            let abi = invoke_context.abi();
            let memory_mapping = invoke_context.memory_contexts.memory_mapping()?;
            translate_slice::<u8>(memory_mapping, addr, len, abi)?.to_vec()
        };
        let transaction_context = &mut invoke_context.transaction_context;
        let program_id = *transaction_context
            .get_current_instruction_context()
            .and_then(|instruction_context| instruction_context.get_program_key())?;

        transaction_context.set_return_data(program_id, return_data)?;

        Ok(0)
    }
}

/// Get return data
pub struct SyscallGetReturnData {}
impl BuiltinFunctionDefinition<InvokeContext<'_, '_>> for SyscallGetReturnData {
    type Error = Error;
    fn rust(
        invoke_context: &mut InvokeContext<'_, '_>,
        return_data_addr: u64,
        length: u64,
        program_id_addr: u64,
        _arg4: u64,
        _arg5: u64,
    ) -> Result<u64, Error> {
        let execution_cost = invoke_context.get_execution_cost();

        invoke_context.consume_checked(execution_cost.syscall_base_cost)?;

        let return_data_len = invoke_context.transaction_context.get_return_data().1.len() as u64;
        let length = length.min(return_data_len);
        if length != 0 {
            let cost = length
                .saturating_add(size_of::<Pubkey>() as u64)
                .checked_div(execution_cost.cpi_bytes_per_unit)
                .unwrap_or(u64::MAX);
            invoke_context.consume_checked(cost)?;
            let abi = invoke_context.abi();
            translate_mut!(
                invoke_context,
                abi,
                let to_slice: (&mut [MaybeUninit<u8>]) = map(return_data_addr, length)?;
                let program_id_result: (&mut MaybeUninit<Pubkey>) = map(program_id_addr)?;
            );

            let (program_id, return_data) = invoke_context.transaction_context.get_return_data();
            let from_slice = return_data
                .get(..length as usize)
                .ok_or(SyscallError::InvokeContextBorrowFailed)?;
            if to_slice.len() != from_slice.len() {
                return Err(SyscallError::InvalidLength.into());
            }
            to_slice.write_copy_of_slice(from_slice);
            program_id_result.write(*program_id);
        }

        // Return the actual length, rather the length returned
        Ok(return_data_len)
    }
}

/// Get a processed sigling instruction
pub struct SyscallGetProcessedSiblingInstruction {}
impl BuiltinFunctionDefinition<InvokeContext<'_, '_>> for SyscallGetProcessedSiblingInstruction {
    type Error = Error;
    fn rust(
        invoke_context: &mut InvokeContext<'_, '_>,
        index: u64,
        meta_addr: u64,
        program_id_addr: u64,
        data_addr: u64,
        accounts_addr: u64,
    ) -> Result<u64, Error> {
        let execution_cost = invoke_context.get_execution_cost();

        invoke_context.consume_checked(execution_cost.syscall_base_cost)?;

        let stack_height = invoke_context.get_stack_height();
        let mut reverse_index_at_stack_height = 0;
        let mut found_index_in_trace = None;
        let current_ix_caller = invoke_context
            .transaction_context
            .get_current_instruction_context()?
            .get_index_of_caller();

        // Either we only search for top level instructions or CPIs, depending on the stack height.
        let range = if stack_height == 1 {
            0..invoke_context
                .transaction_context
                .next_top_level_instruction_index()
        } else {
            let end = invoke_context
                .transaction_context
                .get_instruction_trace_length();
            let start =
                end.saturating_sub(invoke_context.transaction_context.number_of_cpis_in_trace());
            start..end
        };

        for index_in_trace in range.rev() {
            let instruction_context = invoke_context
                .transaction_context
                .get_instruction_context_at_index_in_trace(index_in_trace)?;
            // If we are searching through CPIs, sibling instructions must have the same caller
            // but instructions from different callers are interspaced in the frame.
            if instruction_context.get_index_of_caller() != current_ix_caller {
                continue;
            }

            if instruction_context.get_stack_height() < stack_height {
                break;
            }
            if instruction_context.get_stack_height() == stack_height {
                if index.saturating_add(1) == reverse_index_at_stack_height {
                    found_index_in_trace = Some(index_in_trace);
                    break;
                }
                reverse_index_at_stack_height = reverse_index_at_stack_height.saturating_add(1);
            }
        }

        let abi = invoke_context.abi();
        if let Some(index_in_trace) = found_index_in_trace {
            translate_mut!(
                invoke_context,
                abi,
                let result_header: (&mut ProcessedSiblingInstruction) = map(meta_addr)?;
            );

            let instruction_context = invoke_context
                .transaction_context
                .get_instruction_context_at_index_in_trace(index_in_trace)?;
            let data_len = instruction_context.get_instruction_data().len() as u64;
            let accounts_len = instruction_context.get_number_of_instruction_accounts() as u64;

            if result_header.data_len == data_len && result_header.accounts_len == accounts_len {
                translate_mut!(
                    invoke_context,
                    abi,
                    let program_id: (&mut MaybeUninit<Pubkey>) = map(program_id_addr)?;
                    let data: (&mut [MaybeUninit<u8>]) = map(data_addr, result_header.data_len)?;
                    let accounts: (&mut [MaybeUninit<AccountMeta>]) = map(accounts_addr, result_header.accounts_len)?;
                    let result_header: (&mut ProcessedSiblingInstruction) = map(meta_addr)?;
                );
                // Marks result_header used. It had to be in translate_mut!() for the overlap checks.
                let _ = result_header;

                let instruction_context = invoke_context
                    .transaction_context
                    .get_instruction_context_at_index_in_trace(index_in_trace)?;
                program_id.write(*instruction_context.get_program_key()?);
                data.write_copy_of_slice(instruction_context.get_instruction_data());
                let account_metas = (0..instruction_context.get_number_of_instruction_accounts())
                    .map(|instruction_account_index| {
                        Ok(AccountMeta {
                            pubkey: *instruction_context
                                .get_key_of_instruction_account(instruction_account_index)?,
                            is_signer: instruction_context
                                .is_instruction_account_signer(instruction_account_index)?,
                            is_writable: instruction_context
                                .is_instruction_account_writable(instruction_account_index)?,
                        })
                    })
                    .collect::<Result<Vec<_>, InstructionError>>()?;
                accounts.write_clone_of_slice(account_metas.as_slice());
            } else {
                result_header.data_len = data_len;
                result_header.accounts_len = accounts_len;
            }
            return Ok(true as u64);
        }
        Ok(false as u64)
    }
}

/// Get current call stack height
pub struct SyscallGetStackHeight {}
impl BuiltinFunctionDefinition<InvokeContext<'_, '_>> for SyscallGetStackHeight {
    type Error = Error;
    fn rust(
        invoke_context: &mut InvokeContext<'_, '_>,
        _arg1: u64,
        _arg2: u64,
        _arg3: u64,
        _arg4: u64,
        _arg5: u64,
    ) -> Result<u64, Error> {
        let execution_cost = invoke_context.get_execution_cost();

        invoke_context.consume_checked(execution_cost.syscall_base_cost)?;

        Ok(invoke_context.get_stack_height() as u64)
    }
}

/// alt_bn128 group operations
pub struct SyscallAltBn128 {}
impl BuiltinFunctionDefinition<InvokeContext<'_, '_>> for SyscallAltBn128 {
    type Error = Error;
    fn rust(
        invoke_context: &mut InvokeContext<'_, '_>,
        group_op: u64,
        input_addr: u64,
        input_size: u64,
        result_addr: u64,
        _arg5: u64,
    ) -> Result<u64, Error> {
        use solana_bn254::versioned::{
            ALT_BN128_G1_ADD_BE, ALT_BN128_G1_ADD_LE, ALT_BN128_G1_MUL_BE, ALT_BN128_G1_MUL_LE,
            ALT_BN128_G1_POINT_SIZE, ALT_BN128_G2_ADD_BE, ALT_BN128_G2_ADD_LE, ALT_BN128_G2_MUL_BE,
            ALT_BN128_G2_MUL_LE, ALT_BN128_G2_POINT_SIZE, ALT_BN128_PAIRING_BE,
            ALT_BN128_PAIRING_ELEMENT_SIZE, ALT_BN128_PAIRING_LE, ALT_BN128_PAIRING_OUTPUT_SIZE,
            Endianness, VersionedG1Addition, VersionedG1Multiplication, VersionedG2Addition,
            VersionedG2Multiplication, VersionedPairing, alt_bn128_versioned_g1_addition,
            alt_bn128_versioned_g1_multiplication, alt_bn128_versioned_g2_addition,
            alt_bn128_versioned_g2_multiplication, alt_bn128_versioned_pairing,
        };

        // SIMD-0284: Block LE ops if the feature is not active.
        if !invoke_context.get_feature_set().alt_bn128_little_endian
            && matches!(
                group_op,
                ALT_BN128_G1_ADD_LE | ALT_BN128_G1_MUL_LE | ALT_BN128_PAIRING_LE
            )
        {
            return Err(SyscallError::InvalidAttribute.into());
        }

        // SIMD-0302: Block G2 ops if the feature is not active.
        if !invoke_context
            .get_feature_set()
            .enable_alt_bn128_g2_syscalls
            && matches!(
                group_op,
                ALT_BN128_G2_ADD_BE
                    | ALT_BN128_G2_ADD_LE
                    | ALT_BN128_G2_MUL_BE
                    | ALT_BN128_G2_MUL_LE
            )
        {
            return Err(SyscallError::InvalidAttribute.into());
        }

        let execution_cost = invoke_context.get_execution_cost();
        let (cost, output): (u64, usize) = match group_op {
            ALT_BN128_G1_ADD_BE | ALT_BN128_G1_ADD_LE => (
                execution_cost.alt_bn128_g1_addition_cost,
                ALT_BN128_G1_POINT_SIZE,
            ),
            ALT_BN128_G2_ADD_BE | ALT_BN128_G2_ADD_LE => (
                execution_cost.alt_bn128_g2_addition_cost,
                ALT_BN128_G2_POINT_SIZE,
            ),
            ALT_BN128_G1_MUL_BE | ALT_BN128_G1_MUL_LE => (
                execution_cost.alt_bn128_g1_multiplication_cost,
                ALT_BN128_G1_POINT_SIZE,
            ),
            ALT_BN128_G2_MUL_BE | ALT_BN128_G2_MUL_LE => (
                execution_cost.alt_bn128_g2_multiplication_cost,
                ALT_BN128_G2_POINT_SIZE,
            ),
            ALT_BN128_PAIRING_BE | ALT_BN128_PAIRING_LE => {
                let ele_len = input_size
                    .checked_div(ALT_BN128_PAIRING_ELEMENT_SIZE as u64)
                    .expect("div by non-zero constant");
                let cost = execution_cost
                    .alt_bn128_pairing_one_pair_cost_first
                    .saturating_add(
                        execution_cost
                            .alt_bn128_pairing_one_pair_cost_other
                            .saturating_mul(ele_len.saturating_sub(1)),
                    )
                    .saturating_add(execution_cost.sha256_base_cost)
                    .saturating_add(input_size)
                    .saturating_add(ALT_BN128_PAIRING_OUTPUT_SIZE as u64);
                (cost, ALT_BN128_PAIRING_OUTPUT_SIZE)
            }
            _ => {
                return Err(SyscallError::InvalidAttribute.into());
            }
        };

        invoke_context.consume_checked(cost)?;

        let abi = invoke_context.abi();
        {
            // Just a check that this maps correctly for error compatibility with old code.
            translate_mut!(
                invoke_context,
                abi,
                let _result: (&mut [MaybeUninit<u8>]) = map(result_addr, output as u64)?;
            );
        }
        let memory_mapping = invoke_context.memory_contexts.memory_mapping()?;
        let input = translate_slice::<u8>(memory_mapping, input_addr, input_size, abi)?;

        let result_point = match group_op {
            ALT_BN128_G1_ADD_BE => {
                alt_bn128_versioned_g1_addition(VersionedG1Addition::V0, input, Endianness::BE)
            }
            ALT_BN128_G1_ADD_LE => {
                alt_bn128_versioned_g1_addition(VersionedG1Addition::V0, input, Endianness::LE)
            }
            ALT_BN128_G2_ADD_BE => {
                alt_bn128_versioned_g2_addition(VersionedG2Addition::V0, input, Endianness::BE)
            }
            ALT_BN128_G2_ADD_LE => {
                alt_bn128_versioned_g2_addition(VersionedG2Addition::V0, input, Endianness::LE)
            }
            ALT_BN128_G1_MUL_BE => alt_bn128_versioned_g1_multiplication(
                VersionedG1Multiplication::V1,
                input,
                Endianness::BE,
            ),
            ALT_BN128_G1_MUL_LE => alt_bn128_versioned_g1_multiplication(
                VersionedG1Multiplication::V1,
                input,
                Endianness::LE,
            ),
            ALT_BN128_G2_MUL_BE => alt_bn128_versioned_g2_multiplication(
                VersionedG2Multiplication::V0,
                input,
                Endianness::BE,
            ),
            ALT_BN128_G2_MUL_LE => alt_bn128_versioned_g2_multiplication(
                VersionedG2Multiplication::V0,
                input,
                Endianness::LE,
            ),
            ALT_BN128_PAIRING_BE => {
                alt_bn128_versioned_pairing(VersionedPairing::V1, input, Endianness::BE)
            }
            ALT_BN128_PAIRING_LE => {
                alt_bn128_versioned_pairing(VersionedPairing::V1, input, Endianness::LE)
            }
            _ => {
                return Err(SyscallError::InvalidAttribute.into());
            }
        };

        match result_point {
            Ok(point) => {
                translate_mut!(
                    invoke_context,
                    abi,
                    let result: (&mut [MaybeUninit<u8>]) = map(result_addr, output as u64)?;
                );
                result.write_copy_of_slice(&point);
                Ok(SUCCESS)
            }
            Err(_) => Ok(1),
        }
    }
}

/// Big integer modular exponentiation
pub struct SyscallBigModExp {}
impl BuiltinFunctionDefinition<InvokeContext<'_, '_>> for SyscallBigModExp {
    type Error = Error;
    fn rust(
        invoke_context: &mut InvokeContext<'_, '_>,
        params_addr: u64,
        result_addr: u64,
        _arg3: u64,
        _arg4: u64,
        _arg5: u64,
    ) -> Result<u64, Error> {
        let abi = invoke_context.abi();

        // Charge the flat base cost of the syscall up front, before doing any
        // translation or work that could fail without being paid for.
        let execution_cost = invoke_context.get_execution_cost();
        let base_cost = execution_cost.big_modular_exponentiation_base_cost;
        invoke_context.consume_checked(base_cost)?;

        let memory_mapping = invoke_context.memory_contexts.memory_mapping()?;
        let params = *translate_type::<BigModExpParams>(memory_mapping, params_addr, abi)?;

        if params.base_len > BIG_MOD_EXP_MAX_BYTES
            || params.exponent_len > BIG_MOD_EXP_MAX_BYTES
            || params.modulus_len > BIG_MOD_EXP_MAX_BYTES
        {
            return Err(SyscallError::InvalidLength.into());
        }

        // Only the exponent (and the lengths in `params`) is needed to compute
        // the operation cost, so translate it and charge before translating the
        // base and modulus.
        let exponent =
            translate_slice::<u8>(memory_mapping, params.exponent, params.exponent_len, abi)?;
        let Some(cost) = execution_cost.big_mod_exp_operation_cost(
            params.base_len,
            params.modulus_len,
            exponent,
        ) else {
            // The operation cost cannot be represented as a `u64`, so it can
            // never be paid for; drain the remaining budget and fail.
            invoke_context.consume_checked(u64::MAX)?;
            return Err(Box::new(InstructionError::ComputationalBudgetExceeded));
        };
        invoke_context.consume_checked(cost)?;

        let base = translate_slice::<u8>(memory_mapping, params.base, params.base_len, abi)?;
        let modulus =
            translate_slice::<u8>(memory_mapping, params.modulus, params.modulus_len, abi)?;

        let Some(value) = big_mod_exp(base, exponent, modulus) else {
            return Err(SyscallError::InvalidAttribute.into());
        };

        translate_mut!(
            invoke_context,
            abi,
            let result_ref_mut: (&mut [MaybeUninit<u8>]) = map(result_addr, params.modulus_len)?;
        );
        result_ref_mut.write_copy_of_slice(value.as_slice());

        Ok(SUCCESS)
    }
}

/// Poseidon
pub struct SyscallPoseidon {}
impl BuiltinFunctionDefinition<InvokeContext<'_, '_>> for SyscallPoseidon {
    type Error = Error;
    fn rust(
        invoke_context: &mut InvokeContext<'_, '_>,
        parameters: u64,
        endianness: u64,
        vals_addr: u64,
        vals_len: u64,
        result_addr: u64,
    ) -> Result<u64, Error> {
        let parameters: poseidon::Parameters = parameters.try_into()?;
        let endianness: poseidon::Endianness = endianness.try_into()?;

        if vals_len > 12 {
            ic_msg!(
                invoke_context,
                "Poseidon hashing {} sequences is not supported",
                vals_len,
            );
            return Err(SyscallError::InvalidLength.into());
        }

        let execution_cost = invoke_context.get_execution_cost();
        let Some(cost) = execution_cost.poseidon_cost(vals_len) else {
            ic_msg!(
                invoke_context,
                "Overflow while calculating the compute cost"
            );
            return Err(SyscallError::ArithmeticOverflow.into());
        };
        invoke_context.consume_checked(cost.to_owned())?;

        let abi = invoke_context.abi();
        {
            // Just a check that this will map later for error compatibility with old code.
            translate_mut!(
                invoke_context,
                abi,
                let _result: (&mut [MaybeUninit<u8>]) =
                    map(result_addr, poseidon::HASH_BYTES as u64)?;
            );
        }
        let memory_mapping = invoke_context.memory_contexts.memory_mapping()?;
        let inputs = translate_slice::<VmSlice<u8>>(memory_mapping, vals_addr, vals_len, abi)?;
        let inputs = inputs
            .iter()
            .map(|input| translate_vm_slice(input, memory_mapping, abi))
            .collect::<Result<Vec<_>, Error>>()?;

        let result = poseidon::hashv(parameters, endianness, inputs.as_slice());
        let Ok(hash) = result else {
            return Ok(1);
        };
        drop(inputs);

        translate_mut!(
            invoke_context,
            abi,
            let result: (&mut [MaybeUninit<u8>]) = map(result_addr, poseidon::HASH_BYTES as u64)?;
        );
        result.write_copy_of_slice(&hash.to_bytes());

        Ok(SUCCESS)
    }
}

/// Read remaining compute units
pub struct SyscallRemainingComputeUnits {}
impl BuiltinFunctionDefinition<InvokeContext<'_, '_>> for SyscallRemainingComputeUnits {
    type Error = Error;
    fn rust(
        invoke_context: &mut InvokeContext<'_, '_>,
        _arg1: u64,
        _arg2: u64,
        _arg3: u64,
        _arg4: u64,
        _arg5: u64,
    ) -> Result<u64, Error> {
        let execution_cost = invoke_context.get_execution_cost();
        invoke_context.consume_checked(execution_cost.syscall_base_cost)?;

        use solana_sbpf::vm::ContextObject;
        Ok(invoke_context.get_remaining())
    }
}

/// alt_bn128 g1 and g2 compression and decompression
pub struct SyscallAltBn128Compression {}
impl BuiltinFunctionDefinition<InvokeContext<'_, '_>> for SyscallAltBn128Compression {
    type Error = Error;
    fn rust(
        invoke_context: &mut InvokeContext<'_, '_>,
        op: u64,
        input_addr: u64,
        input_size: u64,
        result_addr: u64,
        _arg5: u64,
    ) -> Result<u64, Error> {
        use solana_bn254::{
            compression::prelude::{
                ALT_BN128_G1_COMPRESS_BE, ALT_BN128_G1_COMPRESS_LE,
                ALT_BN128_G1_COMPRESSED_POINT_SIZE, ALT_BN128_G1_DECOMPRESS_BE,
                ALT_BN128_G1_DECOMPRESS_LE, ALT_BN128_G2_COMPRESS_BE, ALT_BN128_G2_COMPRESS_LE,
                ALT_BN128_G2_COMPRESSED_POINT_SIZE, ALT_BN128_G2_DECOMPRESS_BE,
                ALT_BN128_G2_DECOMPRESS_LE, alt_bn128_g1_compress_be, alt_bn128_g1_compress_le,
                alt_bn128_g1_decompress_be, alt_bn128_g1_decompress_le, alt_bn128_g2_compress_be,
                alt_bn128_g2_compress_le, alt_bn128_g2_decompress_be, alt_bn128_g2_decompress_le,
            },
            prelude::{ALT_BN128_G1_POINT_SIZE, ALT_BN128_G2_POINT_SIZE},
        };

        // SIMD-0284: Block LE ops if the feature is not active.
        if !invoke_context.get_feature_set().alt_bn128_little_endian
            && matches!(
                op,
                ALT_BN128_G1_COMPRESS_LE
                    | ALT_BN128_G2_COMPRESS_LE
                    | ALT_BN128_G1_DECOMPRESS_LE
                    | ALT_BN128_G2_DECOMPRESS_LE
            )
        {
            return Err(SyscallError::InvalidAttribute.into());
        }

        let execution_cost = invoke_context.get_execution_cost();
        let base_cost = execution_cost.syscall_base_cost;
        let (cost, output): (u64, usize) = match op {
            ALT_BN128_G1_COMPRESS_BE | ALT_BN128_G1_COMPRESS_LE => (
                base_cost.saturating_add(execution_cost.alt_bn128_g1_compress),
                ALT_BN128_G1_COMPRESSED_POINT_SIZE,
            ),
            ALT_BN128_G1_DECOMPRESS_BE | ALT_BN128_G1_DECOMPRESS_LE => (
                base_cost.saturating_add(execution_cost.alt_bn128_g1_decompress),
                ALT_BN128_G1_POINT_SIZE,
            ),
            ALT_BN128_G2_COMPRESS_BE | ALT_BN128_G2_COMPRESS_LE => (
                base_cost.saturating_add(execution_cost.alt_bn128_g2_compress),
                ALT_BN128_G2_COMPRESSED_POINT_SIZE,
            ),
            ALT_BN128_G2_DECOMPRESS_BE | ALT_BN128_G2_DECOMPRESS_LE => (
                base_cost.saturating_add(execution_cost.alt_bn128_g2_decompress),
                ALT_BN128_G2_POINT_SIZE,
            ),
            _ => {
                return Err(SyscallError::InvalidAttribute.into());
            }
        };

        invoke_context.consume_checked(cost)?;

        let abi = invoke_context.abi();
        {
            // Just a check that this will map later for error compatibility with old code.
            translate_mut!(
                invoke_context,
                abi,
                let _result: (&mut [MaybeUninit<u8>]) = map(result_addr, output as u64)?;
            );
        }
        let memory_mapping = invoke_context.memory_contexts.memory_mapping()?;
        let input = translate_slice::<u8>(memory_mapping, input_addr, input_size, abi)?;

        match op {
            ALT_BN128_G1_COMPRESS_BE => {
                let Ok(result_point) = alt_bn128_g1_compress_be(input) else {
                    return Ok(1);
                };
                translate_mut!(
                    invoke_context,
                    abi,
                    let result: (&mut [MaybeUninit<u8>]) = map(result_addr, output as u64)?;
                );
                result.write_copy_of_slice(&result_point);
            }
            ALT_BN128_G1_COMPRESS_LE => {
                let Ok(result_point) = alt_bn128_g1_compress_le(input) else {
                    return Ok(1);
                };
                translate_mut!(
                    invoke_context,
                    abi,
                    let result: (&mut [MaybeUninit<u8>]) = map(result_addr, output as u64)?;
                );
                result.write_copy_of_slice(&result_point);
            }
            ALT_BN128_G1_DECOMPRESS_BE => {
                let Ok(result_point) = alt_bn128_g1_decompress_be(input) else {
                    return Ok(1);
                };
                translate_mut!(
                    invoke_context,
                    abi,
                    let result: (&mut [MaybeUninit<u8>]) = map(result_addr, output as u64)?;
                );
                result.write_copy_of_slice(&result_point);
            }
            ALT_BN128_G1_DECOMPRESS_LE => {
                let Ok(result_point) = alt_bn128_g1_decompress_le(input) else {
                    return Ok(1);
                };
                translate_mut!(
                    invoke_context,
                    abi,
                    let result: (&mut [MaybeUninit<u8>]) = map(result_addr, output as u64)?;
                );
                result.write_copy_of_slice(&result_point);
            }
            ALT_BN128_G2_COMPRESS_BE => {
                let Ok(result_point) = alt_bn128_g2_compress_be(input) else {
                    return Ok(1);
                };
                translate_mut!(
                    invoke_context,
                    abi,
                    let result: (&mut [MaybeUninit<u8>]) = map(result_addr, output as u64)?;
                );
                result.write_copy_of_slice(&result_point);
            }
            ALT_BN128_G2_COMPRESS_LE => {
                let Ok(result_point) = alt_bn128_g2_compress_le(input) else {
                    return Ok(1);
                };
                translate_mut!(
                    invoke_context,
                    abi,
                    let result: (&mut [MaybeUninit<u8>]) = map(result_addr, output as u64)?;
                );
                result.write_copy_of_slice(&result_point);
            }
            ALT_BN128_G2_DECOMPRESS_BE => {
                let Ok(result_point) = alt_bn128_g2_decompress_be(input) else {
                    return Ok(1);
                };
                translate_mut!(
                    invoke_context,
                    abi,
                    let result: (&mut [MaybeUninit<u8>]) = map(result_addr, output as u64)?;
                );
                result.write_copy_of_slice(&result_point);
            }
            ALT_BN128_G2_DECOMPRESS_LE => {
                let Ok(result_point) = alt_bn128_g2_decompress_le(input) else {
                    return Ok(1);
                };
                translate_mut!(
                    invoke_context,
                    abi,
                    let result: (&mut [MaybeUninit<u8>]) = map(result_addr, output as u64)?;
                );
                result.write_copy_of_slice(&result_point);
            }
            _ => return Err(SyscallError::InvalidAttribute.into()),
        }

        Ok(SUCCESS)
    }
}

/// Generic Hashing Syscall
pub struct SyscallHash<H: HasherImpl> {
    hasher: std::marker::PhantomData<H>,
}
impl<H: HasherImpl> BuiltinFunctionDefinition<InvokeContext<'_, '_>> for SyscallHash<H> {
    type Error = Error;
    fn rust(
        invoke_context: &mut InvokeContext<'_, '_>,
        vals_addr: u64,
        vals_len: u64,
        result_addr: u64,
        _arg4: u64,
        _arg5: u64,
    ) -> Result<u64, Error> {
        let compute_budget = invoke_context.get_compute_budget();
        let compute_cost = invoke_context.get_execution_cost();
        let hash_base_cost = H::get_base_cost(compute_cost);
        let hash_byte_cost = H::get_byte_cost(compute_cost);
        let hash_max_slices = H::get_max_slices(compute_budget);
        if hash_max_slices < vals_len {
            ic_msg!(
                invoke_context,
                "{} Hashing {} sequences in one syscall is over the limit {}",
                H::NAME,
                vals_len,
                hash_max_slices,
            );
            return Err(SyscallError::TooManySlices.into());
        }

        invoke_context.consume_checked(hash_base_cost)?;
        let abi = invoke_context.abi();
        let mem_op_base_cost = compute_cost.mem_op_base_cost;
        {
            // Just a check that this maps correctly for error compatibility with old code.
            translate_mut!(
                invoke_context,
                abi,
                let _result: (&mut [MaybeUninit<u8>]) =
                    map(result_addr, std::mem::size_of::<H::Output>() as u64)?;
            );
        }
        let memory_mapping = invoke_context.memory_contexts.memory_mapping()?;
        let mut hasher = H::create_hasher();
        if vals_len > 0 {
            let vals = translate_slice::<VmSlice<u8>>(memory_mapping, vals_addr, vals_len, abi)?;

            for val in vals.iter() {
                let bytes = translate_vm_slice(val, memory_mapping, abi)?;
                let cost = mem_op_base_cost
                    .max(hash_byte_cost.saturating_mul(
                        val.len().checked_div(2).expect("div by non-zero literal"),
                    ));
                invoke_context
                    .transaction_context
                    .compute_meter
                    .consume_checked(cost)?;
                hasher.hash(bytes);
            }
        }
        translate_mut!(
            invoke_context,
            abi,
            let result: (&mut [MaybeUninit<u8>]) =
                map(result_addr, std::mem::size_of::<H::Output>() as u64)?;
        );
        result.write_copy_of_slice(hasher.result().as_ref());
        Ok(0)
    }
}

/// Keccak-p[1600, rounds] permutation syscall (SIMD-0579)
///
/// Applies Keccak-p[1600, rounds] in place to a 200 byte state of 25
/// little-endian `u64` lanes, where `state[x + 5 * y]` is lane `A[x, y]`.
pub struct SyscallKeccakP1600 {}
impl SyscallKeccakP1600 {
    const STATE_ALIGN: u64 = 8;
}
impl BuiltinFunctionDefinition<InvokeContext<'_, '_>> for SyscallKeccakP1600 {
    type Error = Error;
    fn rust(
        invoke_context: &mut InvokeContext<'_, '_>,
        state_addr: u64,
        rounds: u64,
        _arg3: u64,
        _arg4: u64,
        _arg5: u64,
    ) -> Result<u64, Error> {
        // The order of the checks below is consensus critical (SIMD-0579).
        // `rounds` is compared as a full `u64`, so values with any upper bits
        // set are rejected.
        let round_count: usize = match rounds {
            12 => 12,
            24 => 24,
            _ => return Err(SyscallError::InvalidAttribute.into()),
        };

        let execution_cost = invoke_context.get_execution_cost();
        let cost = execution_cost.keccak_p1600_base_cost.saturating_add(
            execution_cost
                .keccak_p1600_round_cost
                .saturating_mul(rounds),
        );
        invoke_context.consume_checked(cost)?;

        // SIMD-0579 requires the VM address to be aligned for every ABI, which
        // is why this is checked here rather than left to `translate_mut!`
        // (that only checks the host address, and only for ABI v1).
        if !state_addr.is_multiple_of(Self::STATE_ALIGN) {
            return Err(SyscallError::UnalignedPointer.into());
        }

        // Translated as bytes: under ABI v0 the host address of an aligned VM
        // address is not guaranteed to be aligned for `u64`.
        let abi = invoke_context.abi();
        translate_mut!(
            invoke_context,
            abi,
            let state: (&mut [[u8; 8]; 25]) = map(state_addr)?;
        );

        let mut lanes = [0u64; 25];
        for (lane, bytes) in lanes.iter_mut().zip(state.iter()) {
            *lane = u64::from_le_bytes(*bytes);
        }
        // Applies the last `round_count` round constants of FIPS 202, i.e.
        // Keccak-p[1600, round_count]. `::keccak` is the `keccak` crate, as
        // `keccak` alone refers to `solana_keccak_hasher` in this module.
        ::keccak::p1600(&mut lanes, round_count);
        for (lane, bytes) in lanes.iter().zip(state.iter_mut()) {
            *bytes = lane.to_le_bytes();
        }

        Ok(SUCCESS)
    }
}

/// Get Epoch Stake Syscall
pub struct SyscallGetEpochStake {}
impl BuiltinFunctionDefinition<InvokeContext<'_, '_>> for SyscallGetEpochStake {
    type Error = Error;
    fn rust(
        invoke_context: &mut InvokeContext<'_, '_>,
        var_addr: u64,
        _arg2: u64,
        _arg3: u64,
        _arg4: u64,
        _arg5: u64,
    ) -> Result<u64, Error> {
        let compute_cost = invoke_context.get_execution_cost();

        if var_addr == 0 {
            // As specified by SIMD-0133: If `var_addr` is a null pointer:
            //
            // Compute units:
            //
            // ```
            // syscall_base
            // ```
            let compute_units = compute_cost.syscall_base_cost;
            invoke_context.consume_checked(compute_units)?;
            //
            // Control flow:
            //
            // - The syscall aborts the virtual machine if:
            //     - Compute budget is exceeded.
            // - Otherwise, the syscall returns a `u64` integer representing the total active
            //   stake on the cluster for the current epoch.
            Ok(invoke_context.get_epoch_stake())
        } else {
            // As specified by SIMD-0133: If `var_addr` is _not_ a null pointer:
            //
            // Compute units:
            //
            // ```
            // syscall_base + floor(PUBKEY_BYTES/cpi_bytes_per_unit) + mem_op_base
            // ```
            let compute_units = compute_cost
                .syscall_base_cost
                .saturating_add(
                    (PUBKEY_BYTES as u64)
                        .checked_div(compute_cost.cpi_bytes_per_unit)
                        .unwrap_or(u64::MAX),
                )
                .saturating_add(compute_cost.mem_op_base_cost);
            invoke_context.consume_checked(compute_units)?;
            //
            // Control flow:
            //
            // - The syscall aborts the virtual machine if:
            //     - Not all bytes in VM memory range `[vote_addr, vote_addr + 32)` are
            //       readable.
            //     - Compute budget is exceeded.
            // - Otherwise, the syscall returns a `u64` integer representing the total active
            //   stake delegated to the vote account at the provided address.
            //   If the provided vote address corresponds to an account that is not a vote
            //   account or does not exist, the syscall will return `0` for active stake.
            let abi = invoke_context.abi();
            let memory_mapping = invoke_context.memory_contexts.memory_mapping()?;
            let vote_address = translate_type::<Pubkey>(memory_mapping, var_addr, abi)?;

            Ok(invoke_context.get_epoch_stake_for_vote_account(vote_address))
        }
    }
}

#[cfg(test)]
#[allow(clippy::arithmetic_side_effects)]
#[allow(clippy::indexing_slicing)]
mod tests {
    #[allow(deprecated)]
    use solana_sysvar::fees::Fees;
    use {
        super::*,
        core::slice,
        solana_account::{AccountSharedData, state_traits::StateMutWincode as _},
        solana_account_info::AccountInfo,
        solana_clock::Clock,
        solana_epoch_rewards::EpochRewards,
        solana_epoch_schedule::EpochSchedule,
        solana_fee_calculator::FeeCalculator,
        solana_hash::HASH_BYTES,
        solana_instruction::Instruction,
        solana_last_restart_slot::LastRestartSlot,
        solana_program::program::check_type_assumptions,
        solana_program_entrypoint::BPF_ALIGN_OF_U128,
        solana_program_runtime::{
            execution_budget::MAX_HEAP_FRAME_BYTES,
            invoke_context::{BpfAllocator, InvokeContext},
            memory_context::MemoryContext,
            translate_inner, with_mock_invoke_context, with_mock_invoke_context_with_feature_set,
        },
        solana_sbpf::{
            aligned_memory::AlignedMemory,
            ebpf::{self, HOST_ALIGN},
            error::EbpfError,
            memory_region::{MemoryMapping, MemoryRegion},
            program::SBPFVersion,
            vm::{Config, ContextObject},
        },
        solana_sdk_ids::{
            bpf_loader, bpf_loader_deprecated, bpf_loader_upgradeable, native_loader, sysvar,
        },
        solana_sha256_hasher::hashv,
        solana_slot_hashes::{self as slot_hashes, SlotHashes},
        solana_stable_layout::stable_instruction::StableInstruction,
        solana_stake_history::{
            SIZE as STAKE_HISTORY_ACCOUNT_SIZE, StakeHistory, StakeHistoryEntry,
        },
        solana_sysvar_id::SysvarId,
        solana_transaction_context::instruction_accounts::InstructionAccount,
        std::{
            assert_matches,
            hash::{DefaultHasher, Hash, Hasher},
            mem,
            str::FromStr,
        },
        test_case::test_case,
    };

    fn create_account_shared_data_for_test<T>(value: &T, data_len: usize) -> AccountSharedData
    where
        T: wincode::SchemaWrite<solana_account::WincodeConfig, Src = T>
            + for<'de> wincode::SchemaRead<'de, solana_account::WincodeConfig, Dst = T>,
    {
        let serialized_len = wincode::config::serialized_size(value, solana_account::WINCODE_CONFIG)
            .unwrap() as usize;
        let data_len = data_len.max(serialized_len);
        AccountSharedData::new_data_with_space(1, value, data_len, &sysvar::id()).unwrap()
    }

    macro_rules! assert_access_violation {
        ($result:expr, $va:expr, $len:expr) => {
            match $result.unwrap_err().downcast_ref::<EbpfError>().unwrap() {
                EbpfError::AccessViolation(_, va, len, _) if $va == *va && $len == *len => {}
                EbpfError::StackAccessViolation(_, va, len, _) if $va == *va && $len == *len => {}
                _ => panic!(),
            }
        };
    }

    macro_rules! prepare_mockup {
        ($invoke_context:ident,
         $program_key:ident,
         $loader_key:expr $(,)?) => {
            let $program_key = Pubkey::new_unique();
            let transaction_accounts = vec![
                (
                    $loader_key,
                    AccountSharedData::empty(0, &native_loader::id()),
                ),
                ($program_key, AccountSharedData::empty(0, &$loader_key)),
            ];
            with_mock_invoke_context!($invoke_context, transaction_context, transaction_accounts);
            $invoke_context
                .transaction_context
                .configure_top_level_instruction_for_tests(1, vec![], vec![])
                .unwrap();
            $invoke_context.push().unwrap();
        };
    }

    macro_rules! prepare_mock_with_feature_set {
        ($invoke_context:ident,
         $program_key:ident,
         $loader_key:expr,
         $feature_set:ident $(,)?) => {
            let $program_key = Pubkey::new_unique();
            let transaction_accounts = vec![
                (
                    $loader_key,
                    AccountSharedData::empty(0, &native_loader::id()),
                ),
                ($program_key, AccountSharedData::empty(0, &$loader_key)),
            ];
            with_mock_invoke_context_with_feature_set!(
                $invoke_context,
                transaction_context,
                $feature_set,
                transaction_accounts
            );
            $invoke_context
                .transaction_context
                .configure_top_level_instruction_for_tests(1, vec![], vec![])
                .unwrap();
            $invoke_context.push().unwrap();
        };
    }

    #[allow(dead_code)]
    struct MockSlice {
        vm_addr: u64,
        len: usize,
    }

    #[test]
    fn test_translate() {
        const START: u64 = 0x100000000;
        const LENGTH: u64 = 1000;

        let data = vec![0u8; LENGTH as usize];
        let addr = data.as_ptr().addr();
        let config = Config::default();
        let memory_mapping = unsafe {
            MemoryMapping::new(
                vec![MemoryRegion::new(&raw const data[..], START)],
                &config,
                SBPFVersion::V3,
            )
            .unwrap()
        };

        let cases = vec![
            (true, START, 0, addr),
            (true, START, 1, addr),
            (true, START, LENGTH, addr),
            (true, START + 1, LENGTH - 1, addr + 1),
            (false, START + 1, LENGTH, 0),
            (true, START + LENGTH - 1, 1, addr + LENGTH as usize - 1),
            (true, START + LENGTH, 0, addr + LENGTH as usize),
            (false, START + LENGTH, 1, 0),
            (false, START, LENGTH + 1, 0),
            (false, 0, 0, 0),
            (false, 0, 1, 0),
            (false, START - 1, 0, 0),
            (false, START - 1, 1, 0),
            (
                true,
                START + LENGTH / 2,
                LENGTH / 2,
                addr + LENGTH as usize / 2,
            ),
        ];
        for (ok, start, length, value) in cases {
            if ok {
                assert_eq!(
                    translate_inner!(&memory_mapping, map, AccessType::Load, start, length)
                        .unwrap()
                        .ptr()
                        .addr(),
                    value
                )
            } else {
                assert!(
                    translate_inner!(&memory_mapping, map, AccessType::Load, start, length)
                        .is_err()
                )
            }
        }
    }

    #[test]
    fn test_translate_type() {
        let config = Config::default();

        // Pubkey
        let pubkey = solana_pubkey::new_rand();
        let memory_mapping = unsafe {
            MemoryMapping::new(
                vec![MemoryRegion::new(bytes_of(&pubkey), 0x100000000)],
                &config,
                SBPFVersion::V3,
            )
            .unwrap()
        };
        let translated_pubkey =
            translate_type::<Pubkey>(&memory_mapping, 0x100000000, ABI::V1).unwrap();
        assert_eq!(pubkey, *translated_pubkey);

        // Instruction
        let instruction = Instruction::new_with_bytes(
            solana_pubkey::new_rand(),
            b"foobar",
            vec![AccountMeta::new(solana_pubkey::new_rand(), false)],
        );
        let instruction = StableInstruction::from(instruction);
        let memory_region = MemoryRegion::new(bytes_of(&instruction), 0x100000000);
        let memory_mapping =
            unsafe { MemoryMapping::new(vec![memory_region], &config, SBPFVersion::V3).unwrap() };
        let translated_instruction =
            translate_type::<StableInstruction>(&memory_mapping, 0x100000000, ABI::V1).unwrap();
        assert_eq!(instruction, *translated_instruction);

        let memory_mapping = unsafe {
            let instruction_byte =
                core::ptr::slice_from_raw_parts::<u8>((&raw const instruction).cast(), 1);
            let memory_region = MemoryRegion::new(instruction_byte, 0x100000000);
            MemoryMapping::new(vec![memory_region], &config, SBPFVersion::V3).unwrap()
        };
        assert!(translate_type::<Instruction>(&memory_mapping, 0x100000000, ABI::V1).is_err());
    }

    #[test]
    fn test_translate_slice() {
        let config = Config::default();

        // zero len
        let good_data = [1u8, 2, 3, 4, 5];
        let data: Vec<u8> = vec![];
        assert_eq!(std::ptr::dangling::<u8>(), data.as_ptr());
        let memory_mapping = unsafe {
            MemoryMapping::new(
                vec![MemoryRegion::new(&raw const good_data, 0x100000000)],
                &config,
                SBPFVersion::V3,
            )
            .unwrap()
        };
        let translated_data =
            translate_slice::<u8>(&memory_mapping, data.as_ptr() as u64, 0, ABI::V1).unwrap();
        assert_eq!(data, translated_data);
        assert_eq!(0, translated_data.len());

        // u8
        let mut data = vec![1u8, 2, 3, 4, 5];
        let memory_mapping = unsafe {
            MemoryMapping::new(
                vec![MemoryRegion::new(&raw const data[..], 0x100000000)],
                &config,
                SBPFVersion::V3,
            )
            .unwrap()
        };
        let translated_data =
            translate_slice::<u8>(&memory_mapping, 0x100000000, data.len() as u64, ABI::V1)
                .unwrap();
        assert_eq!(data, translated_data);
        *data.first_mut().unwrap() = 10;
        assert_eq!(data, translated_data);
        assert!(
            translate_slice::<u8>(&memory_mapping, data.as_ptr() as u64, u64::MAX, ABI::V1)
                .is_err()
        );

        assert!(
            translate_slice::<u8>(&memory_mapping, 0x100000000 - 1, data.len() as u64, ABI::V1,)
                .is_err()
        );

        // u64
        let mut data = vec![1u64, 2, 3, 4, 5];
        let memory_mapping = unsafe {
            MemoryMapping::new(
                vec![MemoryRegion::new(bytes_of_slice(&data), 0x100000000)],
                &config,
                SBPFVersion::V3,
            )
            .unwrap()
        };
        let translated_data =
            translate_slice::<u64>(&memory_mapping, 0x100000000, data.len() as u64, ABI::V1)
                .unwrap();
        assert_eq!(data, translated_data);
        *data.first_mut().unwrap() = 10;
        assert_eq!(data, translated_data);
        assert!(translate_slice::<u64>(&memory_mapping, 0x100000000, u64::MAX, ABI::V1).is_err());

        // Pubkeys
        let mut data = vec![solana_pubkey::new_rand(); 5];
        let memory_mapping = unsafe {
            MemoryMapping::new(
                vec![MemoryRegion::new(
                    core::ptr::slice_from_raw_parts(
                        data.as_ptr() as *const u8,
                        mem::size_of::<Pubkey>() * 5,
                    ),
                    0x100000000,
                )],
                &config,
                SBPFVersion::V3,
            )
            .unwrap()
        };
        let translated_data =
            translate_slice::<Pubkey>(&memory_mapping, 0x100000000, data.len() as u64, ABI::V1)
                .unwrap();
        assert_eq!(data, translated_data);
        *data.first_mut().unwrap() = solana_pubkey::new_rand(); // Both should point to same place
        assert_eq!(data, translated_data);
    }

    #[test]
    fn test_translate_string_and_do() {
        let string = "Gaggablaghblagh!";
        let config = Config::default();
        let memory_mapping = unsafe {
            MemoryMapping::new(
                vec![MemoryRegion::new(
                    &raw const *string.as_bytes(),
                    0x100000000,
                )],
                &config,
                SBPFVersion::V3,
            )
            .unwrap()
        };
        assert_eq!(
            42,
            translate_string_and_do(
                &memory_mapping,
                0x100000000,
                string.len() as u64,
                ABI::V1,
                &mut |string: &str| {
                    assert_eq!(string, "Gaggablaghblagh!");
                    Ok(42)
                }
            )
            .unwrap()
        );
    }

    #[test]
    #[should_panic(expected = "Abort")]
    fn test_syscall_abort() {
        prepare_mockup!(invoke_context, program_id, bpf_loader::id());
        let config = Config::default();
        let memory_mapping =
            unsafe { MemoryMapping::new(vec![], &config, SBPFVersion::V3).unwrap() };
        invoke_context
            .memory_contexts
            .mock_set_mapping_abi_v1(memory_mapping);
        let result = SyscallAbort::rust(&mut invoke_context, 0, 0, 0, 0, 0);
        result.unwrap();
    }

    #[test]
    #[should_panic(expected = "Panic(\"Gaggablaghblagh!\", 42, 84)")]
    fn test_syscall_sol_panic() {
        prepare_mockup!(invoke_context, program_id, bpf_loader::id());

        let string = "Gaggablaghblagh!";
        let config = Config::default();
        let memory_mapping = unsafe {
            MemoryMapping::new(
                vec![MemoryRegion::new(
                    &raw const *string.as_bytes(),
                    0x100000000,
                )],
                &config,
                SBPFVersion::V3,
            )
            .unwrap()
        };
        invoke_context
            .memory_contexts
            .mock_set_mapping_abi_v1(memory_mapping);
        invoke_context.mock_set_remaining(string.len() as u64 - 1);
        let result = SyscallPanic::rust(
            &mut invoke_context,
            0x100000000,
            string.len() as u64,
            42,
            84,
            0,
        );
        assert_matches!(
            result,
            Result::Err(error) if error.downcast_ref::<InstructionError>().unwrap() == &InstructionError::ComputationalBudgetExceeded
        );

        invoke_context.mock_set_remaining(string.len() as u64);
        let result = SyscallPanic::rust(
            &mut invoke_context,
            0x100000000,
            string.len() as u64,
            42,
            84,
            0,
        );
        result.unwrap();
    }

    #[test]
    fn test_syscall_sol_log() {
        prepare_mockup!(invoke_context, program_id, bpf_loader::id());

        let string = "Gaggablaghblagh!";
        let config = Config::default();
        let memory_mapping = unsafe {
            MemoryMapping::new(
                vec![MemoryRegion::new(
                    &raw const *string.as_bytes(),
                    0x100000000,
                )],
                &config,
                SBPFVersion::V3,
            )
            .unwrap()
        };
        invoke_context
            .memory_contexts
            .mock_set_mapping_abi_v1(memory_mapping);
        invoke_context.mock_set_remaining(400 - 1);
        let result = SyscallLog::rust(
            &mut invoke_context,
            0x100000001, // AccessViolation
            string.len() as u64,
            0,
            0,
            0,
        );
        assert_access_violation!(result, 0x100000001, string.len() as u64);
        let result = SyscallLog::rust(
            &mut invoke_context,
            0x100000000,
            string.len() as u64 * 2, // AccessViolation
            0,
            0,
            0,
        );
        assert_access_violation!(result, 0x100000000, string.len() as u64 * 2);

        let result = SyscallLog::rust(
            &mut invoke_context,
            0x100000000,
            string.len() as u64,
            0,
            0,
            0,
        );
        result.unwrap();
        let result = SyscallLog::rust(
            &mut invoke_context,
            0x100000000,
            string.len() as u64,
            0,
            0,
            0,
        );
        assert_matches!(
            result,
            Result::Err(error) if error.downcast_ref::<InstructionError>().unwrap() == &InstructionError::ComputationalBudgetExceeded
        );

        assert_eq!(
            invoke_context
                .get_log_collector()
                .unwrap()
                .borrow()
                .get_recorded_content(),
            &["Program log: Gaggablaghblagh!".to_string()]
        );
    }

    #[test]
    fn test_syscall_sol_log_u64() {
        prepare_mockup!(invoke_context, program_id, bpf_loader::id());
        let cost = invoke_context.get_execution_cost().log_64_units;

        invoke_context.mock_set_remaining(cost);
        let config = Config::default();
        let memory_mapping =
            unsafe { MemoryMapping::new(vec![], &config, SBPFVersion::V3).unwrap() };
        invoke_context
            .memory_contexts
            .mock_set_mapping_abi_v1(memory_mapping);
        let result = SyscallLogU64::rust(&mut invoke_context, 1, 2, 3, 4, 5);
        result.unwrap();

        assert_eq!(
            invoke_context
                .get_log_collector()
                .unwrap()
                .borrow()
                .get_recorded_content(),
            &["Program log: 0x1, 0x2, 0x3, 0x4, 0x5".to_string()]
        );
    }

    #[test]
    fn test_syscall_sol_pubkey() {
        prepare_mockup!(invoke_context, program_id, bpf_loader::id());
        let cost = invoke_context.get_execution_cost().log_pubkey_units;

        let pubkey = Pubkey::from_str("MoqiU1vryuCGQSxFKA1SZ316JdLEFFhoAu6cKUNk7dN").unwrap();
        let config = Config::default();
        let memory_mapping = unsafe {
            MemoryMapping::new(
                vec![MemoryRegion::new(bytes_of(&pubkey), 0x100000000)],
                &config,
                SBPFVersion::V3,
            )
            .unwrap()
        };
        invoke_context
            .memory_contexts
            .mock_set_mapping_abi_v1(memory_mapping);

        let result = SyscallLogPubkey::rust(
            &mut invoke_context,
            0x100000001, // AccessViolation
            32,
            0,
            0,
            0,
        );
        assert_access_violation!(result, 0x100000001, 32);

        invoke_context.mock_set_remaining(1);
        let result = SyscallLogPubkey::rust(&mut invoke_context, 100, 32, 0, 0, 0);
        assert_matches!(
            result,
            Result::Err(error) if error.downcast_ref::<InstructionError>().unwrap() == &InstructionError::ComputationalBudgetExceeded
        );

        invoke_context.mock_set_remaining(cost);
        let result = SyscallLogPubkey::rust(&mut invoke_context, 0x100000000, 0, 0, 0, 0);
        result.unwrap();

        assert_eq!(
            invoke_context
                .get_log_collector()
                .unwrap()
                .borrow()
                .get_recorded_content(),
            &["Program log: MoqiU1vryuCGQSxFKA1SZ316JdLEFFhoAu6cKUNk7dN".to_string()]
        );
    }

    macro_rules! setup_alloc_test {
        ($invoke_context:ident, $heap:ident) => {
            setup_alloc_test!($invoke_context, $heap, bpf_loader::id());
        };
        ($invoke_context:ident, $heap:ident, $loader_key:expr) => {
            prepare_mockup!($invoke_context, program_id, $loader_key);
            let config = Config {
                aligned_memory_mapping: false,
                ..Config::default()
            };
            let mut $heap =
                AlignedMemory::<{ HOST_ALIGN }>::zero_filled(MAX_HEAP_FRAME_BYTES as usize);
            let regions = vec![MemoryRegion::new(&mut $heap, ebpf::MM_HEAP_START)];
            let mapping = unsafe { MemoryMapping::new(regions, &config, SBPFVersion::V3).unwrap() };
            $invoke_context
                .memory_contexts
                .set_memory_context_abi_v1(MemoryContext::new(
                    BpfAllocator::new(solana_program_entrypoint::HEAP_LENGTH as u64),
                    Vec::new(),
                    mapping,
                ))
                .unwrap();
        };
    }

    #[test_case(false, 0; "feature inactive")]
    #[test_case(true, 100; "feature active")]
    fn test_syscall_sol_alloc_free_cu_charge(feature_active: bool, expected_charge: u64) {
        let feature_set = &SVMFeatureSet {
            reject_unregistered_static_syscalls: feature_active,
            ..SVMFeatureSet::default()
        };
        let program_id = Pubkey::new_unique();
        let transaction_accounts = vec![
            (
                bpf_loader::id(),
                AccountSharedData::empty(0, &native_loader::id()),
            ),
            (program_id, AccountSharedData::empty(0, &bpf_loader::id())),
        ];
        with_mock_invoke_context_with_feature_set!(
            invoke_context,
            transaction_context,
            feature_set,
            1,
            transaction_accounts
        );
        invoke_context
            .transaction_context
            .configure_top_level_instruction_for_tests(1, vec![], vec![])
            .unwrap();
        invoke_context.push().unwrap();
        let config = Config {
            aligned_memory_mapping: false,
            ..Config::default()
        };
        let mut heap = AlignedMemory::<{ HOST_ALIGN }>::zero_filled(MAX_HEAP_FRAME_BYTES as usize);
        let regions = vec![MemoryRegion::new(&mut heap, ebpf::MM_HEAP_START)];
        let mapping = unsafe { MemoryMapping::new(regions, &config, SBPFVersion::V3).unwrap() };
        invoke_context
            .memory_contexts
            .set_memory_context_abi_v1(MemoryContext::new(
                BpfAllocator::new(solana_program_entrypoint::HEAP_LENGTH as u64),
                Vec::new(),
                mapping,
            ))
            .unwrap();

        assert_eq!(
            invoke_context.get_execution_cost().syscall_base_cost,
            100,
            "update the expected charge"
        );
        let before = invoke_context.get_remaining();
        SyscallAllocFree::rust(&mut invoke_context, 8, 0, 0, 0, 0).unwrap();
        assert_eq!(before - invoke_context.get_remaining(), expected_charge);
    }

    #[test]
    fn test_syscall_sol_alloc_free() {
        // large alloc
        {
            setup_alloc_test!(invoke_context, heap);
            let result = SyscallAllocFree::rust(
                &mut invoke_context,
                solana_program_entrypoint::HEAP_LENGTH as u64,
                0,
                0,
                0,
                0,
            );
            assert_ne!(result.unwrap(), 0);
            let result = SyscallAllocFree::rust(
                &mut invoke_context,
                solana_program_entrypoint::HEAP_LENGTH as u64,
                0,
                0,
                0,
                0,
            );
            assert_eq!(result.unwrap(), 0);
            let result = SyscallAllocFree::rust(&mut invoke_context, u64::MAX, 0, 0, 0, 0);
            assert_eq!(result.unwrap(), 0);
        }

        // many small unaligned allocs
        {
            setup_alloc_test!(invoke_context, heap);
            for _ in 0..100 {
                let result = SyscallAllocFree::rust(&mut invoke_context, 1, 0, 0, 0, 0);
                assert_ne!(result.unwrap(), 0);
            }
            let result = SyscallAllocFree::rust(
                &mut invoke_context,
                solana_program_entrypoint::HEAP_LENGTH as u64,
                0,
                0,
                0,
                0,
            );
            assert_eq!(result.unwrap(), 0);
        }

        // many small aligned allocs
        {
            setup_alloc_test!(invoke_context, heap);
            for _ in 0..12 {
                let result = SyscallAllocFree::rust(&mut invoke_context, 1, 0, 0, 0, 0);
                assert_ne!(result.unwrap(), 0);
            }
            let result = SyscallAllocFree::rust(
                &mut invoke_context,
                solana_program_entrypoint::HEAP_LENGTH as u64,
                0,
                0,
                0,
                0,
            );
            assert_eq!(result.unwrap(), 0);
        }

        // aligned allocs

        fn aligned<T>() {
            setup_alloc_test!(invoke_context, heap);
            let result =
                SyscallAllocFree::rust(&mut invoke_context, size_of::<T>() as u64, 0, 0, 0, 0);
            let address = result.unwrap();
            let align = align_of::<T>() as u64;
            assert_ne!(address, 0);
            assert!((address % align) == 0);
        }
        aligned::<u8>();
        aligned::<u16>();
        aligned::<u32>();
        aligned::<u64>();
        aligned::<u128>();
    }

    #[test]
    fn test_syscall_sha256() {
        let config = Config::default();
        prepare_mockup!(invoke_context, program_id, bpf_loader::id());

        let bytes1 = "Gaggablaghblagh!";
        let bytes2 = "flurbos";

        let mock_slice1 = MockSlice {
            vm_addr: 0x300000000,
            len: bytes1.len(),
        };
        let mock_slice2 = MockSlice {
            vm_addr: 0x400000000,
            len: bytes2.len(),
        };
        let bytes_to_hash = [mock_slice1, mock_slice2];
        let mut hash_result = [0; HASH_BYTES];
        let ro_len = bytes_to_hash.len() as u64;
        let ro_va = 0x100000000;
        let rw_va = 0x200000000;
        let memory_mapping = unsafe {
            MemoryMapping::new(
                vec![
                    MemoryRegion::new(bytes_of_slice(&bytes_to_hash), ro_va),
                    MemoryRegion::new(bytes_of_slice_mut(&mut hash_result), rw_va),
                    MemoryRegion::new(&raw const *bytes1.as_bytes(), bytes_to_hash[0].vm_addr),
                    MemoryRegion::new(&raw const *bytes2.as_bytes(), bytes_to_hash[1].vm_addr),
                ],
                &config,
                SBPFVersion::V3,
            )
            .unwrap()
        };
        invoke_context
            .memory_contexts
            .mock_set_mapping_abi_v1(memory_mapping);
        invoke_context.mock_set_remaining(
            (invoke_context.get_execution_cost().sha256_base_cost
                + invoke_context.get_execution_cost().mem_op_base_cost.max(
                    invoke_context
                        .get_execution_cost()
                        .sha256_byte_cost
                        .saturating_mul((bytes1.len() + bytes2.len()) as u64 / 2),
                ))
                * 4,
        );

        let result =
            SyscallHash::<Sha256Hasher>::rust(&mut invoke_context, ro_va, ro_len, rw_va, 0, 0);
        result.unwrap();

        let hash_local = hashv(&[bytes1.as_ref(), bytes2.as_ref()]).to_bytes();
        assert_eq!(hash_result, hash_local);
        let result = SyscallHash::<Sha256Hasher>::rust(
            &mut invoke_context,
            ro_va - 1, // AccessViolation
            ro_len,
            rw_va,
            0,
            0,
        );
        assert_access_violation!(result, ro_va - 1, 32);
        let result = SyscallHash::<Sha256Hasher>::rust(
            &mut invoke_context,
            ro_va,
            ro_len + 1, // AccessViolation
            rw_va,
            0,
            0,
        );
        assert_access_violation!(result, ro_va, 48);
        let result = SyscallHash::<Sha256Hasher>::rust(
            &mut invoke_context,
            ro_va,
            ro_len,
            rw_va - 1, // AccessViolation
            0,
            0,
        );
        assert_access_violation!(result, rw_va - 1, HASH_BYTES as u64);
        let result =
            SyscallHash::<Sha256Hasher>::rust(&mut invoke_context, ro_va, ro_len, rw_va, 0, 0);
        assert_matches!(
            result,
            Result::Err(error) if error.downcast_ref::<InstructionError>().unwrap() == &InstructionError::ComputationalBudgetExceeded
        );
    }

    #[test]
    fn test_syscall_secp256k1_recover() {
        let config = Config::default();
        prepare_mockup!(invoke_context, program_id, bpf_loader::id());

        let expected_pubkey: [u8; SECP256K1_PUBLIC_KEY_LENGTH] = [
            0x42, 0xcd, 0x27, 0xe4, 0x0f, 0xdf, 0x7c, 0x97, 0x0a, 0xa2, 0xca, 0x0b, 0x88, 0x5b,
            0x96, 0x0f, 0x8b, 0x62, 0x8a, 0x41, 0xa1, 0x81, 0xe7, 0xe6, 0x8e, 0x03, 0xea, 0x0b,
            0x84, 0x20, 0x58, 0x9b, 0x32, 0x06, 0xbd, 0x66, 0x2f, 0x75, 0x65, 0xd6, 0x9d, 0xbd,
            0x1d, 0x34, 0x29, 0x6a, 0xd9, 0x35, 0x38, 0xed, 0x86, 0x9e, 0x99, 0x20, 0x43, 0xc3,
            0xeb, 0xad, 0x65, 0x50, 0xa0, 0x11, 0x6e, 0x5d,
        ];
        let hash: [u8; HASH_BYTES] = [
            0xde, 0xa5, 0x66, 0xb6, 0x94, 0x3b, 0xe0, 0xe9, 0x62, 0x53, 0xc2, 0x21, 0x5b, 0x1b,
            0xac, 0x69, 0xe7, 0xa8, 0x1e, 0xdb, 0x41, 0xc5, 0x02, 0x8b, 0x4f, 0x5c, 0x45, 0xc5,
            0x3b, 0x49, 0x54, 0xd0,
        ];
        let signature: [u8; SECP256K1_SIGNATURE_LENGTH] = [
            0x97, 0xa4, 0xee, 0x31, 0xfe, 0x82, 0x65, 0x72, 0x9f, 0x4a, 0xa6, 0x7d, 0x24, 0xd4,
            0xa7, 0x27, 0xf8, 0xc3, 0x15, 0xa4, 0xc8, 0xf9, 0x80, 0xeb, 0x4c, 0x4d, 0x4a, 0xfa,
            0x6e, 0xc9, 0x42, 0x41, 0x5d, 0x10, 0xd9, 0xc2, 0x8a, 0x90, 0xe9, 0x92, 0x9c, 0x52,
            0x4b, 0x2c, 0xfb, 0x65, 0xdf, 0xbc, 0xf6, 0x8c, 0xfd, 0x68, 0xdb, 0x17, 0xf9, 0x5d,
            0x23, 0x5f, 0x96, 0xd8, 0xf0, 0x72, 0x01, 0x2d,
        ];

        let hash_va = 0x100000000;
        let signature_va = 0x200000000;
        let result_va = 0x300000000;
        let mut recovered_pubkey = [0u8; SECP256K1_PUBLIC_KEY_LENGTH];
        let memory_mapping = unsafe {
            MemoryMapping::new(
                vec![
                    MemoryRegion::new(&raw const hash, hash_va),
                    MemoryRegion::new(&raw const signature, signature_va),
                    MemoryRegion::new(bytes_of_slice_mut(&mut recovered_pubkey), result_va),
                ],
                &config,
                SBPFVersion::V3,
            )
            .unwrap()
        };
        invoke_context
            .memory_contexts
            .mock_set_mapping_abi_v1(memory_mapping);

        let cost = invoke_context.get_execution_cost().secp256k1_recover_cost;
        invoke_context.mock_set_remaining(2 * cost);

        let result = SyscallSecp256k1Recover::rust(
            &mut invoke_context,
            hash_va,
            1,
            signature_va,
            result_va,
            0,
        );

        assert_eq!(0, result.unwrap());
        assert_eq!(recovered_pubkey, expected_pubkey);
    }

    #[test]
    fn test_syscall_secp256k1_recover_allows_malleable_signatures() {
        let config = Config::default();
        prepare_mockup!(invoke_context, program_id, bpf_loader::id());

        let message_hash = {
            let mut hasher = keccak::Hasher::default();
            hasher.hash(b"hello world");
            hasher.result()
        };
        let expected_pubkey: [u8; SECP256K1_PUBLIC_KEY_LENGTH] = [
            0x9B, 0xEE, 0x7C, 0x18, 0x34, 0xE0, 0x18, 0x21, 0x7B, 0x40, 0x14, 0x9B, 0x84, 0x2E,
            0xFA, 0x80, 0x96, 0x00, 0x1A, 0x9B, 0x17, 0x88, 0x01, 0x80, 0xA8, 0x46, 0x99, 0x09,
            0xE9, 0xC4, 0x73, 0x6E, 0x39, 0x0B, 0x94, 0x00, 0x97, 0x68, 0xC2, 0x28, 0xB5, 0x55,
            0xD3, 0x0C, 0x0C, 0x42, 0x43, 0xC1, 0xEE, 0xA5, 0x0D, 0xC0, 0x48, 0x62, 0xD3, 0xAE,
            0xB0, 0x3D, 0xA2, 0x20, 0xAC, 0x11, 0x85, 0xEE,
        ];
        let signature_bytes: [u8; SECP256K1_SIGNATURE_LENGTH] = [
            0x93, 0x92, 0xC4, 0x6C, 0x42, 0xF6, 0x31, 0x73, 0x81, 0xD4, 0xB2, 0x44, 0xE9, 0x2F,
            0xFC, 0xE3, 0xF4, 0x57, 0xDD, 0x50, 0xB3, 0xA5, 0x20, 0x26, 0x3B, 0xE7, 0xEF, 0x8A,
            0xB0, 0x69, 0xBB, 0xDE, 0x2F, 0x90, 0x12, 0x93, 0xD7, 0x3F, 0xA0, 0x29, 0x0C, 0x46,
            0x4B, 0x97, 0xC5, 0x00, 0xAD, 0xEA, 0x6A, 0x64, 0x4D, 0xC3, 0x8D, 0x25, 0x24, 0xEF,
            0x97, 0x6D, 0xC6, 0xD7, 0x1D, 0x9F, 0x5A, 0x26,
        ];

        // The same signature with `s` negated (`n - s`, a high-S signature),
        // which recovers the same public key with the flipped recovery id.
        let alt_signature_bytes: [u8; SECP256K1_SIGNATURE_LENGTH] = [
            0x93, 0x92, 0xC4, 0x6C, 0x42, 0xF6, 0x31, 0x73, 0x81, 0xD4, 0xB2, 0x44, 0xE9, 0x2F,
            0xFC, 0xE3, 0xF4, 0x57, 0xDD, 0x50, 0xB3, 0xA5, 0x20, 0x26, 0x3B, 0xE7, 0xEF, 0x8A,
            0xB0, 0x69, 0xBB, 0xDE, 0xD0, 0x6F, 0xED, 0x6C, 0x28, 0xC0, 0x5F, 0xD6, 0xF3, 0xB9,
            0xB4, 0x68, 0x3A, 0xFF, 0x52, 0x14, 0x50, 0x4A, 0x8F, 0x23, 0x22, 0x23, 0x7B, 0x4C,
            0x28, 0x64, 0x97, 0xB5, 0xB2, 0x96, 0xE7, 0x1B,
        ];
        let alt_recovery_id: u8 = 1;

        let hash_va = 0x100000000;
        let signature_va = 0x200000000;
        let alt_signature_va = 0x300000000;
        let result_va = 0x400000000;
        let alt_result_va = 0x500000000;
        let mut recovered_pubkey = [0u8; SECP256K1_PUBLIC_KEY_LENGTH];
        let mut alt_recovered_pubkey = [0u8; SECP256K1_PUBLIC_KEY_LENGTH];
        let memory_mapping = unsafe {
            MemoryMapping::new(
                vec![
                    MemoryRegion::new(bytes_of_slice(message_hash.as_ref()), hash_va),
                    MemoryRegion::new(&raw const signature_bytes, signature_va),
                    MemoryRegion::new(&raw const alt_signature_bytes, alt_signature_va),
                    MemoryRegion::new(bytes_of_slice_mut(&mut recovered_pubkey), result_va),
                    MemoryRegion::new(bytes_of_slice_mut(&mut alt_recovered_pubkey), alt_result_va),
                ],
                &config,
                SBPFVersion::V3,
            )
            .unwrap()
        };
        invoke_context
            .memory_contexts
            .mock_set_mapping_abi_v1(memory_mapping);

        let cost = invoke_context.get_execution_cost().secp256k1_recover_cost;
        invoke_context.mock_set_remaining(3 * cost);

        let result = SyscallSecp256k1Recover::rust(
            &mut invoke_context,
            hash_va,
            0,
            signature_va,
            result_va,
            0,
        );
        assert_eq!(0, result.unwrap());
        assert_eq!(recovered_pubkey, expected_pubkey);

        let result = SyscallSecp256k1Recover::rust(
            &mut invoke_context,
            hash_va,
            alt_recovery_id.into(),
            alt_signature_va,
            alt_result_va,
            0,
        );
        assert_eq!(0, result.unwrap());
        assert_eq!(alt_recovered_pubkey, expected_pubkey);
    }

    // Known answers from the `libsecp256k1` backend the syscall used before
    // switching to `k256`: successful recovery with every recovery id
    // (including the x-reduced ids 2 and 3), the error codes for invalid
    // recovery ids and signatures, and that a bad recovery id is reported
    // before a bad signature.
    #[test]
    fn test_syscall_secp256k1_recover_known_answers() {
        const ORDER: [u8; 32] = [
            0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
            0xff, 0xfe, 0xba, 0xae, 0xdc, 0xe6, 0xaf, 0x48, 0xa0, 0x3b, 0xbf, 0xd2, 0x5e, 0x8c,
            0xd0, 0x36, 0x41, 0x41,
        ];
        const HASH: [u8; HASH_BYTES] = [
            0xce, 0x1a, 0x06, 0x90, 0x25, 0x3f, 0xd3, 0xc0, 0xc4, 0x24, 0x5b, 0x97, 0x32, 0x08,
            0x97, 0x51, 0x9d, 0xbf, 0x88, 0x27, 0x50, 0xd7, 0x71, 0x74, 0x7e, 0x39, 0x47, 0xf4,
            0x26, 0xf0, 0xf6, 0x68,
        ];
        // `r` is small enough that `r + n` is below the field modulus, and `s`
        // is high, so all four recovery ids recover a public key.
        const SIGNATURE: [u8; SECP256K1_SIGNATURE_LENGTH] = [
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x91, 0x8b, 0x27, 0x2d, 0xdb, 0xa4, 0x1b, 0x04, 0xe2, 0x77, 0x06, 0x34,
            0x65, 0x3b, 0x7e, 0x33, 0xf4, 0x87, 0x5a, 0x0c, 0x5a, 0x25, 0xd4, 0x86, 0xc7, 0x58,
            0x41, 0xf5, 0xb1, 0xb2, 0x33, 0x77, 0xd9, 0xee, 0x6c, 0x23, 0xea, 0xe6, 0x6f, 0xf4,
            0xc2, 0x2b, 0x02, 0x58, 0x9d, 0x33, 0xa6, 0xc0,
        ];
        // The public keys recovered with recovery ids 0 through 3.
        const PUBKEYS: [[u8; SECP256K1_PUBLIC_KEY_LENGTH]; 4] = [
            [
                0x0c, 0xdf, 0xd2, 0x27, 0xa7, 0xca, 0x1d, 0xfd, 0x9f, 0x9d, 0xc1, 0x5e, 0xb2, 0x19,
                0x57, 0x55, 0x81, 0x31, 0x3e, 0x08, 0x9e, 0x08, 0x83, 0xb2, 0xcc, 0x54, 0xd8, 0x39,
                0x26, 0xf8, 0xc8, 0xe9, 0xd4, 0xc0, 0x5f, 0x0b, 0x1f, 0x05, 0x04, 0xae, 0x2c, 0xc4,
                0x8d, 0x4b, 0x78, 0x2f, 0x21, 0x9a, 0xf1, 0x0a, 0x70, 0x9f, 0xd3, 0x3c, 0xc6, 0x0f,
                0xca, 0xd4, 0x8f, 0x91, 0xe0, 0xc7, 0x3d, 0xef,
            ],
            [
                0x5f, 0x0c, 0x4d, 0x58, 0xe2, 0xf5, 0xc1, 0xdf, 0xa8, 0x15, 0x75, 0x75, 0xbb, 0xe5,
                0x30, 0xa5, 0xb9, 0x28, 0xf1, 0x1b, 0xc9, 0x52, 0x6b, 0xf2, 0xaa, 0x7d, 0x18, 0x14,
                0x83, 0xec, 0x43, 0xae, 0x1e, 0x17, 0x16, 0x0c, 0x97, 0x23, 0x8b, 0x4c, 0xd2, 0xe9,
                0xb7, 0xa6, 0x49, 0x61, 0x71, 0x65, 0xce, 0xa1, 0x7e, 0x2f, 0x58, 0x92, 0x45, 0x2d,
                0xed, 0x61, 0xe8, 0xfc, 0xa5, 0x16, 0x28, 0x91,
            ],
            [
                0xe3, 0x57, 0x1a, 0xd9, 0x07, 0xaf, 0x09, 0x58, 0xc5, 0x75, 0xa1, 0xea, 0x05, 0x04,
                0x90, 0x05, 0xbf, 0x7c, 0x66, 0xce, 0xea, 0x74, 0x7c, 0x20, 0x88, 0xd3, 0xd6, 0xb0,
                0x3e, 0x4c, 0xc3, 0x4d, 0x68, 0x32, 0xd1, 0x1a, 0x49, 0xee, 0xb6, 0x36, 0xb8, 0x81,
                0x0d, 0xfa, 0xd2, 0x21, 0x4d, 0x09, 0xe4, 0x43, 0x51, 0xe2, 0x64, 0x50, 0x2b, 0x69,
                0x42, 0xe7, 0xc1, 0x6d, 0x45, 0x23, 0x60, 0xc7,
            ],
            [
                0x2d, 0x57, 0xc6, 0x61, 0xb5, 0x2d, 0xc4, 0x28, 0x56, 0x77, 0xee, 0xd5, 0xfe, 0x1c,
                0x22, 0x9c, 0x77, 0xc4, 0x16, 0x10, 0x16, 0xca, 0x48, 0xa8, 0xec, 0xe0, 0x8d, 0x04,
                0x70, 0xa4, 0xd8, 0xb4, 0x8f, 0x78, 0xf7, 0x12, 0x58, 0xcf, 0xed, 0x4c, 0xd9, 0xc8,
                0xb2, 0x7d, 0x2f, 0xee, 0x47, 0x2e, 0xb1, 0x87, 0x1d, 0x94, 0xc1, 0x5b, 0x5e, 0xba,
                0xa9, 0x5d, 0x60, 0xe0, 0xbf, 0x6a, 0x5a, 0x8e,
            ],
        ];

        // The valid signature followed by ones with `r` or `s` set to zero,
        // the curve order or all ones.
        let mut signatures = vec![SIGNATURE];
        for half in [0..32, 32..64] {
            for value in [[0u8; 32], ORDER, [0xff; 32]] {
                let mut signature = SIGNATURE;
                signature[half.clone()].copy_from_slice(&value);
                signatures.push(signature);
            }
        }

        let config = Config::default();
        prepare_mockup!(invoke_context, program_id, bpf_loader::id());
        let hash = HASH;
        let hash_va = 0x100000000;
        let signatures_va = 0x200000000;
        let result_va = 0x300000000;
        let mut recovered_pubkey = [0u8; SECP256K1_PUBLIC_KEY_LENGTH];
        let memory_mapping = unsafe {
            MemoryMapping::new(
                vec![
                    MemoryRegion::new(&raw const hash, hash_va),
                    MemoryRegion::new(bytes_of_slice(signatures.as_flattened()), signatures_va),
                    MemoryRegion::new(bytes_of_slice_mut(&mut recovered_pubkey), result_va),
                ],
                &config,
                SBPFVersion::V3,
            )
            .unwrap()
        };
        invoke_context
            .memory_contexts
            .mock_set_mapping_abi_v1(memory_mapping);
        let cost = invoke_context.get_execution_cost().secp256k1_recover_cost;
        invoke_context.mock_set_remaining(100 * cost);

        let mut recover = |signature_index: usize, recovery_id: u64| {
            SyscallSecp256k1Recover::rust(
                &mut invoke_context,
                hash_va,
                recovery_id,
                signatures_va + (signature_index * SECP256K1_SIGNATURE_LENGTH) as u64,
                result_va,
                0,
            )
            .unwrap()
        };

        for (recovery_id, expected_pubkey) in PUBKEYS.iter().enumerate() {
            assert_eq!(recover(0, recovery_id as u64), SUCCESS);
            assert_eq!(&recovered_pubkey, expected_pubkey);
        }

        let invalid_recovery_id = u64::from(Secp256k1RecoverError::InvalidRecoveryId);
        let invalid_signature = u64::from(Secp256k1RecoverError::InvalidSignature);
        for signature_index in 0..signatures.len() {
            // Recovery ids of 4 and above, including ones that don't fit in a
            // `u8`, are rejected before the signature is looked at.
            for recovery_id in [4, 5, 255, 256, u64::MAX] {
                assert_eq!(
                    recover(signature_index, recovery_id),
                    invalid_recovery_id,
                    "signature {signature_index} recovery id {recovery_id}",
                );
            }
            if signature_index > 0 {
                for recovery_id in 0..4 {
                    assert_eq!(
                        recover(signature_index, recovery_id),
                        invalid_signature,
                        "signature {signature_index} recovery id {recovery_id}",
                    );
                }
            }
        }
    }

    #[test]
    fn test_syscall_edwards_curve_point_validation() {
        use solana_curve25519::curve_syscall_traits::CURVE25519_EDWARDS;

        let config = Config::default();
        prepare_mockup!(invoke_context, program_id, bpf_loader::id());

        let valid_bytes: [u8; 32] = [
            201, 179, 241, 122, 180, 185, 239, 50, 183, 52, 221, 0, 153, 195, 43, 18, 22, 38, 187,
            206, 179, 192, 210, 58, 53, 45, 150, 98, 89, 17, 158, 11,
        ];
        let valid_bytes_va = 0x100000000;

        let invalid_bytes: [u8; 32] = [
            120, 140, 152, 233, 41, 227, 203, 27, 87, 115, 25, 251, 219, 5, 84, 148, 117, 38, 84,
            60, 87, 144, 161, 146, 42, 34, 91, 155, 158, 189, 121, 79,
        ];
        let invalid_bytes_va = 0x200000000;

        let memory_mapping = unsafe {
            MemoryMapping::new(
                vec![
                    MemoryRegion::new(&raw const valid_bytes, valid_bytes_va),
                    MemoryRegion::new(&raw const invalid_bytes, invalid_bytes_va),
                ],
                &config,
                SBPFVersion::V3,
            )
            .unwrap()
        };

        invoke_context
            .memory_contexts
            .mock_set_mapping_abi_v1(memory_mapping);
        invoke_context.mock_set_remaining(
            (invoke_context
                .get_execution_cost()
                .curve25519_edwards_validate_point_cost)
                * 2,
        );

        let result = SyscallCurvePointValidation::rust(
            &mut invoke_context,
            CURVE25519_EDWARDS,
            valid_bytes_va,
            0,
            0,
            0,
        );
        assert_eq!(0, result.unwrap());

        let result = SyscallCurvePointValidation::rust(
            &mut invoke_context,
            CURVE25519_EDWARDS,
            invalid_bytes_va,
            0,
            0,
            0,
        );
        assert_eq!(1, result.unwrap());

        let result = SyscallCurvePointValidation::rust(
            &mut invoke_context,
            CURVE25519_EDWARDS,
            valid_bytes_va,
            0,
            0,
            0,
        );
        assert_matches!(
            result,
            Result::Err(error) if error.downcast_ref::<InstructionError>().unwrap() == &InstructionError::ComputationalBudgetExceeded
        );
    }

    #[test]
    fn test_syscall_ristretto_curve_point_validation() {
        use solana_curve25519::curve_syscall_traits::CURVE25519_RISTRETTO;

        let config = Config::default();
        prepare_mockup!(invoke_context, program_id, bpf_loader::id());

        let valid_bytes: [u8; 32] = [
            226, 242, 174, 10, 106, 188, 78, 113, 168, 132, 169, 97, 197, 0, 81, 95, 88, 227, 11,
            106, 165, 130, 221, 141, 182, 166, 89, 69, 224, 141, 45, 118,
        ];
        let valid_bytes_va = 0x100000000;

        let invalid_bytes: [u8; 32] = [
            120, 140, 152, 233, 41, 227, 203, 27, 87, 115, 25, 251, 219, 5, 84, 148, 117, 38, 84,
            60, 87, 144, 161, 146, 42, 34, 91, 155, 158, 189, 121, 79,
        ];
        let invalid_bytes_va = 0x200000000;

        let memory_mapping = unsafe {
            MemoryMapping::new(
                vec![
                    MemoryRegion::new(&raw const valid_bytes, valid_bytes_va),
                    MemoryRegion::new(&raw const invalid_bytes, invalid_bytes_va),
                ],
                &config,
                SBPFVersion::V3,
            )
            .unwrap()
        };

        invoke_context
            .memory_contexts
            .mock_set_mapping_abi_v1(memory_mapping);
        invoke_context.mock_set_remaining(
            (invoke_context
                .get_execution_cost()
                .curve25519_ristretto_validate_point_cost)
                * 2,
        );

        let result = SyscallCurvePointValidation::rust(
            &mut invoke_context,
            CURVE25519_RISTRETTO,
            valid_bytes_va,
            0,
            0,
            0,
        );
        assert_eq!(0, result.unwrap());

        let result = SyscallCurvePointValidation::rust(
            &mut invoke_context,
            CURVE25519_RISTRETTO,
            invalid_bytes_va,
            0,
            0,
            0,
        );
        assert_eq!(1, result.unwrap());

        let result = SyscallCurvePointValidation::rust(
            &mut invoke_context,
            CURVE25519_RISTRETTO,
            valid_bytes_va,
            0,
            0,
            0,
        );
        assert_matches!(
            result,
            Result::Err(error) if error.downcast_ref::<InstructionError>().unwrap() == &InstructionError::ComputationalBudgetExceeded
        );
    }

    #[test]
    fn test_syscall_edwards_curve_group_ops() {
        use solana_curve25519::curve_syscall_traits::{ADD, CURVE25519_EDWARDS, MUL, SUB};

        let config = Config::default();
        prepare_mockup!(invoke_context, program_id, bpf_loader::id());

        let left_point: [u8; 32] = [
            33, 124, 71, 170, 117, 69, 151, 247, 59, 12, 95, 125, 133, 166, 64, 5, 2, 27, 90, 27,
            200, 167, 59, 164, 52, 54, 52, 200, 29, 13, 34, 213,
        ];
        let left_point_va = 0x100000000;
        let right_point: [u8; 32] = [
            70, 222, 137, 221, 253, 204, 71, 51, 78, 8, 124, 1, 67, 200, 102, 225, 122, 228, 111,
            183, 129, 14, 131, 210, 212, 95, 109, 246, 55, 10, 159, 91,
        ];
        let right_point_va = 0x200000000;
        let scalar: [u8; 32] = [
            254, 198, 23, 138, 67, 243, 184, 110, 236, 115, 236, 205, 205, 215, 79, 114, 45, 250,
            78, 137, 3, 107, 136, 237, 49, 126, 117, 223, 37, 191, 88, 6,
        ];
        let scalar_va = 0x300000000;
        let invalid_point: [u8; 32] = [
            120, 140, 152, 233, 41, 227, 203, 27, 87, 115, 25, 251, 219, 5, 84, 148, 117, 38, 84,
            60, 87, 144, 161, 146, 42, 34, 91, 155, 158, 189, 121, 79,
        ];
        let invalid_point_va = 0x400000000;
        let mut result_point: [u8; 32] = [0; 32];
        let result_point_va = 0x500000000;

        let memory_mapping = unsafe {
            MemoryMapping::new(
                vec![
                    MemoryRegion::new(bytes_of_slice(&left_point), left_point_va),
                    MemoryRegion::new(bytes_of_slice(&right_point), right_point_va),
                    MemoryRegion::new(bytes_of_slice(&scalar), scalar_va),
                    MemoryRegion::new(bytes_of_slice(&invalid_point), invalid_point_va),
                    MemoryRegion::new(bytes_of_slice_mut(&mut result_point), result_point_va),
                ],
                &config,
                SBPFVersion::V3,
            )
            .unwrap()
        };

        invoke_context
            .memory_contexts
            .mock_set_mapping_abi_v1(memory_mapping);
        invoke_context.mock_set_remaining(
            (invoke_context
                .get_execution_cost()
                .curve25519_edwards_add_cost
                + invoke_context
                    .get_execution_cost()
                    .curve25519_edwards_subtract_cost
                + invoke_context
                    .get_execution_cost()
                    .curve25519_edwards_multiply_cost)
                * 2,
        );

        let result = SyscallCurveGroupOps::rust(
            &mut invoke_context,
            CURVE25519_EDWARDS,
            ADD,
            left_point_va,
            right_point_va,
            result_point_va,
        );

        assert_eq!(0, result.unwrap());
        let expected_sum = [
            7, 251, 187, 86, 186, 232, 57, 242, 193, 236, 49, 200, 90, 29, 254, 82, 46, 80, 83, 70,
            244, 153, 23, 156, 2, 138, 207, 51, 165, 38, 200, 85,
        ];
        assert_eq!(expected_sum, result_point);

        let result = SyscallCurveGroupOps::rust(
            &mut invoke_context,
            CURVE25519_EDWARDS,
            ADD,
            invalid_point_va,
            right_point_va,
            result_point_va,
        );
        assert_eq!(1, result.unwrap());

        let result = SyscallCurveGroupOps::rust(
            &mut invoke_context,
            CURVE25519_EDWARDS,
            SUB,
            left_point_va,
            right_point_va,
            result_point_va,
        );

        assert_eq!(0, result.unwrap());
        let expected_difference = [
            60, 87, 90, 68, 232, 25, 7, 172, 247, 120, 158, 104, 52, 127, 94, 244, 5, 79, 253, 15,
            48, 69, 82, 134, 155, 70, 188, 81, 108, 95, 212, 9,
        ];
        assert_eq!(expected_difference, result_point);

        let result = SyscallCurveGroupOps::rust(
            &mut invoke_context,
            CURVE25519_EDWARDS,
            SUB,
            invalid_point_va,
            right_point_va,
            result_point_va,
        );
        assert_eq!(1, result.unwrap());

        let result = SyscallCurveGroupOps::rust(
            &mut invoke_context,
            CURVE25519_EDWARDS,
            MUL,
            scalar_va,
            right_point_va,
            result_point_va,
        );

        result.unwrap();
        let expected_product = [
            64, 150, 40, 55, 80, 49, 217, 209, 105, 229, 181, 65, 241, 68, 2, 106, 220, 234, 211,
            71, 159, 76, 156, 114, 242, 68, 147, 31, 243, 211, 191, 124,
        ];
        assert_eq!(expected_product, result_point);

        let result = SyscallCurveGroupOps::rust(
            &mut invoke_context,
            CURVE25519_EDWARDS,
            MUL,
            scalar_va,
            invalid_point_va,
            result_point_va,
        );
        assert_eq!(1, result.unwrap());

        let result = SyscallCurveGroupOps::rust(
            &mut invoke_context,
            CURVE25519_EDWARDS,
            MUL,
            scalar_va,
            invalid_point_va,
            result_point_va,
        );
        assert_matches!(
            result,
            Result::Err(error) if error.downcast_ref::<InstructionError>().unwrap() == &InstructionError::ComputationalBudgetExceeded
        );
    }

    #[test]
    fn test_syscall_ristretto_curve_group_ops() {
        use solana_curve25519::curve_syscall_traits::{ADD, CURVE25519_RISTRETTO, MUL, SUB};

        let config = Config::default();
        prepare_mockup!(invoke_context, program_id, bpf_loader::id());

        let left_point: [u8; 32] = [
            208, 165, 125, 204, 2, 100, 218, 17, 170, 194, 23, 9, 102, 156, 134, 136, 217, 190, 98,
            34, 183, 194, 228, 153, 92, 11, 108, 103, 28, 57, 88, 15,
        ];
        let left_point_va = 0x100000000;
        let right_point: [u8; 32] = [
            208, 241, 72, 163, 73, 53, 32, 174, 54, 194, 71, 8, 70, 181, 244, 199, 93, 147, 99,
            231, 162, 127, 25, 40, 39, 19, 140, 132, 112, 212, 145, 108,
        ];
        let right_point_va = 0x200000000;
        let scalar: [u8; 32] = [
            254, 198, 23, 138, 67, 243, 184, 110, 236, 115, 236, 205, 205, 215, 79, 114, 45, 250,
            78, 137, 3, 107, 136, 237, 49, 126, 117, 223, 37, 191, 88, 6,
        ];
        let scalar_va = 0x300000000;
        let invalid_point: [u8; 32] = [
            120, 140, 152, 233, 41, 227, 203, 27, 87, 115, 25, 251, 219, 5, 84, 148, 117, 38, 84,
            60, 87, 144, 161, 146, 42, 34, 91, 155, 158, 189, 121, 79,
        ];
        let invalid_point_va = 0x400000000;
        let mut result_point: [u8; 32] = [0; 32];
        let result_point_va = 0x500000000;

        let memory_mapping = unsafe {
            MemoryMapping::new(
                vec![
                    MemoryRegion::new(bytes_of_slice(&left_point), left_point_va),
                    MemoryRegion::new(bytes_of_slice(&right_point), right_point_va),
                    MemoryRegion::new(bytes_of_slice(&scalar), scalar_va),
                    MemoryRegion::new(bytes_of_slice(&invalid_point), invalid_point_va),
                    MemoryRegion::new(bytes_of_slice_mut(&mut result_point), result_point_va),
                ],
                &config,
                SBPFVersion::V3,
            )
            .unwrap()
        };

        invoke_context
            .memory_contexts
            .mock_set_mapping_abi_v1(memory_mapping);
        invoke_context.mock_set_remaining(
            (invoke_context
                .get_execution_cost()
                .curve25519_ristretto_add_cost
                + invoke_context
                    .get_execution_cost()
                    .curve25519_ristretto_subtract_cost
                + invoke_context
                    .get_execution_cost()
                    .curve25519_ristretto_multiply_cost)
                * 2,
        );

        let result = SyscallCurveGroupOps::rust(
            &mut invoke_context,
            CURVE25519_RISTRETTO,
            ADD,
            left_point_va,
            right_point_va,
            result_point_va,
        );

        assert_eq!(0, result.unwrap());
        let expected_sum = [
            78, 173, 9, 241, 180, 224, 31, 107, 176, 210, 144, 240, 118, 73, 70, 191, 128, 119,
            141, 113, 125, 215, 161, 71, 49, 176, 87, 38, 180, 177, 39, 78,
        ];
        assert_eq!(expected_sum, result_point);

        let result = SyscallCurveGroupOps::rust(
            &mut invoke_context,
            CURVE25519_RISTRETTO,
            ADD,
            invalid_point_va,
            right_point_va,
            result_point_va,
        );
        assert_eq!(1, result.unwrap());

        let result = SyscallCurveGroupOps::rust(
            &mut invoke_context,
            CURVE25519_RISTRETTO,
            SUB,
            left_point_va,
            right_point_va,
            result_point_va,
        );

        assert_eq!(0, result.unwrap());
        let expected_difference = [
            150, 72, 222, 61, 148, 79, 96, 130, 151, 176, 29, 217, 231, 211, 0, 215, 76, 86, 212,
            146, 110, 128, 24, 151, 187, 144, 108, 233, 221, 208, 157, 52,
        ];
        assert_eq!(expected_difference, result_point);

        let result = SyscallCurveGroupOps::rust(
            &mut invoke_context,
            CURVE25519_RISTRETTO,
            SUB,
            invalid_point_va,
            right_point_va,
            result_point_va,
        );

        assert_eq!(1, result.unwrap());

        let result = SyscallCurveGroupOps::rust(
            &mut invoke_context,
            CURVE25519_RISTRETTO,
            MUL,
            scalar_va,
            right_point_va,
            result_point_va,
        );

        result.unwrap();
        let expected_product = [
            4, 16, 46, 2, 53, 151, 201, 133, 117, 149, 232, 164, 119, 109, 136, 20, 153, 24, 124,
            21, 101, 124, 80, 19, 119, 100, 77, 108, 65, 187, 228, 5,
        ];
        assert_eq!(expected_product, result_point);

        let result = SyscallCurveGroupOps::rust(
            &mut invoke_context,
            CURVE25519_RISTRETTO,
            MUL,
            scalar_va,
            invalid_point_va,
            result_point_va,
        );

        assert_eq!(1, result.unwrap());

        let result = SyscallCurveGroupOps::rust(
            &mut invoke_context,
            CURVE25519_RISTRETTO,
            MUL,
            scalar_va,
            invalid_point_va,
            result_point_va,
        );
        assert_matches!(
            result,
            Result::Err(error) if error.downcast_ref::<InstructionError>().unwrap() == &InstructionError::ComputationalBudgetExceeded
        );
    }

    #[test]
    fn test_syscall_multiscalar_multiplication() {
        use solana_curve25519::curve_syscall_traits::{CURVE25519_EDWARDS, CURVE25519_RISTRETTO};

        let config = Config::default();
        prepare_mockup!(invoke_context, program_id, bpf_loader::id());

        let scalar_a: [u8; 32] = [
            254, 198, 23, 138, 67, 243, 184, 110, 236, 115, 236, 205, 205, 215, 79, 114, 45, 250,
            78, 137, 3, 107, 136, 237, 49, 126, 117, 223, 37, 191, 88, 6,
        ];
        let scalar_b: [u8; 32] = [
            254, 198, 23, 138, 67, 243, 184, 110, 236, 115, 236, 205, 205, 215, 79, 114, 45, 250,
            78, 137, 3, 107, 136, 237, 49, 126, 117, 223, 37, 191, 88, 6,
        ];

        let scalars = [scalar_a, scalar_b];
        let scalars_va = 0x100000000;

        let edwards_point_x: [u8; 32] = [
            252, 31, 230, 46, 173, 95, 144, 148, 158, 157, 63, 10, 8, 68, 58, 176, 142, 192, 168,
            53, 61, 105, 194, 166, 43, 56, 246, 236, 28, 146, 114, 133,
        ];
        let edwards_point_y: [u8; 32] = [
            10, 111, 8, 236, 97, 189, 124, 69, 89, 176, 222, 39, 199, 253, 111, 11, 248, 186, 128,
            90, 120, 128, 248, 210, 232, 183, 93, 104, 111, 150, 7, 241,
        ];
        let edwards_points = [edwards_point_x, edwards_point_y];
        let edwards_points_va = 0x200000000;

        let ristretto_point_x: [u8; 32] = [
            130, 35, 97, 25, 18, 199, 33, 239, 85, 143, 119, 111, 49, 51, 224, 40, 167, 185, 240,
            179, 25, 194, 213, 41, 14, 155, 104, 18, 181, 197, 15, 112,
        ];
        let ristretto_point_y: [u8; 32] = [
            152, 156, 155, 197, 152, 232, 92, 206, 219, 159, 193, 134, 121, 128, 139, 36, 56, 191,
            51, 143, 72, 204, 87, 76, 110, 124, 101, 96, 238, 158, 42, 108,
        ];
        let ristretto_points = [ristretto_point_x, ristretto_point_y];
        let ristretto_points_va = 0x300000000;

        let mut result_point: [u8; 32] = [0; 32];
        let result_point_va = 0x400000000;

        let memory_mapping = unsafe {
            MemoryMapping::new(
                vec![
                    MemoryRegion::new(bytes_of_slice(&scalars), scalars_va),
                    MemoryRegion::new(bytes_of_slice(&edwards_points), edwards_points_va),
                    MemoryRegion::new(bytes_of_slice(&ristretto_points), ristretto_points_va),
                    MemoryRegion::new(bytes_of_slice_mut(&mut result_point), result_point_va),
                ],
                &config,
                SBPFVersion::V3,
            )
            .unwrap()
        };

        invoke_context
            .memory_contexts
            .mock_set_mapping_abi_v1(memory_mapping);
        invoke_context.mock_set_remaining(
            invoke_context
                .get_execution_cost()
                .curve25519_edwards_msm_base_cost
                + invoke_context
                    .get_execution_cost()
                    .curve25519_edwards_msm_incremental_cost
                + invoke_context
                    .get_execution_cost()
                    .curve25519_ristretto_msm_base_cost
                + invoke_context
                    .get_execution_cost()
                    .curve25519_ristretto_msm_incremental_cost,
        );

        let result = SyscallCurveMultiscalarMultiplication::rust(
            &mut invoke_context,
            CURVE25519_EDWARDS,
            scalars_va,
            edwards_points_va,
            2,
            result_point_va,
        );

        assert_eq!(0, result.unwrap());
        let expected_product = [
            30, 174, 168, 34, 160, 70, 63, 166, 236, 18, 74, 144, 185, 222, 208, 243, 5, 54, 223,
            172, 185, 75, 244, 26, 70, 18, 248, 46, 207, 184, 235, 60,
        ];
        assert_eq!(expected_product, result_point);

        let result = SyscallCurveMultiscalarMultiplication::rust(
            &mut invoke_context,
            CURVE25519_RISTRETTO,
            scalars_va,
            ristretto_points_va,
            2,
            result_point_va,
        );

        assert_eq!(0, result.unwrap());
        let expected_product = [
            78, 120, 86, 111, 152, 64, 146, 84, 14, 236, 77, 147, 237, 190, 251, 241, 136, 167, 21,
            94, 84, 118, 92, 140, 120, 81, 30, 246, 173, 140, 195, 86,
        ];
        assert_eq!(expected_product, result_point);
    }

    #[test]
    fn test_syscall_multiscalar_multiplication_maximum_length_exceeded() {
        use solana_curve25519::curve_syscall_traits::{CURVE25519_EDWARDS, CURVE25519_RISTRETTO};

        let config = Config::default();
        prepare_mockup!(invoke_context, program_id, bpf_loader::id());

        let scalar: [u8; 32] = [
            254, 198, 23, 138, 67, 243, 184, 110, 236, 115, 236, 205, 205, 215, 79, 114, 45, 250,
            78, 137, 3, 107, 136, 237, 49, 126, 117, 223, 37, 191, 88, 6,
        ];
        let scalars = [scalar; 513];
        let scalars_va = 0x100000000;

        let edwards_point: [u8; 32] = [
            252, 31, 230, 46, 173, 95, 144, 148, 158, 157, 63, 10, 8, 68, 58, 176, 142, 192, 168,
            53, 61, 105, 194, 166, 43, 56, 246, 236, 28, 146, 114, 133,
        ];
        let edwards_points = [edwards_point; 513];
        let edwards_points_va = 0x200000000;

        let ristretto_point: [u8; 32] = [
            130, 35, 97, 25, 18, 199, 33, 239, 85, 143, 119, 111, 49, 51, 224, 40, 167, 185, 240,
            179, 25, 194, 213, 41, 14, 155, 104, 18, 181, 197, 15, 112,
        ];
        let ristretto_points = [ristretto_point; 513];
        let ristretto_points_va = 0x300000000;

        let mut result_point: [u8; 32] = [0; 32];
        let result_point_va = 0x400000000;

        let memory_mapping = unsafe {
            MemoryMapping::new(
                vec![
                    MemoryRegion::new(bytes_of_slice(&scalars), scalars_va),
                    MemoryRegion::new(bytes_of_slice(&edwards_points), edwards_points_va),
                    MemoryRegion::new(bytes_of_slice(&ristretto_points), ristretto_points_va),
                    MemoryRegion::new(bytes_of_slice_mut(&mut result_point), result_point_va),
                ],
                &config,
                SBPFVersion::V3,
            )
            .unwrap()
        };

        // test Edwards
        invoke_context
            .memory_contexts
            .mock_set_mapping_abi_v1(memory_mapping);
        invoke_context.mock_set_remaining(500_000);
        let result = SyscallCurveMultiscalarMultiplication::rust(
            &mut invoke_context,
            CURVE25519_EDWARDS,
            scalars_va,
            edwards_points_va,
            512, // below maximum vector length
            result_point_va,
        );

        assert_eq!(0, result.unwrap());
        let expected_product = [
            20, 146, 226, 37, 22, 61, 86, 249, 208, 40, 38, 11, 126, 101, 10, 82, 81, 77, 88, 209,
            15, 76, 82, 251, 180, 133, 84, 243, 162, 0, 11, 145,
        ];
        assert_eq!(expected_product, result_point);

        invoke_context.mock_set_remaining(500_000);
        let result = SyscallCurveMultiscalarMultiplication::rust(
            &mut invoke_context,
            CURVE25519_EDWARDS,
            scalars_va,
            edwards_points_va,
            513, // above maximum vector length
            result_point_va,
        )
        .unwrap_err()
        .downcast::<SyscallError>()
        .unwrap();

        assert_eq!(*result, SyscallError::InvalidLength);

        // test Ristretto
        invoke_context.mock_set_remaining(500_000);
        let result = SyscallCurveMultiscalarMultiplication::rust(
            &mut invoke_context,
            CURVE25519_RISTRETTO,
            scalars_va,
            ristretto_points_va,
            512, // below maximum vector length
            result_point_va,
        );

        assert_eq!(0, result.unwrap());
        let expected_product = [
            146, 224, 127, 193, 252, 64, 196, 181, 246, 104, 27, 116, 183, 52, 200, 239, 2, 108,
            21, 27, 97, 44, 95, 65, 26, 218, 223, 39, 197, 132, 51, 49,
        ];
        assert_eq!(expected_product, result_point);

        invoke_context.mock_set_remaining(500_000);
        let result = SyscallCurveMultiscalarMultiplication::rust(
            &mut invoke_context,
            CURVE25519_RISTRETTO,
            scalars_va,
            ristretto_points_va,
            513, // above maximum vector length
            result_point_va,
        )
        .unwrap_err()
        .downcast::<SyscallError>()
        .unwrap();

        assert_eq!(*result, SyscallError::InvalidLength);
    }

    fn create_filled_type<T: Default>(zero_init: bool) -> T {
        let mut val = T::default();
        let p = &mut val as *mut _ as *mut u8;
        for i in 0..(size_of::<T>() as isize) {
            unsafe {
                *p.offset(i) = if zero_init { 0 } else { i as u8 };
            }
        }
        val
    }

    fn are_bytes_equal<T>(first: &T, second: &T) -> bool {
        let p_first = first as *const _ as *const u8;
        let p_second = second as *const _ as *const u8;

        for i in 0..(size_of::<T>() as isize) {
            unsafe {
                if *p_first.offset(i) != *p_second.offset(i) {
                    return false;
                }
            }
        }
        true
    }

    #[test]
    #[expect(deprecated)]
    #[expect(clippy::redundant_clone)]
    fn test_syscall_get_sysvar() {
        let config = Config::default();

        let mut src_clock = create_filled_type::<Clock>(false);
        src_clock.slot = 1;
        src_clock.epoch_start_timestamp = 2;
        src_clock.epoch = 3;
        src_clock.leader_schedule_epoch = 4;
        src_clock.unix_timestamp = 5;

        let mut src_epochschedule = create_filled_type::<EpochSchedule>(false);
        src_epochschedule.slots_per_epoch = 1;
        src_epochschedule.leader_schedule_slot_offset = 2;
        src_epochschedule.warmup = false;
        src_epochschedule.first_normal_epoch = 3;
        src_epochschedule.first_normal_slot = 4;

        let mut src_fees = create_filled_type::<Fees>(false);
        src_fees.fee_calculator = FeeCalculator {
            lamports_per_signature: 1,
        };

        let mut src_rent = create_filled_type::<Rent>(false);
        src_rent.lamports_per_byte = 1;
        src_rent.exemption_threshold = 1.0f64.to_le_bytes();
        src_rent.burn_percent = 3;

        let mut src_rewards = create_filled_type::<EpochRewards>(false);
        src_rewards.distribution_starting_block_height = 42;
        src_rewards.num_partitions = 2;
        src_rewards.parent_blockhash = Hash::new_from_array([3; 32]);
        src_rewards.total_points = 4;
        src_rewards.total_rewards = 100;
        src_rewards.distributed_rewards = 10;
        src_rewards.active = true;

        let mut src_restart = create_filled_type::<LastRestartSlot>(false);
        src_restart.last_restart_slot = 1;

        let transaction_accounts = vec![
            (
                sysvar::clock::id(),
                create_account_shared_data_for_test(&src_clock, solana_clock::SIZE),
            ),
            (
                sysvar::epoch_schedule::id(),
                create_account_shared_data_for_test(
                    &src_epochschedule,
                    solana_epoch_schedule::SIZE,
                ),
            ),
            (
                sysvar::fees::id(),
                create_account_shared_data_for_test(&src_fees, solana_sysvar::fees::SIZE),
            ),
            (
                sysvar::rent::id(),
                create_account_shared_data_for_test(&src_rent, solana_sysvar::rent::SIZE),
            ),
            (
                sysvar::epoch_rewards::id(),
                create_account_shared_data_for_test(&src_rewards, solana_epoch_rewards::SIZE),
            ),
            (
                sysvar::last_restart_slot::id(),
                create_account_shared_data_for_test(&src_restart, solana_last_restart_slot::SIZE),
            ),
        ];
        with_mock_invoke_context!(invoke_context, transaction_context, transaction_accounts);

        // Test clock sysvar
        {
            let mut got_clock_obj = Clock::default();
            let got_clock_obj_va = 0x100000000;

            let mut got_clock_buf = vec![0; solana_clock::SIZE];
            let got_clock_buf_va = 0x200000000;
            let clock_id_va = 0x300000000;
            let clock_id = Clock::id().to_bytes();

            let memory_mapping = unsafe {
                MemoryMapping::new(
                    vec![
                        MemoryRegion::new(bytes_of_mut(&mut got_clock_obj), got_clock_obj_va),
                        MemoryRegion::new(&raw mut got_clock_buf[..], got_clock_buf_va),
                        MemoryRegion::new(&raw const clock_id, clock_id_va),
                    ],
                    &config,
                    SBPFVersion::V3,
                )
                .unwrap()
            };
            invoke_context
                .memory_contexts
                .mock_set_mapping_abi_v1(memory_mapping);

            let result =
                SyscallGetClockSysvar::rust(&mut invoke_context, got_clock_obj_va, 0, 0, 0, 0);
            assert_eq!(result.unwrap(), 0);
            assert_eq!(got_clock_obj, src_clock);

            let mut clean_clock = create_filled_type::<Clock>(true);
            clean_clock.slot = src_clock.slot;
            clean_clock.epoch_start_timestamp = src_clock.epoch_start_timestamp;
            clean_clock.epoch = src_clock.epoch;
            clean_clock.leader_schedule_epoch = src_clock.leader_schedule_epoch;
            clean_clock.unix_timestamp = src_clock.unix_timestamp;
            assert!(are_bytes_equal(&got_clock_obj, &clean_clock));

            let result = SyscallGetSysvar::rust(
                &mut invoke_context,
                clock_id_va,
                got_clock_buf_va,
                0,
                solana_clock::SIZE as u64,
                0,
            );
            assert_eq!(result.unwrap(), 0);

            let clock_from_buf = wincode::deserialize::<Clock>(&got_clock_buf).unwrap();

            assert_eq!(clock_from_buf, src_clock);
            assert!(are_bytes_equal(&clock_from_buf, &clean_clock));
        }

        // Test epoch_schedule sysvar
        {
            let mut got_epochschedule_obj = EpochSchedule::default();
            let got_epochschedule_obj_va = 0x100000000;

            let mut got_epochschedule_buf = vec![0; solana_epoch_schedule::SIZE];
            let got_epochschedule_buf_va = 0x200000000;
            let epochschedule_id_va = 0x300000000;
            let epochschedule_id = EpochSchedule::id().to_bytes();

            let memory_mapping = unsafe {
                MemoryMapping::new(
                    vec![
                        MemoryRegion::new(
                            bytes_of_mut(&mut got_epochschedule_obj),
                            got_epochschedule_obj_va,
                        ),
                        MemoryRegion::new(
                            &raw mut got_epochschedule_buf[..],
                            got_epochschedule_buf_va,
                        ),
                        MemoryRegion::new(&raw const epochschedule_id, epochschedule_id_va),
                    ],
                    &config,
                    SBPFVersion::V3,
                )
                .unwrap()
            };
            invoke_context
                .memory_contexts
                .mock_set_mapping_abi_v1(memory_mapping);

            let result = SyscallGetEpochScheduleSysvar::rust(
                &mut invoke_context,
                got_epochschedule_obj_va,
                0,
                0,
                0,
                0,
            );
            assert_eq!(result.unwrap(), 0);
            assert_eq!(got_epochschedule_obj, src_epochschedule);

            let mut clean_epochschedule = create_filled_type::<EpochSchedule>(true);
            clean_epochschedule.slots_per_epoch = src_epochschedule.slots_per_epoch;
            clean_epochschedule.leader_schedule_slot_offset =
                src_epochschedule.leader_schedule_slot_offset;
            clean_epochschedule.warmup = src_epochschedule.warmup;
            clean_epochschedule.first_normal_epoch = src_epochschedule.first_normal_epoch;
            clean_epochschedule.first_normal_slot = src_epochschedule.first_normal_slot;
            assert!(are_bytes_equal(
                &got_epochschedule_obj,
                &clean_epochschedule
            ));

            let result = SyscallGetSysvar::rust(
                &mut invoke_context,
                epochschedule_id_va,
                got_epochschedule_buf_va,
                0,
                solana_epoch_schedule::SIZE as u64,
                0,
            );
            assert_eq!(result.unwrap(), 0);

            let epochschedule_from_buf =
                wincode::deserialize::<EpochSchedule>(&got_epochschedule_buf).unwrap();

            assert_eq!(epochschedule_from_buf, src_epochschedule);

            // clone is to zero the alignment padding
            assert!(are_bytes_equal(
                &epochschedule_from_buf.clone(),
                &clean_epochschedule
            ));
        }

        // Test fees sysvar
        {
            let mut got_fees = Fees::default();
            let got_fees_va = 0x100000000;

            let memory_mapping = unsafe {
                MemoryMapping::new(
                    vec![MemoryRegion::new(bytes_of_mut(&mut got_fees), got_fees_va)],
                    &config,
                    SBPFVersion::V3,
                )
                .unwrap()
            };
            invoke_context
                .memory_contexts
                .mock_set_mapping_abi_v1(memory_mapping);

            let result = SyscallGetFeesSysvar::rust(&mut invoke_context, got_fees_va, 0, 0, 0, 0);
            assert_eq!(result.unwrap(), 0);
            assert_eq!(got_fees, src_fees);

            let mut clean_fees = create_filled_type::<Fees>(true);
            clean_fees.fee_calculator = src_fees.fee_calculator;
            assert!(are_bytes_equal(&got_fees, &clean_fees));

            // fees sysvar is not accessible via sol_get_sysvar so nothing further to test
        }

        // Test rent sysvar
        {
            let mut got_rent_obj = create_filled_type::<Rent>(true);
            let got_rent_obj_va = 0x100000000;

            let mut got_rent_buf = vec![0; solana_sysvar::rent::SIZE];
            let got_rent_buf_va = 0x200000000;
            let rent_id_va = 0x300000000;
            let rent_id = Rent::id().to_bytes();

            let memory_mapping = unsafe {
                MemoryMapping::new(
                    vec![
                        MemoryRegion::new(bytes_of_mut(&mut got_rent_obj), got_rent_obj_va),
                        MemoryRegion::new(&raw mut got_rent_buf[..], got_rent_buf_va),
                        MemoryRegion::new(&raw const rent_id, rent_id_va),
                    ],
                    &config,
                    SBPFVersion::V3,
                )
                .unwrap()
            };
            invoke_context
                .memory_contexts
                .mock_set_mapping_abi_v1(memory_mapping);

            let result =
                SyscallGetRentSysvar::rust(&mut invoke_context, got_rent_obj_va, 0, 0, 0, 0);
            assert_eq!(result.unwrap(), 0);
            assert_eq!(got_rent_obj, src_rent);

            let mut clean_rent = create_filled_type::<Rent>(true);
            clean_rent.lamports_per_byte = src_rent.lamports_per_byte;
            clean_rent.exemption_threshold = src_rent.exemption_threshold;
            clean_rent.burn_percent = src_rent.burn_percent;
            assert!(are_bytes_equal(&got_rent_obj, &clean_rent));

            let result = SyscallGetSysvar::rust(
                &mut invoke_context,
                rent_id_va,
                got_rent_buf_va,
                0,
                solana_sysvar::rent::SIZE as u64,
                0,
            );
            assert_eq!(result.unwrap(), 0);

            let rent_from_buf = wincode::deserialize::<Rent>(&got_rent_buf).unwrap();

            assert_eq!(rent_from_buf, src_rent);

            // clone is to zero the alignment padding
            assert!(are_bytes_equal(&rent_from_buf.clone(), &clean_rent));
        }

        // Test epoch rewards sysvar
        {
            let mut got_rewards_obj = create_filled_type::<EpochRewards>(true);
            let got_rewards_obj_va = 0x100000000;

            let mut got_rewards_buf = vec![0; solana_epoch_rewards::SIZE];
            let got_rewards_buf_va = 0x200000000;
            let rewards_id_va = 0x300000000;
            let rewards_id = EpochRewards::id().to_bytes();

            let memory_mapping = unsafe {
                MemoryMapping::new(
                    vec![
                        MemoryRegion::new(bytes_of_mut(&mut got_rewards_obj), got_rewards_obj_va),
                        MemoryRegion::new(&raw mut got_rewards_buf[..], got_rewards_buf_va),
                        MemoryRegion::new(&raw const rewards_id, rewards_id_va),
                    ],
                    &config,
                    SBPFVersion::V3,
                )
                .unwrap()
            };
            invoke_context
                .memory_contexts
                .mock_set_mapping_abi_v1(memory_mapping);

            let result = SyscallGetEpochRewardsSysvar::rust(
                &mut invoke_context,
                got_rewards_obj_va,
                0,
                0,
                0,
                0,
            );
            assert_eq!(result.unwrap(), 0);
            assert_eq!(got_rewards_obj, src_rewards);

            let mut clean_rewards = create_filled_type::<EpochRewards>(true);
            clean_rewards.distribution_starting_block_height =
                src_rewards.distribution_starting_block_height;
            clean_rewards.num_partitions = src_rewards.num_partitions;
            clean_rewards.parent_blockhash = src_rewards.parent_blockhash;
            clean_rewards.total_points = src_rewards.total_points;
            clean_rewards.total_rewards = src_rewards.total_rewards;
            clean_rewards.distributed_rewards = src_rewards.distributed_rewards;
            clean_rewards.active = src_rewards.active;
            assert!(are_bytes_equal(&got_rewards_obj, &clean_rewards));

            let result = SyscallGetSysvar::rust(
                &mut invoke_context,
                rewards_id_va,
                got_rewards_buf_va,
                0,
                solana_epoch_rewards::SIZE as u64,
                0,
            );
            assert_eq!(result.unwrap(), 0);

            let rewards_from_buf = wincode::deserialize::<EpochRewards>(&got_rewards_buf).unwrap();

            assert_eq!(rewards_from_buf, src_rewards);

            // clone is to zero the alignment padding
            assert!(are_bytes_equal(&rewards_from_buf.clone(), &clean_rewards));
        }

        // Test last restart slot sysvar
        {
            let mut got_restart_obj = LastRestartSlot::default();
            let got_restart_obj_va = 0x100000000;

            let mut got_restart_buf = vec![0; solana_last_restart_slot::SIZE];
            let got_restart_buf_va = 0x200000000;
            let restart_id_va = 0x300000000;
            let restart_id = LastRestartSlot::id().to_bytes();

            let memory_mapping = unsafe {
                MemoryMapping::new(
                    vec![
                        MemoryRegion::new(bytes_of_mut(&mut got_restart_obj), got_restart_obj_va),
                        MemoryRegion::new(&raw mut got_restart_buf[..], got_restart_buf_va),
                        MemoryRegion::new(&raw const restart_id, restart_id_va),
                    ],
                    &config,
                    SBPFVersion::V3,
                )
                .unwrap()
            };
            invoke_context
                .memory_contexts
                .mock_set_mapping_abi_v1(memory_mapping);

            let result = SyscallGetLastRestartSlotSysvar::rust(
                &mut invoke_context,
                got_restart_obj_va,
                0,
                0,
                0,
                0,
            );
            assert_eq!(result.unwrap(), 0);
            assert_eq!(got_restart_obj, src_restart);

            let mut clean_restart = create_filled_type::<LastRestartSlot>(true);
            clean_restart.last_restart_slot = src_restart.last_restart_slot;
            assert!(are_bytes_equal(&got_restart_obj, &clean_restart));

            let result = SyscallGetSysvar::rust(
                &mut invoke_context,
                restart_id_va,
                got_restart_buf_va,
                0,
                solana_last_restart_slot::SIZE as u64,
                0,
            );
            assert_eq!(result.unwrap(), 0);

            let restart_from_buf =
                wincode::deserialize::<LastRestartSlot>(&got_restart_buf).unwrap();

            assert_eq!(restart_from_buf, src_restart);
            assert!(are_bytes_equal(&restart_from_buf, &clean_restart));
        }
    }

    #[test_case(false; "partial")]
    #[test_case(true; "full")]
    fn test_syscall_get_stake_history(filled: bool) {
        let config = Config::default();

        let mut src_history = StakeHistory::default();

        let epochs = if filled {
            solana_stake_history::MAX_ENTRIES + 1
        } else {
            solana_stake_history::MAX_ENTRIES / 2
        } as u64;

        for epoch in 1..epochs {
            src_history.add(
                epoch,
                StakeHistoryEntry {
                    effective: epoch * 2,
                    activating: epoch * 3,
                    deactivating: epoch * 5,
                },
            );
        }

        let src_history = src_history;

        let transaction_accounts = vec![(
            sysvar::stake_history::id(),
            create_account_shared_data_for_test(&src_history, STAKE_HISTORY_ACCOUNT_SIZE),
        )];
        with_mock_invoke_context!(invoke_context, transaction_context, transaction_accounts);

        {
            let mut got_history_buf = vec![0; STAKE_HISTORY_ACCOUNT_SIZE];
            let got_history_buf_va = 0x100000000;
            let history_id_va = 0x200000000;
            let history_id = StakeHistory::id().to_bytes();

            let memory_mapping = unsafe {
                MemoryMapping::new(
                    vec![
                        MemoryRegion::new(&raw mut got_history_buf[..], got_history_buf_va),
                        MemoryRegion::new(&raw const history_id, history_id_va),
                    ],
                    &config,
                    SBPFVersion::V3,
                )
                .unwrap()
            };
            invoke_context
                .memory_contexts
                .mock_set_mapping_abi_v1(memory_mapping);

            let result = SyscallGetSysvar::rust(
                &mut invoke_context,
                history_id_va,
                got_history_buf_va,
                0,
                STAKE_HISTORY_ACCOUNT_SIZE as u64,
                0,
            );
            assert_eq!(result.unwrap(), 0);

            let history_from_buf = wincode::deserialize::<StakeHistory>(&got_history_buf).unwrap();
            assert_eq!(history_from_buf, src_history);
        }
    }

    #[test_case(false; "partial")]
    #[test_case(true; "full")]
    fn test_syscall_get_slot_hashes(filled: bool) {
        let config = Config::default();

        let mut src_hashes = SlotHashes::default();

        let slots = if filled {
            slot_hashes::MAX_ENTRIES + 1
        } else {
            slot_hashes::MAX_ENTRIES / 2
        } as u64;

        for slot in 1..slots {
            src_hashes.add(slot, hashv(&[&slot.to_le_bytes()]));
        }

        let src_hashes = src_hashes;

        let mut src_hashes_buf = vec![0; solana_slot_hashes::SIZE];
        wincode::serialize_into(&mut src_hashes_buf, &src_hashes).unwrap();

        let transaction_accounts = vec![(
            sysvar::slot_hashes::id(),
            create_account_shared_data_for_test(&src_hashes, solana_slot_hashes::SIZE),
        )];
        with_mock_invoke_context!(invoke_context, transaction_context, transaction_accounts);

        {
            let mut got_hashes_buf = vec![0; solana_slot_hashes::SIZE];
            let got_hashes_buf_va = 0x100000000;
            let hashes_id_va = 0x200000000;
            let hashes_id = SlotHashes::id().to_bytes();

            let memory_mapping = unsafe {
                MemoryMapping::new(
                    vec![
                        MemoryRegion::new(&raw mut got_hashes_buf[..], got_hashes_buf_va),
                        MemoryRegion::new(&raw const hashes_id, hashes_id_va),
                    ],
                    &config,
                    SBPFVersion::V3,
                )
                .unwrap()
            };
            invoke_context
                .memory_contexts
                .mock_set_mapping_abi_v1(memory_mapping);

            let result = SyscallGetSysvar::rust(
                &mut invoke_context,
                hashes_id_va,
                got_hashes_buf_va,
                0,
                solana_slot_hashes::SIZE as u64,
                0,
            );
            assert_eq!(result.unwrap(), 0);

            let hashes_from_buf = wincode::deserialize::<SlotHashes>(&got_hashes_buf).unwrap();
            assert_eq!(hashes_from_buf, src_hashes);
        }
    }

    #[test]
    fn test_syscall_get_sysvar_errors() {
        let config = Config::default();

        let mut src_clock = create_filled_type::<Clock>(false);
        src_clock.slot = 1;
        src_clock.epoch_start_timestamp = 2;
        src_clock.epoch = 3;
        src_clock.leader_schedule_epoch = 4;
        src_clock.unix_timestamp = 5;

        let clock_id_va = 0x300000000;
        let clock_id = Clock::id().to_bytes();

        let mut got_clock_buf_rw = vec![0; solana_clock::SIZE];
        let got_clock_buf_rw_va = 0x300000100;

        let got_clock_buf_ro = [0; solana_clock::SIZE];
        let got_clock_buf_ro_va = 0x300000200;

        let access_violation_err =
            std::mem::discriminant(&EbpfError::AccessViolation(AccessType::Load, 0, 0, ""));

        let got_clock_empty = vec![0; solana_clock::SIZE];

        {
            // start without the clock sysvar because we expect to hit specific errors before loading it
            with_mock_invoke_context!(invoke_context, transaction_context, vec![]);
            let memory_mapping = unsafe {
                MemoryMapping::new(
                    vec![
                        MemoryRegion::new(&raw const clock_id, clock_id_va),
                        MemoryRegion::new(&raw mut got_clock_buf_rw[..], got_clock_buf_rw_va),
                        MemoryRegion::new(&raw const got_clock_buf_ro[..], got_clock_buf_ro_va),
                    ],
                    &config,
                    SBPFVersion::V3,
                )
                .unwrap()
            };
            invoke_context
                .memory_contexts
                .mock_set_mapping_abi_v1(memory_mapping);

            // Abort: "Not all bytes in VM memory range `[sysvar_id, sysvar_id + 32)` are readable."
            let e = SyscallGetSysvar::rust(
                &mut invoke_context,
                clock_id_va + 1,
                got_clock_buf_rw_va,
                0,
                solana_clock::SIZE as u64,
                0,
            )
            .unwrap_err();

            assert_eq!(
                std::mem::discriminant(e.downcast_ref::<EbpfError>().unwrap()),
                access_violation_err,
            );
            assert_eq!(got_clock_buf_rw, got_clock_empty);

            // Abort: "Not all bytes in VM memory range `[var_addr, var_addr + length)` are writable."
            let e = SyscallGetSysvar::rust(
                &mut invoke_context,
                clock_id_va,
                got_clock_buf_rw_va + 1,
                0,
                solana_clock::SIZE as u64,
                0,
            )
            .unwrap_err();

            assert_eq!(
                std::mem::discriminant(e.downcast_ref::<EbpfError>().unwrap()),
                access_violation_err,
            );
            assert_eq!(got_clock_buf_rw, got_clock_empty);

            let e = SyscallGetSysvar::rust(
                &mut invoke_context,
                clock_id_va,
                got_clock_buf_ro_va,
                0,
                solana_clock::SIZE as u64,
                0,
            )
            .unwrap_err();

            assert_eq!(
                std::mem::discriminant(e.downcast_ref::<EbpfError>().unwrap()),
                access_violation_err,
            );
            assert_eq!(got_clock_buf_rw, got_clock_empty);

            // Abort: "`offset + length` is not in `[0, 2^64)`."
            let e = SyscallGetSysvar::rust(
                &mut invoke_context,
                clock_id_va,
                got_clock_buf_rw_va,
                u64::MAX - solana_clock::SIZE as u64 / 2,
                solana_clock::SIZE as u64,
                0,
            )
            .unwrap_err();

            assert_eq!(
                *e.downcast_ref::<InstructionError>().unwrap(),
                InstructionError::ArithmeticOverflow,
            );
            assert_eq!(got_clock_buf_rw, got_clock_empty);

            // "`var_addr + length` is not in `[0, 2^64)`" is theoretically impossible to trigger
            // because if the sum extended outside u64::MAX then it would not be writable and translate would fail

            // "`2` if the sysvar data is not present in the Sysvar Cache."
            let result = SyscallGetSysvar::rust(
                &mut invoke_context,
                clock_id_va,
                got_clock_buf_rw_va,
                0,
                solana_clock::SIZE as u64,
                0,
            )
            .unwrap();

            assert_eq!(result, 2);
            assert_eq!(got_clock_buf_rw, got_clock_empty);
        }

        {
            let transaction_accounts = vec![(
                sysvar::clock::id(),
                create_account_shared_data_for_test(&src_clock, solana_clock::SIZE),
            )];
            let memory_mapping = unsafe {
                MemoryMapping::new(
                    vec![
                        MemoryRegion::new(&raw const clock_id, clock_id_va),
                        MemoryRegion::new(&raw mut got_clock_buf_rw[..], got_clock_buf_rw_va),
                        MemoryRegion::new(&raw const got_clock_buf_ro[..], got_clock_buf_ro_va),
                    ],
                    &config,
                    SBPFVersion::V3,
                )
                .unwrap()
            };
            with_mock_invoke_context!(invoke_context, transaction_context, transaction_accounts);
            invoke_context
                .memory_contexts
                .mock_set_mapping_abi_v1(memory_mapping);

            // "`1` if `offset + length` is greater than the length of the sysvar data."
            let result = SyscallGetSysvar::rust(
                &mut invoke_context,
                clock_id_va,
                got_clock_buf_rw_va,
                1,
                solana_clock::SIZE as u64,
                0,
            )
            .unwrap();

            assert_eq!(result, 1);
            assert_eq!(got_clock_buf_rw, got_clock_empty);

            // and now lets succeed
            SyscallGetSysvar::rust(
                &mut invoke_context,
                clock_id_va,
                got_clock_buf_rw_va,
                0,
                solana_clock::SIZE as u64,
                0,
            )
            .unwrap();

            let clock_from_buf = wincode::deserialize::<Clock>(&got_clock_buf_rw).unwrap();

            assert_eq!(clock_from_buf, src_clock);
        }
    }

    type BuiltinFunctionRustInterface<'a> = fn(
        &mut InvokeContext<'a, 'a>,
        u64,
        u64,
        u64,
        u64,
        u64,
    ) -> Result<u64, Box<dyn std::error::Error>>;

    fn call_program_address_common<'a, 'b: 'a>(
        invoke_context: &'a mut InvokeContext<'b, 'b>,
        seeds: &[&[u8]],
        program_id: &Pubkey,
        overlap_outputs: bool,
        syscall: BuiltinFunctionRustInterface<'b>,
    ) -> Result<(Pubkey, u8), Error> {
        const SEEDS_VA: u64 = 0x100000000;
        const PROGRAM_ID_VA: u64 = 0x200000000;
        const ADDRESS_VA: u64 = 0x300000000;
        const BUMP_SEED_VA: u64 = 0x400000000;
        const SEED_VA: u64 = 0x500000000;

        let config = Config::default();
        let mut address = Pubkey::default();
        let mut bump_seed = 0;
        let mut regions = vec![
            MemoryRegion::new(bytes_of(program_id), PROGRAM_ID_VA),
            MemoryRegion::new(bytes_of_mut(&mut address), ADDRESS_VA),
            MemoryRegion::new(bytes_of_mut(&mut bump_seed), BUMP_SEED_VA),
        ];

        let mut mock_slices = Vec::with_capacity(seeds.len());
        for (i, seed) in seeds.iter().enumerate() {
            let vm_addr = SEED_VA.saturating_add((i as u64).saturating_mul(0x100000000));
            let mock_slice = MockSlice {
                vm_addr,
                len: seed.len(),
            };
            mock_slices.push(mock_slice);
            regions.push(MemoryRegion::new(bytes_of_slice(seed), vm_addr));
        }
        regions.push(MemoryRegion::new(bytes_of_slice(&mock_slices), SEEDS_VA));
        let memory_mapping =
            unsafe { MemoryMapping::new(regions, &config, SBPFVersion::V3).unwrap() };
        invoke_context
            .memory_contexts
            .mock_set_mapping_abi_v1(memory_mapping);

        let result = syscall(
            invoke_context,
            SEEDS_VA,
            seeds.len() as u64,
            PROGRAM_ID_VA,
            ADDRESS_VA,
            if overlap_outputs {
                ADDRESS_VA
            } else {
                BUMP_SEED_VA
            },
        );
        result.map(|_| (address, bump_seed))
    }

    fn create_program_address<'a>(
        invoke_context: &mut InvokeContext<'a, 'a>,
        seeds: &[&[u8]],
        address: &Pubkey,
    ) -> Result<Pubkey, Error> {
        let (address, _) = call_program_address_common(
            invoke_context,
            seeds,
            address,
            false,
            SyscallCreateProgramAddress::rust,
        )?;
        Ok(address)
    }

    fn try_find_program_address<'a>(
        invoke_context: &mut InvokeContext<'a, 'a>,
        seeds: &[&[u8]],
        address: &Pubkey,
    ) -> Result<(Pubkey, u8), Error> {
        call_program_address_common(
            invoke_context,
            seeds,
            address,
            false,
            SyscallTryFindProgramAddress::rust,
        )
    }

    #[test]
    fn test_set_and_get_return_data() {
        const SRC_VA: u64 = 0x100000000;
        const DST_VA: u64 = 0x200000000;
        const PROGRAM_ID_VA: u64 = 0x300000000;
        let data = [42; 24];
        let mut data_buffer = vec![0; 16];
        let mut id_buffer = vec![0; 32];

        let config = Config::default();
        let memory_mapping = unsafe {
            MemoryMapping::new(
                vec![
                    MemoryRegion::new(&raw const data, SRC_VA),
                    MemoryRegion::new(&raw mut data_buffer[..], DST_VA),
                    MemoryRegion::new(&raw mut id_buffer[..], PROGRAM_ID_VA),
                ],
                &config,
                SBPFVersion::V3,
            )
            .unwrap()
        };

        prepare_mockup!(invoke_context, program_id, bpf_loader::id());
        invoke_context
            .memory_contexts
            .mock_set_mapping_abi_v1(memory_mapping);

        let result =
            SyscallSetReturnData::rust(&mut invoke_context, SRC_VA, data.len() as u64, 0, 0, 0);
        assert_eq!(result.unwrap(), 0);

        let result = SyscallGetReturnData::rust(
            &mut invoke_context,
            DST_VA,
            data_buffer.len() as u64,
            PROGRAM_ID_VA,
            0,
            0,
        );
        assert_eq!(result.unwrap() as usize, data.len());
        assert_eq!(data.get(0..data_buffer.len()).unwrap(), data_buffer);
        assert_eq!(id_buffer, program_id.to_bytes());

        let result = SyscallGetReturnData::rust(
            &mut invoke_context,
            PROGRAM_ID_VA,
            data_buffer.len() as u64,
            PROGRAM_ID_VA,
            0,
            0,
        );
        assert_matches!(
            result,
            Result::Err(error) if error.downcast_ref::<SyscallError>().unwrap() == &SyscallError::CopyOverlapping
        );
    }

    #[test]
    fn test_syscall_sol_get_processed_sibling_instruction_top_level() {
        let transaction_accounts = (0..9)
            .map(|_| {
                (
                    Pubkey::new_unique(),
                    AccountSharedData::empty(0, &bpf_loader::id()),
                )
            })
            .collect::<Vec<_>>();
        with_mock_invoke_context!(invoke_context, transaction_context, 4, transaction_accounts);

        /*
        We are testing GetProcessedSiblingInstruction for top level instructions.

        We are simulating this scenario:
        Top level:   A | B  | C | D
        CPI level I:   | B1 |   |

        We are invoking the syscall from C.

         */

        // Prepare four top level instructions: A, B, C and D
        let ixs = *b"ABCD";
        for (idx, ix) in ixs.iter().enumerate() {
            invoke_context
                .transaction_context
                .configure_top_level_instruction_for_tests(
                    0,
                    vec![InstructionAccount::new(idx as u16, false, false)],
                    vec![*ix],
                )
                .unwrap();
        }

        /*
        The trace looks like this:
        IX:    |A|B|C|D|B1|
        INDEX: |0|1|2|3|4 |
         */

        // Execute A
        invoke_context.transaction_context.push(true).unwrap();
        invoke_context.transaction_context.pop().unwrap();

        // Execute B
        invoke_context.transaction_context.push(true).unwrap();
        // B does a CPI into B1
        invoke_context
            .transaction_context
            .configure_next_cpi_for_tests(
                1,
                vec![InstructionAccount::new(4, false, false)],
                vec![b'B', 1],
            )
            .unwrap();
        invoke_context.transaction_context.push(true).unwrap();
        invoke_context.transaction_context.pop().unwrap();
        invoke_context.transaction_context.pop().unwrap();

        // Start instruction C
        invoke_context.transaction_context.push(true).unwrap();

        const VM_BASE_ADDRESS: u64 = 0x100000000;
        const META_OFFSET: usize = 0;
        const PROGRAM_ID_OFFSET: usize =
            META_OFFSET + std::mem::size_of::<ProcessedSiblingInstruction>();
        const DATA_OFFSET: usize = PROGRAM_ID_OFFSET + std::mem::size_of::<Pubkey>();
        const ACCOUNTS_OFFSET: usize = DATA_OFFSET + 0x100;
        const END_OFFSET: usize = ACCOUNTS_OFFSET + std::mem::size_of::<AccountInfo>() * 4;
        let mut memory = [0u8; END_OFFSET];
        let config = Config::default();
        let memory_mapping = unsafe {
            MemoryMapping::new(
                vec![MemoryRegion::new(&raw mut memory, VM_BASE_ADDRESS)],
                &config,
                SBPFVersion::V3,
            )
            .unwrap()
        };
        invoke_context
            .memory_contexts
            .mock_set_mapping_abi_v1(memory_mapping);
        let processed_sibling_instruction =
            unsafe { &mut *memory.as_mut_ptr().cast::<ProcessedSiblingInstruction>() };
        processed_sibling_instruction.data_len = 1;
        processed_sibling_instruction.accounts_len = 1;

        let syscall_base_cost = invoke_context.get_execution_cost().syscall_base_cost;
        invoke_context.mock_set_remaining(syscall_base_cost);
        let result = SyscallGetProcessedSiblingInstruction::rust(
            &mut invoke_context,
            0,
            VM_BASE_ADDRESS.saturating_add(META_OFFSET as u64),
            VM_BASE_ADDRESS.saturating_add(PROGRAM_ID_OFFSET as u64),
            VM_BASE_ADDRESS.saturating_add(DATA_OFFSET as u64),
            VM_BASE_ADDRESS.saturating_add(ACCOUNTS_OFFSET as u64),
        );
        assert_eq!(result.unwrap(), 1);
        {
            let memory_mapping = invoke_context.memory_contexts.memory_mapping().unwrap();
            let program_id = translate_type::<Pubkey>(
                memory_mapping,
                VM_BASE_ADDRESS.saturating_add(PROGRAM_ID_OFFSET as u64),
                ABI::V1,
            )
            .unwrap();
            let data = translate_slice::<u8>(
                memory_mapping,
                VM_BASE_ADDRESS.saturating_add(DATA_OFFSET as u64),
                processed_sibling_instruction.data_len,
                ABI::V1,
            )
            .unwrap();
            let accounts = translate_slice::<AccountMeta>(
                memory_mapping,
                VM_BASE_ADDRESS.saturating_add(ACCOUNTS_OFFSET as u64),
                processed_sibling_instruction.accounts_len,
                ABI::V1,
            )
            .unwrap();
            let transaction_context = &invoke_context.transaction_context;
            assert_eq!(processed_sibling_instruction.data_len, 1);
            assert_eq!(processed_sibling_instruction.accounts_len, 1);
            assert_eq!(
                program_id,
                transaction_context.get_key_of_account_at_index(0).unwrap(),
            );
            assert_eq!(data, b"B");
            assert_eq!(
                accounts,
                &[AccountMeta {
                    pubkey: *transaction_context.get_key_of_account_at_index(1).unwrap(),
                    is_signer: false,
                    is_writable: false
                }]
            );
        }

        let syscall_base_cost = invoke_context.get_execution_cost().syscall_base_cost;
        invoke_context.mock_set_remaining(syscall_base_cost);
        let result = SyscallGetProcessedSiblingInstruction::rust(
            &mut invoke_context,
            1,
            VM_BASE_ADDRESS.saturating_add(META_OFFSET as u64),
            VM_BASE_ADDRESS.saturating_add(PROGRAM_ID_OFFSET as u64),
            VM_BASE_ADDRESS.saturating_add(DATA_OFFSET as u64),
            VM_BASE_ADDRESS.saturating_add(ACCOUNTS_OFFSET as u64),
        );

        assert_eq!(result.unwrap(), 1);
        {
            let memory_mapping = invoke_context.memory_contexts.memory_mapping().unwrap();
            let program_id = translate_type::<Pubkey>(
                memory_mapping,
                VM_BASE_ADDRESS.saturating_add(PROGRAM_ID_OFFSET as u64),
                ABI::V1,
            )
            .unwrap();
            let data = translate_slice::<u8>(
                memory_mapping,
                VM_BASE_ADDRESS.saturating_add(DATA_OFFSET as u64),
                processed_sibling_instruction.data_len,
                ABI::V1,
            )
            .unwrap();
            let accounts = translate_slice::<AccountMeta>(
                memory_mapping,
                VM_BASE_ADDRESS.saturating_add(ACCOUNTS_OFFSET as u64),
                processed_sibling_instruction.accounts_len,
                ABI::V1,
            )
            .unwrap();
            let transaction_context = &invoke_context.transaction_context;
            assert_eq!(processed_sibling_instruction.data_len, 1);
            assert_eq!(processed_sibling_instruction.accounts_len, 1);
            assert_eq!(
                program_id,
                transaction_context.get_key_of_account_at_index(0).unwrap(),
            );
            assert_eq!(data, b"A");
            assert_eq!(
                accounts,
                &[AccountMeta {
                    pubkey: *transaction_context.get_key_of_account_at_index(0).unwrap(),
                    is_signer: false,
                    is_writable: false
                }]
            );
        }

        let syscall_base_cost = invoke_context.get_execution_cost().syscall_base_cost;
        invoke_context.mock_set_remaining(syscall_base_cost);
        let result = SyscallGetProcessedSiblingInstruction::rust(
            &mut invoke_context,
            2,
            VM_BASE_ADDRESS.saturating_add(META_OFFSET as u64),
            VM_BASE_ADDRESS.saturating_add(PROGRAM_ID_OFFSET as u64),
            VM_BASE_ADDRESS.saturating_add(DATA_OFFSET as u64),
            VM_BASE_ADDRESS.saturating_add(ACCOUNTS_OFFSET as u64),
        );

        assert_eq!(result.unwrap(), 0);

        invoke_context.mock_set_remaining(syscall_base_cost);
        let result = SyscallGetProcessedSiblingInstruction::rust(
            &mut invoke_context,
            0,
            VM_BASE_ADDRESS.saturating_add(META_OFFSET as u64),
            VM_BASE_ADDRESS.saturating_add(META_OFFSET as u64),
            VM_BASE_ADDRESS.saturating_add(META_OFFSET as u64),
            VM_BASE_ADDRESS.saturating_add(META_OFFSET as u64),
        );
        assert_matches!(
            result,
            Result::Err(error) if error.downcast_ref::<SyscallError>().unwrap() == &SyscallError::CopyOverlapping
        );
    }

    #[test]
    fn test_syscall_sol_get_processed_sibling_instruction_cpi() {
        let transaction_accounts = (0..9)
            .map(|_| {
                (
                    Pubkey::new_unique(),
                    AccountSharedData::empty(0, &bpf_loader::id()),
                )
            })
            .collect::<Vec<_>>();
        with_mock_invoke_context!(invoke_context, transaction_context, 3, transaction_accounts);

        const VM_BASE_ADDRESS: u64 = 0x100000000;
        const META_OFFSET: usize = 0;
        const PROGRAM_ID_OFFSET: usize =
            META_OFFSET + std::mem::size_of::<ProcessedSiblingInstruction>();
        const DATA_OFFSET: usize = PROGRAM_ID_OFFSET + std::mem::size_of::<Pubkey>();
        const ACCOUNTS_OFFSET: usize = DATA_OFFSET + 0x100;
        const END_OFFSET: usize = ACCOUNTS_OFFSET + std::mem::size_of::<AccountInfo>() * 4;
        let mut memory = [0u8; END_OFFSET];
        let config = Config::default();
        let memory_mapping = unsafe {
            MemoryMapping::new(
                vec![MemoryRegion::new(&raw mut memory, VM_BASE_ADDRESS)],
                &config,
                SBPFVersion::V3,
            )
            .unwrap()
        };
        invoke_context
            .memory_contexts
            .mock_set_mapping_abi_v1(memory_mapping);
        let processed_sibling_instruction =
            unsafe { &mut *memory.as_mut_ptr().cast::<ProcessedSiblingInstruction>() };
        processed_sibling_instruction.data_len = 2;
        processed_sibling_instruction.accounts_len = 1;
        let syscall_base_cost = invoke_context.get_execution_cost().syscall_base_cost;

        /*
        We are testing GetProcessedSiblingInstruction for CPIs
        We are simulating this scenario:
        Top level:   A | B | C

        CPIs from B:
        Level 1:         B
                    /    |      \
        Level 2:   B1    B3      B4
                   |           /  |  \
        Level 3:   B2         B5  B6 B8
                              |
        Level 4:              B7

        CPIs from C:
        Level 1: C
                 | \
        Level 2: C1 C2

        We are invoking the syscall from B5, B6, B8, C, C1 and C2 for comprehensive testing.
        */

        let top_level = *b"ABC";
        for (idx, ix) in top_level.iter().enumerate() {
            invoke_context
                .transaction_context
                .configure_top_level_instruction_for_tests(
                    0,
                    vec![InstructionAccount::new(idx as u16, false, false)],
                    vec![*ix],
                )
                .unwrap();
        }

        /*
        The trace looks like this:
        IX:    |A|B|C|B1|B2|B3|B4|B5|B6|B7|B8|C1|C2|
        Index: |0|1|2|3 |4 |5 |6 |7 |8 |9 |10|11|12|
         */

        // Execute Instr A
        invoke_context.transaction_context.push(true).unwrap();
        invoke_context.transaction_context.pop().unwrap();
        // Execute Instr B
        invoke_context.transaction_context.push(true).unwrap();
        // CPI into B1
        invoke_context
            .transaction_context
            .configure_next_cpi_for_tests(
                1,
                vec![InstructionAccount::new(1, false, false)],
                vec![b'B', 1],
            )
            .unwrap();
        invoke_context.transaction_context.push(true).unwrap();
        // CPI into B2
        invoke_context
            .transaction_context
            .configure_next_cpi_for_tests(
                1,
                vec![InstructionAccount::new(2, false, false)],
                vec![b'B', 2],
            )
            .unwrap();
        invoke_context.transaction_context.push(true).unwrap();
        // Return from B2 and B1
        invoke_context.transaction_context.pop().unwrap();
        invoke_context.transaction_context.pop().unwrap();
        // CPI into B3
        invoke_context
            .transaction_context
            .configure_next_cpi_for_tests(
                1,
                vec![InstructionAccount::new(3, false, false)],
                vec![b'B', 3],
            )
            .unwrap();
        invoke_context.transaction_context.push(true).unwrap();
        // Return from B3
        invoke_context.transaction_context.pop().unwrap();
        // CPI into B4
        invoke_context
            .transaction_context
            .configure_next_cpi_for_tests(
                1,
                vec![InstructionAccount::new(4, false, false)],
                vec![b'B', 4],
            )
            .unwrap();
        invoke_context.transaction_context.push(true).unwrap();
        // CPI into B5
        invoke_context
            .transaction_context
            .configure_next_cpi_for_tests(
                1,
                vec![InstructionAccount::new(5, false, false)],
                vec![b'B', 5],
            )
            .unwrap();
        invoke_context.transaction_context.push(true).unwrap();

        // Invoking the syscall from B5 should return false
        invoke_context.mock_set_remaining(syscall_base_cost);
        let result = SyscallGetProcessedSiblingInstruction::rust(
            &mut invoke_context,
            0,
            VM_BASE_ADDRESS.saturating_add(META_OFFSET as u64),
            VM_BASE_ADDRESS.saturating_add(PROGRAM_ID_OFFSET as u64),
            VM_BASE_ADDRESS.saturating_add(DATA_OFFSET as u64),
            VM_BASE_ADDRESS.saturating_add(ACCOUNTS_OFFSET as u64),
        );
        assert_eq!(result.unwrap(), 0);

        // Return from B5
        invoke_context.transaction_context.pop().unwrap();
        // CPI into B6
        invoke_context
            .transaction_context
            .configure_next_cpi_for_tests(
                2,
                vec![InstructionAccount::new(6, false, false)],
                vec![b'B', 6],
            )
            .unwrap();
        invoke_context.transaction_context.push(true).unwrap();
        // CPI into B7
        invoke_context
            .transaction_context
            .configure_next_cpi_for_tests(
                1,
                vec![InstructionAccount::new(6, false, false)],
                vec![b'B', 7],
            )
            .unwrap();
        invoke_context.transaction_context.push(true).unwrap();
        // Return from B7
        invoke_context.transaction_context.pop().unwrap();

        // Invoking the syscall from B6 with index zero should return ix B5
        invoke_context.mock_set_remaining(syscall_base_cost);
        let result = SyscallGetProcessedSiblingInstruction::rust(
            &mut invoke_context,
            0,
            VM_BASE_ADDRESS.saturating_add(META_OFFSET as u64),
            VM_BASE_ADDRESS.saturating_add(PROGRAM_ID_OFFSET as u64),
            VM_BASE_ADDRESS.saturating_add(DATA_OFFSET as u64),
            VM_BASE_ADDRESS.saturating_add(ACCOUNTS_OFFSET as u64),
        );

        assert_eq!(result.unwrap(), 1);
        {
            let memory_mapping = invoke_context.memory_contexts.memory_mapping().unwrap();
            let program_id = translate_type::<Pubkey>(
                memory_mapping,
                VM_BASE_ADDRESS.saturating_add(PROGRAM_ID_OFFSET as u64),
                ABI::V1,
            )
            .unwrap();
            let data = translate_slice::<u8>(
                memory_mapping,
                VM_BASE_ADDRESS.saturating_add(DATA_OFFSET as u64),
                processed_sibling_instruction.data_len,
                ABI::V1,
            )
            .unwrap();
            let accounts = translate_slice::<AccountMeta>(
                memory_mapping,
                VM_BASE_ADDRESS.saturating_add(ACCOUNTS_OFFSET as u64),
                processed_sibling_instruction.accounts_len,
                ABI::V1,
            )
            .unwrap();
            let transaction_context = &invoke_context.transaction_context;
            assert_eq!(processed_sibling_instruction.data_len, 2);
            assert_eq!(processed_sibling_instruction.accounts_len, 1);
            assert_eq!(
                program_id,
                transaction_context.get_key_of_account_at_index(1).unwrap(),
            );
            assert_eq!(data, &[b'B', 5]);
            assert_eq!(
                accounts,
                &[AccountMeta {
                    pubkey: *transaction_context.get_key_of_account_at_index(5).unwrap(),
                    is_signer: false,
                    is_writable: false
                }]
            );
        }

        // Invoking the syscall from B6 with index one should return false
        invoke_context.mock_set_remaining(syscall_base_cost);
        let result = SyscallGetProcessedSiblingInstruction::rust(
            &mut invoke_context,
            1,
            VM_BASE_ADDRESS.saturating_add(META_OFFSET as u64),
            VM_BASE_ADDRESS.saturating_add(PROGRAM_ID_OFFSET as u64),
            VM_BASE_ADDRESS.saturating_add(DATA_OFFSET as u64),
            VM_BASE_ADDRESS.saturating_add(ACCOUNTS_OFFSET as u64),
        );
        assert_eq!(result.unwrap(), 0);

        // Return from B6
        invoke_context.transaction_context.pop().unwrap();

        // CPI into B8
        invoke_context
            .transaction_context
            .configure_next_cpi_for_tests(
                3,
                vec![InstructionAccount::new(8, false, false)],
                vec![b'B', 8],
            )
            .unwrap();
        invoke_context.transaction_context.push(true).unwrap();

        // Invoking the syscall from B8 with index zero should return ix B6
        invoke_context.mock_set_remaining(syscall_base_cost);
        let result = SyscallGetProcessedSiblingInstruction::rust(
            &mut invoke_context,
            0,
            VM_BASE_ADDRESS.saturating_add(META_OFFSET as u64),
            VM_BASE_ADDRESS.saturating_add(PROGRAM_ID_OFFSET as u64),
            VM_BASE_ADDRESS.saturating_add(DATA_OFFSET as u64),
            VM_BASE_ADDRESS.saturating_add(ACCOUNTS_OFFSET as u64),
        );

        assert_eq!(result.unwrap(), 1);
        {
            let memory_mapping = invoke_context.memory_contexts.memory_mapping().unwrap();
            let program_id = translate_type::<Pubkey>(
                memory_mapping,
                VM_BASE_ADDRESS.saturating_add(PROGRAM_ID_OFFSET as u64),
                ABI::V1,
            )
            .unwrap();
            let data = translate_slice::<u8>(
                memory_mapping,
                VM_BASE_ADDRESS.saturating_add(DATA_OFFSET as u64),
                processed_sibling_instruction.data_len,
                ABI::V1,
            )
            .unwrap();
            let accounts = translate_slice::<AccountMeta>(
                memory_mapping,
                VM_BASE_ADDRESS.saturating_add(ACCOUNTS_OFFSET as u64),
                processed_sibling_instruction.accounts_len,
                ABI::V1,
            )
            .unwrap();
            let transaction_context = &invoke_context.transaction_context;
            assert_eq!(processed_sibling_instruction.data_len, 2);
            assert_eq!(processed_sibling_instruction.accounts_len, 1);
            assert_eq!(
                program_id,
                transaction_context.get_key_of_account_at_index(2).unwrap(),
            );
            assert_eq!(data, &[b'B', 6]);
            assert_eq!(
                accounts,
                &[AccountMeta {
                    pubkey: *transaction_context.get_key_of_account_at_index(6).unwrap(),
                    is_signer: false,
                    is_writable: false
                }]
            );
        }

        // Invoking the syscall from B6 with index one should return ix B5
        invoke_context.mock_set_remaining(syscall_base_cost);
        let result = SyscallGetProcessedSiblingInstruction::rust(
            &mut invoke_context,
            1,
            VM_BASE_ADDRESS.saturating_add(META_OFFSET as u64),
            VM_BASE_ADDRESS.saturating_add(PROGRAM_ID_OFFSET as u64),
            VM_BASE_ADDRESS.saturating_add(DATA_OFFSET as u64),
            VM_BASE_ADDRESS.saturating_add(ACCOUNTS_OFFSET as u64),
        );

        assert_eq!(result.unwrap(), 1);
        {
            let memory_mapping = invoke_context.memory_contexts.memory_mapping().unwrap();
            let program_id = translate_type::<Pubkey>(
                memory_mapping,
                VM_BASE_ADDRESS.saturating_add(PROGRAM_ID_OFFSET as u64),
                ABI::V1,
            )
            .unwrap();
            let data = translate_slice::<u8>(
                memory_mapping,
                VM_BASE_ADDRESS.saturating_add(DATA_OFFSET as u64),
                processed_sibling_instruction.data_len,
                ABI::V1,
            )
            .unwrap();
            let accounts = translate_slice::<AccountMeta>(
                memory_mapping,
                VM_BASE_ADDRESS.saturating_add(ACCOUNTS_OFFSET as u64),
                processed_sibling_instruction.accounts_len,
                ABI::V1,
            )
            .unwrap();
            let transaction_context = &invoke_context.transaction_context;
            assert_eq!(processed_sibling_instruction.data_len, 2);
            assert_eq!(processed_sibling_instruction.accounts_len, 1);
            assert_eq!(
                program_id,
                transaction_context.get_key_of_account_at_index(1).unwrap(),
            );
            assert_eq!(data, &[b'B', 5]);
            assert_eq!(
                accounts,
                &[AccountMeta {
                    pubkey: *transaction_context.get_key_of_account_at_index(5).unwrap(),
                    is_signer: false,
                    is_writable: false
                }]
            );
        }

        // Invoking the syscall from B8 with index two should return false
        invoke_context.mock_set_remaining(syscall_base_cost);
        let result = SyscallGetProcessedSiblingInstruction::rust(
            &mut invoke_context,
            2,
            VM_BASE_ADDRESS.saturating_add(META_OFFSET as u64),
            VM_BASE_ADDRESS.saturating_add(PROGRAM_ID_OFFSET as u64),
            VM_BASE_ADDRESS.saturating_add(DATA_OFFSET as u64),
            VM_BASE_ADDRESS.saturating_add(ACCOUNTS_OFFSET as u64),
        );
        assert_eq!(result.unwrap(), 0);

        // Return from B8
        invoke_context.transaction_context.pop().unwrap();
        // Return from B4
        invoke_context.transaction_context.pop().unwrap();
        // Return from B
        invoke_context.transaction_context.pop().unwrap();

        // Execute C
        invoke_context.transaction_context.push(true).unwrap();

        // Invoking the syscall from B with index zero should return ix C
        invoke_context.mock_set_remaining(syscall_base_cost);
        processed_sibling_instruction.data_len = 1;
        let result = SyscallGetProcessedSiblingInstruction::rust(
            &mut invoke_context,
            0,
            VM_BASE_ADDRESS.saturating_add(META_OFFSET as u64),
            VM_BASE_ADDRESS.saturating_add(PROGRAM_ID_OFFSET as u64),
            VM_BASE_ADDRESS.saturating_add(DATA_OFFSET as u64),
            VM_BASE_ADDRESS.saturating_add(ACCOUNTS_OFFSET as u64),
        );

        assert_eq!(result.unwrap(), 1);
        {
            let memory_mapping = invoke_context.memory_contexts.memory_mapping().unwrap();
            let program_id = translate_type::<Pubkey>(
                memory_mapping,
                VM_BASE_ADDRESS.saturating_add(PROGRAM_ID_OFFSET as u64),
                ABI::V1,
            )
            .unwrap();
            let data = translate_slice::<u8>(
                memory_mapping,
                VM_BASE_ADDRESS.saturating_add(DATA_OFFSET as u64),
                processed_sibling_instruction.data_len,
                ABI::V1,
            )
            .unwrap();
            let accounts = translate_slice::<AccountMeta>(
                memory_mapping,
                VM_BASE_ADDRESS.saturating_add(ACCOUNTS_OFFSET as u64),
                processed_sibling_instruction.accounts_len,
                ABI::V1,
            )
            .unwrap();
            let transaction_context = &invoke_context.transaction_context;
            assert_eq!(processed_sibling_instruction.data_len, 1);
            assert_eq!(processed_sibling_instruction.accounts_len, 1);
            assert_eq!(
                program_id,
                transaction_context.get_key_of_account_at_index(0).unwrap(),
            );
            assert_eq!(data, b"B");
            assert_eq!(
                accounts,
                &[AccountMeta {
                    pubkey: *transaction_context.get_key_of_account_at_index(1).unwrap(),
                    is_signer: false,
                    is_writable: false
                }]
            );
        }

        // CPI into C1
        invoke_context
            .transaction_context
            .configure_next_cpi_for_tests(
                2,
                vec![InstructionAccount::new(7, false, false)],
                vec![b'C', 1],
            )
            .unwrap();
        invoke_context.transaction_context.push(true).unwrap();

        // Invoking the CPI from C1 with index zero should return false.
        invoke_context.mock_set_remaining(syscall_base_cost);
        let result = SyscallGetProcessedSiblingInstruction::rust(
            &mut invoke_context,
            0,
            VM_BASE_ADDRESS.saturating_add(META_OFFSET as u64),
            VM_BASE_ADDRESS.saturating_add(PROGRAM_ID_OFFSET as u64),
            VM_BASE_ADDRESS.saturating_add(DATA_OFFSET as u64),
            VM_BASE_ADDRESS.saturating_add(ACCOUNTS_OFFSET as u64),
        );
        assert_eq!(result.unwrap(), 0);

        // Return from C1
        invoke_context.transaction_context.pop().unwrap();
        // CPI into C2
        invoke_context
            .transaction_context
            .configure_next_cpi_for_tests(
                2,
                vec![InstructionAccount::new(7, false, false)],
                vec![b'C', 2],
            )
            .unwrap();
        invoke_context.transaction_context.push(true).unwrap();

        // Invoking the syscall from C2 with index zero should return ix C1
        invoke_context.mock_set_remaining(syscall_base_cost);
        processed_sibling_instruction.data_len = 2;
        let result = SyscallGetProcessedSiblingInstruction::rust(
            &mut invoke_context,
            0,
            VM_BASE_ADDRESS.saturating_add(META_OFFSET as u64),
            VM_BASE_ADDRESS.saturating_add(PROGRAM_ID_OFFSET as u64),
            VM_BASE_ADDRESS.saturating_add(DATA_OFFSET as u64),
            VM_BASE_ADDRESS.saturating_add(ACCOUNTS_OFFSET as u64),
        );

        assert_eq!(result.unwrap(), 1);
        {
            let memory_mapping = invoke_context.memory_contexts.memory_mapping().unwrap();
            let program_id = translate_type::<Pubkey>(
                memory_mapping,
                VM_BASE_ADDRESS.saturating_add(PROGRAM_ID_OFFSET as u64),
                ABI::V1,
            )
            .unwrap();
            let data = translate_slice::<u8>(
                memory_mapping,
                VM_BASE_ADDRESS.saturating_add(DATA_OFFSET as u64),
                processed_sibling_instruction.data_len,
                ABI::V1,
            )
            .unwrap();
            let accounts = translate_slice::<AccountMeta>(
                memory_mapping,
                VM_BASE_ADDRESS.saturating_add(ACCOUNTS_OFFSET as u64),
                processed_sibling_instruction.accounts_len,
                ABI::V1,
            )
            .unwrap();
            let transaction_context = &invoke_context.transaction_context;
            assert_eq!(processed_sibling_instruction.data_len, 2);
            assert_eq!(processed_sibling_instruction.accounts_len, 1);
            assert_eq!(
                program_id,
                transaction_context.get_key_of_account_at_index(2).unwrap(),
            );
            assert_eq!(data, &[b'C', 1]);
            assert_eq!(
                accounts,
                &[AccountMeta {
                    pubkey: *transaction_context.get_key_of_account_at_index(7).unwrap(),
                    is_signer: false,
                    is_writable: false
                }]
            );
        }

        // Invoking the CPI from C2 with index one should return false.
        invoke_context.mock_set_remaining(syscall_base_cost);
        let result = SyscallGetProcessedSiblingInstruction::rust(
            &mut invoke_context,
            1,
            VM_BASE_ADDRESS.saturating_add(META_OFFSET as u64),
            VM_BASE_ADDRESS.saturating_add(PROGRAM_ID_OFFSET as u64),
            VM_BASE_ADDRESS.saturating_add(DATA_OFFSET as u64),
            VM_BASE_ADDRESS.saturating_add(ACCOUNTS_OFFSET as u64),
        );
        assert_eq!(result.unwrap(), 0);
    }

    #[test]
    fn test_create_program_address() {
        // These tests duplicate the direct tests in solana_pubkey

        prepare_mockup!(invoke_context, program_id, bpf_loader::id());
        let address = bpf_loader_upgradeable::id();

        let exceeded_seed = &[127; MAX_SEED_LEN + 1];
        assert_matches!(
            create_program_address(&mut invoke_context, &[exceeded_seed], &address),
            Result::Err(error) if error.downcast_ref::<SyscallError>().unwrap() == &SyscallError::BadSeeds(PubkeyError::MaxSeedLengthExceeded)
        );
        assert_matches!(
            create_program_address(
                &mut invoke_context,
                &[b"short_seed", exceeded_seed],
                &address,
            ),
            Result::Err(error) if error.downcast_ref::<SyscallError>().unwrap() == &SyscallError::BadSeeds(PubkeyError::MaxSeedLengthExceeded)
        );
        let max_seed = &[0; MAX_SEED_LEN];
        assert!(create_program_address(&mut invoke_context, &[max_seed], &address).is_ok());
        let exceeded_seeds: &[&[u8]] = &[
            &[1],
            &[2],
            &[3],
            &[4],
            &[5],
            &[6],
            &[7],
            &[8],
            &[9],
            &[10],
            &[11],
            &[12],
            &[13],
            &[14],
            &[15],
            &[16],
        ];
        assert!(create_program_address(&mut invoke_context, exceeded_seeds, &address).is_ok());
        let max_seeds: &[&[u8]] = &[
            &[1],
            &[2],
            &[3],
            &[4],
            &[5],
            &[6],
            &[7],
            &[8],
            &[9],
            &[10],
            &[11],
            &[12],
            &[13],
            &[14],
            &[15],
            &[16],
            &[17],
        ];
        assert_matches!(
            create_program_address(&mut invoke_context, max_seeds, &address),
            Result::Err(error) if error.downcast_ref::<SyscallError>().unwrap() == &SyscallError::BadSeeds(PubkeyError::MaxSeedLengthExceeded)
        );
        assert_eq!(
            create_program_address(&mut invoke_context, &[b"", &[1]], &address).unwrap(),
            "BwqrghZA2htAcqq8dzP1WDAhTXYTYWj7CHxF5j7TDBAe"
                .parse()
                .unwrap(),
        );
        assert_eq!(
            create_program_address(&mut invoke_context, &["☉".as_ref(), &[0]], &address).unwrap(),
            "13yWmRpaTR4r5nAktwLqMpRNr28tnVUZw26rTvPSSB19"
                .parse()
                .unwrap(),
        );
        assert_eq!(
            create_program_address(&mut invoke_context, &[b"Talking", b"Squirrels"], &address)
                .unwrap(),
            "2fnQrngrQT4SeLcdToJAD96phoEjNL2man2kfRLCASVk"
                .parse()
                .unwrap(),
        );
        let public_key = Pubkey::from_str("SeedPubey1111111111111111111111111111111111").unwrap();
        assert_eq!(
            create_program_address(&mut invoke_context, &[public_key.as_ref(), &[1]], &address)
                .unwrap(),
            "976ymqVnfE32QFe6NfGDctSvVa36LWnvYxhU6G2232YL"
                .parse()
                .unwrap(),
        );
        assert_ne!(
            create_program_address(&mut invoke_context, &[b"Talking", b"Squirrels"], &address)
                .unwrap(),
            create_program_address(&mut invoke_context, &[b"Talking"], &address).unwrap(),
        );
        invoke_context.mock_set_remaining(0);
        assert_matches!(
            create_program_address(&mut invoke_context, &[b"", &[1]], &address),
            Result::Err(error) if error.downcast_ref::<InstructionError>().unwrap() == &InstructionError::ComputationalBudgetExceeded
        );
    }

    #[test]
    fn test_find_program_address() {
        prepare_mockup!(invoke_context, program_id, bpf_loader::id());
        let cost = invoke_context
            .get_execution_cost()
            .create_program_address_units;
        let address = bpf_loader_upgradeable::id();
        let max_tries = 256; // one per seed

        for _ in 0..1_000 {
            let address = Pubkey::new_unique();
            invoke_context.mock_set_remaining(cost * max_tries);
            let (found_address, bump_seed) =
                try_find_program_address(&mut invoke_context, &[b"Lil'", b"Bits"], &address)
                    .unwrap();
            assert_eq!(
                found_address,
                create_program_address(
                    &mut invoke_context,
                    &[b"Lil'", b"Bits", &[bump_seed]],
                    &address,
                )
                .unwrap()
            );
        }

        let seeds: &[&[u8]] = &[b""];
        invoke_context.mock_set_remaining(cost * max_tries);
        let (_, bump_seed) =
            try_find_program_address(&mut invoke_context, seeds, &address).unwrap();
        invoke_context.mock_set_remaining(cost * (max_tries - bump_seed as u64));
        try_find_program_address(&mut invoke_context, seeds, &address).unwrap();
        invoke_context.mock_set_remaining(cost * (max_tries - bump_seed as u64 - 1));
        assert_matches!(
            try_find_program_address(&mut invoke_context, seeds, &address),
            Result::Err(error) if error.downcast_ref::<InstructionError>().unwrap() == &InstructionError::ComputationalBudgetExceeded
        );

        let exceeded_seed = &[127; MAX_SEED_LEN + 1];
        invoke_context.mock_set_remaining(cost * (max_tries - 1));
        assert_matches!(
            try_find_program_address(&mut invoke_context, &[exceeded_seed], &address),
            Result::Err(error) if error.downcast_ref::<SyscallError>().unwrap() == &SyscallError::BadSeeds(PubkeyError::MaxSeedLengthExceeded)
        );
        let exceeded_seeds: &[&[u8]] = &[
            &[1],
            &[2],
            &[3],
            &[4],
            &[5],
            &[6],
            &[7],
            &[8],
            &[9],
            &[10],
            &[11],
            &[12],
            &[13],
            &[14],
            &[15],
            &[16],
            &[17],
        ];
        invoke_context.mock_set_remaining(cost * (max_tries - 1));
        assert_matches!(
            try_find_program_address(&mut invoke_context, exceeded_seeds, &address),
            Result::Err(error) if error.downcast_ref::<SyscallError>().unwrap() == &SyscallError::BadSeeds(PubkeyError::MaxSeedLengthExceeded)
        );

        assert_matches!(
            call_program_address_common(
                &mut invoke_context,
                seeds,
                &address,
                true,
                SyscallTryFindProgramAddress::rust,
            ),
            Result::Err(error) if error.downcast_ref::<SyscallError>().unwrap() == &SyscallError::CopyOverlapping
        );
    }

    #[test]
    fn test_syscall_big_mod_exp() {
        let config = Config::default();
        prepare_mockup!(invoke_context, program_id, bpf_loader::id());

        const VADDR_PARAMS: u64 = 0x100000000;
        const VADDR_BASE: u64 = 0x200000000;
        const VADDR_EXPONENT: u64 = 0x300000000;
        const VADDR_MODULUS: u64 = 0x400000000;
        const VADDR_OUT: u64 = 0x500000000;

        let base = [0x03];
        let exponent = [
            0x2e, 0xfc, 0xff, 0xff, 0xfe, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
            0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
            0xff, 0xff, 0xff, 0xff,
        ];
        let modulus = [
            0x2f, 0xfc, 0xff, 0xff, 0xfe, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
            0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
            0xff, 0xff, 0xff, 0xff,
        ];
        let mut data_out = [0u8; 32];
        let mut expected = [0u8; 32];
        expected[0] = 1;
        assert_eq!(
            big_mod_exp(&base, &exponent, &modulus),
            Some(expected.to_vec())
        );
        let params = BigModExpParams {
            base: VADDR_BASE,
            base_len: base.len() as u64,
            exponent: VADDR_EXPONENT,
            exponent_len: exponent.len() as u64,
            modulus: VADDR_MODULUS,
            modulus_len: modulus.len() as u64,
        };

        let memory_mapping = unsafe {
            MemoryMapping::new(
                vec![
                    MemoryRegion::new(bytes_of(&params), VADDR_PARAMS),
                    MemoryRegion::new(bytes_of_slice(&base), VADDR_BASE),
                    MemoryRegion::new(bytes_of_slice(&exponent), VADDR_EXPONENT),
                    MemoryRegion::new(bytes_of_slice(&modulus), VADDR_MODULUS),
                    MemoryRegion::new(bytes_of_slice_mut(&mut data_out), VADDR_OUT),
                ],
                &config,
                SBPFVersion::V3,
            )
            .unwrap()
        };
        invoke_context
            .memory_contexts
            .mock_set_mapping_abi_v1(memory_mapping);
        let budget = invoke_context.get_execution_cost();
        let cost = budget.big_modular_exponentiation_base_cost
            + budget
                .big_mod_exp_operation_cost(params.base_len, params.modulus_len, &exponent)
                .unwrap();
        invoke_context.mock_set_remaining(cost);

        let result = SyscallBigModExp::rust(&mut invoke_context, VADDR_PARAMS, VADDR_OUT, 0, 0, 0);

        assert_eq!(result.unwrap(), SUCCESS);
        assert_eq!(data_out, expected);
    }

    #[test]
    fn test_syscall_big_mod_exp_invalid_modulus() {
        let config = Config::default();
        prepare_mockup!(invoke_context, program_id, bpf_loader::id());

        const VADDR_PARAMS: u64 = 0x100000000;
        const VADDR_BASE: u64 = 0x200000000;
        const VADDR_EXPONENT: u64 = 0x300000000;
        const VADDR_MODULUS: u64 = 0x400000000;
        const VADDR_OUT: u64 = 0x500000000;

        let base = [0x05];
        let exponent = [0x02];
        let modulus = [0x02];
        let mut data_out = [0u8; 1];
        let params = BigModExpParams {
            base: VADDR_BASE,
            base_len: base.len() as u64,
            exponent: VADDR_EXPONENT,
            exponent_len: exponent.len() as u64,
            modulus: VADDR_MODULUS,
            modulus_len: modulus.len() as u64,
        };

        let memory_mapping = unsafe {
            MemoryMapping::new(
                vec![
                    MemoryRegion::new(bytes_of(&params), VADDR_PARAMS),
                    MemoryRegion::new(bytes_of_slice(&base), VADDR_BASE),
                    MemoryRegion::new(bytes_of_slice(&exponent), VADDR_EXPONENT),
                    MemoryRegion::new(bytes_of_slice(&modulus), VADDR_MODULUS),
                    MemoryRegion::new(bytes_of_slice_mut(&mut data_out), VADDR_OUT),
                ],
                &config,
                SBPFVersion::V3,
            )
            .unwrap()
        };
        invoke_context
            .memory_contexts
            .mock_set_mapping_abi_v1(memory_mapping);
        let budget = invoke_context.get_execution_cost();
        let cost = budget.big_modular_exponentiation_base_cost
            + budget
                .big_mod_exp_operation_cost(params.base_len, params.modulus_len, &exponent)
                .unwrap();
        invoke_context.mock_set_remaining(cost);

        let result = SyscallBigModExp::rust(&mut invoke_context, VADDR_PARAMS, VADDR_OUT, 0, 0, 0);

        assert_matches!(
            result,
            Result::Err(error) if error.downcast_ref::<SyscallError>().unwrap() == &SyscallError::InvalidAttribute
        );
        assert_eq!(data_out, [0x00]);
    }

    #[test]
    fn test_syscall_big_mod_exp_overlapping_result() {
        let config = Config::default();
        prepare_mockup!(invoke_context, program_id, bpf_loader::id());

        const VADDR_PARAMS: u64 = 0x100000000;
        const VADDR_BASE: u64 = 0x200000000;
        const VADDR_EXPONENT: u64 = 0x300000000;
        const VADDR_MODULUS: u64 = 0x400000000;
        let mut base = [0x05];
        let exponent = [0x02];
        let modulus = [0x07];
        assert_eq!(big_mod_exp(&[0x05], &[0x02], &[0x07]), Some(vec![0x04]));
        let params = BigModExpParams {
            base: VADDR_BASE,
            base_len: 1,
            exponent: VADDR_EXPONENT,
            exponent_len: 1,
            modulus: VADDR_MODULUS,
            modulus_len: 1,
        };

        let memory_mapping = unsafe {
            MemoryMapping::new(
                vec![
                    MemoryRegion::new(bytes_of(&params), VADDR_PARAMS),
                    MemoryRegion::new(bytes_of_slice_mut(&mut base), VADDR_BASE),
                    MemoryRegion::new(bytes_of_slice(&exponent), VADDR_EXPONENT),
                    MemoryRegion::new(bytes_of_slice(&modulus), VADDR_MODULUS),
                ],
                &config,
                SBPFVersion::V3,
            )
            .unwrap()
        };
        invoke_context
            .memory_contexts
            .mock_set_mapping_abi_v1(memory_mapping);
        let budget = invoke_context.get_execution_cost();
        let cost = budget.big_modular_exponentiation_base_cost
            + budget
                .big_mod_exp_operation_cost(params.base_len, params.modulus_len, &exponent)
                .unwrap();
        invoke_context.mock_set_remaining(cost);

        let result = SyscallBigModExp::rust(&mut invoke_context, VADDR_PARAMS, VADDR_BASE, 0, 0, 0);

        assert_eq!(result.unwrap(), SUCCESS);
        assert_eq!(base, [0x04]);
    }

    #[test]
    fn test_syscall_big_mod_exp_abort_conditions() {
        let config = Config::default();
        prepare_mockup!(invoke_context, program_id, bpf_loader::id());

        const VADDR_PARAMS: u64 = 0x100000000;
        const VADDR_DATA: u64 = 0x200000000;
        const VADDR_OUT: u64 = 0x300000000;
        let data = [0u8; 1];
        let mut data_out = [0u8; 1];
        let params = BigModExpParams {
            base: VADDR_DATA,
            base_len: BIG_MOD_EXP_MAX_BYTES + 1,
            exponent: VADDR_DATA,
            exponent_len: 0,
            modulus: VADDR_DATA,
            modulus_len: 1,
        };

        let memory_mapping = unsafe {
            MemoryMapping::new(
                vec![
                    MemoryRegion::new(bytes_of(&params), VADDR_PARAMS),
                    MemoryRegion::new(bytes_of_slice(&data), VADDR_DATA),
                    MemoryRegion::new(bytes_of_slice_mut(&mut data_out), VADDR_OUT),
                ],
                &config,
                SBPFVersion::V3,
            )
            .unwrap()
        };
        invoke_context
            .memory_contexts
            .mock_set_mapping_abi_v1(memory_mapping);

        let result = SyscallBigModExp::rust(&mut invoke_context, VADDR_PARAMS, VADDR_OUT, 0, 0, 0);
        assert_matches!(
            result,
            Result::Err(error) if error.downcast_ref::<SyscallError>().unwrap() == &SyscallError::InvalidLength
        );
    }

    #[test]
    fn test_syscall_get_epoch_stake_total_stake() {
        let config = Config::default();
        let compute_cost = SVMTransactionExecutionCost::default();
        let mut compute_budget = SVMTransactionExecutionBudget::default();
        let sysvar_cache = Arc::<SysvarCache>::default();

        const EXPECTED_TOTAL_STAKE: u64 = 200_000_000_000_000;

        struct MockCallback {}
        impl InvokeContextCallback for MockCallback {
            fn get_epoch_stake(&self) -> u64 {
                EXPECTED_TOTAL_STAKE
            }
            // Vote accounts are not needed for this test.
        }

        // Compute units, as specified by SIMD-0133.
        // cu = syscall_base_cost
        let expected_cus = compute_cost.syscall_base_cost;

        // Set the compute budget to the expected CUs to ensure the syscall
        // doesn't exceed the expected usage.
        compute_budget.compute_unit_limit = expected_cus;

        with_mock_invoke_context!(invoke_context, transaction_context, vec![]);
        let feature_set = SVMFeatureSet::default();
        let program_runtime_environments = ProgramRuntimeEnvironments::mock();
        invoke_context.environment_config = EnvironmentConfig::new(
            Hash::default(),
            0,
            &MockCallback {},
            &feature_set,
            &program_runtime_environments,
            &sysvar_cache,
        );
        invoke_context.mock_set_remaining(compute_budget.compute_unit_limit);

        let null_pointer_var = std::ptr::null::<Pubkey>() as u64;

        let memory_mapping =
            unsafe { MemoryMapping::new(vec![], &config, SBPFVersion::V3).unwrap() };
        invoke_context
            .memory_contexts
            .mock_set_mapping_abi_v1(memory_mapping);

        let result =
            SyscallGetEpochStake::rust(&mut invoke_context, null_pointer_var, 0, 0, 0, 0).unwrap();

        assert_eq!(result, EXPECTED_TOTAL_STAKE);
    }

    #[test]
    fn test_syscall_get_epoch_stake_vote_account_stake() {
        let config = Config::default();
        let mut compute_budget = SVMTransactionExecutionBudget::default();
        let compute_cost = SVMTransactionExecutionCost::default();
        let sysvar_cache = Arc::<SysvarCache>::default();

        const TARGET_VOTE_ADDRESS: Pubkey = Pubkey::new_from_array([2; 32]);
        const EXPECTED_EPOCH_STAKE: u64 = 55_000_000_000;

        struct MockCallback {}
        impl InvokeContextCallback for MockCallback {
            // Total stake is not needed for this test.
            fn get_epoch_stake_for_vote_account(&self, vote_address: &Pubkey) -> u64 {
                if *vote_address == TARGET_VOTE_ADDRESS {
                    EXPECTED_EPOCH_STAKE
                } else {
                    0
                }
            }
        }

        // Compute units, as specified by SIMD-0133.
        // cu = syscall_base_cost
        //     + floor(32/cpi_bytes_per_unit)
        //     + mem_op_base_cost
        let expected_cus = compute_cost.syscall_base_cost
            + (PUBKEY_BYTES as u64) / compute_cost.cpi_bytes_per_unit
            + compute_cost.mem_op_base_cost;

        // Set the compute budget to the expected CUs to ensure the syscall
        // doesn't exceed the expected usage.
        compute_budget.compute_unit_limit = expected_cus;

        with_mock_invoke_context!(invoke_context, transaction_context, vec![]);
        let feature_set = SVMFeatureSet::default();
        let program_runtime_environments = ProgramRuntimeEnvironments::mock();
        invoke_context.environment_config = EnvironmentConfig::new(
            Hash::default(),
            0,
            &MockCallback {},
            &feature_set,
            &program_runtime_environments,
            &sysvar_cache,
        );

        {
            // The syscall aborts the virtual machine if not all bytes in VM
            // memory range `[vote_addr, vote_addr + 32)` are readable.
            let vote_address_var = 0x100000000;
            let memory = [2; 31];

            let memory_mapping = unsafe {
                MemoryMapping::new(
                    vec![
                        // Invalid read-only memory region.
                        MemoryRegion::new(&raw const memory, vote_address_var),
                    ],
                    &config,
                    SBPFVersion::V3,
                )
                .unwrap()
            };
            invoke_context
                .memory_contexts
                .mock_set_mapping_abi_v1(memory_mapping);

            let result =
                SyscallGetEpochStake::rust(&mut invoke_context, vote_address_var, 0, 0, 0, 0);

            assert_access_violation!(result, vote_address_var, 32);
        }

        invoke_context.mock_set_remaining(compute_budget.compute_unit_limit);
        {
            // Otherwise, the syscall returns a `u64` integer representing the
            // total active stake delegated to the vote account at the provided
            // address.
            let vote_address_var = 0x100000000;

            let memory_mapping = unsafe {
                MemoryMapping::new(
                    vec![MemoryRegion::new(
                        bytes_of(&TARGET_VOTE_ADDRESS),
                        vote_address_var,
                    )],
                    &config,
                    SBPFVersion::V3,
                )
                .unwrap()
            };
            invoke_context
                .memory_contexts
                .mock_set_mapping_abi_v1(memory_mapping);

            let result =
                SyscallGetEpochStake::rust(&mut invoke_context, vote_address_var, 0, 0, 0, 0)
                    .unwrap();

            assert_eq!(result, EXPECTED_EPOCH_STAKE);
        }

        invoke_context.mock_set_remaining(compute_budget.compute_unit_limit);
        {
            // If the provided vote address corresponds to an account that is
            // not a vote account or does not exist, the syscall will write
            // `0` for active stake.
            let vote_address_var = 0x100000000;
            let not_a_vote_address = Pubkey::new_unique(); // Not a vote account.

            let memory_mapping = unsafe {
                MemoryMapping::new(
                    vec![MemoryRegion::new(
                        bytes_of(&not_a_vote_address),
                        vote_address_var,
                    )],
                    &config,
                    SBPFVersion::V3,
                )
                .unwrap()
            };
            invoke_context
                .memory_contexts
                .mock_set_mapping_abi_v1(memory_mapping);

            let result =
                SyscallGetEpochStake::rust(&mut invoke_context, vote_address_var, 0, 0, 0, 0)
                    .unwrap();

            assert_eq!(result, 0); // `0` for active stake.
        }
    }

    #[test]
    fn test_check_type_assumptions() {
        check_type_assumptions();
    }

    fn bytes_of<T>(val: &T) -> *const [u8] {
        let size = mem::size_of::<T>();
        core::ptr::slice_from_raw_parts(std::slice::from_ref(val).as_ptr().cast(), size)
    }

    fn bytes_of_mut<T>(val: &mut T) -> *mut [u8] {
        let size = mem::size_of::<T>();
        core::ptr::slice_from_raw_parts_mut(slice::from_mut(val).as_mut_ptr().cast(), size)
    }

    fn bytes_of_slice<T>(val: &[T]) -> *const [u8] {
        let size = val.len().wrapping_mul(mem::size_of::<T>());
        core::ptr::slice_from_raw_parts(val.as_ptr().cast(), size)
    }

    fn bytes_of_slice_mut<T>(val: &mut [T]) -> *mut [u8] {
        let size = val.len().wrapping_mul(mem::size_of::<T>());
        core::ptr::slice_from_raw_parts_mut(val.as_mut_ptr().cast(), size)
    }

    #[test_case(0x100000004, 0x100000004, &[0x00, 0x00, 0x00, 0x00])] // Intra region match
    #[test_case(0x100000003, 0x100000004, &[0xFF, 0xFF, 0xFF, 0xFF])] // Intra region down
    #[test_case(0x100000005, 0x100000004, &[0x01, 0x00, 0x00, 0x00])] // Intra region up
    #[test_case(0x100000004, 0x200000004, &[0x00, 0x00, 0x00, 0x00])] // Inter region match
    #[test_case(0x100000003, 0x200000004, &[0xFF, 0xFF, 0xFF, 0xFF])] // Inter region down
    #[test_case(0x100000005, 0x200000004, &[0x01, 0x00, 0x00, 0x00])] // Inter region up
    fn test_memcmp_success(src_a: u64, src_b: u64, expected_result: &[u8; 4]) {
        prepare_mockup!(invoke_context, program_id, bpf_loader::id());
        let mem = (0..12).collect::<Vec<u8>>();
        let mut result_mem = vec![0; 4];
        let config = Config::default();
        let memory_mapping = unsafe {
            MemoryMapping::new(
                vec![
                    MemoryRegion::new(&raw const mem[..], 0x100000000),
                    MemoryRegion::new(&raw const mem[..], 0x200000000),
                    MemoryRegion::new(&raw mut result_mem[..], 0x300000000),
                ],
                &config,
                SBPFVersion::V3,
            )
            .unwrap()
        };
        invoke_context
            .memory_contexts
            .mock_set_mapping_abi_v1(memory_mapping);

        let result = SyscallMemcmp::rust(&mut invoke_context, src_a, src_b, 4, 0x300000000, 0);
        result.unwrap();
        assert_eq!(result_mem, expected_result);
    }

    #[test_case(0x100000002, 0x100000004, 18245498089483734664)] // Down overlapping
    #[test_case(0x100000004, 0x100000002, 6092969436446403628)] // Up overlapping
    #[test_case(0x100000002, 0x100000006, 16598193894146733116)] // Down touching
    #[test_case(0x100000006, 0x100000002, 8940776276357560353)] // Up touching
    #[test_case(0x100000000, 0x100000008, 1288053912680171784)] // Down apart
    #[test_case(0x100000008, 0x100000000, 4652742827052033592)] // Up apart
    #[test_case(0x100000004, 0x200000004, 8833460765081683332)] // Down inter region
    #[test_case(0x200000004, 0x100000004, 11837649335115988407)] // Up inter region
    fn test_memmove_success(dst: u64, src: u64, expected_hash: u64) {
        prepare_mockup!(invoke_context, program_id, bpf_loader::id());
        let mut mem = (0..24).collect::<Vec<u8>>();
        let config = Config::default();
        let memory_mapping = unsafe {
            MemoryMapping::new(
                vec![
                    MemoryRegion::new(&raw mut mem[..12], 0x100000000),
                    MemoryRegion::new(&raw mut mem[12..], 0x200000000),
                ],
                &config,
                SBPFVersion::V3,
            )
            .unwrap()
        };
        invoke_context
            .memory_contexts
            .mock_set_mapping_abi_v1(memory_mapping);

        let result = SyscallMemmove::rust(&mut invoke_context, dst, src, 4, 0, 0);
        result.unwrap();
        let mut hasher = DefaultHasher::new();
        mem.hash(&mut hasher);
        assert_eq!(hasher.finish(), expected_hash);
    }

    #[test_case(0x100000002, 0x00, 6070675560359421890)]
    #[test_case(0x100000002, 0xFF, 3413209638111181029)]
    fn test_memset_success(dst: u64, value: u64, expected_hash: u64) {
        prepare_mockup!(invoke_context, program_id, bpf_loader::id());
        let mut mem = (0..12).collect::<Vec<u8>>();
        let config = Config::default();
        let memory_mapping = unsafe {
            MemoryMapping::new(
                vec![MemoryRegion::new(&raw mut mem[..], 0x100000000)],
                &config,
                SBPFVersion::V3,
            )
            .unwrap()
        };
        invoke_context
            .memory_contexts
            .mock_set_mapping_abi_v1(memory_mapping);

        let result = SyscallMemset::rust(&mut invoke_context, dst, value, 4, 0, 0);
        result.unwrap();
        let mut hasher = DefaultHasher::new();
        mem.hash(&mut hasher);
        assert_eq!(hasher.finish(), expected_hash);
    }

    #[test_case(0x100000002, 0x100000004)] // Down overlapping
    #[test_case(0x100000004, 0x100000002)] // Up overlapping
    fn test_memcpy_overlapping(dst: u64, src: u64) {
        prepare_mockup!(invoke_context, program_id, bpf_loader::id());
        let mut mem = (0..12).collect::<Vec<u8>>();
        let config = Config::default();
        let memory_mapping = unsafe {
            MemoryMapping::new(
                vec![MemoryRegion::new(&raw mut mem[..], 0x100000000)],
                &config,
                SBPFVersion::V3,
            )
            .unwrap()
        };
        invoke_context
            .memory_contexts
            .mock_set_mapping_abi_v1(memory_mapping);

        let result = SyscallMemcpy::rust(&mut invoke_context, dst, src, 4, 0, 0);
        assert_matches!(
            result,
            Result::Err(error) if error.downcast_ref::<SyscallError>().unwrap() == &SyscallError::CopyOverlapping
        );
    }

    #[test_case(0xFFFFFFFFF, 0x100000006, 0xFFFFFFFFF)] // Dst lower bound
    #[test_case(0x100000010, 0x100000006, 0x100000010)] // Dst upper bound
    #[test_case(0x100000002, 0xFFFFFFFFF, 0xFFFFFFFFF)] // Src lower bound
    #[test_case(0x100000002, 0x100000010, 0x100000010)] // Src upper bound
    fn test_memops_access_violation(dst: u64, src: u64, fault_address: u64) {
        prepare_mockup!(invoke_context, program_id, bpf_loader::id());
        let mut mem = (0..12).collect::<Vec<u8>>();
        let config = Config::default();
        let memory_mapping = unsafe {
            MemoryMapping::new(
                vec![MemoryRegion::new(&raw mut mem[..], 0x100000000)],
                &config,
                SBPFVersion::V3,
            )
            .unwrap()
        };
        invoke_context
            .memory_contexts
            .mock_set_mapping_abi_v1(memory_mapping);

        let result = SyscallMemcpy::rust(&mut invoke_context, dst, src, 4, 0, 0);
        assert_access_violation!(result, fault_address, 4);
        let result = SyscallMemmove::rust(&mut invoke_context, dst, src, 4, 0, 0);
        assert_access_violation!(result, fault_address, 4);
        let result = SyscallMemcmp::rust(&mut invoke_context, dst, src, 4, 0, 0);
        assert_access_violation!(result, fault_address, 4);
    }

    #[test_case(0xFFFFFFFFF)] // Dst lower bound
    #[test_case(0x100000010)] // Dst upper bound
    fn test_memset_access_violation(dst: u64) {
        prepare_mockup!(invoke_context, program_id, bpf_loader::id());
        let mut mem = (0..12).collect::<Vec<u8>>();
        let config = Config::default();
        let memory_mapping = unsafe {
            MemoryMapping::new(
                vec![MemoryRegion::new(&raw mut mem[..], 0x100000000)],
                &config,
                SBPFVersion::V3,
            )
            .unwrap()
        };
        invoke_context
            .memory_contexts
            .mock_set_mapping_abi_v1(memory_mapping);

        let result = SyscallMemset::rust(&mut invoke_context, dst, 0, 4, 0, 0);
        assert_access_violation!(result, dst, 4);
    }

    #[test]
    fn test_memcmp_result_access_violation() {
        prepare_mockup!(invoke_context, program_id, bpf_loader::id());
        let mem = (0..12).collect::<Vec<u8>>();
        let config = Config::default();
        let memory_mapping = unsafe {
            MemoryMapping::new(
                vec![MemoryRegion::new(&raw const mem[..], 0x100000000)],
                &config,
                SBPFVersion::V3,
            )
            .unwrap()
        };
        invoke_context
            .memory_contexts
            .mock_set_mapping_abi_v1(memory_mapping);

        let result = SyscallMemcmp::rust(
            &mut invoke_context,
            0x100000000,
            0x100000000,
            4,
            0x100000000,
            0,
        );
        assert_access_violation!(result, 0x100000000, 4);
    }

    #[test]
    fn test_syscall_bls12_381_g1_add() {
        use {
            solana_curve25519::curve_syscall_traits::ADD,
            solana_define_syscall::curve_constants::{BLS12_381_G1_BE, BLS12_381_G1_LE},
        };

        let config = Config::default();
        prepare_mockup!(invoke_context, program_id, bpf_loader::id());

        let p1_bytes_be: [u8; 96] = [
            9, 86, 169, 212, 236, 245, 17, 101, 127, 183, 56, 13, 99, 100, 183, 133, 57, 107, 96,
            220, 198, 197, 2, 215, 225, 175, 212, 57, 168, 143, 104, 127, 117, 242, 180, 200, 162,
            135, 72, 155, 88, 154, 58, 90, 58, 46, 248, 176, 10, 206, 25, 112, 240, 1, 57, 89, 10,
            30, 165, 94, 164, 252, 219, 225, 133, 214, 161, 4, 118, 177, 123, 53, 57, 53, 233, 255,
            112, 117, 241, 247, 185, 195, 232, 36, 123, 31, 221, 6, 57, 176, 251, 163, 195, 39, 35,
            175,
        ];
        let p2_bytes_be: [u8; 96] = [
            13, 32, 61, 215, 83, 124, 186, 189, 82, 0, 79, 244, 67, 167, 21, 50, 48, 229, 8, 107,
            51, 15, 19, 47, 75, 77, 246, 185, 63, 66, 143, 109, 237, 211, 153, 146, 163, 175, 74,
            69, 50, 198, 235, 218, 9, 170, 225, 46, 22, 211, 116, 84, 32, 115, 130, 224, 106, 250,
            205, 143, 238, 115, 74, 207, 238, 193, 232, 16, 59, 140, 20, 252, 7, 34, 144, 47, 137,
            56, 190, 170, 235, 189, 238, 45, 97, 58, 199, 202, 45, 164, 139, 200, 190, 215, 9, 59,
        ];
        let expected_sum_be: [u8; 96] = [
            23, 62, 255, 137, 157, 188, 98, 86, 192, 102, 136, 171, 187, 49, 155, 83, 204, 133,
            217, 144, 137, 103, 15, 4, 116, 75, 127, 65, 29, 89, 223, 147, 32, 161, 91, 104, 96,
            211, 239, 102, 233, 95, 48, 130, 207, 154, 19, 189, 18, 112, 102, 145, 36, 73, 17, 27,
            47, 96, 116, 45, 56, 25, 16, 191, 56, 21, 86, 216, 133, 245, 207, 71, 158, 31, 29, 51,
            84, 185, 134, 138, 64, 68, 55, 161, 55, 153, 214, 155, 250, 21, 233, 4, 3, 117, 41,
            239,
        ];
        let p1_bytes_le: [u8; 96] = [
            176, 248, 46, 58, 90, 58, 154, 88, 155, 72, 135, 162, 200, 180, 242, 117, 127, 104,
            143, 168, 57, 212, 175, 225, 215, 2, 197, 198, 220, 96, 107, 57, 133, 183, 100, 99, 13,
            56, 183, 127, 101, 17, 245, 236, 212, 169, 86, 9, 175, 35, 39, 195, 163, 251, 176, 57,
            6, 221, 31, 123, 36, 232, 195, 185, 247, 241, 117, 112, 255, 233, 53, 57, 53, 123, 177,
            118, 4, 161, 214, 133, 225, 219, 252, 164, 94, 165, 30, 10, 89, 57, 1, 240, 112, 25,
            206, 10,
        ];
        let p2_bytes_le: [u8; 96] = [
            46, 225, 170, 9, 218, 235, 198, 50, 69, 74, 175, 163, 146, 153, 211, 237, 109, 143, 66,
            63, 185, 246, 77, 75, 47, 19, 15, 51, 107, 8, 229, 48, 50, 21, 167, 67, 244, 79, 0, 82,
            189, 186, 124, 83, 215, 61, 32, 13, 59, 9, 215, 190, 200, 139, 164, 45, 202, 199, 58,
            97, 45, 238, 189, 235, 170, 190, 56, 137, 47, 144, 34, 7, 252, 20, 140, 59, 16, 232,
            193, 238, 207, 74, 115, 238, 143, 205, 250, 106, 224, 130, 115, 32, 84, 116, 211, 22,
        ];
        let expected_sum_le: [u8; 96] = [
            189, 19, 154, 207, 130, 48, 95, 233, 102, 239, 211, 96, 104, 91, 161, 32, 147, 223, 89,
            29, 65, 127, 75, 116, 4, 15, 103, 137, 144, 217, 133, 204, 83, 155, 49, 187, 171, 136,
            102, 192, 86, 98, 188, 157, 137, 255, 62, 23, 239, 41, 117, 3, 4, 233, 21, 250, 155,
            214, 153, 55, 161, 55, 68, 64, 138, 134, 185, 84, 51, 29, 31, 158, 71, 207, 245, 133,
            216, 86, 21, 56, 191, 16, 25, 56, 45, 116, 96, 47, 27, 17, 73, 36, 145, 102, 112, 18,
        ];

        let p1_be_va = 0x100000000;
        let p2_be_va = 0x200000000;
        let p1_le_va = 0x300000000;
        let p2_le_va = 0x400000000;
        let result_be_va = 0x500000000;
        let result_le_va = 0x600000000;

        let mut result_be_buf = [0u8; 96];
        let mut result_le_buf = [0u8; 96];

        let memory_mapping = unsafe {
            MemoryMapping::new(
                vec![
                    MemoryRegion::new(&raw const p1_bytes_be, p1_be_va),
                    MemoryRegion::new(&raw const p2_bytes_be, p2_be_va),
                    MemoryRegion::new(&raw mut result_be_buf, result_be_va),
                    MemoryRegion::new(&raw const p1_bytes_le, p1_le_va),
                    MemoryRegion::new(&raw const p2_bytes_le, p2_le_va),
                    MemoryRegion::new(&raw mut result_le_buf, result_le_va),
                ],
                &config,
                SBPFVersion::V3,
            )
            .unwrap()
        };
        invoke_context
            .memory_contexts
            .mock_set_mapping_abi_v1(memory_mapping);

        let bls12_381_g1_add_cost = invoke_context.get_execution_cost().bls12_381_g1_add_cost;
        invoke_context.mock_set_remaining(2 * bls12_381_g1_add_cost);

        let result = SyscallCurveGroupOps::rust(
            &mut invoke_context,
            BLS12_381_G1_BE,
            ADD,
            p1_be_va,
            p2_be_va,
            result_be_va,
        );

        assert_eq!(0, result.unwrap());
        assert_eq!(result_be_buf, expected_sum_be);

        let result = SyscallCurveGroupOps::rust(
            &mut invoke_context,
            BLS12_381_G1_LE,
            ADD,
            p1_le_va,
            p2_le_va,
            result_le_va,
        );

        assert_eq!(0, result.unwrap());
        assert_eq!(result_le_buf, expected_sum_le);
    }

    #[test]
    fn test_syscall_bls12_381_g1_sub() {
        use {
            solana_curve25519::curve_syscall_traits::SUB,
            solana_define_syscall::curve_constants::{BLS12_381_G1_BE, BLS12_381_G1_LE},
        };

        let config = Config::default();
        prepare_mockup!(invoke_context, program_id, bpf_loader::id());

        let sub_p1_be: [u8; 96] = [
            6, 126, 67, 177, 221, 168, 219, 147, 17, 32, 109, 112, 204, 95, 207, 179, 227, 202, 32,
            250, 118, 43, 195, 105, 176, 47, 188, 43, 181, 226, 123, 119, 132, 240, 97, 172, 225,
            247, 180, 76, 58, 229, 188, 121, 247, 28, 245, 198, 17, 128, 94, 239, 206, 10, 10, 20,
            148, 186, 226, 202, 12, 196, 71, 72, 167, 44, 87, 64, 24, 214, 238, 218, 6, 166, 113,
            165, 178, 8, 221, 0, 21, 154, 72, 160, 158, 70, 46, 244, 127, 4, 250, 158, 31, 2, 130,
            152,
        ];
        let sub_p2_be: [u8; 96] = [
            12, 173, 131, 106, 17, 172, 169, 46, 205, 228, 83, 25, 204, 216, 118, 223, 16, 102, 52,
            235, 202, 255, 183, 91, 99, 78, 141, 169, 14, 244, 161, 28, 240, 32, 214, 46, 0, 93,
            106, 73, 41, 176, 220, 160, 251, 37, 18, 110, 15, 86, 67, 210, 137, 114, 71, 220, 167,
            121, 177, 224, 142, 151, 152, 29, 206, 12, 35, 6, 46, 60, 53, 127, 84, 78, 231, 88, 49,
            95, 219, 36, 224, 182, 0, 253, 136, 115, 59, 15, 80, 229, 136, 103, 27, 211, 120, 90,
        ];
        let expected_sub_be: [u8; 96] = [
            13, 144, 131, 116, 67, 229, 136, 165, 135, 146, 181, 191, 197, 215, 68, 126, 103, 158,
            231, 50, 49, 105, 8, 243, 53, 209, 99, 16, 39, 177, 211, 99, 128, 164, 37, 101, 139,
            186, 14, 225, 84, 210, 120, 16, 203, 115, 160, 49, 10, 243, 68, 241, 87, 193, 186, 179,
            87, 214, 88, 39, 123, 126, 136, 31, 178, 134, 203, 222, 127, 206, 218, 240, 135, 183,
            93, 145, 136, 148, 174, 238, 159, 0, 117, 212, 171, 247, 148, 197, 206, 7, 225, 81,
            114, 74, 63, 201,
        ];
        let sub_p1_le: [u8; 96] = [
            198, 245, 28, 247, 121, 188, 229, 58, 76, 180, 247, 225, 172, 97, 240, 132, 119, 123,
            226, 181, 43, 188, 47, 176, 105, 195, 43, 118, 250, 32, 202, 227, 179, 207, 95, 204,
            112, 109, 32, 17, 147, 219, 168, 221, 177, 67, 126, 6, 152, 130, 2, 31, 158, 250, 4,
            127, 244, 46, 70, 158, 160, 72, 154, 21, 0, 221, 8, 178, 165, 113, 166, 6, 218, 238,
            214, 24, 64, 87, 44, 167, 72, 71, 196, 12, 202, 226, 186, 148, 20, 10, 10, 206, 239,
            94, 128, 17,
        ];
        let sub_p2_le: [u8; 96] = [
            110, 18, 37, 251, 160, 220, 176, 41, 73, 106, 93, 0, 46, 214, 32, 240, 28, 161, 244,
            14, 169, 141, 78, 99, 91, 183, 255, 202, 235, 52, 102, 16, 223, 118, 216, 204, 25, 83,
            228, 205, 46, 169, 172, 17, 106, 131, 173, 12, 90, 120, 211, 27, 103, 136, 229, 80, 15,
            59, 115, 136, 253, 0, 182, 224, 36, 219, 95, 49, 88, 231, 78, 84, 127, 53, 60, 46, 6,
            35, 12, 206, 29, 152, 151, 142, 224, 177, 121, 167, 220, 71, 114, 137, 210, 67, 86, 15,
        ];
        let expected_sub_le: [u8; 96] = [
            49, 160, 115, 203, 16, 120, 210, 84, 225, 14, 186, 139, 101, 37, 164, 128, 99, 211,
            177, 39, 16, 99, 209, 53, 243, 8, 105, 49, 50, 231, 158, 103, 126, 68, 215, 197, 191,
            181, 146, 135, 165, 136, 229, 67, 116, 131, 144, 13, 201, 63, 74, 114, 81, 225, 7, 206,
            197, 148, 247, 171, 212, 117, 0, 159, 238, 174, 148, 136, 145, 93, 183, 135, 240, 218,
            206, 127, 222, 203, 134, 178, 31, 136, 126, 123, 39, 88, 214, 87, 179, 186, 193, 87,
            241, 68, 243, 10,
        ];

        let p1_be_va = 0x100000000;
        let p2_be_va = 0x200000000;
        let p1_le_va = 0x300000000;
        let p2_le_va = 0x400000000;
        let result_be_va = 0x500000000;
        let result_le_va = 0x600000000;

        let mut result_be_buf = [0u8; 96];
        let mut result_le_buf = [0u8; 96];

        let memory_mapping = unsafe {
            MemoryMapping::new(
                vec![
                    MemoryRegion::new(&raw const sub_p1_be, p1_be_va),
                    MemoryRegion::new(&raw const sub_p2_be, p2_be_va),
                    MemoryRegion::new(&raw mut result_be_buf, result_be_va),
                    MemoryRegion::new(&raw const sub_p1_le, p1_le_va),
                    MemoryRegion::new(&raw const sub_p2_le, p2_le_va),
                    MemoryRegion::new(&raw mut result_le_buf, result_le_va),
                ],
                &config,
                SBPFVersion::V3,
            )
            .unwrap()
        };
        invoke_context
            .memory_contexts
            .mock_set_mapping_abi_v1(memory_mapping);

        let bls12_381_g1_subtract_cost = invoke_context
            .get_execution_cost()
            .bls12_381_g1_subtract_cost;
        invoke_context.mock_set_remaining(2 * bls12_381_g1_subtract_cost);

        let result = SyscallCurveGroupOps::rust(
            &mut invoke_context,
            BLS12_381_G1_BE,
            SUB,
            p1_be_va,
            p2_be_va,
            result_be_va,
        );

        assert_eq!(0, result.unwrap());
        assert_eq!(result_be_buf, expected_sub_be);

        let result = SyscallCurveGroupOps::rust(
            &mut invoke_context,
            BLS12_381_G1_LE,
            SUB,
            p1_le_va,
            p2_le_va,
            result_le_va,
        );

        assert_eq!(0, result.unwrap());
        assert_eq!(result_le_buf, expected_sub_le);
    }

    #[test]
    fn test_syscall_bls12_381_g1_mul() {
        use {
            solana_curve25519::curve_syscall_traits::MUL,
            solana_define_syscall::curve_constants::{BLS12_381_G1_BE, BLS12_381_G1_LE},
        };

        let config = Config::default();
        prepare_mockup!(invoke_context, program_id, bpf_loader::id());

        let mul_point_be: [u8; 96] = [
            20, 18, 233, 201, 110, 206, 56, 32, 8, 44, 140, 121, 37, 196, 157, 56, 180, 134, 164,
            33, 180, 130, 147, 7, 26, 239, 183, 163, 219, 85, 143, 197, 247, 243, 117, 252, 201,
            171, 156, 90, 210, 7, 43, 92, 89, 130, 165, 224, 5, 101, 24, 54, 189, 22, 73, 76, 145,
            136, 99, 59, 51, 255, 124, 43, 61, 8, 121, 30, 118, 90, 254, 12, 126, 92, 152, 78, 44,
            231, 126, 56, 220, 35, 54, 117, 2, 175, 190, 105, 138, 188, 202, 36, 171, 12, 231, 225,
        ];
        let mul_scalar_be: [u8; 32] = [
            29, 192, 111, 151, 187, 37, 109, 91, 129, 223, 188, 225, 117, 3, 120, 162, 107, 66,
            159, 255, 61, 128, 41, 32, 242, 95, 232, 202, 106, 188, 154, 147,
        ];
        let expected_mul_be: [u8; 96] = [
            22, 101, 72, 255, 3, 247, 39, 218, 234, 117, 208, 91, 158, 114, 126, 55, 166, 71, 227,
            205, 6, 124, 55, 255, 167, 66, 154, 237, 83, 143, 8, 179, 98, 185, 162, 164, 170, 62,
            141, 4, 1, 179, 41, 49, 95, 212, 139, 227, 18, 125, 245, 10, 169, 201, 171, 172, 152,
            1, 105, 81, 159, 160, 252, 184, 80, 59, 165, 170, 185, 114, 248, 208, 228, 111, 229,
            200, 221, 204, 9, 120, 153, 142, 88, 240, 228, 164, 157, 79, 72, 55, 119, 239, 56, 104,
            54, 58,
        ];
        let mul_point_le: [u8; 96] = [
            224, 165, 130, 89, 92, 43, 7, 210, 90, 156, 171, 201, 252, 117, 243, 247, 197, 143, 85,
            219, 163, 183, 239, 26, 7, 147, 130, 180, 33, 164, 134, 180, 56, 157, 196, 37, 121,
            140, 44, 8, 32, 56, 206, 110, 201, 233, 18, 20, 225, 231, 12, 171, 36, 202, 188, 138,
            105, 190, 175, 2, 117, 54, 35, 220, 56, 126, 231, 44, 78, 152, 92, 126, 12, 254, 90,
            118, 30, 121, 8, 61, 43, 124, 255, 51, 59, 99, 136, 145, 76, 73, 22, 189, 54, 24, 101,
            5,
        ];
        let mul_scalar_le: [u8; 32] = [
            147, 154, 188, 106, 202, 232, 95, 242, 32, 41, 128, 61, 255, 159, 66, 107, 162, 120, 3,
            117, 225, 188, 223, 129, 91, 109, 37, 187, 151, 111, 192, 29,
        ];
        let expected_mul_le: [u8; 96] = [
            227, 139, 212, 95, 49, 41, 179, 1, 4, 141, 62, 170, 164, 162, 185, 98, 179, 8, 143, 83,
            237, 154, 66, 167, 255, 55, 124, 6, 205, 227, 71, 166, 55, 126, 114, 158, 91, 208, 117,
            234, 218, 39, 247, 3, 255, 72, 101, 22, 58, 54, 104, 56, 239, 119, 55, 72, 79, 157,
            164, 228, 240, 88, 142, 153, 120, 9, 204, 221, 200, 229, 111, 228, 208, 248, 114, 185,
            170, 165, 59, 80, 184, 252, 160, 159, 81, 105, 1, 152, 172, 171, 201, 169, 10, 245,
            125, 18,
        ];

        let scalar_be_va = 0x100000000;
        let point_be_va = 0x200000000;
        let scalar_le_va = 0x300000000;
        let point_le_va = 0x400000000;
        let result_be_va = 0x500000000;
        let result_le_va = 0x600000000;

        let mut result_be_buf = [0u8; 96];
        let mut result_le_buf = [0u8; 96];

        let memory_mapping = unsafe {
            MemoryMapping::new(
                vec![
                    MemoryRegion::new(&raw const mul_scalar_be, scalar_be_va),
                    MemoryRegion::new(&raw const mul_point_be, point_be_va),
                    MemoryRegion::new(&raw mut result_be_buf, result_be_va),
                    MemoryRegion::new(&raw const mul_scalar_le, scalar_le_va),
                    MemoryRegion::new(&raw const mul_point_le, point_le_va),
                    MemoryRegion::new(&raw mut result_le_buf, result_le_va),
                ],
                &config,
                SBPFVersion::V3,
            )
            .unwrap()
        };
        invoke_context
            .memory_contexts
            .mock_set_mapping_abi_v1(memory_mapping);

        let bls12_381_g1_multiply_cost = invoke_context
            .get_execution_cost()
            .bls12_381_g1_multiply_cost;
        invoke_context.mock_set_remaining(2 * bls12_381_g1_multiply_cost);

        let result = SyscallCurveGroupOps::rust(
            &mut invoke_context,
            BLS12_381_G1_BE,
            MUL,
            scalar_be_va,
            point_be_va,
            result_be_va,
        );

        assert_eq!(0, result.unwrap());
        assert_eq!(result_be_buf, expected_mul_be);

        let result = SyscallCurveGroupOps::rust(
            &mut invoke_context,
            BLS12_381_G1_LE,
            MUL,
            scalar_le_va,
            point_le_va,
            result_le_va,
        );

        assert_eq!(0, result.unwrap());
        assert_eq!(result_le_buf, expected_mul_le);
    }

    #[test]
    fn test_syscall_bls12_381_g2_add() {
        use {
            solana_curve25519::curve_syscall_traits::ADD,
            solana_define_syscall::curve_constants::{BLS12_381_G2_BE, BLS12_381_G2_LE},
        };

        let config = Config::default();
        prepare_mockup!(invoke_context, program_id, bpf_loader::id());

        let p1_bytes_be: [u8; 192] = [
            11, 83, 21, 62, 4, 174, 123, 131, 163, 19, 62, 216, 192, 48, 25, 184, 57, 207, 80, 70,
            253, 51, 129, 169, 87, 182, 142, 1, 148, 102, 203, 99, 86, 111, 207, 55, 204, 117, 82,
            138, 199, 89, 131, 207, 158, 244, 204, 139, 18, 151, 214, 201, 158, 39, 101, 252, 189,
            53, 251, 236, 205, 27, 152, 163, 232, 101, 53, 197, 18, 238, 241, 70, 182, 113, 111,
            249, 99, 122, 42, 220, 55, 127, 55, 247, 172, 164, 183, 169, 146, 229, 218, 185, 144,
            176, 86, 174, 21, 132, 150, 29, 241, 241, 215, 77, 12, 75, 238, 103, 23, 90, 189, 191,
            85, 72, 181, 214, 85, 253, 183, 150, 158, 8, 250, 178, 220, 169, 215, 243, 146, 213,
            150, 12, 6, 40, 188, 197, 56, 210, 46, 125, 87, 5, 17, 7, 24, 27, 160, 22, 99, 114, 9,
            7, 244, 108, 179, 201, 38, 33, 153, 219, 10, 211, 2, 212, 74, 95, 151, 223, 200, 96,
            121, 166, 10, 186, 122, 40, 222, 87, 34, 227, 49, 166, 195, 139, 37, 221, 44, 227, 86,
            119, 190, 41,
        ];
        let p2_bytes_be: [u8; 192] = [
            14, 110, 180, 174, 46, 74, 145, 125, 94, 28, 39, 205, 107, 126, 53, 188, 36, 69, 162,
            98, 105, 79, 49, 148, 136, 229, 5, 128, 197, 187, 0, 234, 141, 201, 246, 223, 103, 75,
            177, 33, 2, 75, 90, 33, 139, 152, 156, 89, 25, 91, 158, 100, 20, 12, 135, 130, 191,
            181, 5, 41, 94, 195, 89, 36, 181, 111, 238, 24, 187, 178, 179, 143, 17, 181, 68, 203,
            184, 134, 185, 195, 176, 27, 90, 2, 29, 165, 209, 16, 143, 11, 224, 251, 63, 188, 218,
            41, 23, 71, 91, 90, 202, 108, 80, 160, 200, 194, 162, 109, 200, 96, 5, 102, 156, 245,
            43, 247, 221, 139, 148, 254, 253, 183, 161, 83, 253, 247, 22, 71, 133, 93, 36, 127,
            162, 248, 49, 64, 173, 201, 17, 210, 8, 214, 18, 65, 7, 222, 11, 4, 120, 17, 85, 49,
            205, 95, 132, 208, 152, 136, 92, 19, 195, 176, 136, 39, 90, 207, 17, 195, 14, 215, 33,
            191, 232, 59, 3, 86, 78, 78, 149, 165, 179, 145, 161, 190, 247, 67, 243, 252, 137, 1,
            39, 71,
        ];
        let expected_sum_be: [u8; 192] = [
            21, 157, 10, 251, 156, 56, 24, 174, 24, 91, 98, 201, 33, 37, 68, 76, 41, 161, 12, 166,
            16, 128, 161, 31, 108, 31, 92, 216, 56, 197, 198, 66, 210, 6, 64, 106, 154, 96, 135,
            57, 170, 119, 220, 210, 238, 73, 98, 83, 15, 146, 74, 122, 70, 40, 186, 123, 191, 139,
            11, 249, 221, 20, 12, 62, 81, 37, 191, 22, 248, 113, 78, 124, 29, 157, 228, 220, 187,
            6, 252, 15, 59, 236, 98, 198, 252, 205, 176, 190, 192, 199, 154, 213, 92, 126, 189, 55,
            2, 109, 8, 15, 128, 190, 31, 106, 180, 130, 96, 215, 125, 50, 11, 124, 71, 119, 83, 28,
            65, 209, 128, 47, 7, 46, 212, 157, 230, 199, 51, 98, 143, 220, 157, 254, 179, 203, 186,
            116, 41, 76, 35, 28, 123, 207, 54, 17, 5, 248, 36, 247, 193, 201, 116, 118, 202, 201,
            125, 201, 200, 13, 68, 244, 39, 207, 70, 206, 12, 117, 206, 192, 9, 232, 62, 33, 137,
            88, 73, 16, 121, 190, 139, 91, 158, 80, 147, 207, 125, 23, 177, 93, 227, 132, 103, 89,
        ];
        let p1_bytes_le: [u8; 192] = [
            174, 86, 176, 144, 185, 218, 229, 146, 169, 183, 164, 172, 247, 55, 127, 55, 220, 42,
            122, 99, 249, 111, 113, 182, 70, 241, 238, 18, 197, 53, 101, 232, 163, 152, 27, 205,
            236, 251, 53, 189, 252, 101, 39, 158, 201, 214, 151, 18, 139, 204, 244, 158, 207, 131,
            89, 199, 138, 82, 117, 204, 55, 207, 111, 86, 99, 203, 102, 148, 1, 142, 182, 87, 169,
            129, 51, 253, 70, 80, 207, 57, 184, 25, 48, 192, 216, 62, 19, 163, 131, 123, 174, 4,
            62, 21, 83, 11, 41, 190, 119, 86, 227, 44, 221, 37, 139, 195, 166, 49, 227, 34, 87,
            222, 40, 122, 186, 10, 166, 121, 96, 200, 223, 151, 95, 74, 212, 2, 211, 10, 219, 153,
            33, 38, 201, 179, 108, 244, 7, 9, 114, 99, 22, 160, 27, 24, 7, 17, 5, 87, 125, 46, 210,
            56, 197, 188, 40, 6, 12, 150, 213, 146, 243, 215, 169, 220, 178, 250, 8, 158, 150, 183,
            253, 85, 214, 181, 72, 85, 191, 189, 90, 23, 103, 238, 75, 12, 77, 215, 241, 241, 29,
            150, 132, 21,
        ];
        let p2_bytes_le: [u8; 192] = [
            41, 218, 188, 63, 251, 224, 11, 143, 16, 209, 165, 29, 2, 90, 27, 176, 195, 185, 134,
            184, 203, 68, 181, 17, 143, 179, 178, 187, 24, 238, 111, 181, 36, 89, 195, 94, 41, 5,
            181, 191, 130, 135, 12, 20, 100, 158, 91, 25, 89, 156, 152, 139, 33, 90, 75, 2, 33,
            177, 75, 103, 223, 246, 201, 141, 234, 0, 187, 197, 128, 5, 229, 136, 148, 49, 79, 105,
            98, 162, 69, 36, 188, 53, 126, 107, 205, 39, 28, 94, 125, 145, 74, 46, 174, 180, 110,
            14, 71, 39, 1, 137, 252, 243, 67, 247, 190, 161, 145, 179, 165, 149, 78, 78, 86, 3, 59,
            232, 191, 33, 215, 14, 195, 17, 207, 90, 39, 136, 176, 195, 19, 92, 136, 152, 208, 132,
            95, 205, 49, 85, 17, 120, 4, 11, 222, 7, 65, 18, 214, 8, 210, 17, 201, 173, 64, 49,
            248, 162, 127, 36, 93, 133, 71, 22, 247, 253, 83, 161, 183, 253, 254, 148, 139, 221,
            247, 43, 245, 156, 102, 5, 96, 200, 109, 162, 194, 200, 160, 80, 108, 202, 90, 91, 71,
            23,
        ];
        let expected_sum_le: [u8; 192] = [
            55, 189, 126, 92, 213, 154, 199, 192, 190, 176, 205, 252, 198, 98, 236, 59, 15, 252, 6,
            187, 220, 228, 157, 29, 124, 78, 113, 248, 22, 191, 37, 81, 62, 12, 20, 221, 249, 11,
            139, 191, 123, 186, 40, 70, 122, 74, 146, 15, 83, 98, 73, 238, 210, 220, 119, 170, 57,
            135, 96, 154, 106, 64, 6, 210, 66, 198, 197, 56, 216, 92, 31, 108, 31, 161, 128, 16,
            166, 12, 161, 41, 76, 68, 37, 33, 201, 98, 91, 24, 174, 24, 56, 156, 251, 10, 157, 21,
            89, 103, 132, 227, 93, 177, 23, 125, 207, 147, 80, 158, 91, 139, 190, 121, 16, 73, 88,
            137, 33, 62, 232, 9, 192, 206, 117, 12, 206, 70, 207, 39, 244, 68, 13, 200, 201, 125,
            201, 202, 118, 116, 201, 193, 247, 36, 248, 5, 17, 54, 207, 123, 28, 35, 76, 41, 116,
            186, 203, 179, 254, 157, 220, 143, 98, 51, 199, 230, 157, 212, 46, 7, 47, 128, 209, 65,
            28, 83, 119, 71, 124, 11, 50, 125, 215, 96, 130, 180, 106, 31, 190, 128, 15, 8, 109, 2,
        ];

        let p1_be_va = 0x100000000;
        let p2_be_va = 0x200000000;
        let p1_le_va = 0x300000000;
        let p2_le_va = 0x400000000;
        let result_be_va = 0x500000000;
        let result_le_va = 0x600000000;

        let mut result_be_buf = [0u8; 192];
        let mut result_le_buf = [0u8; 192];

        let memory_mapping = unsafe {
            MemoryMapping::new(
                vec![
                    MemoryRegion::new(&raw const p1_bytes_be, p1_be_va),
                    MemoryRegion::new(&raw const p2_bytes_be, p2_be_va),
                    MemoryRegion::new(&raw mut result_be_buf, result_be_va),
                    MemoryRegion::new(&raw const p1_bytes_le, p1_le_va),
                    MemoryRegion::new(&raw const p2_bytes_le, p2_le_va),
                    MemoryRegion::new(&raw mut result_le_buf, result_le_va),
                ],
                &config,
                SBPFVersion::V3,
            )
            .unwrap()
        };
        invoke_context
            .memory_contexts
            .mock_set_mapping_abi_v1(memory_mapping);

        let bls12_381_g2_add_cost = invoke_context.get_execution_cost().bls12_381_g2_add_cost;
        invoke_context.mock_set_remaining(2 * bls12_381_g2_add_cost);

        let result = SyscallCurveGroupOps::rust(
            &mut invoke_context,
            BLS12_381_G2_BE,
            ADD,
            p1_be_va,
            p2_be_va,
            result_be_va,
        );

        assert_eq!(0, result.unwrap());
        assert_eq!(result_be_buf, expected_sum_be);

        let result = SyscallCurveGroupOps::rust(
            &mut invoke_context,
            BLS12_381_G2_LE,
            ADD,
            p1_le_va,
            p2_le_va,
            result_le_va,
        );

        assert_eq!(0, result.unwrap());
        assert_eq!(result_le_buf, expected_sum_le);
    }

    #[test]
    fn test_syscall_bls12_381_g2_sub() {
        use {
            solana_curve25519::curve_syscall_traits::SUB,
            solana_define_syscall::curve_constants::{BLS12_381_G2_BE, BLS12_381_G2_LE},
        };

        let config = Config::default();
        prepare_mockup!(invoke_context, program_id, bpf_loader::id());

        let sub_p1_be: [u8; 192] = [
            1, 111, 113, 42, 165, 128, 194, 26, 130, 142, 58, 198, 61, 244, 113, 64, 25, 96, 196,
            12, 211, 55, 213, 85, 109, 210, 211, 177, 96, 48, 15, 122, 155, 173, 166, 16, 113, 95,
            253, 69, 196, 15, 187, 201, 207, 255, 81, 176, 15, 77, 24, 199, 78, 142, 23, 177, 55,
            118, 62, 248, 123, 41, 213, 72, 169, 177, 5, 176, 197, 158, 62, 1, 5, 219, 190, 92, 36,
            37, 117, 162, 202, 9, 231, 199, 13, 72, 102, 36, 246, 241, 52, 68, 185, 44, 238, 23,
            23, 1, 192, 28, 61, 103, 236, 74, 46, 28, 64, 67, 194, 243, 208, 186, 46, 201, 142, 7,
            166, 139, 114, 215, 101, 234, 108, 184, 93, 135, 61, 176, 154, 208, 28, 79, 210, 132,
            96, 21, 199, 11, 73, 210, 40, 241, 107, 215, 8, 203, 156, 2, 211, 33, 203, 196, 124,
            172, 148, 232, 121, 116, 109, 226, 15, 13, 147, 241, 20, 70, 28, 10, 17, 51, 143, 140,
            35, 127, 109, 7, 202, 220, 208, 97, 11, 167, 119, 94, 192, 92, 165, 215, 230, 160, 16,
            56,
        ];
        let sub_p2_be: [u8; 192] = [
            14, 73, 101, 89, 211, 85, 5, 115, 148, 81, 82, 216, 141, 148, 50, 174, 17, 86, 246,
            146, 42, 230, 181, 250, 40, 64, 248, 121, 6, 167, 117, 190, 219, 96, 57, 80, 127, 234,
            141, 179, 154, 109, 5, 82, 233, 254, 7, 48, 5, 108, 253, 196, 16, 144, 81, 140, 252,
            184, 236, 193, 97, 200, 129, 223, 132, 28, 135, 121, 129, 129, 60, 33, 77, 43, 181,
            180, 60, 224, 108, 127, 207, 112, 54, 66, 81, 185, 166, 120, 54, 169, 55, 238, 32, 219,
            172, 212, 24, 165, 106, 207, 20, 68, 130, 233, 190, 75, 177, 17, 157, 112, 174, 88,
            189, 182, 126, 219, 114, 136, 67, 15, 167, 133, 50, 172, 124, 94, 8, 149, 203, 232, 35,
            218, 144, 142, 74, 150, 94, 182, 33, 106, 111, 120, 203, 59, 10, 121, 79, 248, 118,
            165, 232, 57, 87, 60, 42, 223, 98, 104, 158, 238, 68, 152, 59, 19, 172, 89, 20, 238,
            63, 49, 204, 138, 108, 195, 10, 233, 81, 79, 215, 107, 43, 197, 190, 231, 15, 14, 251,
            203, 179, 205, 224, 195,
        ];
        let expected_sub_be: [u8; 192] = [
            15, 192, 220, 234, 246, 126, 141, 163, 107, 162, 43, 117, 171, 158, 195, 132, 196, 214,
            237, 133, 98, 133, 112, 248, 161, 148, 3, 163, 20, 26, 49, 136, 161, 244, 36, 179, 237,
            204, 58, 22, 51, 106, 0, 4, 239, 244, 242, 89, 5, 14, 149, 31, 78, 213, 70, 153, 147,
            43, 84, 19, 223, 100, 235, 61, 172, 66, 136, 201, 11, 81, 168, 136, 207, 46, 198, 208,
            171, 144, 187, 35, 77, 58, 186, 147, 191, 243, 9, 12, 224, 22, 230, 36, 112, 246, 114,
            19, 13, 116, 186, 62, 158, 176, 201, 150, 187, 13, 32, 135, 140, 108, 178, 174, 90,
            212, 50, 184, 238, 17, 229, 167, 195, 104, 179, 156, 166, 251, 99, 115, 133, 25, 144,
            101, 45, 70, 19, 86, 91, 247, 236, 93, 252, 14, 106, 212, 15, 42, 62, 104, 162, 216, 8,
            180, 156, 52, 254, 179, 29, 95, 94, 16, 245, 215, 165, 67, 115, 50, 186, 190, 227, 213,
            71, 126, 29, 81, 217, 43, 157, 12, 100, 105, 211, 172, 101, 212, 73, 140, 149, 109,
            252, 180, 98, 22,
        ];
        let sub_p1_le: [u8; 192] = [
            23, 238, 44, 185, 68, 52, 241, 246, 36, 102, 72, 13, 199, 231, 9, 202, 162, 117, 37,
            36, 92, 190, 219, 5, 1, 62, 158, 197, 176, 5, 177, 169, 72, 213, 41, 123, 248, 62, 118,
            55, 177, 23, 142, 78, 199, 24, 77, 15, 176, 81, 255, 207, 201, 187, 15, 196, 69, 253,
            95, 113, 16, 166, 173, 155, 122, 15, 48, 96, 177, 211, 210, 109, 85, 213, 55, 211, 12,
            196, 96, 25, 64, 113, 244, 61, 198, 58, 142, 130, 26, 194, 128, 165, 42, 113, 111, 1,
            56, 16, 160, 230, 215, 165, 92, 192, 94, 119, 167, 11, 97, 208, 220, 202, 7, 109, 127,
            35, 140, 143, 51, 17, 10, 28, 70, 20, 241, 147, 13, 15, 226, 109, 116, 121, 232, 148,
            172, 124, 196, 203, 33, 211, 2, 156, 203, 8, 215, 107, 241, 40, 210, 73, 11, 199, 21,
            96, 132, 210, 79, 28, 208, 154, 176, 61, 135, 93, 184, 108, 234, 101, 215, 114, 139,
            166, 7, 142, 201, 46, 186, 208, 243, 194, 67, 64, 28, 46, 74, 236, 103, 61, 28, 192, 1,
            23,
        ];
        let sub_p2_le: [u8; 192] = [
            212, 172, 219, 32, 238, 55, 169, 54, 120, 166, 185, 81, 66, 54, 112, 207, 127, 108,
            224, 60, 180, 181, 43, 77, 33, 60, 129, 129, 121, 135, 28, 132, 223, 129, 200, 97, 193,
            236, 184, 252, 140, 81, 144, 16, 196, 253, 108, 5, 48, 7, 254, 233, 82, 5, 109, 154,
            179, 141, 234, 127, 80, 57, 96, 219, 190, 117, 167, 6, 121, 248, 64, 40, 250, 181, 230,
            42, 146, 246, 86, 17, 174, 50, 148, 141, 216, 82, 81, 148, 115, 5, 85, 211, 89, 101,
            73, 14, 195, 224, 205, 179, 203, 251, 14, 15, 231, 190, 197, 43, 107, 215, 79, 81, 233,
            10, 195, 108, 138, 204, 49, 63, 238, 20, 89, 172, 19, 59, 152, 68, 238, 158, 104, 98,
            223, 42, 60, 87, 57, 232, 165, 118, 248, 79, 121, 10, 59, 203, 120, 111, 106, 33, 182,
            94, 150, 74, 142, 144, 218, 35, 232, 203, 149, 8, 94, 124, 172, 50, 133, 167, 15, 67,
            136, 114, 219, 126, 182, 189, 88, 174, 112, 157, 17, 177, 75, 190, 233, 130, 68, 20,
            207, 106, 165, 24,
        ];
        let expected_sub_le: [u8; 192] = [
            19, 114, 246, 112, 36, 230, 22, 224, 12, 9, 243, 191, 147, 186, 58, 77, 35, 187, 144,
            171, 208, 198, 46, 207, 136, 168, 81, 11, 201, 136, 66, 172, 61, 235, 100, 223, 19, 84,
            43, 147, 153, 70, 213, 78, 31, 149, 14, 5, 89, 242, 244, 239, 4, 0, 106, 51, 22, 58,
            204, 237, 179, 36, 244, 161, 136, 49, 26, 20, 163, 3, 148, 161, 248, 112, 133, 98, 133,
            237, 214, 196, 132, 195, 158, 171, 117, 43, 162, 107, 163, 141, 126, 246, 234, 220,
            192, 15, 22, 98, 180, 252, 109, 149, 140, 73, 212, 101, 172, 211, 105, 100, 12, 157,
            43, 217, 81, 29, 126, 71, 213, 227, 190, 186, 50, 115, 67, 165, 215, 245, 16, 94, 95,
            29, 179, 254, 52, 156, 180, 8, 216, 162, 104, 62, 42, 15, 212, 106, 14, 252, 93, 236,
            247, 91, 86, 19, 70, 45, 101, 144, 25, 133, 115, 99, 251, 166, 156, 179, 104, 195, 167,
            229, 17, 238, 184, 50, 212, 90, 174, 178, 108, 140, 135, 32, 13, 187, 150, 201, 176,
            158, 62, 186, 116, 13,
        ];

        let p1_be_va = 0x100000000;
        let p2_be_va = 0x200000000;
        let p1_le_va = 0x300000000;
        let p2_le_va = 0x400000000;
        let result_be_va = 0x500000000;
        let result_le_va = 0x600000000;

        let mut result_be_buf = [0u8; 192];
        let mut result_le_buf = [0u8; 192];

        let memory_mapping = unsafe {
            MemoryMapping::new(
                vec![
                    MemoryRegion::new(&raw const sub_p1_be, p1_be_va),
                    MemoryRegion::new(&raw const sub_p2_be, p2_be_va),
                    MemoryRegion::new(&raw mut result_be_buf, result_be_va),
                    MemoryRegion::new(&raw const sub_p1_le, p1_le_va),
                    MemoryRegion::new(&raw const sub_p2_le, p2_le_va),
                    MemoryRegion::new(&raw mut result_le_buf, result_le_va),
                ],
                &config,
                SBPFVersion::V3,
            )
            .unwrap()
        };
        invoke_context
            .memory_contexts
            .mock_set_mapping_abi_v1(memory_mapping);

        let bls12_381_g2_subtract_cost = invoke_context
            .get_execution_cost()
            .bls12_381_g2_subtract_cost;
        invoke_context.mock_set_remaining(2 * bls12_381_g2_subtract_cost);

        let result = SyscallCurveGroupOps::rust(
            &mut invoke_context,
            BLS12_381_G2_BE,
            SUB,
            p1_be_va,
            p2_be_va,
            result_be_va,
        );

        assert_eq!(0, result.unwrap());
        assert_eq!(result_be_buf, expected_sub_be);

        let result = SyscallCurveGroupOps::rust(
            &mut invoke_context,
            BLS12_381_G2_LE,
            SUB,
            p1_le_va,
            p2_le_va,
            result_le_va,
        );

        assert_eq!(0, result.unwrap());
        assert_eq!(result_le_buf, expected_sub_le);
    }

    #[test]
    fn test_syscall_bls12_381_g2_mul() {
        use {
            solana_curve25519::curve_syscall_traits::MUL,
            solana_define_syscall::curve_constants::{BLS12_381_G2_BE, BLS12_381_G2_LE},
        };

        let config = Config::default();
        prepare_mockup!(invoke_context, program_id, bpf_loader::id());

        let mul_point_be: [u8; 192] = [
            1, 95, 16, 90, 117, 185, 253, 76, 25, 68, 54, 111, 154, 161, 125, 203, 121, 4, 154, 67,
            205, 157, 76, 9, 128, 224, 37, 81, 214, 226, 71, 59, 224, 187, 152, 153, 199, 62, 58,
            74, 137, 245, 46, 101, 155, 17, 212, 64, 5, 134, 0, 185, 19, 132, 205, 101, 77, 204,
            118, 63, 71, 172, 208, 29, 210, 61, 51, 4, 190, 191, 211, 175, 105, 245, 204, 57, 56,
            84, 210, 184, 235, 169, 231, 161, 128, 83, 252, 234, 227, 255, 166, 219, 201, 176, 169,
            16, 20, 218, 203, 38, 181, 98, 213, 89, 152, 123, 230, 201, 4, 95, 42, 86, 29, 137, 67,
            233, 230, 161, 206, 231, 201, 176, 79, 12, 197, 56, 212, 36, 235, 216, 160, 27, 221,
            99, 124, 220, 133, 76, 123, 209, 200, 78, 122, 36, 16, 171, 18, 247, 111, 111, 132, 38,
            240, 183, 27, 76, 135, 211, 136, 202, 55, 93, 246, 235, 191, 146, 183, 161, 110, 129,
            4, 58, 238, 59, 77, 242, 56, 88, 96, 150, 146, 247, 137, 230, 137, 35, 9, 108, 95, 127,
            75, 78,
        ];
        let mul_scalar_be: [u8; 32] = [
            29, 192, 111, 151, 187, 37, 109, 91, 129, 223, 188, 225, 117, 3, 120, 162, 107, 66,
            159, 255, 61, 128, 41, 32, 242, 95, 232, 202, 106, 188, 154, 147,
        ];
        let expected_mul_be: [u8; 192] = [
            10, 92, 88, 192, 26, 200, 38, 128, 188, 148, 254, 16, 202, 39, 174, 252, 33, 111, 41,
            121, 211, 9, 209, 138, 43, 104, 122, 214, 4, 251, 34, 81, 36, 92, 143, 19, 151, 213,
            111, 240, 100, 15, 33, 74, 123, 143, 181, 153, 6, 107, 82, 96, 141, 147, 63, 200, 13,
            31, 66, 5, 184, 135, 24, 82, 189, 240, 58, 250, 48, 61, 132, 13, 23, 240, 31, 238, 252,
            33, 191, 241, 38, 90, 221, 201, 164, 137, 98, 92, 148, 246, 225, 22, 239, 99, 97, 179,
            20, 251, 39, 114, 14, 156, 165, 182, 58, 233, 100, 41, 34, 59, 119, 103, 40, 206, 50,
            175, 223, 126, 146, 17, 161, 14, 84, 43, 149, 58, 212, 197, 250, 15, 208, 122, 33, 4,
            87, 219, 82, 201, 12, 11, 44, 76, 59, 182, 18, 76, 38, 184, 175, 11, 211, 4, 64, 133,
            41, 104, 185, 153, 63, 246, 39, 145, 38, 113, 162, 183, 77, 2, 51, 134, 243, 196, 74,
            111, 183, 169, 222, 228, 191, 53, 129, 53, 186, 94, 97, 144, 31, 117, 218, 207, 214,
            189,
        ];
        let mul_point_le: [u8; 192] = [
            16, 169, 176, 201, 219, 166, 255, 227, 234, 252, 83, 128, 161, 231, 169, 235, 184, 210,
            84, 56, 57, 204, 245, 105, 175, 211, 191, 190, 4, 51, 61, 210, 29, 208, 172, 71, 63,
            118, 204, 77, 101, 205, 132, 19, 185, 0, 134, 5, 64, 212, 17, 155, 101, 46, 245, 137,
            74, 58, 62, 199, 153, 152, 187, 224, 59, 71, 226, 214, 81, 37, 224, 128, 9, 76, 157,
            205, 67, 154, 4, 121, 203, 125, 161, 154, 111, 54, 68, 25, 76, 253, 185, 117, 90, 16,
            95, 1, 78, 75, 127, 95, 108, 9, 35, 137, 230, 137, 247, 146, 150, 96, 88, 56, 242, 77,
            59, 238, 58, 4, 129, 110, 161, 183, 146, 191, 235, 246, 93, 55, 202, 136, 211, 135, 76,
            27, 183, 240, 38, 132, 111, 111, 247, 18, 171, 16, 36, 122, 78, 200, 209, 123, 76, 133,
            220, 124, 99, 221, 27, 160, 216, 235, 36, 212, 56, 197, 12, 79, 176, 201, 231, 206,
            161, 230, 233, 67, 137, 29, 86, 42, 95, 4, 201, 230, 123, 152, 89, 213, 98, 181, 38,
            203, 218, 20,
        ];
        let mul_scalar_le: [u8; 32] = [
            147, 154, 188, 106, 202, 232, 95, 242, 32, 41, 128, 61, 255, 159, 66, 107, 162, 120, 3,
            117, 225, 188, 223, 129, 91, 109, 37, 187, 151, 111, 192, 29,
        ];
        let expected_mul_le: [u8; 192] = [
            179, 97, 99, 239, 22, 225, 246, 148, 92, 98, 137, 164, 201, 221, 90, 38, 241, 191, 33,
            252, 238, 31, 240, 23, 13, 132, 61, 48, 250, 58, 240, 189, 82, 24, 135, 184, 5, 66, 31,
            13, 200, 63, 147, 141, 96, 82, 107, 6, 153, 181, 143, 123, 74, 33, 15, 100, 240, 111,
            213, 151, 19, 143, 92, 36, 81, 34, 251, 4, 214, 122, 104, 43, 138, 209, 9, 211, 121,
            41, 111, 33, 252, 174, 39, 202, 16, 254, 148, 188, 128, 38, 200, 26, 192, 88, 92, 10,
            189, 214, 207, 218, 117, 31, 144, 97, 94, 186, 53, 129, 53, 191, 228, 222, 169, 183,
            111, 74, 196, 243, 134, 51, 2, 77, 183, 162, 113, 38, 145, 39, 246, 63, 153, 185, 104,
            41, 133, 64, 4, 211, 11, 175, 184, 38, 76, 18, 182, 59, 76, 44, 11, 12, 201, 82, 219,
            87, 4, 33, 122, 208, 15, 250, 197, 212, 58, 149, 43, 84, 14, 161, 17, 146, 126, 223,
            175, 50, 206, 40, 103, 119, 59, 34, 41, 100, 233, 58, 182, 165, 156, 14, 114, 39, 251,
            20,
        ];

        let scalar_be_va = 0x100000000;
        let point_be_va = 0x200000000;
        let scalar_le_va = 0x300000000;
        let point_le_va = 0x400000000;
        let result_be_va = 0x500000000;
        let result_le_va = 0x600000000;

        let mut result_be_buf = [0u8; 192];
        let mut result_le_buf = [0u8; 192];

        let memory_mapping = unsafe {
            MemoryMapping::new(
                vec![
                    MemoryRegion::new(&raw const mul_scalar_be, scalar_be_va),
                    MemoryRegion::new(&raw const mul_point_be, point_be_va),
                    MemoryRegion::new(&raw mut result_be_buf, result_be_va),
                    MemoryRegion::new(&raw const mul_scalar_le, scalar_le_va),
                    MemoryRegion::new(&raw const mul_point_le, point_le_va),
                    MemoryRegion::new(&raw mut result_le_buf, result_le_va),
                ],
                &config,
                SBPFVersion::V3,
            )
            .unwrap()
        };
        invoke_context
            .memory_contexts
            .mock_set_mapping_abi_v1(memory_mapping);

        let bls12_381_g2_multiply_cost = invoke_context
            .get_execution_cost()
            .bls12_381_g2_multiply_cost;
        invoke_context.mock_set_remaining(2 * bls12_381_g2_multiply_cost);

        let result = SyscallCurveGroupOps::rust(
            &mut invoke_context,
            BLS12_381_G2_BE,
            MUL,
            scalar_be_va,
            point_be_va,
            result_be_va,
        );

        assert_eq!(0, result.unwrap());
        assert_eq!(result_be_buf, expected_mul_be);

        let result = SyscallCurveGroupOps::rust(
            &mut invoke_context,
            BLS12_381_G2_LE,
            MUL,
            scalar_le_va,
            point_le_va,
            result_le_va,
        );

        assert_eq!(0, result.unwrap());
        assert_eq!(result_le_buf, expected_mul_le);
    }

    #[test]
    fn test_syscall_bls12_381_pairing_be() {
        use solana_define_syscall::curve_constants::BLS12_381_BE;

        let config = Config::default();
        prepare_mockup!(invoke_context, program_id, bpf_loader::id());

        let g1_bytes: [u8; 96] = [
            3, 161, 104, 54, 242, 116, 16, 50, 15, 113, 42, 38, 108, 11, 127, 64, 43, 249, 50, 133,
            105, 8, 133, 238, 34, 6, 189, 119, 153, 36, 75, 65, 87, 249, 90, 109, 133, 200, 203,
            25, 127, 68, 251, 243, 14, 210, 204, 35, 18, 124, 149, 5, 68, 178, 57, 230, 253, 154,
            192, 163, 5, 146, 144, 100, 7, 102, 9, 76, 67, 251, 147, 45, 27, 111, 204, 213, 219,
            141, 58, 11, 235, 100, 6, 220, 77, 230, 232, 200, 210, 200, 3, 184, 10, 80, 23, 164,
        ];
        let g2_bytes: [u8; 192] = [
            8, 249, 218, 154, 232, 125, 250, 185, 153, 60, 132, 155, 188, 119, 50, 205, 32, 76,
            184, 181, 164, 158, 64, 12, 179, 181, 150, 95, 226, 9, 175, 51, 169, 185, 34, 178, 249,
            161, 27, 164, 210, 107, 171, 203, 246, 11, 158, 86, 14, 135, 197, 225, 7, 44, 94, 243,
            216, 200, 100, 199, 118, 14, 106, 181, 88, 202, 207, 156, 227, 101, 126, 236, 46, 189,
            238, 73, 220, 118, 151, 73, 255, 249, 103, 103, 255, 185, 91, 82, 212, 148, 110, 19,
            212, 111, 199, 197, 4, 144, 25, 145, 196, 142, 205, 252, 85, 85, 48, 243, 209, 62, 57,
            212, 44, 149, 81, 113, 171, 60, 193, 73, 40, 11, 36, 120, 19, 62, 2, 25, 22, 232, 227,
            50, 35, 75, 172, 205, 2, 37, 27, 65, 182, 6, 74, 43, 1, 239, 105, 129, 184, 98, 215,
            81, 15, 19, 171, 39, 252, 57, 176, 171, 181, 71, 124, 251, 53, 202, 213, 33, 58, 175,
            52, 41, 89, 230, 217, 177, 32, 24, 82, 166, 240, 232, 223, 24, 141, 70, 121, 25, 51,
            173, 30, 6,
        ];
        let expected_gt: [u8; 576] = [
            14, 57, 164, 128, 118, 229, 58, 194, 163, 179, 7, 155, 19, 27, 195, 184, 247, 246, 83,
            76, 63, 71, 120, 72, 143, 130, 2, 192, 35, 251, 36, 232, 229, 122, 68, 126, 54, 228,
            197, 249, 112, 234, 93, 130, 133, 246, 75, 41, 13, 31, 232, 225, 105, 219, 180, 105,
            225, 184, 43, 57, 184, 10, 228, 147, 245, 227, 40, 68, 215, 217, 15, 164, 14, 231, 119,
            134, 120, 33, 210, 52, 64, 47, 39, 42, 171, 221, 225, 58, 249, 247, 204, 161, 20, 16,
            103, 1, 0, 168, 109, 157, 223, 60, 147, 11, 76, 2, 95, 86, 174, 4, 100, 125, 124, 226,
            31, 159, 199, 160, 49, 98, 76, 124, 221, 101, 6, 213, 111, 44, 24, 172, 78, 42, 216,
            137, 91, 68, 211, 40, 210, 172, 242, 29, 115, 220, 11, 156, 249, 117, 118, 12, 59, 59,
            87, 137, 217, 190, 144, 62, 249, 103, 244, 247, 152, 112, 238, 31, 122, 136, 39, 9, 49,
            215, 22, 180, 164, 120, 166, 115, 62, 130, 4, 216, 57, 155, 8, 214, 116, 9, 222, 168,
            34, 242, 19, 47, 183, 124, 196, 222, 58, 135, 75, 97, 242, 231, 190, 238, 162, 50, 124,
            230, 229, 172, 156, 140, 196, 163, 213, 49, 153, 144, 167, 118, 122, 167, 70, 203, 145,
            120, 237, 46, 135, 130, 0, 204, 139, 61, 22, 10, 243, 232, 15, 38, 161, 146, 106, 138,
            86, 198, 8, 167, 229, 125, 95, 28, 120, 51, 23, 161, 250, 105, 125, 177, 169, 168, 97,
            5, 0, 231, 143, 141, 22, 92, 143, 148, 95, 66, 151, 154, 55, 169, 0, 91, 107, 5, 59,
            252, 8, 140, 0, 195, 64, 135, 197, 226, 235, 170, 127, 176, 217, 7, 180, 235, 222, 58,
            195, 221, 192, 130, 86, 143, 0, 199, 225, 53, 57, 181, 151, 152, 81, 183, 252, 251, 5,
            124, 61, 164, 133, 169, 14, 20, 206, 36, 56, 1, 197, 214, 23, 10, 32, 223, 128, 87,
            166, 33, 61, 29, 190, 90, 150, 82, 121, 109, 255, 211, 79, 46, 57, 48, 213, 125, 8, 93,
            10, 151, 162, 137, 133, 129, 237, 101, 77, 39, 85, 94, 234, 43, 85, 101, 240, 233, 93,
            57, 171, 13, 18, 38, 31, 29, 41, 169, 193, 49, 108, 119, 231, 130, 97, 45, 35, 252,
            149, 125, 116, 64, 163, 70, 40, 143, 160, 14, 15, 91, 168, 207, 77, 40, 74, 208, 114,
            50, 64, 119, 216, 182, 96, 218, 0, 185, 69, 105, 194, 103, 19, 129, 33, 204, 250, 237,
            191, 143, 122, 56, 234, 62, 8, 224, 1, 242, 110, 10, 194, 178, 198, 220, 151, 167, 234,
            235, 207, 148, 93, 249, 221, 153, 15, 86, 89, 76, 49, 29, 18, 74, 0, 246, 42, 143, 89,
            60, 48, 96, 23, 173, 209, 213, 156, 80, 154, 159, 161, 12, 178, 225, 226, 77, 99, 249,
            154, 246, 110, 96, 176, 79, 90, 2, 190, 63, 189, 123, 170, 206, 119, 142, 138, 15, 93,
            191, 230, 100, 159, 142, 50, 119, 204, 157, 201, 230, 93, 57, 3, 125, 96, 195, 247,
            195, 76, 24, 176, 99, 88, 206, 86, 63, 204, 37, 173, 182, 116, 51, 240, 15, 155, 199,
            199, 198, 183, 44, 241, 251, 236, 35, 178, 36, 8, 107, 82, 153, 144, 28, 29, 229, 150,
            157, 37, 216, 96, 116,
        ];

        let g1_va = 0x100000000;
        let g2_va = 0x200000000;
        let result_va = 0x300000000;

        let mut result_buf = [0u8; 576]; // GT size

        let memory_mapping = unsafe {
            MemoryMapping::new(
                vec![
                    MemoryRegion::new(&raw const g1_bytes, g1_va),
                    MemoryRegion::new(&raw const g2_bytes, g2_va),
                    MemoryRegion::new(&raw mut result_buf, result_va),
                ],
                &config,
                SBPFVersion::V3,
            )
            .unwrap()
        };
        invoke_context
            .memory_contexts
            .mock_set_mapping_abi_v1(memory_mapping);

        let bls12_381_one_pair_cost = invoke_context.get_execution_cost().bls12_381_one_pair_cost;
        invoke_context.mock_set_remaining(bls12_381_one_pair_cost);

        let result = SyscallCurvePairingMap::rust(
            &mut invoke_context,
            BLS12_381_BE,
            1,
            g1_va,
            g2_va,
            result_va,
        );

        assert_eq!(0, result.unwrap());
        assert_eq!(result_buf, expected_gt);
    }

    #[test]
    fn test_syscall_bls12_381_pairing_le() {
        use solana_define_syscall::curve_constants::BLS12_381_LE;

        let config = Config::default();
        prepare_mockup!(invoke_context, program_id, bpf_loader::id());

        let g1_bytes: [u8; 96] = [
            35, 204, 210, 14, 243, 251, 68, 127, 25, 203, 200, 133, 109, 90, 249, 87, 65, 75, 36,
            153, 119, 189, 6, 34, 238, 133, 8, 105, 133, 50, 249, 43, 64, 127, 11, 108, 38, 42,
            113, 15, 50, 16, 116, 242, 54, 104, 161, 3, 164, 23, 80, 10, 184, 3, 200, 210, 200,
            232, 230, 77, 220, 6, 100, 235, 11, 58, 141, 219, 213, 204, 111, 27, 45, 147, 251, 67,
            76, 9, 102, 7, 100, 144, 146, 5, 163, 192, 154, 253, 230, 57, 178, 68, 5, 149, 124, 18,
        ];
        let g2_bytes: [u8; 192] = [
            197, 199, 111, 212, 19, 110, 148, 212, 82, 91, 185, 255, 103, 103, 249, 255, 73, 151,
            118, 220, 73, 238, 189, 46, 236, 126, 101, 227, 156, 207, 202, 88, 181, 106, 14, 118,
            199, 100, 200, 216, 243, 94, 44, 7, 225, 197, 135, 14, 86, 158, 11, 246, 203, 171, 107,
            210, 164, 27, 161, 249, 178, 34, 185, 169, 51, 175, 9, 226, 95, 150, 181, 179, 12, 64,
            158, 164, 181, 184, 76, 32, 205, 50, 119, 188, 155, 132, 60, 153, 185, 250, 125, 232,
            154, 218, 249, 8, 6, 30, 173, 51, 25, 121, 70, 141, 24, 223, 232, 240, 166, 82, 24, 32,
            177, 217, 230, 89, 41, 52, 175, 58, 33, 213, 202, 53, 251, 124, 71, 181, 171, 176, 57,
            252, 39, 171, 19, 15, 81, 215, 98, 184, 129, 105, 239, 1, 43, 74, 6, 182, 65, 27, 37,
            2, 205, 172, 75, 35, 50, 227, 232, 22, 25, 2, 62, 19, 120, 36, 11, 40, 73, 193, 60,
            171, 113, 81, 149, 44, 212, 57, 62, 209, 243, 48, 85, 85, 252, 205, 142, 196, 145, 25,
            144, 4,
        ];
        let expected_gt: [u8; 576] = [
            116, 96, 216, 37, 157, 150, 229, 29, 28, 144, 153, 82, 107, 8, 36, 178, 35, 236, 251,
            241, 44, 183, 198, 199, 199, 155, 15, 240, 51, 116, 182, 173, 37, 204, 63, 86, 206, 88,
            99, 176, 24, 76, 195, 247, 195, 96, 125, 3, 57, 93, 230, 201, 157, 204, 119, 50, 142,
            159, 100, 230, 191, 93, 15, 138, 142, 119, 206, 170, 123, 189, 63, 190, 2, 90, 79, 176,
            96, 110, 246, 154, 249, 99, 77, 226, 225, 178, 12, 161, 159, 154, 80, 156, 213, 209,
            173, 23, 96, 48, 60, 89, 143, 42, 246, 0, 74, 18, 29, 49, 76, 89, 86, 15, 153, 221,
            249, 93, 148, 207, 235, 234, 167, 151, 220, 198, 178, 194, 10, 110, 242, 1, 224, 8, 62,
            234, 56, 122, 143, 191, 237, 250, 204, 33, 129, 19, 103, 194, 105, 69, 185, 0, 218, 96,
            182, 216, 119, 64, 50, 114, 208, 74, 40, 77, 207, 168, 91, 15, 14, 160, 143, 40, 70,
            163, 64, 116, 125, 149, 252, 35, 45, 97, 130, 231, 119, 108, 49, 193, 169, 41, 29, 31,
            38, 18, 13, 171, 57, 93, 233, 240, 101, 85, 43, 234, 94, 85, 39, 77, 101, 237, 129,
            133, 137, 162, 151, 10, 93, 8, 125, 213, 48, 57, 46, 79, 211, 255, 109, 121, 82, 150,
            90, 190, 29, 61, 33, 166, 87, 128, 223, 32, 10, 23, 214, 197, 1, 56, 36, 206, 20, 14,
            169, 133, 164, 61, 124, 5, 251, 252, 183, 81, 152, 151, 181, 57, 53, 225, 199, 0, 143,
            86, 130, 192, 221, 195, 58, 222, 235, 180, 7, 217, 176, 127, 170, 235, 226, 197, 135,
            64, 195, 0, 140, 8, 252, 59, 5, 107, 91, 0, 169, 55, 154, 151, 66, 95, 148, 143, 92,
            22, 141, 143, 231, 0, 5, 97, 168, 169, 177, 125, 105, 250, 161, 23, 51, 120, 28, 95,
            125, 229, 167, 8, 198, 86, 138, 106, 146, 161, 38, 15, 232, 243, 10, 22, 61, 139, 204,
            0, 130, 135, 46, 237, 120, 145, 203, 70, 167, 122, 118, 167, 144, 153, 49, 213, 163,
            196, 140, 156, 172, 229, 230, 124, 50, 162, 238, 190, 231, 242, 97, 75, 135, 58, 222,
            196, 124, 183, 47, 19, 242, 34, 168, 222, 9, 116, 214, 8, 155, 57, 216, 4, 130, 62,
            115, 166, 120, 164, 180, 22, 215, 49, 9, 39, 136, 122, 31, 238, 112, 152, 247, 244,
            103, 249, 62, 144, 190, 217, 137, 87, 59, 59, 12, 118, 117, 249, 156, 11, 220, 115, 29,
            242, 172, 210, 40, 211, 68, 91, 137, 216, 42, 78, 172, 24, 44, 111, 213, 6, 101, 221,
            124, 76, 98, 49, 160, 199, 159, 31, 226, 124, 125, 100, 4, 174, 86, 95, 2, 76, 11, 147,
            60, 223, 157, 109, 168, 0, 1, 103, 16, 20, 161, 204, 247, 249, 58, 225, 221, 171, 42,
            39, 47, 64, 52, 210, 33, 120, 134, 119, 231, 14, 164, 15, 217, 215, 68, 40, 227, 245,
            147, 228, 10, 184, 57, 43, 184, 225, 105, 180, 219, 105, 225, 232, 31, 13, 41, 75, 246,
            133, 130, 93, 234, 112, 249, 197, 228, 54, 126, 68, 122, 229, 232, 36, 251, 35, 192, 2,
            130, 143, 72, 120, 71, 63, 76, 83, 246, 247, 184, 195, 27, 19, 155, 7, 179, 163, 194,
            58, 229, 118, 128, 164, 57, 14,
        ];

        let g1_va = 0x100000000;
        let g2_va = 0x200000000;
        let result_va = 0x300000000;

        let mut result_buf = [0u8; 576]; // GT size

        let memory_mapping = unsafe {
            MemoryMapping::new(
                vec![
                    MemoryRegion::new(&raw const g1_bytes, g1_va),
                    MemoryRegion::new(&raw const g2_bytes, g2_va),
                    MemoryRegion::new(&raw mut result_buf, result_va),
                ],
                &config,
                SBPFVersion::V3,
            )
            .unwrap()
        };
        invoke_context
            .memory_contexts
            .mock_set_mapping_abi_v1(memory_mapping);

        let bls12_381_one_pair_cost = invoke_context.get_execution_cost().bls12_381_one_pair_cost;
        invoke_context.mock_set_remaining(bls12_381_one_pair_cost);

        let result = SyscallCurvePairingMap::rust(
            &mut invoke_context,
            BLS12_381_LE,
            1,
            g1_va,
            g2_va,
            result_va,
        );

        assert_eq!(0, result.unwrap());
        assert_eq!(result_buf, expected_gt);
    }

    #[test]
    fn test_syscall_bls12_381_decompress_g1() {
        use solana_define_syscall::curve_constants::{BLS12_381_G1_BE, BLS12_381_G1_LE};

        let config = Config::default();
        prepare_mockup!(invoke_context, program_id, bpf_loader::id());

        let compressed_be: [u8; 48] = [
            175, 159, 245, 68, 142, 96, 188, 154, 113, 143, 70, 58, 193, 2, 189, 111, 135, 114,
            230, 70, 12, 25, 7, 106, 108, 137, 213, 128, 110, 90, 142, 244, 75, 111, 59, 138, 240,
            158, 55, 164, 229, 100, 152, 122, 38, 185, 222, 218,
        ];
        let expected_affine_be: [u8; 96] = [
            15, 159, 245, 68, 142, 96, 188, 154, 113, 143, 70, 58, 193, 2, 189, 111, 135, 114, 230,
            70, 12, 25, 7, 106, 108, 137, 213, 128, 110, 90, 142, 244, 75, 111, 59, 138, 240, 158,
            55, 164, 229, 100, 152, 122, 38, 185, 222, 218, 18, 79, 1, 246, 62, 35, 162, 234, 146,
            109, 7, 85, 44, 104, 10, 250, 158, 31, 181, 244, 117, 193, 27, 53, 184, 79, 160, 237,
            168, 51, 41, 200, 58, 4, 107, 95, 246, 171, 241, 202, 120, 228, 135, 135, 100, 50, 123,
            58,
        ];
        let compressed_le: [u8; 48] = [
            218, 222, 185, 38, 122, 152, 100, 229, 164, 55, 158, 240, 138, 59, 111, 75, 244, 142,
            90, 110, 128, 213, 137, 108, 106, 7, 25, 12, 70, 230, 114, 135, 111, 189, 2, 193, 58,
            70, 143, 113, 154, 188, 96, 142, 68, 245, 159, 175,
        ];
        let expected_affine_le: [u8; 96] = [
            218, 222, 185, 38, 122, 152, 100, 229, 164, 55, 158, 240, 138, 59, 111, 75, 244, 142,
            90, 110, 128, 213, 137, 108, 106, 7, 25, 12, 70, 230, 114, 135, 111, 189, 2, 193, 58,
            70, 143, 113, 154, 188, 96, 142, 68, 245, 159, 15, 58, 123, 50, 100, 135, 135, 228,
            120, 202, 241, 171, 246, 95, 107, 4, 58, 200, 41, 51, 168, 237, 160, 79, 184, 53, 27,
            193, 117, 244, 181, 31, 158, 250, 10, 104, 44, 85, 7, 109, 146, 234, 162, 35, 62, 246,
            1, 79, 18,
        ];

        let input_be_va = 0x100000000;
        let result_be_va = 0x200000000;
        let input_le_va = 0x300000000;
        let result_le_va = 0x400000000;
        let mut result_be_buf = [0u8; 96];
        let mut result_le_buf = [0u8; 96];

        let memory_mapping = unsafe {
            MemoryMapping::new(
                vec![
                    MemoryRegion::new(&raw const compressed_be, input_be_va),
                    MemoryRegion::new(&raw mut result_be_buf, result_be_va),
                    MemoryRegion::new(&raw const compressed_le, input_le_va),
                    MemoryRegion::new(&raw mut result_le_buf, result_le_va),
                ],
                &config,
                SBPFVersion::V3,
            )
            .unwrap()
        };
        invoke_context
            .memory_contexts
            .mock_set_mapping_abi_v1(memory_mapping);

        let bls12_381_g2_decompress_cost = invoke_context
            .get_execution_cost()
            .bls12_381_g2_decompress_cost;
        invoke_context.mock_set_remaining(2 * bls12_381_g2_decompress_cost);

        let result = SyscallCurveDecompress::rust(
            &mut invoke_context,
            BLS12_381_G1_BE,
            input_be_va,
            result_be_va,
            0,
            0,
        );

        assert_eq!(0, result.unwrap());
        assert_eq!(result_be_buf, expected_affine_be);

        let result = SyscallCurveDecompress::rust(
            &mut invoke_context,
            BLS12_381_G1_LE,
            input_le_va,
            result_le_va,
            0,
            0,
        );

        assert_eq!(0, result.unwrap());
        assert_eq!(result_le_buf, expected_affine_le);
    }

    #[test]
    fn test_syscall_bls12_381_decompress_g2() {
        use solana_define_syscall::curve_constants::{BLS12_381_G2_BE, BLS12_381_G2_LE};

        let config = Config::default();
        prepare_mockup!(invoke_context, program_id, bpf_loader::id());

        let compressed_be: [u8; 96] = [
            143, 106, 18, 220, 40, 152, 4, 228, 139, 35, 104, 146, 179, 74, 205, 172, 146, 137, 11,
            106, 74, 42, 135, 137, 53, 249, 64, 251, 173, 232, 48, 209, 125, 222, 13, 209, 121,
            238, 185, 179, 111, 105, 71, 223, 39, 48, 195, 104, 23, 24, 170, 59, 111, 106, 167, 51,
            231, 186, 224, 182, 172, 73, 15, 18, 211, 143, 59, 2, 115, 190, 196, 163, 111, 11, 36,
            133, 86, 96, 188, 135, 16, 37, 216, 175, 71, 182, 222, 31, 207, 155, 16, 255, 112, 78,
            242, 111,
        ];
        let expected_affine_be: [u8; 192] = [
            15, 106, 18, 220, 40, 152, 4, 228, 139, 35, 104, 146, 179, 74, 205, 172, 146, 137, 11,
            106, 74, 42, 135, 137, 53, 249, 64, 251, 173, 232, 48, 209, 125, 222, 13, 209, 121,
            238, 185, 179, 111, 105, 71, 223, 39, 48, 195, 104, 23, 24, 170, 59, 111, 106, 167, 51,
            231, 186, 224, 182, 172, 73, 15, 18, 211, 143, 59, 2, 115, 190, 196, 163, 111, 11, 36,
            133, 86, 96, 188, 135, 16, 37, 216, 175, 71, 182, 222, 31, 207, 155, 16, 255, 112, 78,
            242, 111, 11, 217, 244, 83, 201, 111, 182, 168, 171, 205, 183, 118, 199, 85, 130, 157,
            95, 69, 159, 126, 122, 27, 92, 84, 253, 147, 96, 176, 74, 57, 13, 228, 178, 111, 246,
            157, 74, 120, 174, 255, 146, 92, 32, 214, 164, 56, 206, 144, 13, 59, 111, 251, 170, 85,
            159, 219, 108, 187, 31, 15, 106, 176, 64, 191, 56, 77, 217, 87, 144, 196, 148, 21, 12,
            171, 99, 121, 128, 120, 187, 224, 192, 107, 104, 178, 75, 205, 118, 64, 234, 168, 214,
            11, 125, 153, 55, 5,
        ];
        let compressed_le: [u8; 96] = [
            111, 242, 78, 112, 255, 16, 155, 207, 31, 222, 182, 71, 175, 216, 37, 16, 135, 188, 96,
            86, 133, 36, 11, 111, 163, 196, 190, 115, 2, 59, 143, 211, 18, 15, 73, 172, 182, 224,
            186, 231, 51, 167, 106, 111, 59, 170, 24, 23, 104, 195, 48, 39, 223, 71, 105, 111, 179,
            185, 238, 121, 209, 13, 222, 125, 209, 48, 232, 173, 251, 64, 249, 53, 137, 135, 42,
            74, 106, 11, 137, 146, 172, 205, 74, 179, 146, 104, 35, 139, 228, 4, 152, 40, 220, 18,
            106, 143,
        ];
        let expected_affine_le: [u8; 192] = [
            111, 242, 78, 112, 255, 16, 155, 207, 31, 222, 182, 71, 175, 216, 37, 16, 135, 188, 96,
            86, 133, 36, 11, 111, 163, 196, 190, 115, 2, 59, 143, 211, 18, 15, 73, 172, 182, 224,
            186, 231, 51, 167, 106, 111, 59, 170, 24, 23, 104, 195, 48, 39, 223, 71, 105, 111, 179,
            185, 238, 121, 209, 13, 222, 125, 209, 48, 232, 173, 251, 64, 249, 53, 137, 135, 42,
            74, 106, 11, 137, 146, 172, 205, 74, 179, 146, 104, 35, 139, 228, 4, 152, 40, 220, 18,
            106, 15, 5, 55, 153, 125, 11, 214, 168, 234, 64, 118, 205, 75, 178, 104, 107, 192, 224,
            187, 120, 128, 121, 99, 171, 12, 21, 148, 196, 144, 87, 217, 77, 56, 191, 64, 176, 106,
            15, 31, 187, 108, 219, 159, 85, 170, 251, 111, 59, 13, 144, 206, 56, 164, 214, 32, 92,
            146, 255, 174, 120, 74, 157, 246, 111, 178, 228, 13, 57, 74, 176, 96, 147, 253, 84, 92,
            27, 122, 126, 159, 69, 95, 157, 130, 85, 199, 118, 183, 205, 171, 168, 182, 111, 201,
            83, 244, 217, 11,
        ];

        let input_be_va = 0x100000000;
        let result_be_va = 0x200000000;
        let input_le_va = 0x300000000;
        let result_le_va = 0x400000000;
        let mut result_be_buf = [0u8; 192];
        let mut result_le_buf = [0u8; 192];

        let memory_mapping = unsafe {
            MemoryMapping::new(
                vec![
                    MemoryRegion::new(&raw const compressed_be, input_be_va),
                    MemoryRegion::new(&raw mut result_be_buf, result_be_va),
                    MemoryRegion::new(&raw const compressed_le, input_le_va),
                    MemoryRegion::new(&raw mut result_le_buf, result_le_va),
                ],
                &config,
                SBPFVersion::V3,
            )
            .unwrap()
        };
        invoke_context
            .memory_contexts
            .mock_set_mapping_abi_v1(memory_mapping);

        let bls12_381_g2_decompress_cost = invoke_context
            .get_execution_cost()
            .bls12_381_g2_decompress_cost;
        invoke_context.mock_set_remaining(2 * bls12_381_g2_decompress_cost);

        let result = SyscallCurveDecompress::rust(
            &mut invoke_context,
            BLS12_381_G2_BE,
            input_be_va,
            result_be_va,
            0,
            0,
        );

        assert_eq!(0, result.unwrap());
        assert_eq!(result_be_buf, expected_affine_be);

        let result = SyscallCurveDecompress::rust(
            &mut invoke_context,
            BLS12_381_G2_LE,
            input_le_va,
            result_le_va,
            0,
            0,
        );

        assert_eq!(0, result.unwrap());
        assert_eq!(result_le_buf, expected_affine_le);
    }

    #[test]
    fn test_syscall_bls12_381_validate_g1() {
        use solana_define_syscall::curve_constants::{BLS12_381_G1_BE, BLS12_381_G1_LE};

        let config = Config::default();
        prepare_mockup!(invoke_context, program_id, bpf_loader::id());

        let point_bytes_be: [u8; 96] = [
            22, 163, 250, 67, 197, 168, 103, 201, 128, 33, 170, 96, 74, 40, 45, 90, 105, 181, 244,
            124, 128, 107, 27, 142, 158, 96, 0, 46, 144, 27, 61, 205, 65, 38, 141, 165, 55, 113,
            114, 23, 36, 105, 252, 115, 147, 16, 12, 39, 11, 19, 53, 215, 107, 128, 94, 68, 22, 46,
            74, 179, 236, 232, 220, 30, 48, 169, 85, 16, 70, 112, 26, 37, 73, 104, 203, 189, 42,
            96, 141, 90, 167, 41, 61, 82, 184, 80, 93, 112, 204, 140, 225, 245, 103, 130, 184, 194,
        ];

        let point_bytes_le: [u8; 96] = [
            39, 12, 16, 147, 115, 252, 105, 36, 23, 114, 113, 55, 165, 141, 38, 65, 205, 61, 27,
            144, 46, 0, 96, 158, 142, 27, 107, 128, 124, 244, 181, 105, 90, 45, 40, 74, 96, 170,
            33, 128, 201, 103, 168, 197, 67, 250, 163, 22, 194, 184, 130, 103, 245, 225, 140, 204,
            112, 93, 80, 184, 82, 61, 41, 167, 90, 141, 96, 42, 189, 203, 104, 73, 37, 26, 112, 70,
            16, 85, 169, 48, 30, 220, 232, 236, 179, 74, 46, 22, 68, 94, 128, 107, 215, 53, 19, 11,
        ];

        let point_be_va = 0x100000000;
        let point_le_va = 0x200000000;

        let memory_mapping = unsafe {
            MemoryMapping::new(
                vec![
                    MemoryRegion::new(&raw const point_bytes_be, point_be_va),
                    MemoryRegion::new(&raw const point_bytes_le, point_le_va),
                ],
                &config,
                SBPFVersion::V3,
            )
            .unwrap()
        };
        invoke_context
            .memory_contexts
            .mock_set_mapping_abi_v1(memory_mapping);

        let bls12_381_g1_validate_cost = invoke_context
            .get_execution_cost()
            .bls12_381_g1_validate_cost;
        invoke_context.mock_set_remaining(2 * bls12_381_g1_validate_cost);

        let result = SyscallCurvePointValidation::rust(
            &mut invoke_context,
            BLS12_381_G1_BE,
            point_be_va,
            0,
            0,
            0,
        );

        assert_eq!(0, result.unwrap());

        let result = SyscallCurvePointValidation::rust(
            &mut invoke_context,
            BLS12_381_G1_LE,
            point_le_va,
            0,
            0,
            0,
        );

        assert_eq!(0, result.unwrap());
    }

    #[test]
    fn test_syscall_bls12_381_validate_g2() {
        use solana_define_syscall::curve_constants::{BLS12_381_G2_BE, BLS12_381_G2_LE};

        let config = Config::default();
        prepare_mockup!(invoke_context, program_id, bpf_loader::id());

        let point_bytes_be: [u8; 192] = [
            0, 79, 207, 115, 91, 72, 0, 80, 49, 59, 203, 189, 178, 240, 18, 141, 223, 147, 62, 79,
            98, 131, 147, 33, 103, 151, 137, 12, 160, 13, 78, 180, 13, 221, 89, 239, 178, 249, 141,
            8, 38, 137, 23, 71, 213, 2, 28, 13, 24, 168, 51, 6, 34, 184, 228, 22, 173, 11, 224,
            168, 14, 103, 154, 18, 166, 51, 255, 154, 45, 230, 253, 149, 145, 16, 251, 107, 248,
            55, 53, 150, 37, 131, 133, 138, 156, 195, 70, 202, 131, 144, 166, 164, 80, 251, 179,
            167, 8, 54, 188, 153, 10, 235, 83, 14, 211, 95, 212, 54, 120, 175, 148, 83, 253, 106,
            53, 178, 157, 118, 208, 110, 0, 187, 111, 14, 140, 246, 139, 200, 205, 178, 72, 36, 67,
            140, 39, 100, 163, 104, 140, 78, 91, 123, 130, 197, 12, 176, 70, 104, 65, 43, 104, 232,
            102, 238, 229, 115, 253, 62, 61, 207, 116, 223, 245, 206, 250, 163, 30, 200, 76, 101,
            93, 69, 216, 240, 189, 198, 253, 27, 199, 32, 215, 224, 12, 50, 78, 204, 106, 40, 117,
            68, 44, 113,
        ];

        let point_bytes_le: [u8; 192] = [
            167, 179, 251, 80, 164, 166, 144, 131, 202, 70, 195, 156, 138, 133, 131, 37, 150, 53,
            55, 248, 107, 251, 16, 145, 149, 253, 230, 45, 154, 255, 51, 166, 18, 154, 103, 14,
            168, 224, 11, 173, 22, 228, 184, 34, 6, 51, 168, 24, 13, 28, 2, 213, 71, 23, 137, 38,
            8, 141, 249, 178, 239, 89, 221, 13, 180, 78, 13, 160, 12, 137, 151, 103, 33, 147, 131,
            98, 79, 62, 147, 223, 141, 18, 240, 178, 189, 203, 59, 49, 80, 0, 72, 91, 115, 207, 79,
            0, 113, 44, 68, 117, 40, 106, 204, 78, 50, 12, 224, 215, 32, 199, 27, 253, 198, 189,
            240, 216, 69, 93, 101, 76, 200, 30, 163, 250, 206, 245, 223, 116, 207, 61, 62, 253,
            115, 229, 238, 102, 232, 104, 43, 65, 104, 70, 176, 12, 197, 130, 123, 91, 78, 140,
            104, 163, 100, 39, 140, 67, 36, 72, 178, 205, 200, 139, 246, 140, 14, 111, 187, 0, 110,
            208, 118, 157, 178, 53, 106, 253, 83, 148, 175, 120, 54, 212, 95, 211, 14, 83, 235, 10,
            153, 188, 54, 8,
        ];

        let point_be_va = 0x100000000;
        let point_le_va = 0x200000000;

        let memory_mapping = unsafe {
            MemoryMapping::new(
                vec![
                    MemoryRegion::new(&raw const point_bytes_be, point_be_va),
                    MemoryRegion::new(&raw const point_bytes_le, point_le_va),
                ],
                &config,
                SBPFVersion::V3,
            )
            .unwrap()
        };
        invoke_context
            .memory_contexts
            .mock_set_mapping_abi_v1(memory_mapping);

        let bls12_381_g2_validate_cost = invoke_context
            .get_execution_cost()
            .bls12_381_g2_validate_cost;
        invoke_context.mock_set_remaining(2 * bls12_381_g2_validate_cost);

        let result = SyscallCurvePointValidation::rust(
            &mut invoke_context,
            BLS12_381_G2_BE,
            point_be_va,
            0,
            0,
            0,
        );

        assert_eq!(0, result.unwrap());

        let result = SyscallCurvePointValidation::rust(
            &mut invoke_context,
            BLS12_381_G2_LE,
            point_le_va,
            0,
            0,
            0,
        );

        assert_eq!(0, result.unwrap());
    }

    #[test]
    fn test_syscall_secp256r1_validate() {
        use solana_define_syscall::curve_constants::{SECP256R1_BE, SECP256R1_LE};

        let config = Config::default();
        let feature_set = SVMFeatureSet {
            secp256r1_syscall_enabled: true,
            ..Default::default()
        };
        let feature_set = &feature_set;
        prepare_mock_with_feature_set!(invoke_context, program_id, bpf_loader::id(), feature_set);

        let point_bytes_be: [u8; 64] = [
            227, 94, 177, 158, 183, 157, 183, 136, 81, 250, 147, 122, 247, 57, 167, 230, 116, 168,
            146, 47, 216, 146, 254, 135, 144, 160, 32, 182, 38, 148, 174, 214, 67, 181, 43, 184,
            139, 34, 134, 238, 88, 197, 105, 67, 244, 45, 111, 160, 107, 205, 99, 167, 132, 105,
            249, 146, 194, 158, 163, 69, 27, 141, 229, 202,
        ];
        let point_bytes_le: [u8; 64] = [
            214, 174, 148, 38, 182, 32, 160, 144, 135, 254, 146, 216, 47, 146, 168, 116, 230, 167,
            57, 247, 122, 147, 250, 81, 136, 183, 157, 183, 158, 177, 94, 227, 202, 229, 141, 27,
            69, 163, 158, 194, 146, 249, 105, 132, 167, 99, 205, 107, 160, 111, 45, 244, 67, 105,
            197, 88, 238, 134, 34, 139, 184, 43, 181, 67,
        ];
        // `point_bytes` with the Y-coordinate incremented by one, which is off the curve.
        let invalid_bytes_be: [u8; 64] = [
            227, 94, 177, 158, 183, 157, 183, 136, 81, 250, 147, 122, 247, 57, 167, 230, 116, 168,
            146, 47, 216, 146, 254, 135, 144, 160, 32, 182, 38, 148, 174, 214, 67, 181, 43, 184,
            139, 34, 134, 238, 88, 197, 105, 67, 244, 45, 111, 160, 107, 205, 99, 167, 132, 105,
            249, 146, 194, 158, 163, 69, 27, 141, 229, 203,
        ];
        let invalid_bytes_le: [u8; 64] = [
            214, 174, 148, 38, 182, 32, 160, 144, 135, 254, 146, 216, 47, 146, 168, 116, 230, 167,
            57, 247, 122, 147, 250, 81, 136, 183, 157, 183, 158, 177, 94, 227, 203, 229, 141, 27,
            69, 163, 158, 194, 146, 249, 105, 132, 167, 99, 205, 107, 160, 111, 45, 244, 67, 105,
            197, 88, 238, 134, 34, 139, 184, 43, 181, 67,
        ];

        let point_be_va = 0x100000000;
        let point_le_va = 0x200000000;
        let invalid_be_va = 0x300000000;
        let invalid_le_va = 0x400000000;

        let memory_mapping = unsafe {
            MemoryMapping::new(
                vec![
                    MemoryRegion::new(&raw const point_bytes_be, point_be_va),
                    MemoryRegion::new(&raw const point_bytes_le, point_le_va),
                    MemoryRegion::new(&raw const invalid_bytes_be, invalid_be_va),
                    MemoryRegion::new(&raw const invalid_bytes_le, invalid_le_va),
                ],
                &config,
                SBPFVersion::V3,
            )
            .unwrap()
        };
        invoke_context
            .memory_contexts
            .mock_set_mapping_abi_v1(memory_mapping);

        let secp256r1_validate_cost = invoke_context.get_execution_cost().secp256r1_validate_cost;
        invoke_context.mock_set_remaining(4 * secp256r1_validate_cost);

        let result = SyscallCurvePointValidation::rust(
            &mut invoke_context,
            SECP256R1_BE,
            point_be_va,
            0,
            0,
            0,
        );
        assert_eq!(0, result.unwrap());

        let result = SyscallCurvePointValidation::rust(
            &mut invoke_context,
            SECP256R1_LE,
            point_le_va,
            0,
            0,
            0,
        );
        assert_eq!(0, result.unwrap());

        let result = SyscallCurvePointValidation::rust(
            &mut invoke_context,
            SECP256R1_BE,
            invalid_be_va,
            0,
            0,
            0,
        );
        assert_eq!(1, result.unwrap());

        let result = SyscallCurvePointValidation::rust(
            &mut invoke_context,
            SECP256R1_LE,
            invalid_le_va,
            0,
            0,
            0,
        );
        assert_eq!(1, result.unwrap());

        let result = SyscallCurvePointValidation::rust(
            &mut invoke_context,
            SECP256R1_BE,
            point_be_va,
            0,
            0,
            0,
        );
        assert_matches!(
            result,
            Result::Err(error) if error.downcast_ref::<InstructionError>().unwrap() == &InstructionError::ComputationalBudgetExceeded
        );
    }

    #[test]
    fn test_syscall_secp256r1_decompress() {
        use solana_define_syscall::curve_constants::{SECP256R1_BE, SECP256R1_LE};

        let config = Config::default();
        let feature_set = SVMFeatureSet {
            secp256r1_syscall_enabled: true,
            ..Default::default()
        };
        let feature_set = &feature_set;
        prepare_mock_with_feature_set!(invoke_context, program_id, bpf_loader::id(), feature_set);

        let compressed_be: [u8; 33] = [
            2, 227, 94, 177, 158, 183, 157, 183, 136, 81, 250, 147, 122, 247, 57, 167, 230, 116,
            168, 146, 47, 216, 146, 254, 135, 144, 160, 32, 182, 38, 148, 174, 214,
        ];
        let expected_affine_be: [u8; 64] = [
            227, 94, 177, 158, 183, 157, 183, 136, 81, 250, 147, 122, 247, 57, 167, 230, 116, 168,
            146, 47, 216, 146, 254, 135, 144, 160, 32, 182, 38, 148, 174, 214, 67, 181, 43, 184,
            139, 34, 134, 238, 88, 197, 105, 67, 244, 45, 111, 160, 107, 205, 99, 167, 132, 105,
            249, 146, 194, 158, 163, 69, 27, 141, 229, 202,
        ];
        let compressed_le: [u8; 33] = [
            2, 214, 174, 148, 38, 182, 32, 160, 144, 135, 254, 146, 216, 47, 146, 168, 116, 230,
            167, 57, 247, 122, 147, 250, 81, 136, 183, 157, 183, 158, 177, 94, 227,
        ];
        let expected_affine_le: [u8; 64] = [
            214, 174, 148, 38, 182, 32, 160, 144, 135, 254, 146, 216, 47, 146, 168, 116, 230, 167,
            57, 247, 122, 147, 250, 81, 136, 183, 157, 183, 158, 177, 94, 227, 202, 229, 141, 27,
            69, 163, 158, 194, 146, 249, 105, 132, 167, 99, 205, 107, 160, 111, 45, 244, 67, 105,
            197, 88, 238, 134, 34, 139, 184, 43, 181, 67,
        ];

        let input_be_va = 0x100000000;
        let result_be_va = 0x200000000;
        let input_le_va = 0x300000000;
        let result_le_va = 0x400000000;
        let mut result_be_buf = [0u8; 64];
        let mut result_le_buf = [0u8; 64];

        let memory_mapping = unsafe {
            MemoryMapping::new(
                vec![
                    MemoryRegion::new(&raw const compressed_be, input_be_va),
                    MemoryRegion::new(&raw mut result_be_buf, result_be_va),
                    MemoryRegion::new(&raw const compressed_le, input_le_va),
                    MemoryRegion::new(&raw mut result_le_buf, result_le_va),
                ],
                &config,
                SBPFVersion::V3,
            )
            .unwrap()
        };
        invoke_context
            .memory_contexts
            .mock_set_mapping_abi_v1(memory_mapping);

        let secp256r1_decompress_cost = invoke_context
            .get_execution_cost()
            .secp256r1_decompress_cost;
        invoke_context.mock_set_remaining(2 * secp256r1_decompress_cost);

        let result = SyscallCurveDecompress::rust(
            &mut invoke_context,
            SECP256R1_BE,
            input_be_va,
            result_be_va,
            0,
            0,
        );
        assert_eq!(0, result.unwrap());
        assert_eq!(result_be_buf, expected_affine_be);

        let result = SyscallCurveDecompress::rust(
            &mut invoke_context,
            SECP256R1_LE,
            input_le_va,
            result_le_va,
            0,
            0,
        );
        assert_eq!(0, result.unwrap());
        assert_eq!(result_le_buf, expected_affine_le);

        let result = SyscallCurveDecompress::rust(
            &mut invoke_context,
            SECP256R1_BE,
            input_be_va,
            result_be_va,
            0,
            0,
        );
        assert_matches!(
            result,
            Result::Err(error) if error.downcast_ref::<InstructionError>().unwrap() == &InstructionError::ComputationalBudgetExceeded
        );
    }

    #[test]
    fn test_syscall_secp256r1_add() {
        use {
            solana_curve25519::curve_syscall_traits::ADD,
            solana_define_syscall::curve_constants::{SECP256R1_BE, SECP256R1_LE},
        };

        let config = Config::default();
        let feature_set = SVMFeatureSet {
            secp256r1_syscall_enabled: true,
            ..Default::default()
        };
        let feature_set = &feature_set;
        prepare_mock_with_feature_set!(invoke_context, program_id, bpf_loader::id(), feature_set);

        let p1_bytes_be: [u8; 64] = [
            227, 94, 177, 158, 183, 157, 183, 136, 81, 250, 147, 122, 247, 57, 167, 230, 116, 168,
            146, 47, 216, 146, 254, 135, 144, 160, 32, 182, 38, 148, 174, 214, 67, 181, 43, 184,
            139, 34, 134, 238, 88, 197, 105, 67, 244, 45, 111, 160, 107, 205, 99, 167, 132, 105,
            249, 146, 194, 158, 163, 69, 27, 141, 229, 202,
        ];
        let p2_bytes_be: [u8; 64] = [
            19, 83, 106, 78, 50, 201, 180, 8, 250, 247, 235, 195, 252, 108, 54, 5, 194, 39, 20, 70,
            182, 229, 168, 172, 129, 242, 53, 56, 175, 232, 26, 67, 228, 2, 126, 213, 149, 61, 96,
            80, 250, 86, 94, 145, 245, 20, 97, 64, 247, 106, 59, 173, 156, 236, 27, 172, 192, 45,
            5, 119, 235, 170, 240, 203,
        ];
        let expected_sum_be: [u8; 64] = [
            79, 177, 77, 125, 177, 59, 48, 83, 180, 204, 102, 217, 114, 1, 16, 74, 65, 142, 201,
            23, 133, 5, 184, 208, 242, 1, 196, 55, 101, 85, 183, 14, 53, 184, 232, 199, 8, 28, 155,
            49, 125, 132, 107, 246, 57, 243, 121, 241, 99, 157, 14, 231, 191, 97, 204, 158, 85,
            107, 145, 208, 167, 10, 129, 28,
        ];
        let p1_bytes_le: [u8; 64] = [
            214, 174, 148, 38, 182, 32, 160, 144, 135, 254, 146, 216, 47, 146, 168, 116, 230, 167,
            57, 247, 122, 147, 250, 81, 136, 183, 157, 183, 158, 177, 94, 227, 202, 229, 141, 27,
            69, 163, 158, 194, 146, 249, 105, 132, 167, 99, 205, 107, 160, 111, 45, 244, 67, 105,
            197, 88, 238, 134, 34, 139, 184, 43, 181, 67,
        ];
        let p2_bytes_le: [u8; 64] = [
            67, 26, 232, 175, 56, 53, 242, 129, 172, 168, 229, 182, 70, 20, 39, 194, 5, 54, 108,
            252, 195, 235, 247, 250, 8, 180, 201, 50, 78, 106, 83, 19, 203, 240, 170, 235, 119, 5,
            45, 192, 172, 27, 236, 156, 173, 59, 106, 247, 64, 97, 20, 245, 145, 94, 86, 250, 80,
            96, 61, 149, 213, 126, 2, 228,
        ];
        let expected_sum_le: [u8; 64] = [
            14, 183, 85, 101, 55, 196, 1, 242, 208, 184, 5, 133, 23, 201, 142, 65, 74, 16, 1, 114,
            217, 102, 204, 180, 83, 48, 59, 177, 125, 77, 177, 79, 28, 129, 10, 167, 208, 145, 107,
            85, 158, 204, 97, 191, 231, 14, 157, 99, 241, 121, 243, 57, 246, 107, 132, 125, 49,
            155, 28, 8, 199, 232, 184, 53,
        ];

        let p1_be_va = 0x100000000;
        let p2_be_va = 0x200000000;
        let p1_le_va = 0x300000000;
        let p2_le_va = 0x400000000;
        let result_be_va = 0x500000000;
        let result_le_va = 0x600000000;

        let mut result_be_buf = [0u8; 64];
        let mut result_le_buf = [0u8; 64];

        let memory_mapping = unsafe {
            MemoryMapping::new(
                vec![
                    MemoryRegion::new(&raw const p1_bytes_be, p1_be_va),
                    MemoryRegion::new(&raw const p2_bytes_be, p2_be_va),
                    MemoryRegion::new(&raw mut result_be_buf, result_be_va),
                    MemoryRegion::new(&raw const p1_bytes_le, p1_le_va),
                    MemoryRegion::new(&raw const p2_bytes_le, p2_le_va),
                    MemoryRegion::new(&raw mut result_le_buf, result_le_va),
                ],
                &config,
                SBPFVersion::V3,
            )
            .unwrap()
        };
        invoke_context
            .memory_contexts
            .mock_set_mapping_abi_v1(memory_mapping);

        let secp256r1_add_cost = invoke_context.get_execution_cost().secp256r1_add_cost;
        invoke_context.mock_set_remaining(2 * secp256r1_add_cost);

        let result = SyscallCurveGroupOps::rust(
            &mut invoke_context,
            SECP256R1_BE,
            ADD,
            p1_be_va,
            p2_be_va,
            result_be_va,
        );
        assert_eq!(0, result.unwrap());
        assert_eq!(result_be_buf, expected_sum_be);

        let result = SyscallCurveGroupOps::rust(
            &mut invoke_context,
            SECP256R1_LE,
            ADD,
            p1_le_va,
            p2_le_va,
            result_le_va,
        );
        assert_eq!(0, result.unwrap());
        assert_eq!(result_le_buf, expected_sum_le);

        let result = SyscallCurveGroupOps::rust(
            &mut invoke_context,
            SECP256R1_BE,
            ADD,
            p1_be_va,
            p2_be_va,
            result_be_va,
        );
        assert_matches!(
            result,
            Result::Err(error) if error.downcast_ref::<InstructionError>().unwrap() == &InstructionError::ComputationalBudgetExceeded
        );
    }

    #[test]
    fn test_syscall_secp256r1_sub() {
        use {
            solana_curve25519::curve_syscall_traits::SUB,
            solana_define_syscall::curve_constants::{SECP256R1_BE, SECP256R1_LE},
        };

        let config = Config::default();
        let feature_set = SVMFeatureSet {
            secp256r1_syscall_enabled: true,
            ..Default::default()
        };
        let feature_set = &feature_set;
        prepare_mock_with_feature_set!(invoke_context, program_id, bpf_loader::id(), feature_set);

        let p1_bytes_be: [u8; 64] = [
            227, 94, 177, 158, 183, 157, 183, 136, 81, 250, 147, 122, 247, 57, 167, 230, 116, 168,
            146, 47, 216, 146, 254, 135, 144, 160, 32, 182, 38, 148, 174, 214, 67, 181, 43, 184,
            139, 34, 134, 238, 88, 197, 105, 67, 244, 45, 111, 160, 107, 205, 99, 167, 132, 105,
            249, 146, 194, 158, 163, 69, 27, 141, 229, 202,
        ];
        let p2_bytes_be: [u8; 64] = [
            19, 83, 106, 78, 50, 201, 180, 8, 250, 247, 235, 195, 252, 108, 54, 5, 194, 39, 20, 70,
            182, 229, 168, 172, 129, 242, 53, 56, 175, 232, 26, 67, 228, 2, 126, 213, 149, 61, 96,
            80, 250, 86, 94, 145, 245, 20, 97, 64, 247, 106, 59, 173, 156, 236, 27, 172, 192, 45,
            5, 119, 235, 170, 240, 203,
        ];
        let expected_difference_be: [u8; 64] = [
            156, 237, 27, 186, 204, 90, 88, 179, 41, 238, 7, 33, 199, 112, 209, 16, 92, 167, 168,
            182, 144, 245, 3, 51, 67, 221, 142, 59, 130, 240, 96, 4, 218, 236, 152, 175, 235, 185,
            52, 210, 233, 205, 114, 45, 65, 173, 150, 115, 245, 136, 9, 226, 140, 214, 17, 95, 168,
            81, 117, 43, 29, 125, 72, 254,
        ];
        let p1_bytes_le: [u8; 64] = [
            214, 174, 148, 38, 182, 32, 160, 144, 135, 254, 146, 216, 47, 146, 168, 116, 230, 167,
            57, 247, 122, 147, 250, 81, 136, 183, 157, 183, 158, 177, 94, 227, 202, 229, 141, 27,
            69, 163, 158, 194, 146, 249, 105, 132, 167, 99, 205, 107, 160, 111, 45, 244, 67, 105,
            197, 88, 238, 134, 34, 139, 184, 43, 181, 67,
        ];
        let p2_bytes_le: [u8; 64] = [
            67, 26, 232, 175, 56, 53, 242, 129, 172, 168, 229, 182, 70, 20, 39, 194, 5, 54, 108,
            252, 195, 235, 247, 250, 8, 180, 201, 50, 78, 106, 83, 19, 203, 240, 170, 235, 119, 5,
            45, 192, 172, 27, 236, 156, 173, 59, 106, 247, 64, 97, 20, 245, 145, 94, 86, 250, 80,
            96, 61, 149, 213, 126, 2, 228,
        ];
        let expected_difference_le: [u8; 64] = [
            4, 96, 240, 130, 59, 142, 221, 67, 51, 3, 245, 144, 182, 168, 167, 92, 16, 209, 112,
            199, 33, 7, 238, 41, 179, 88, 90, 204, 186, 27, 237, 156, 254, 72, 125, 29, 43, 117,
            81, 168, 95, 17, 214, 140, 226, 9, 136, 245, 115, 150, 173, 65, 45, 114, 205, 233, 210,
            52, 185, 235, 175, 152, 236, 218,
        ];

        let p1_be_va = 0x100000000;
        let p2_be_va = 0x200000000;
        let p1_le_va = 0x300000000;
        let p2_le_va = 0x400000000;
        let result_be_va = 0x500000000;
        let result_le_va = 0x600000000;

        let mut result_be_buf = [0u8; 64];
        let mut result_le_buf = [0u8; 64];

        let memory_mapping = unsafe {
            MemoryMapping::new(
                vec![
                    MemoryRegion::new(&raw const p1_bytes_be, p1_be_va),
                    MemoryRegion::new(&raw const p2_bytes_be, p2_be_va),
                    MemoryRegion::new(&raw mut result_be_buf, result_be_va),
                    MemoryRegion::new(&raw const p1_bytes_le, p1_le_va),
                    MemoryRegion::new(&raw const p2_bytes_le, p2_le_va),
                    MemoryRegion::new(&raw mut result_le_buf, result_le_va),
                ],
                &config,
                SBPFVersion::V3,
            )
            .unwrap()
        };
        invoke_context
            .memory_contexts
            .mock_set_mapping_abi_v1(memory_mapping);

        let secp256r1_subtract_cost = invoke_context.get_execution_cost().secp256r1_subtract_cost;
        invoke_context.mock_set_remaining(2 * secp256r1_subtract_cost);

        let result = SyscallCurveGroupOps::rust(
            &mut invoke_context,
            SECP256R1_BE,
            SUB,
            p1_be_va,
            p2_be_va,
            result_be_va,
        );
        assert_eq!(0, result.unwrap());
        assert_eq!(result_be_buf, expected_difference_be);

        let result = SyscallCurveGroupOps::rust(
            &mut invoke_context,
            SECP256R1_LE,
            SUB,
            p1_le_va,
            p2_le_va,
            result_le_va,
        );
        assert_eq!(0, result.unwrap());
        assert_eq!(result_le_buf, expected_difference_le);

        let result = SyscallCurveGroupOps::rust(
            &mut invoke_context,
            SECP256R1_BE,
            SUB,
            p1_be_va,
            p2_be_va,
            result_be_va,
        );
        assert_matches!(
            result,
            Result::Err(error) if error.downcast_ref::<InstructionError>().unwrap() == &InstructionError::ComputationalBudgetExceeded
        );
    }

    #[test]
    fn test_syscall_secp256r1_mul() {
        use {
            solana_curve25519::curve_syscall_traits::MUL,
            solana_define_syscall::curve_constants::{SECP256R1_BE, SECP256R1_LE},
        };

        let config = Config::default();
        let feature_set = SVMFeatureSet {
            secp256r1_syscall_enabled: true,
            ..Default::default()
        };
        let feature_set = &feature_set;
        prepare_mock_with_feature_set!(invoke_context, program_id, bpf_loader::id(), feature_set);

        let mul_point_be: [u8; 64] = [
            227, 94, 177, 158, 183, 157, 183, 136, 81, 250, 147, 122, 247, 57, 167, 230, 116, 168,
            146, 47, 216, 146, 254, 135, 144, 160, 32, 182, 38, 148, 174, 214, 67, 181, 43, 184,
            139, 34, 134, 238, 88, 197, 105, 67, 244, 45, 111, 160, 107, 205, 99, 167, 132, 105,
            249, 146, 194, 158, 163, 69, 27, 141, 229, 202,
        ];
        let mul_scalar_be: [u8; 32] = [
            123, 75, 87, 241, 163, 30, 217, 99, 108, 128, 103, 18, 169, 189, 3, 188, 131, 100, 221,
            154, 64, 69, 146, 192, 147, 126, 244, 138, 161, 116, 163, 106,
        ];
        let expected_mul_be: [u8; 64] = [
            160, 74, 108, 116, 82, 60, 178, 227, 119, 110, 53, 216, 127, 75, 145, 74, 35, 220, 208,
            81, 5, 96, 107, 57, 180, 234, 165, 74, 30, 176, 31, 83, 184, 105, 135, 163, 132, 230,
            125, 221, 166, 72, 232, 92, 131, 114, 52, 115, 9, 143, 90, 36, 162, 39, 52, 170, 83,
            232, 188, 104, 67, 87, 6, 226,
        ];
        let mul_point_le: [u8; 64] = [
            214, 174, 148, 38, 182, 32, 160, 144, 135, 254, 146, 216, 47, 146, 168, 116, 230, 167,
            57, 247, 122, 147, 250, 81, 136, 183, 157, 183, 158, 177, 94, 227, 202, 229, 141, 27,
            69, 163, 158, 194, 146, 249, 105, 132, 167, 99, 205, 107, 160, 111, 45, 244, 67, 105,
            197, 88, 238, 134, 34, 139, 184, 43, 181, 67,
        ];
        let mul_scalar_le: [u8; 32] = [
            106, 163, 116, 161, 138, 244, 126, 147, 192, 146, 69, 64, 154, 221, 100, 131, 188, 3,
            189, 169, 18, 103, 128, 108, 99, 217, 30, 163, 241, 87, 75, 123,
        ];
        let expected_mul_le: [u8; 64] = [
            83, 31, 176, 30, 74, 165, 234, 180, 57, 107, 96, 5, 81, 208, 220, 35, 74, 145, 75, 127,
            216, 53, 110, 119, 227, 178, 60, 82, 116, 108, 74, 160, 226, 6, 87, 67, 104, 188, 232,
            83, 170, 52, 39, 162, 36, 90, 143, 9, 115, 52, 114, 131, 92, 232, 72, 166, 221, 125,
            230, 132, 163, 135, 105, 184,
        ];
        // The group order n, the smallest scalar that must be rejected.
        let order_be: [u8; 32] = [
            0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
            0xff, 0xff, 0xbc, 0xe6, 0xfa, 0xad, 0xa7, 0x17, 0x9e, 0x84, 0xf3, 0xb9, 0xca, 0xc2,
            0xfc, 0x63, 0x25, 0x51,
        ];
        let mut order_le = order_be;
        order_le.reverse();

        let scalar_be_va = 0x100000000;
        let point_be_va = 0x200000000;
        let scalar_le_va = 0x300000000;
        let point_le_va = 0x400000000;
        let result_be_va = 0x500000000;
        let result_le_va = 0x600000000;
        let order_be_va = 0x700000000;
        let order_le_va = 0x800000000;

        let mut result_be_buf = [0u8; 64];
        let mut result_le_buf = [0u8; 64];

        let memory_mapping = unsafe {
            MemoryMapping::new(
                vec![
                    MemoryRegion::new(&raw const mul_scalar_be, scalar_be_va),
                    MemoryRegion::new(&raw const mul_point_be, point_be_va),
                    MemoryRegion::new(&raw mut result_be_buf, result_be_va),
                    MemoryRegion::new(&raw const mul_scalar_le, scalar_le_va),
                    MemoryRegion::new(&raw const mul_point_le, point_le_va),
                    MemoryRegion::new(&raw mut result_le_buf, result_le_va),
                    MemoryRegion::new(&raw const order_be, order_be_va),
                    MemoryRegion::new(&raw const order_le, order_le_va),
                ],
                &config,
                SBPFVersion::V3,
            )
            .unwrap()
        };
        invoke_context
            .memory_contexts
            .mock_set_mapping_abi_v1(memory_mapping);

        let secp256r1_multiply_cost = invoke_context.get_execution_cost().secp256r1_multiply_cost;
        invoke_context.mock_set_remaining(4 * secp256r1_multiply_cost);

        let result = SyscallCurveGroupOps::rust(
            &mut invoke_context,
            SECP256R1_BE,
            MUL,
            scalar_be_va,
            point_be_va,
            result_be_va,
        );
        assert_eq!(0, result.unwrap());
        assert_eq!(result_be_buf, expected_mul_be);

        let result = SyscallCurveGroupOps::rust(
            &mut invoke_context,
            SECP256R1_LE,
            MUL,
            scalar_le_va,
            point_le_va,
            result_le_va,
        );
        assert_eq!(0, result.unwrap());
        assert_eq!(result_le_buf, expected_mul_le);

        let result = SyscallCurveGroupOps::rust(
            &mut invoke_context,
            SECP256R1_BE,
            MUL,
            order_be_va,
            point_be_va,
            result_be_va,
        );
        assert_eq!(1, result.unwrap());

        let result = SyscallCurveGroupOps::rust(
            &mut invoke_context,
            SECP256R1_LE,
            MUL,
            order_le_va,
            point_le_va,
            result_le_va,
        );
        assert_eq!(1, result.unwrap());

        let result = SyscallCurveGroupOps::rust(
            &mut invoke_context,
            SECP256R1_BE,
            MUL,
            scalar_be_va,
            point_be_va,
            result_be_va,
        );
        assert_matches!(
            result,
            Result::Err(error) if error.downcast_ref::<InstructionError>().unwrap() == &InstructionError::ComputationalBudgetExceeded
        );
    }

    #[test]
    fn test_syscall_secp256r1_multiscalar_multiplication() {
        use solana_define_syscall::curve_constants::{SECP256R1_BE, SECP256R1_LE};

        let config = Config::default();
        let feature_set = SVMFeatureSet {
            secp256r1_syscall_enabled: true,
            ..Default::default()
        };
        let feature_set = &feature_set;
        prepare_mock_with_feature_set!(invoke_context, program_id, bpf_loader::id(), feature_set);

        let scalar_a_be: [u8; 32] = [
            123, 75, 87, 241, 163, 30, 217, 99, 108, 128, 103, 18, 169, 189, 3, 188, 131, 100, 221,
            154, 64, 69, 146, 192, 147, 126, 244, 138, 161, 116, 163, 106,
        ];
        let scalar_b_be: [u8; 32] = [
            73, 47, 162, 181, 116, 139, 241, 139, 136, 14, 209, 4, 221, 4, 131, 50, 31, 83, 248,
            125, 99, 218, 113, 37, 212, 18, 10, 176, 8, 83, 154, 219,
        ];
        let point_a_be: [u8; 64] = [
            227, 94, 177, 158, 183, 157, 183, 136, 81, 250, 147, 122, 247, 57, 167, 230, 116, 168,
            146, 47, 216, 146, 254, 135, 144, 160, 32, 182, 38, 148, 174, 214, 67, 181, 43, 184,
            139, 34, 134, 238, 88, 197, 105, 67, 244, 45, 111, 160, 107, 205, 99, 167, 132, 105,
            249, 146, 194, 158, 163, 69, 27, 141, 229, 202,
        ];
        let point_b_be: [u8; 64] = [
            19, 83, 106, 78, 50, 201, 180, 8, 250, 247, 235, 195, 252, 108, 54, 5, 194, 39, 20, 70,
            182, 229, 168, 172, 129, 242, 53, 56, 175, 232, 26, 67, 228, 2, 126, 213, 149, 61, 96,
            80, 250, 86, 94, 145, 245, 20, 97, 64, 247, 106, 59, 173, 156, 236, 27, 172, 192, 45,
            5, 119, 235, 170, 240, 203,
        ];
        let expected_msm_be: [u8; 64] = [
            24, 153, 93, 59, 179, 147, 184, 24, 208, 98, 132, 137, 74, 176, 184, 215, 255, 90, 175,
            129, 136, 251, 70, 188, 197, 137, 248, 239, 47, 79, 69, 193, 252, 148, 215, 203, 227,
            137, 121, 121, 180, 246, 0, 218, 12, 102, 199, 45, 40, 216, 128, 231, 217, 19, 179, 57,
            94, 150, 113, 232, 93, 246, 60, 177,
        ];
        let scalar_a_le: [u8; 32] = [
            106, 163, 116, 161, 138, 244, 126, 147, 192, 146, 69, 64, 154, 221, 100, 131, 188, 3,
            189, 169, 18, 103, 128, 108, 99, 217, 30, 163, 241, 87, 75, 123,
        ];
        let scalar_b_le: [u8; 32] = [
            219, 154, 83, 8, 176, 10, 18, 212, 37, 113, 218, 99, 125, 248, 83, 31, 50, 131, 4, 221,
            4, 209, 14, 136, 139, 241, 139, 116, 181, 162, 47, 73,
        ];
        let point_a_le: [u8; 64] = [
            214, 174, 148, 38, 182, 32, 160, 144, 135, 254, 146, 216, 47, 146, 168, 116, 230, 167,
            57, 247, 122, 147, 250, 81, 136, 183, 157, 183, 158, 177, 94, 227, 202, 229, 141, 27,
            69, 163, 158, 194, 146, 249, 105, 132, 167, 99, 205, 107, 160, 111, 45, 244, 67, 105,
            197, 88, 238, 134, 34, 139, 184, 43, 181, 67,
        ];
        let point_b_le: [u8; 64] = [
            67, 26, 232, 175, 56, 53, 242, 129, 172, 168, 229, 182, 70, 20, 39, 194, 5, 54, 108,
            252, 195, 235, 247, 250, 8, 180, 201, 50, 78, 106, 83, 19, 203, 240, 170, 235, 119, 5,
            45, 192, 172, 27, 236, 156, 173, 59, 106, 247, 64, 97, 20, 245, 145, 94, 86, 250, 80,
            96, 61, 149, 213, 126, 2, 228,
        ];
        let expected_msm_le: [u8; 64] = [
            193, 69, 79, 47, 239, 248, 137, 197, 188, 70, 251, 136, 129, 175, 90, 255, 215, 184,
            176, 74, 137, 132, 98, 208, 24, 184, 147, 179, 59, 93, 153, 24, 177, 60, 246, 93, 232,
            113, 150, 94, 57, 179, 19, 217, 231, 128, 216, 40, 45, 199, 102, 12, 218, 0, 246, 180,
            121, 121, 137, 227, 203, 215, 148, 252,
        ];
        // The group order n, the smallest scalar that must be rejected.
        let order_be: [u8; 32] = [
            0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
            0xff, 0xff, 0xbc, 0xe6, 0xfa, 0xad, 0xa7, 0x17, 0x9e, 0x84, 0xf3, 0xb9, 0xca, 0xc2,
            0xfc, 0x63, 0x25, 0x51,
        ];
        let mut order_le = order_be;
        order_le.reverse();

        let scalars_be = [scalar_a_be, scalar_b_be];
        let points_be = [point_a_be, point_b_be];
        let scalars_le = [scalar_a_le, scalar_b_le];
        let points_le = [point_a_le, point_b_le];
        let invalid_scalars_be = [scalar_a_be, order_be];
        let invalid_scalars_le = [scalar_a_le, order_le];

        let scalars_be_va = 0x100000000;
        let points_be_va = 0x200000000;
        let scalars_le_va = 0x300000000;
        let points_le_va = 0x400000000;
        let result_be_va = 0x500000000;
        let result_le_va = 0x600000000;
        let invalid_scalars_be_va = 0x700000000;
        let invalid_scalars_le_va = 0x800000000;

        let mut result_be_buf = [0u8; 64];
        let mut result_le_buf = [0u8; 64];

        let memory_mapping = unsafe {
            MemoryMapping::new(
                vec![
                    MemoryRegion::new(bytes_of_slice(&scalars_be), scalars_be_va),
                    MemoryRegion::new(bytes_of_slice(&points_be), points_be_va),
                    MemoryRegion::new(&raw mut result_be_buf, result_be_va),
                    MemoryRegion::new(bytes_of_slice(&scalars_le), scalars_le_va),
                    MemoryRegion::new(bytes_of_slice(&points_le), points_le_va),
                    MemoryRegion::new(&raw mut result_le_buf, result_le_va),
                    MemoryRegion::new(bytes_of_slice(&invalid_scalars_be), invalid_scalars_be_va),
                    MemoryRegion::new(bytes_of_slice(&invalid_scalars_le), invalid_scalars_le_va),
                ],
                &config,
                SBPFVersion::V3,
            )
            .unwrap()
        };
        invoke_context
            .memory_contexts
            .mock_set_mapping_abi_v1(memory_mapping);

        let execution_cost = invoke_context.get_execution_cost();
        let secp256r1_msm_cost =
            execution_cost.secp256r1_msm_base_cost + execution_cost.secp256r1_msm_incremental_cost;
        invoke_context.mock_set_remaining(4 * secp256r1_msm_cost);

        let result = SyscallCurveMultiscalarMultiplication::rust(
            &mut invoke_context,
            SECP256R1_BE,
            scalars_be_va,
            points_be_va,
            2,
            result_be_va,
        );
        assert_eq!(0, result.unwrap());
        assert_eq!(result_be_buf, expected_msm_be);

        let result = SyscallCurveMultiscalarMultiplication::rust(
            &mut invoke_context,
            SECP256R1_LE,
            scalars_le_va,
            points_le_va,
            2,
            result_le_va,
        );
        assert_eq!(0, result.unwrap());
        assert_eq!(result_le_buf, expected_msm_le);

        // An out-of-range scalar fails without overwriting the previous result.
        let result = SyscallCurveMultiscalarMultiplication::rust(
            &mut invoke_context,
            SECP256R1_BE,
            invalid_scalars_be_va,
            points_be_va,
            2,
            result_be_va,
        );
        assert_eq!(1, result.unwrap());
        assert_eq!(result_be_buf, expected_msm_be);

        let result = SyscallCurveMultiscalarMultiplication::rust(
            &mut invoke_context,
            SECP256R1_LE,
            invalid_scalars_le_va,
            points_le_va,
            2,
            result_le_va,
        );
        assert_eq!(1, result.unwrap());
        assert_eq!(result_le_buf, expected_msm_le);

        let result = SyscallCurveMultiscalarMultiplication::rust(
            &mut invoke_context,
            SECP256R1_BE,
            scalars_be_va,
            points_be_va,
            2,
            result_be_va,
        );
        assert_matches!(
            result,
            Result::Err(error) if error.downcast_ref::<InstructionError>().unwrap() == &InstructionError::ComputationalBudgetExceeded
        );
    }

    #[test]
    fn test_syscall_secp256r1_feature_disabled() {
        use {
            solana_curve25519::curve_syscall_traits::ADD,
            solana_define_syscall::curve_constants::{SECP256R1_BE, SECP256R1_LE},
        };

        let feature_set = SVMFeatureSet::default();
        let feature_set = &feature_set;
        prepare_mock_with_feature_set!(invoke_context, program_id, bpf_loader::id(), feature_set);

        for curve_id in [SECP256R1_BE, SECP256R1_LE] {
            for result in [
                SyscallCurvePointValidation::rust(&mut invoke_context, curve_id, 0, 0, 0, 0),
                SyscallCurveDecompress::rust(&mut invoke_context, curve_id, 0, 0, 0, 0),
                SyscallCurveGroupOps::rust(&mut invoke_context, curve_id, ADD, 0, 0, 0),
                SyscallCurveMultiscalarMultiplication::rust(
                    &mut invoke_context,
                    curve_id,
                    0,
                    0,
                    1,
                    0,
                ),
            ] {
                assert_matches!(
                    result,
                    Result::Err(error) if error.downcast_ref::<SyscallError>().unwrap() == &SyscallError::InvalidAttribute
                );
            }
        }
    }

    #[test]
    fn test_sol_alloc_free_registration() {
        let feature_set = SVMFeatureSet::all_enabled();
        let compute_budget = SVMTransactionExecutionBudget::default();

        // Execution environment: sol_alloc_free_ should be registered.
        {
            let env = create_program_runtime_environment(
                &feature_set,
                &compute_budget,
                /* reject_deployment_of_broken_elfs */ false,
                /* debugging_features */ false,
            )
            .unwrap();
            assert!(
                env.get_function_registry()
                    .lookup_by_name(b"sol_alloc_free_")
                    .is_some()
            );
        }

        // Deployment environment: sol_alloc_free_ should NOT be registered.
        {
            let env = create_program_runtime_environment(
                &feature_set,
                &compute_budget,
                /* reject_deployment_of_broken_elfs */ true,
                /* debugging_features */ false,
            )
            .unwrap();
            assert!(
                env.get_function_registry()
                    .lookup_by_name(b"sol_alloc_free_")
                    .is_none()
            );
        }
    }

    #[test]
    fn test_sol_big_mod_exp_registration() {
        let compute_budget = SVMTransactionExecutionBudget::default();

        let mut feature_set = SVMFeatureSet::all_enabled();
        feature_set.enable_big_mod_exp_syscall = true;
        let env = create_program_runtime_environment(
            &feature_set,
            &compute_budget,
            /* reject_deployment_of_broken_elfs */ false,
            /* debugging_features */ false,
        )
        .unwrap();
        assert!(
            env.get_function_registry()
                .lookup_by_name(b"sol_big_mod_exp")
                .is_some()
        );

        feature_set.enable_big_mod_exp_syscall = false;
        let env = create_program_runtime_environment(
            &feature_set,
            &compute_budget,
            /* reject_deployment_of_broken_elfs */ false,
            /* debugging_features */ false,
        )
        .unwrap();
        assert!(
            env.get_function_registry()
                .lookup_by_name(b"sol_big_mod_exp")
                .is_none()
        );
    }

    #[test]
    fn test_syscall_sha512() {
        let config = Config::default();
        prepare_mockup!(invoke_context, program_id, bpf_loader::id());

        let bytes1 = "Gaggablaghblagh!";
        let bytes2 = "flurbos";

        let mock_slice1 = MockSlice {
            vm_addr: 0x300000000,
            len: bytes1.len(),
        };
        let mock_slice2 = MockSlice {
            vm_addr: 0x400000000,
            len: bytes2.len(),
        };
        let bytes_to_hash = [mock_slice1, mock_slice2];
        let mut hash_result = [0; solana_hash_512::HASH_BYTES];
        let ro_len = bytes_to_hash.len() as u64;
        let ro_va = 0x100000000;
        let rw_va = 0x200000000;
        let memory_mapping = unsafe {
            MemoryMapping::new(
                vec![
                    MemoryRegion::new(bytes_of_slice(&bytes_to_hash), ro_va),
                    MemoryRegion::new(bytes_of_slice_mut(&mut hash_result), rw_va),
                    MemoryRegion::new(&raw const *bytes1.as_bytes(), bytes_to_hash[0].vm_addr),
                    MemoryRegion::new(&raw const *bytes2.as_bytes(), bytes_to_hash[1].vm_addr),
                ],
                &config,
                SBPFVersion::V3,
            )
            .unwrap()
        };
        invoke_context
            .memory_contexts
            .mock_set_mapping_abi_v1(memory_mapping);
        invoke_context.mock_set_remaining(
            (invoke_context.get_execution_cost().sha256_base_cost
                + invoke_context.get_execution_cost().mem_op_base_cost.max(
                    invoke_context
                        .get_execution_cost()
                        .sha256_byte_cost
                        .saturating_mul((bytes1.len() + bytes2.len()) as u64 / 2),
                ))
                * 4,
        );

        let result =
            SyscallHash::<Sha512Hasher>::rust(&mut invoke_context, ro_va, ro_len, rw_va, 0, 0);
        result.unwrap();

        let hash_local = sha512::hashv(&[bytes1.as_ref(), bytes2.as_ref()]).to_bytes();
        assert_eq!(hash_result, hash_local);
        let result = SyscallHash::<Sha512Hasher>::rust(
            &mut invoke_context,
            ro_va - 1, // AccessViolation
            ro_len,
            rw_va,
            0,
            0,
        );
        assert_access_violation!(result, ro_va - 1, 32);
        let result = SyscallHash::<Sha512Hasher>::rust(
            &mut invoke_context,
            ro_va,
            ro_len + 1, // AccessViolation
            rw_va,
            0,
            0,
        );
        assert_access_violation!(result, ro_va, 48);
        let result = SyscallHash::<Sha512Hasher>::rust(
            &mut invoke_context,
            ro_va,
            ro_len,
            rw_va - 1, // AccessViolation
            0,
            0,
        );
        assert_access_violation!(result, rw_va - 1, solana_hash_512::HASH_BYTES as u64);
        let result =
            SyscallHash::<Sha512Hasher>::rust(&mut invoke_context, ro_va, ro_len, rw_va, 0, 0);
        assert_matches!(
            result,
            Result::Err(error) if error.downcast_ref::<InstructionError>().unwrap() == &InstructionError::ComputationalBudgetExceeded
        );
    }

    #[test_case(bpf_loader_deprecated::id(), 1; "abi_v0")]
    #[test_case(bpf_loader::id(), BPF_ALIGN_OF_U128 as u64; "abi_v1")]
    fn test_syscall_sol_alloc_free_alignment(loader_key: Pubkey, alignment: u64) {
        setup_alloc_test!(invoke_context, heap, loader_key);

        let first = SyscallAllocFree::rust(&mut invoke_context, 1, 0, 0, 0, 0).unwrap();
        let second = SyscallAllocFree::rust(&mut invoke_context, 1, 0, 0, 0, 0).unwrap();
        assert_eq!(second - first, alignment);
    }

    #[test_case(bpf_loader_deprecated::id(), true; "abi_v0")]
    #[test_case(bpf_loader::id(), false; "abi_v1")]
    fn test_syscall_invoke_signed_v2_requires_abi_v1(loader_key: Pubkey, is_rejected: bool) {
        setup_alloc_test!(invoke_context, heap, loader_key);

        let error = SyscallInvokeSignedV2::rust(&mut invoke_context, 0, 0, 0, 0, 0).unwrap_err();
        assert_eq!(
            error.downcast_ref::<MemoryTranslationError>()
                == Some(&MemoryTranslationError::UnalignedPointer),
            is_rejected,
        );
    }

    #[test_case(bpf_loader_deprecated::id(), true; "abi_v0")]
    #[test_case(bpf_loader::id(), false; "abi_v1")]
    fn test_syscall_get_sysvar_requires_abi_v1(loader_key: Pubkey, is_rejected: bool) {
        setup_alloc_test!(invoke_context, heap, loader_key);

        let result = SyscallGetSysvar::rust(&mut invoke_context, 0, 0, 0, 0, 0);
        assert_eq!(
            matches!(
                result
                    .as_ref()
                    .err()
                    .and_then(|error| error.downcast_ref::<SyscallError>()),
                Some(SyscallError::UnalignedPointer)
            ),
            is_rejected,
        );
    }

    // Known-answer values for Keccak-f[1600] applied to the all-zero state,
    // from the XKCP test vectors (tests/TestVectors/KeccakF-1600-IntermediateValues.txt),
    // laid out as in the source: row `y` holds lanes `A[0..5, y]`.
    //
    // State after rounds 0..=11 of Keccak-f[1600] on the all-zero state.
    #[rustfmt::skip]
    const KECCAK_P1600_ZERO_STATE_AFTER_ROUND_11: [u64; 25] = [
        0x4089b1d2ef5d3a26, 0x8409f6c9be239ecb, 0x12657d5a4568ead5, 0x4d9f3e32387e66d3, 0x3be7f6680bb1c847,
        0x61ed7fb0ce6ca6af, 0x3671348a3fbd6487, 0x81e9f633f01dcf03, 0xab5eefa38e5546d9, 0x8298d4e430062494,
        0x3229e84a8e1704c2, 0x56f221867a1b3140, 0xdb7043cf08757bb2, 0x52de6de69935b888, 0x98a1c2d38194eda1,
        0x9af85d4549fb53c7, 0x667e09de6b59e740, 0xc08877b3d1a7a9f3, 0x5da108d19209739f, 0xe0e096ffe4ff71ea,
        0x77badafbfd43d602, 0x50a13329b93c785f, 0xf8ae145adffbe076, 0x366d5164bb8f0bb5, 0x438298aa08f16a54,
    ];
    // Keccak-f[1600] (24 rounds) of the all-zero state.
    #[rustfmt::skip]
    const KECCAK_F1600_ZERO_STATE: [u64; 25] = [
        0xf1258f7940e1dde7, 0x84d5ccf933c0478a, 0xd598261ea65aa9ee, 0xbd1547306f80494d, 0x8b284e056253d057,
        0xff97a42d7f8e6fd4, 0x90fee5a0a44647c4, 0x8c5bda0cd6192e76, 0xad30a6f71b19059c, 0x30935ab7d08ffc64,
        0xeb5aa93f2317d635, 0xa9a6e6260d712103, 0x81a57c16dbcf555f, 0x43b831cd0347c826, 0x01f22f1a11a5569f,
        0x05e5635a21d9ae61, 0x64befef28cc970f2, 0x613670957bc46611, 0xb87c5a554fd00ecb, 0x8c3ee88a1ccf32c8,
        0x940c7922ae3a2614, 0x1841f924a2c509e4, 0x16f53526e70465c2, 0x75f644e97f30a13b, 0xeaf1ff7b5ceca249,
    ];
    // Keccak-f[1600] (24 rounds) applied twice to the all-zero state.
    #[rustfmt::skip]
    const KECCAK_F1600_ZERO_STATE_TWICE: [u64; 25] = [
        0x2d5c954df96ecb3c, 0x6a332cd07057b56d, 0x093d8d1270d76b6c, 0x8a20d9b25569d094, 0x4f9c4f99e5e7f156,
        0xf957b9a2da65fb38, 0x85773dae1275af0d, 0xfaf4f247c3d810f7, 0x1f1b9ee6f79a8759, 0xe4fecc0fee98b425,
        0x68ce61b6b9ce68a1, 0xdeea66c4ba8f974f, 0x33c43d836eafb1f5, 0xe00654042719dbd9, 0x7cf8a9f009831265,
        0xfd5449a6bf174743, 0x97ddad33d8994b40, 0x48ead5fc5d0be774, 0xe3b8c8ee55b7b03c, 0x91a0226e649e42e9,
        0x900e3129e7badd7b, 0x202a9ec5faa3cce8, 0x5b3402464e1c3db6, 0x609f4e62a44c1059, 0x20d06cd26a8fbf5c,
    ];

    const KECCAK_P1600_STATE_VA: u64 = 0x100000000;

    fn keccak_p1600_lanes_to_bytes(lanes: &[u64; 25]) -> [u8; 200] {
        let mut bytes = [0u8; 200];
        for (lane, chunk) in lanes.iter().zip(bytes.as_chunks_mut::<8>().0) {
            *chunk = lane.to_le_bytes();
        }
        bytes
    }

    fn keccak_p1600_cost(invoke_context: &InvokeContext, rounds: u64) -> u64 {
        let execution_cost = invoke_context.get_execution_cost();
        execution_cost.keccak_p1600_base_cost + execution_cost.keccak_p1600_round_cost * rounds
    }

    fn keccak_p1600_mock_mapping(invoke_context: &mut InvokeContext, region: MemoryRegion) {
        let memory_mapping =
            unsafe { MemoryMapping::new(vec![region], &Config::default(), SBPFVersion::V3) }
                .unwrap();
        invoke_context
            .memory_contexts
            .mock_set_mapping_abi_v1(memory_mapping);
    }

    #[test]
    fn test_syscall_keccak_p1600_cost() {
        prepare_mockup!(invoke_context, program_id, bpf_loader::id());
        // SIMD-0579: cost(rounds) = 10 + 5 * rounds
        assert_eq!(keccak_p1600_cost(&invoke_context, 12), 70);
        assert_eq!(keccak_p1600_cost(&invoke_context, 24), 130);
    }

    #[test_case([0; 25], 24, KECCAK_F1600_ZERO_STATE; "24 rounds zero state")]
    #[test_case(KECCAK_F1600_ZERO_STATE, 24, KECCAK_F1600_ZERO_STATE_TWICE; "24 rounds chained")]
    #[test_case(KECCAK_P1600_ZERO_STATE_AFTER_ROUND_11, 12, KECCAK_F1600_ZERO_STATE; "12 rounds")]
    fn test_syscall_keccak_p1600(input: [u64; 25], rounds: u64, expected: [u64; 25]) {
        prepare_mockup!(invoke_context, program_id, bpf_loader::id());
        let mut state = keccak_p1600_lanes_to_bytes(&input);
        keccak_p1600_mock_mapping(
            &mut invoke_context,
            MemoryRegion::new(&raw mut state, KECCAK_P1600_STATE_VA),
        );
        let cost = keccak_p1600_cost(&invoke_context, rounds);
        invoke_context.mock_set_remaining(cost);

        let result =
            SyscallKeccakP1600::rust(&mut invoke_context, KECCAK_P1600_STATE_VA, rounds, 0, 0, 0);
        assert_eq!(result.unwrap(), SUCCESS);
        assert_eq!(state, keccak_p1600_lanes_to_bytes(&expected));
        assert_eq!(invoke_context.get_remaining(), 0);
    }

    /// Parses hex, ignoring whitespace, so that vectors can be pasted as
    /// printed in their source documents.
    fn keccak_p1600_hex(hex: &str) -> Vec<u8> {
        let digits: Vec<u8> = hex.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
        let (pairs, odd) = digits.as_chunks::<2>();
        assert!(odd.is_empty());
        pairs
            .iter()
            .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
            .collect()
    }

    /// The `ptn(n)` message pattern of RFC 9861, section 5.
    fn keccak_p1600_ptn(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i % 251) as u8).collect()
    }

    /// A Keccak sponge with the padding of FIPS 202 and RFC 9861 (the domain
    /// byte, then a final 0x80 bit in the last byte of the block), built on the
    /// syscall: every permutation is one `sol_keccak_p1600` call that must
    /// consume exactly its cost. `security_bits` selects the capacity.
    fn keccak_p1600_sponge(
        security_bits: usize,
        rounds: u64,
        domain: u8,
        message: &[u8],
        output_len: usize,
    ) -> Vec<u8> {
        prepare_mockup!(invoke_context, program_id, bpf_loader::id());
        let cost = keccak_p1600_cost(&invoke_context, rounds);
        let rate = 200 - security_bits / 4;
        let mut state = [0u8; 200];
        let mut permute = |state: &mut [u8; 200]| {
            keccak_p1600_mock_mapping(
                &mut invoke_context,
                MemoryRegion::new(&raw mut *state, KECCAK_P1600_STATE_VA),
            );
            invoke_context.mock_set_remaining(cost);
            let result = SyscallKeccakP1600::rust(
                &mut invoke_context,
                KECCAK_P1600_STATE_VA,
                rounds,
                0,
                0,
                0,
            );
            assert_eq!(result.unwrap(), SUCCESS);
            assert_eq!(invoke_context.get_remaining(), 0);
        };

        let mut blocks = message.chunks_exact(rate);
        for block in &mut blocks {
            state.iter_mut().zip(block).for_each(|(s, m)| *s ^= m);
            permute(&mut state);
        }
        let last = blocks.remainder();
        state.iter_mut().zip(last).for_each(|(s, m)| *s ^= m);
        state[last.len()] ^= domain;
        state[rate - 1] ^= 0x80;
        permute(&mut state);

        let mut output = Vec::with_capacity(output_len);
        loop {
            let take = (output_len - output.len()).min(rate);
            output.extend_from_slice(&state[..take]);
            if output.len() == output_len {
                return output;
            }
            permute(&mut state);
        }
    }

    // TurboSHAKE128 and TurboSHAKE256 (12 rounds): every TurboSHAKE test
    // vector of RFC 9861, section 5, as printed there. Vectors with an output
    // length of 10032 bytes list only the last 32 bytes.
    #[test_case(128, Vec::new(), 0x1f, 32,
        "1E 41 5F 1C 59 83 AF F2 16 92 17 27 7D 17 BB 53\
         8C D9 45 A3 97 DD EC 54 1F 1C E4 1A F2 C1 B7 4C";
        "TurboSHAKE128(M=`00`^0, D=`1F`, 32)")]
    #[test_case(128, Vec::new(), 0x1f, 64,
        "1E 41 5F 1C 59 83 AF F2 16 92 17 27 7D 17 BB 53\
         8C D9 45 A3 97 DD EC 54 1F 1C E4 1A F2 C1 B7 4C\
         3E 8C CA E2 A4 DA E5 6C 84 A0 4C 23 85 C0 3C 15\
         E8 19 3B DF 58 73 73 63 32 16 91 C0 54 62 C8 DF";
        "TurboSHAKE128(M=`00`^0, D=`1F`, 64)")]
    #[test_case(128, Vec::new(), 0x1f, 10032,
        "A3 B9 B0 38 59 00 CE 76 1F 22 AE D5 48 E7 54 DA\
         10 A5 24 2D 62 E8 C6 58 E3 F3 A9 23 A7 55 56 07";
        "TurboSHAKE128(M=`00`^0, D=`1F`, 10032), last 32 bytes")]
    #[test_case(128, keccak_p1600_ptn(17usize.pow(0)), 0x1f, 32,
        "55 CE DD 6F 60 AF 7B B2 9A 40 42 AE 83 2E F3 F5\
         8D B7 29 9F 89 3E BB 92 47 24 7D 85 69 58 DA A9";
        "TurboSHAKE128(M=ptn(17**0 bytes), D=`1F`, 32)")]
    #[test_case(128, keccak_p1600_ptn(17usize.pow(1)), 0x1f, 32,
        "9C 97 D0 36 A3 BA C8 19 DB 70 ED E0 CA 55 4E C6\
         E4 C2 A1 A4 FF BF D9 EC 26 9C A6 A1 11 16 12 33";
        "TurboSHAKE128(M=ptn(17**1 bytes), D=`1F`, 32)")]
    #[test_case(128, keccak_p1600_ptn(17usize.pow(2)), 0x1f, 32,
        "96 C7 7C 27 9E 01 26 F7 FC 07 C9 B0 7F 5C DA E1\
         E0 BE 60 BD BE 10 62 00 40 E7 5D 72 23 A6 24 D2";
        "TurboSHAKE128(M=ptn(17**2 bytes), D=`1F`, 32)")]
    #[test_case(128, keccak_p1600_ptn(17usize.pow(3)), 0x1f, 32,
        "D4 97 6E B5 6B CF 11 85 20 58 2B 70 9F 73 E1 D6\
         85 3E 00 1F DA F8 0E 1B 13 E0 D0 59 9D 5F B3 72";
        "TurboSHAKE128(M=ptn(17**3 bytes), D=`1F`, 32)")]
    #[test_case(128, keccak_p1600_ptn(17usize.pow(4)), 0x1f, 32,
        "DA 67 C7 03 9E 98 BF 53 0C F7 A3 78 30 C6 66 4E\
         14 CB AB 7F 54 0F 58 40 3B 1B 82 95 13 18 EE 5C";
        "TurboSHAKE128(M=ptn(17**4 bytes), D=`1F`, 32)")]
    #[test_case(128, keccak_p1600_ptn(17usize.pow(5)), 0x1f, 32,
        "B9 7A 90 6F BF 83 EF 7C 81 25 17 AB F3 B2 D0 AE\
         A0 C4 F6 03 18 CE 11 CF 10 39 25 12 7F 59 EE CD";
        "TurboSHAKE128(M=ptn(17**5 bytes), D=`1F`, 32)")]
    #[test_case(128, keccak_p1600_ptn(17usize.pow(6)), 0x1f, 32,
        "35 CD 49 4A DE DE D2 F2 52 39 AF 09 A7 B8 EF 0C\
         4D 1C A4 FE 2D 1A C3 70 FA 63 21 6F E7 B4 C2 B1";
        "TurboSHAKE128(M=ptn(17**6 bytes), D=`1F`, 32)")]
    #[test_case(128, vec![0xff; 3], 0x01, 32,
        "BF 32 3F 94 04 94 E8 8E E1 C5 40 FE 66 0B E8 A0\
         C9 3F 43 D1 5E C0 06 99 84 62 FA 99 4E ED 5D AB";
        "TurboSHAKE128(M=`FF FF FF`, D=`01`, 32)")]
    #[test_case(128, vec![0xff; 1], 0x06, 32,
        "8E C9 C6 64 65 ED 0D 4A 6C 35 D1 35 06 71 8D 68\
         7A 25 CB 05 C7 4C CA 1E 42 50 1A BD 83 87 4A 67";
        "TurboSHAKE128(M=`FF`, D=`06`, 32)")]
    #[test_case(128, vec![0xff; 3], 0x07, 32,
        "B6 58 57 60 01 CA D9 B1 E5 F3 99 A9 F7 77 23 BB\
         A0 54 58 04 2D 68 20 6F 72 52 68 2D BA 36 63 ED";
        "TurboSHAKE128(M=`FF FF FF`, D=`07`, 32)")]
    #[test_case(128, vec![0xff; 7], 0x0b, 32,
        "8D EE AA 1A EC 47 CC EE 56 9F 65 9C 21 DF A8 E1\
         12 DB 3C EE 37 B1 81 78 B2 AC D8 05 B7 99 CC 37";
        "TurboSHAKE128(M=`FF FF FF FF FF FF FF`, D=`0B`, 32)")]
    #[test_case(128, vec![0xff; 1], 0x30, 32,
        "55 31 22 E2 13 5E 36 3C 32 92 BE D2 C6 42 1F A2\
         32 BA B0 3D AA 07 C7 D6 63 66 03 28 65 06 32 5B";
        "TurboSHAKE128(M=`FF`, D=`30`, 32)")]
    #[test_case(128, vec![0xff; 3], 0x7f, 32,
        "16 27 4C C6 56 D4 4C EF D4 22 39 5D 0F 90 53 BD\
         A6 D2 8E 12 2A BA 15 C7 65 E5 AD 0E 6E AF 26 F9";
        "TurboSHAKE128(M=`FF FF FF`, D=`7F`, 32)")]
    #[test_case(256, Vec::new(), 0x1f, 64,
        "36 7A 32 9D AF EA 87 1C 78 02 EC 67 F9 05 AE 13\
         C5 76 95 DC 2C 66 63 C6 10 35 F5 9A 18 F8 E7 DB\
         11 ED C0 E1 2E 91 EA 60 EB 6B 32 DF 06 DD 7F 00\
         2F BA FA BB 6E 13 EC 1C C2 0D 99 55 47 60 0D B0";
        "TurboSHAKE256(M=`00`^0, D=`1F`, 64)")]
    #[test_case(256, Vec::new(), 0x1f, 10032,
        "AB EF A1 16 30 C6 61 26 92 49 74 26 85 EC 08 2F\
         20 72 65 DC CF 2F 43 53 4E 9C 61 BA 0C 9D 1D 75";
        "TurboSHAKE256(M=`00`^0, D=`1F`, 10032), last 32 bytes")]
    #[test_case(256, keccak_p1600_ptn(17usize.pow(0)), 0x1f, 64,
        "3E 17 12 F9 28 F8 EA F1 05 46 32 B2 AA 0A 24 6E\
         D8 B0 C3 78 72 8F 60 BC 97 04 10 15 5C 28 82 0E\
         90 CC 90 D8 A3 00 6A A2 37 2C 5C 5E A1 76 B0 68\
         2B F2 2B AE 74 67 AC 94 F7 4D 43 D3 9B 04 82 E2";
        "TurboSHAKE256(M=ptn(17**0 bytes), D=`1F`, 64)")]
    #[test_case(256, keccak_p1600_ptn(17usize.pow(1)), 0x1f, 64,
        "B3 BA B0 30 0E 6A 19 1F BE 61 37 93 98 35 92 35\
         78 79 4E A5 48 43 F5 01 10 90 FA 2F 37 80 A9 E5\
         CB 22 C5 9D 78 B4 0A 0F BF F9 E6 72 C0 FB E0 97\
         0B D2 C8 45 09 1C 60 44 D6 87 05 4D A5 D8 E9 C7";
        "TurboSHAKE256(M=ptn(17**1 bytes), D=`1F`, 64)")]
    #[test_case(256, keccak_p1600_ptn(17usize.pow(2)), 0x1f, 64,
        "66 B8 10 DB 8E 90 78 04 24 C0 84 73 72 FD C9 57\
         10 88 2F DE 31 C6 DF 75 BE B9 D4 CD 93 05 CF CA\
         E3 5E 7B 83 E8 B7 E6 EB 4B 78 60 58 80 11 63 16\
         FE 2C 07 8A 09 B9 4A D7 B8 21 3C 0A 73 8B 65 C0";
        "TurboSHAKE256(M=ptn(17**2 bytes), D=`1F`, 64)")]
    #[test_case(256, keccak_p1600_ptn(17usize.pow(3)), 0x1f, 64,
        "C7 4E BC 91 9A 5B 3B 0D D1 22 81 85 BA 02 D2 9E\
         F4 42 D6 9D 3D 42 76 A9 3E FE 0B F9 A1 6A 7D C0\
         CD 4E AB AD AB 8C D7 A5 ED D9 66 95 F5 D3 60 AB\
         E0 9E 2C 65 11 A3 EC 39 7D A3 B7 6B 9E 16 74 FB";
        "TurboSHAKE256(M=ptn(17**3 bytes), D=`1F`, 64)")]
    #[test_case(256, keccak_p1600_ptn(17usize.pow(4)), 0x1f, 64,
        "02 CC 3A 88 97 E6 F4 F6 CC B6 FD 46 63 1B 1F 52\
         07 B6 6C 6D E9 C7 B5 5B 2D 1A 23 13 4A 17 0A FD\
         AC 23 4E AB A9 A7 7C FF 88 C1 F0 20 B7 37 24 61\
         8C 56 87 B3 62 C4 30 B2 48 CD 38 64 7F 84 8A 1D";
        "TurboSHAKE256(M=ptn(17**4 bytes), D=`1F`, 64)")]
    #[test_case(256, keccak_p1600_ptn(17usize.pow(5)), 0x1f, 64,
        "AD D5 3B 06 54 3E 58 4B 58 23 F6 26 99 6A EE 50\
         FE 45 ED 15 F2 02 43 A7 16 54 85 AC B4 AA 76 B4\
         FF DA 75 CE DF 6D 8C DC 95 C3 32 BD 56 F4 B9 86\
         B5 8B B1 7D 17 78 BF C1 B1 A9 75 45 CD F4 EC 9F";
        "TurboSHAKE256(M=ptn(17**5 bytes), D=`1F`, 64)")]
    #[test_case(256, keccak_p1600_ptn(17usize.pow(6)), 0x1f, 64,
        "9E 11 BC 59 C2 4E 73 99 3C 14 84 EC 66 35 8E F7\
         1D B7 4A EF D8 4E 12 3F 78 00 BA 9C 48 53 E0 2C\
         FE 70 1D 9E 6B B7 65 A3 04 F0 DC 34 A4 EE 3B A8\
         2C 41 0F 0D A7 0E 86 BF BD 90 EA 87 7C 2D 61 04";
        "TurboSHAKE256(M=ptn(17**6 bytes), D=`1F`, 64)")]
    #[test_case(256, vec![0xff; 3], 0x01, 64,
        "D2 1C 6F BB F5 87 FA 22 82 F2 9A EA 62 01 75 FB\
         02 57 41 3A F7 8A 0B 1B 2A 87 41 9C E0 31 D9 33\
         AE 7A 4D 38 33 27 A8 A1 76 41 A3 4F 8A 1D 10 03\
         AD 7D A6 B7 2D BA 84 BB 62 FE F2 8F 62 F1 24 24";
        "TurboSHAKE256(M=`FF FF FF`, D=`01`, 64)")]
    #[test_case(256, vec![0xff; 1], 0x06, 64,
        "73 8D 7B 4E 37 D1 8B 7F 22 AD 1B 53 13 E3 57 E3\
         DD 7D 07 05 6A 26 A3 03 C4 33 FA 35 33 45 52 80\
         F4 F5 A7 D4 F7 00 EF B4 37 FE 6D 28 14 05 E0 7B\
         E3 2A 0A 97 2E 22 E6 3A DC 1B 09 0D AE FE 00 4B";
        "TurboSHAKE256(M=`FF`, D=`06`, 64)")]
    #[test_case(256, vec![0xff; 3], 0x07, 64,
        "18 B3 B5 B7 06 1C 2E 67 C1 75 3A 00 E6 AD 7E D7\
         BA 1C 90 6C F9 3E FB 70 92 EA F2 7F BE EB B7 55\
         AE 6E 29 24 93 C1 10 E4 8D 26 00 28 49 2B 8E 09\
         B5 50 06 12 B8 F2 57 89 85 DE D5 35 7D 00 EC 67";
        "TurboSHAKE256(M=`FF FF FF`, D=`07`, 64)")]
    #[test_case(256, vec![0xff; 7], 0x0b, 64,
        "BB 36 76 49 51 EC 97 E9 D8 5F 7E E9 A6 7A 77 18\
         FC 00 5C F4 25 56 BE 79 CE 12 C0 BD E5 0E 57 36\
         D6 63 2B 0D 0D FB 20 2D 1B BB 8F FE 3D D7 4C B0\
         08 34 FA 75 6C B0 34 71 BA B1 3A 1E 2C 16 B3 C0";
        "TurboSHAKE256(M=`FF FF FF FF FF FF FF`, D=`0B`, 64)")]
    #[test_case(256, vec![0xff; 1], 0x30, 64,
        "F3 FE 12 87 3D 34 BC BB 2E 60 87 79 D6 B7 0E 7F\
         86 BE C7 E9 0B F1 13 CB D4 FD D0 C4 E2 F4 62 5E\
         14 8D D7 EE 1A 52 77 6C F7 7F 24 05 14 D9 CC FC\
         3B 5D DA B8 EE 25 5E 39 EE 38 90 72 96 2C 11 1A";
        "TurboSHAKE256(M=`FF`, D=`30`, 64)")]
    #[test_case(256, vec![0xff; 3], 0x7f, 64,
        "AB E5 69 C1 F7 7E C3 40 F0 27 05 E7 D3 7C 9A B7\
         E1 55 51 6E 4A 6A 15 00 21 D7 0B 6F AC 0B B4 0C\
         06 9F 9A 98 28 A0 D5 75 CD 99 F9 BA E4 35 AB 1A\
         CF 7E D9 11 0B A9 7C E0 38 8D 07 4B AC 76 87 76";
        "TurboSHAKE256(M=`FF FF FF`, D=`7F`, 64)")]
    fn test_syscall_keccak_p1600_turboshake_rfc9861(
        security_bits: usize,
        message: Vec<u8>,
        domain: u8,
        output_len: usize,
        expected_tail: &str,
    ) {
        let expected_tail = keccak_p1600_hex(expected_tail);
        let output = keccak_p1600_sponge(security_bits, 12, domain, &message, output_len);
        assert_eq!(output[output_len - expected_tail.len()..], expected_tail);
    }

    // SHAKE128 and SHAKE256 (24 rounds): NIST CAVP byte-oriented SHAKE test
    // vectors (shakebytetestvectors.zip). The ShortMsg lengths are those around
    // the rate (empty, one byte, rate - 1, rate, rate + 1, two blocks), the
    // first LongMsg vector, and the VariableOut lengths at the bounds and, for
    // SHAKE256, around the rate.
    #[test_case(128,
        "",
        "7f9c2ba4e88f827d616045507605853e";
        "SHAKE128ShortMsg Len = 0")]
    #[test_case(128,
        "0e",
        "fa996dafaa208d72287c23bc4ed4bfd5";
        "SHAKE128ShortMsg Len = 8")]
    #[test_case(128,
        "18636f702f216b1b9302e59d82192f4e002f82d526c3f04cbd4f9b9f0bcd2535\
         ed7a67d326da66bdf7fc821ef0fff1a905d56c81e4472856863908d104301133\
         ad111e39552cd542ef78d9b35f20419b893f4a93aee848e9f86ae3fd53d27fea\
         7fb1fc69631fa0f3a5ff51267785086ab4f682d42baf394b3b6992e9a0bb58a3\
         8ce0692df9bbaf183e18523ee1352c5fad817e0c04a3e1c476be7f5e92f482a6\
         fb29cd4bbf09ea",
        "b7b9db481898f888e5ee4ed629859844";
        "SHAKE128ShortMsg Len = 1336")]
    #[test_case(128,
        "5d9ff9fe63c328ddbe0c865ac6ba605c52a14ee8e4870ba320ce849283532f25\
         51959e74cf1a54c8b30ed75dd92e076637e4ad5213b3574e73d6640bd6245bc1\
         21378174dccdaa769e6e4f2dc650e1166c775d0a982021c0b160fe9438098e86\
         b6cdc786f2a6d1ef68751551f7e99773daa28598d9961002c0b47ab511c8707d\
         f69f9b32796b723bf7685251d2c0d08567ad4e8540ddcc1b8a1a01f6c92aaaad\
         caf42301d9e53463",
        "f50af2684408915871948779a14c147c";
        "SHAKE128ShortMsg Len = 1344")]
    #[test_case(128,
        "38c0be76e7b60f262f1499e328e0519f864bbb9d134d00345d8942d0ab762c39\
         36c0cd1896eca6b77b3c01089dd285e9f61708a62e5ea4bf57c50decda5c215f\
         b18ac149d7ace09ffdfed91e7fbf068d96908e42cf1e7ee7bc001c7ee9e378a3\
         11e44311923de4681f24c92eb5f0fb13d07ef679ded3b733f402168dc050568d\
         bf97fb79afe8db994874783e27ad8d040ba8e75343c6762c6793a42247eee5a6\
         216b908817f5edbbdf",
        "e4786ad8f2ea9c8e420a6f50b5feec9a";
        "SHAKE128ShortMsg Len = 1352")]
    #[test_case(128,
        "5d8f84b2f208b58a68e88ce8efb543a8404f0ec0c9805c760ad359d13faab84d\
         3f8bb1d2a4bb45e72c0ec9245ffda2e572f94e466cffa44b876d5c5ed914d1ff\
         338e06b74ad1e74d1405d23d759356661b7f3b03a7f7c2dc0d2c2dbe3d608228\
         03408d472b752424ea76af1d79a0e7920388dde0c1903e9364b8d6d7b3b75430\
         754b4d6b91cd83d5740866aab34bdbd0f1bd3dc504f1a1d753ba5f938241ce7f\
         52544e0cc2018cc67b6401ce6abdbc8aafc5629bb643730fa3daced8f425787d\
         61069910073ac760c631876fe81d1127034a544820ad3aa51cbf2d904f8cda93\
         6c063561a8a0bd0b1f1801777394630fb6f11cb68a588000861283a2dc9d7d27\
         39ff2ae5ed5af5304cc176cd544a39a99064c1cb3b6bcc88a97ad9f6e381e8a3\
         929781861e91f73516d3ee59d3661b5f584b4b717d0fa7a54da03674ac5fa36d\
         3d76412a826c4c8445f7720337119198",
        "b4813895ae01b43c9d9ed85a8b03aaf4";
        "SHAKE128ShortMsg Len = 2688")]
    #[test_case(128,
        "a6fe00064257aa318b621c5eb311d32bb8004c2fa1a969d205d71762cc5d2e63\
         3907992629d1b69d9557ff6d5e8deb454ab00f6e497c89a4fea09e257a6fa207\
         4bd818ceb5981b3e3faefd6e720f2d1edd9c5e4a5c51e5009abf636ed5bca53f\
         e159c8287014a1bd904f5c8a7501625f79ac81eb618f478ce21cae6664acffb3\
         0572f059e1ad0fc2912264e8f1ca52af26c8bf78e09d75f3dd9fc734afa8770a\
         be0bd78c90cc2ff448105fb16dd2c5b7edd8611a62e537db9331f5023e16d6ec\
         150cc6e706d7c7fcbfff930c7281831fd5c4aff86ece57ed0db882f59a5fe403\
         105d0592ca38a081fed84922873f538ee774f13b8cc09bd0521db4374aec69f4\
         bae6dcb66455822c0b84c91a3474ffac2ad06f0a4423cd2c6a49d4f0d6242d6a\
         1890937b5d9835a5f0ea5b1d01884d22a6c1718e1f60b3ab5e232947c76ef70b\
         344171083c688093b5f1475377e3069863",
        "3109d9472ca436e805c6b3db2251a9bc";
        "SHAKE128LongMsg Len = 2696")]
    #[test_case(128,
        "84e950051876050dc851fbd99e6247b8",
        "8599bd89f63a848c49ca593ec37a12c6";
        "SHAKE128VariableOut Outputlen = 128")]
    #[test_case(128,
        "a8ded9816defca8327c194a48a88ae4e",
        "ed7397b2215c6c412bf444b1b96fc55c531aef025c6dd13fb4ab53fcc20c9191\
         7d82c8d6710a8d7b4c24d18b54150490e98ee01b4a4b9790d1878810a8392d3f\
         a203b066327c0c67cace3a08c57d0d30b62ba43121d8d715637884f055c55ad6\
         689692249885dce01c96979f1a2b309943e14abb0ba8e227bceb381667579e10\
         694bd442b99064aa88501431";
        "SHAKE128VariableOut Outputlen = 1120")]
    #[test_case(256,
        "",
        "46b9dd2b0ba88d13233b3feb743eeb243fcd52ea62b81b82b50c27646ed5762f";
        "SHAKE256ShortMsg Len = 0")]
    #[test_case(256,
        "0f",
        "aabb07488ff9edd05d6a603b7791b60a16d45093608f1badc0c9cc9a9154f215";
        "SHAKE256ShortMsg Len = 8")]
    #[test_case(256,
        "362f1eb00b37a9613b1ae82b90452579d42f8b1f9ede95f86badc6cdf04c9b79\
         af08be4bc94d7cac136979026b92a2d44d2b642ea1431b47d75fce61367919f1\
         71486a007cc271d19de0d1c4c6a11c7a2251fe3aee0bb8938a7dd043d0eb0758\
         a4768c95cc9f6f1703075839487879b47c29c10b2c3e5326ac8f363c65aa4ef7\
         6f1b8bd363eb60",
        "c6ce60c1852ea780ed845aac4ca6a30e09f5c0064c9675865178717cfeb1dc97";
        "SHAKE256ShortMsg Len = 1080")]
    #[test_case(256,
        "d8f12b97f81d47aebbfb7314ff04172cf2be71c3778e238bcccdeecb691fbd54\
         2b00e5b7b1a0abb507f107f781fea700ea7e375fdea9e029754a0ea62216774b\
         da3c59e8783d022360fe9625621c0d93e27f7bc03632942150716f019d048a75\
         2ccc0f93139c55df0f4aaa066a0550cf22e8c54e47d0475ba56b9842a392ffbc\
         6bd98f1e4b64abd1",
        "e2e1c432dd07c2ee89a78f31211c92eeb5306c4fa4db93c4e5cd43080d6079e4";
        "SHAKE256ShortMsg Len = 1088")]
    #[test_case(256,
        "a10d05d7e51e75dc150f640ec4722837220b86df2a3580ca1c826ec22ea25097\
         7e8663634cc4f212663e6f22e3ffc2a81465e194b885a1356fcbcc0072e1738d\
         80d285e21c70a1f4f5f3296ba6e298a69f3715ff63be4850f5be6cb68cdba594\
         8e3b94dbbce82989aa75b97073e55139aac849a894a71c2294a2776ce6588fb5\
         9007b8d796f434da6e",
        "02f17bf86dc7b7f9c3fb96e4b3a10ca574cd0f8dedda50f3dda8008ce9e8fec9";
        "SHAKE256ShortMsg Len = 1096")]
    #[test_case(256,
        "104fefe89f08d15d36a2233f42a7defa917c5ad2642e06cac56d5cc51ad914ec\
         fb7d984f4199b9cf5fa5a03bf69207b9a353a9681c9cf6437bea0c49d9c3e3db\
         1f3fc76519c70c40cc1dfdd70a9c150943c272cf9eeb861f485f10100c8f4a3e\
         259c6470501932782512225ba64d70b219cf9d5013a21d25d6d65062dcc6b3de\
         b49d58b90d18933f118df70ff42c807ccc851233a34a221eca56b38971ef8584\
         75488988794a975d3894633a19c1ae2f05e9b9c0756affd3cfe823ccf29228f6\
         0fa7e025bc39a79943325126409460926b057a3fb28a1b098b938872883804fd\
         2bc245d7fd6d29bcda6ca6198f2eff6ea7e03ef78133de8ba65fc8c45a688160\
         719fa1e7646d878ea44c4b5c2e16f48b",
        "46293a63c235750d58a24edca5ba637b96cae74325c6c8122c4155c0d15805e6";
        "SHAKE256ShortMsg Len = 2176")]
    #[test_case(256,
        "dc5a100fa16df1583c79722a0d72833d3bf22c109b8889dbd35213c6bfce2058\
         13edae3242695cfd9f59b9a1c203c1b72ef1a5423147cb990b5316a852666758\
         94e2644c3f9578cebe451a09e58c53788fe77a9e850943f8a275f830354b0593\
         a762bac55e984db3e0661eca3cb83f67a6fb348e6177f7dee2df40c4322602f0\
         94953905681be3954fe44c4c902c8f6bba565a788b38f13411ba76ce0f9f6756\
         a2a2687424c5435a51e62df7a8934b6e141f74c6ccf539e3782d22b5955d3baf\
         1ab2cf7b5c3f74ec2f9447344e937957fd7f0bdfec56d5d25f61cde18c0986e2\
         44ecf780d6307e313117256948d4230ebb9ea62bb302cfe80d7dfebabc4a51d7\
         687967ed5b416a139e974c005fff507a96",
        "2bac5716803a9cda8f9e84365ab0a681327b5ba34fdedfb1c12e6e807f45284b";
        "SHAKE256LongMsg Len = 2184")]
    #[test_case(256,
        "c61a9188812ae73994bc0d6d4021e31bf124dc72669749111232da7ac29e61c4",
        "23ce";
        "SHAKE256VariableOut Outputlen = 16")]
    #[test_case(256,
        "dc886df3f69c49513de3627e9481db5871e8ee88eb9f99611541930a8bc885e0",
        "00648afbc5e651649db1fd82936b00dbbc122fb4c877860d385c4950d56de7e0\
         96d613d7a3f27ed8f26334b0ccc1407b41dccb23dfaa529818d1125cd5348092\
         524366b85fabb97c6cd1e6066f459bcc566da87ec9b7ba36792d118ac39a4cce\
         f6192bbf3a54af18e57b0c146101f6aeaa822bc4b4c9708b09f0b3bab41bcce9\
         64d999d1107bd7c2";
        "SHAKE256VariableOut Outputlen = 1088")]
    #[test_case(256,
        "8d8001e2c096f1b88e7c9224a086efd4797fbf74a8033a2d422a2b6b8f6747e4",
        "2e975f6a8a14f0704d51b13667d8195c219f71e6345696c49fa4b9d08e9225d3\
         d39393425152c97e71dd24601c11abcfa0f12f53c680bd3ae757b8134a9c10d4\
         29615869217fdd5885c4db174985703a6d6de94a667eac3023443a8337ae1bc6\
         01b76d7d38ec3c34463105f0d3949d78e562a039e4469548b609395de5a4fd43\
         c46ca9fd6ee29ada5e";
        "SHAKE256VariableOut Outputlen = 1096")]
    #[test_case(256,
        "dc886df3f69c49513de3627e9481db5871e8ee88eb9f99611541930a8bc885e0",
        "00648afbc5e651649db1fd82936b00dbbc122fb4c877860d385c4950d56de7e0\
         96d613d7a3f27ed8f26334b0ccc1407b41dccb23dfaa529818d1125cd5348092\
         524366b85fabb97c6cd1e6066f459bcc566da87ec9b7ba36792d118ac39a4cce\
         f6192bbf3a54af18e57b0c146101f6aeaa822bc4b4c9708b09f0b3bab41bcce9\
         64d999d1107bd7c27af989ebe1e104a35478df362ec4c9628f5ea29cc1164b92\
         960d42068a59b1ddcb8875722ed59df36ea654d97b6bf39e5075121ec93f8a8e\
         a6ee5d923997ae8a9d4c315a3d074e3ff83dfa26490f0f5b00a3cc3f110f0f76\
         1eaac885a3d1eee302014191733bf77b4d58cca49258897d6460";
        "SHAKE256VariableOut Outputlen = 2000")]
    fn test_syscall_keccak_p1600_shake_nist_cavp(
        security_bits: usize,
        message: &str,
        output: &str,
    ) {
        let output = keccak_p1600_hex(output);
        assert_eq!(
            keccak_p1600_sponge(
                security_bits,
                24,
                0x1f,
                &keccak_p1600_hex(message),
                output.len()
            ),
            output
        );
    }

    // The NIST CAVP SHAKE Monte Carlo test (SHA3VS), first checkpoint: 1000
    // chained SHAKE invocations with pseudorandom output lengths.
    #[test_case(128, 16, 140, "c8b310cb97efa3855434998fa81c7674", &[
            "fe8c476993b47b10c98303a04c6212dfb341426d748d3926140aee0a151fc80f\
             a1",
        ]; "SHAKE128Monte")]
    #[test_case(256, 2, 250, "48a0321b3653e4e86446d00f6a036efd", &[
            "5410fae0cd08b96ac832890a2f4caa8b3d404e9f71e5ced4f3ef34f15c5aeb7b\
             4c69ab3526dbe59118d5db5eb90f11a0e7f0aa5e10f648dace0e043732f6e948\
             c8cf02af090107e3f9e8e07be835d0cdce6343248df67c669a36c6d3d0dcbbbb\
             7b135e1751f0ed01f275840e0c20309d77ac802bbb0bf991373e7560ceb7d332\
             bfad7ae827c97233fb79b66f01619759e2c7dab42a2ef3dfdda8a18fe4a4047d\
             e51279f513b318e7765b52f71575df51e6720936f68d9e4cd8342a8aafdd82d4\
             7a2f08de05956a5d97c6e72d2c77b74f5a3cc6d68c3549206c8485fc87b408e1\
             9ebbb7f9c0027a492120bc",
        ]; "SHAKE256Monte")]
    fn test_syscall_keccak_p1600_shake_nist_cavp_monte(
        security_bits: usize,
        min_output_len: usize,
        max_output_len: usize,
        seed: &str,
        checkpoints: &[&str],
    ) {
        let mut message = keccak_p1600_hex(seed);
        let mut output_len = max_output_len;
        for checkpoint in checkpoints {
            for _ in 0..1000 {
                message.resize(16, 0);
                message = keccak_p1600_sponge(security_bits, 24, 0x1f, &message, output_len);
                let rightmost =
                    u16::from_be_bytes(message[message.len() - 2..].try_into().unwrap());
                output_len =
                    min_output_len + usize::from(rightmost) % (max_output_len - min_output_len + 1);
            }
            assert_eq!(message, keccak_p1600_hex(checkpoint));
        }
    }

    // Only the VM address has to be aligned: under ABI v0 an aligned VM
    // address can map to an unaligned host address, and the syscall must not
    // depend on host alignment under ABI v1 either. The ABI follows the loader
    // key passed to `prepare_mockup!`; `mock_set_mapping_abi_v1` only names the
    // memory context type.
    #[test_case(bpf_loader_deprecated::id(); "abi_v0")]
    #[test_case(bpf_loader::id(); "abi_v1")]
    fn test_syscall_keccak_p1600_unaligned_host_buffer(loader_key: Pubkey) {
        prepare_mockup!(invoke_context, program_id, loader_key);
        let mut buffer = AlignedMemory::<{ HOST_ALIGN }>::zero_filled(201);
        let state = &mut buffer.as_slice_mut()[1..];
        assert!(!state.as_ptr().cast::<u64>().is_aligned());
        keccak_p1600_mock_mapping(
            &mut invoke_context,
            MemoryRegion::new(&raw mut *state, KECCAK_P1600_STATE_VA),
        );
        invoke_context.mock_set_remaining(keccak_p1600_cost(&invoke_context, 24));

        SyscallKeccakP1600::rust(&mut invoke_context, KECCAK_P1600_STATE_VA, 24, 0, 0, 0).unwrap();
        assert_eq!(
            *state,
            keccak_p1600_lanes_to_bytes(&KECCAK_F1600_ZERO_STATE)
        );
    }

    #[test_case(0)]
    #[test_case(1)]
    #[test_case(11)]
    #[test_case(13)]
    #[test_case(23)]
    #[test_case(25)]
    #[test_case(u64::MAX)]
    #[test_case((1 << 32) | 12; "low 32 bits are 12")]
    #[test_case((1 << 32) | 24; "low 32 bits are 24")]
    #[test_case((24 << 8) | 12; "low 8 bits are 12")]
    #[test_case((1 << 63) | 24; "high bit and 24")]
    fn test_syscall_keccak_p1600_invalid_rounds(rounds: u64) {
        prepare_mockup!(invoke_context, program_id, bpf_loader::id());
        let mut state = [0u8; 200];
        keccak_p1600_mock_mapping(
            &mut invoke_context,
            MemoryRegion::new(&raw mut state, KECCAK_P1600_STATE_VA),
        );
        invoke_context.mock_set_remaining(1_000);

        let result =
            SyscallKeccakP1600::rust(&mut invoke_context, KECCAK_P1600_STATE_VA, rounds, 0, 0, 0);
        assert_matches!(
            result,
            Result::Err(error) if error.downcast_ref::<SyscallError>().unwrap() == &SyscallError::InvalidAttribute
        );
        // Rejected before metering.
        assert_eq!(invoke_context.get_remaining(), 1_000);
        assert_eq!(state, [0u8; 200]);
    }

    #[test_case(12)]
    #[test_case(24)]
    fn test_syscall_keccak_p1600_insufficient_compute_units(rounds: u64) {
        prepare_mockup!(invoke_context, program_id, bpf_loader::id());
        let mut state = [0u8; 200];
        keccak_p1600_mock_mapping(
            &mut invoke_context,
            MemoryRegion::new(&raw mut state, KECCAK_P1600_STATE_VA),
        );
        invoke_context.mock_set_remaining(keccak_p1600_cost(&invoke_context, rounds) - 1);

        let result =
            SyscallKeccakP1600::rust(&mut invoke_context, KECCAK_P1600_STATE_VA, rounds, 0, 0, 0);
        assert_matches!(
            result,
            Result::Err(error) if error.downcast_ref::<InstructionError>().unwrap() == &InstructionError::ComputationalBudgetExceeded
        );
        assert_eq!(invoke_context.get_remaining(), 0);
        assert_eq!(state, [0u8; 200]);
    }

    #[test_case(bpf_loader::id(), 1; "abi_v1 offset 1")]
    #[test_case(bpf_loader::id(), 4; "abi_v1 offset 4")]
    #[test_case(bpf_loader::id(), 7; "abi_v1 offset 7")]
    #[test_case(bpf_loader_deprecated::id(), 1; "abi_v0 offset 1")]
    #[test_case(bpf_loader_deprecated::id(), 4; "abi_v0 offset 4")]
    #[test_case(bpf_loader_deprecated::id(), 7; "abi_v0 offset 7")]
    fn test_syscall_keccak_p1600_unaligned(loader_key: Pubkey, offset: u64) {
        prepare_mockup!(invoke_context, program_id, loader_key);
        let mut state = [0u8; 208];
        keccak_p1600_mock_mapping(
            &mut invoke_context,
            MemoryRegion::new(&raw mut state, KECCAK_P1600_STATE_VA),
        );
        invoke_context.mock_set_remaining(keccak_p1600_cost(&invoke_context, 24));

        let result = SyscallKeccakP1600::rust(
            &mut invoke_context,
            KECCAK_P1600_STATE_VA + offset,
            24,
            0,
            0,
            0,
        );
        assert_matches!(
            result,
            Result::Err(error) if error.downcast_ref::<SyscallError>().unwrap() == &SyscallError::UnalignedPointer
        );
        // Rejected after metering.
        assert_eq!(invoke_context.get_remaining(), 0);
        assert_eq!(state, [0u8; 208]);
    }

    #[test]
    fn test_syscall_keccak_p1600_access_violation() {
        prepare_mockup!(invoke_context, program_id, bpf_loader::id());
        let mut state = [0u8; 200];
        let readonly_state = [0u8; 200];
        let readonly_va = 0x200000000;
        let memory_mapping = unsafe {
            MemoryMapping::new(
                vec![
                    MemoryRegion::new(&raw mut state, KECCAK_P1600_STATE_VA),
                    MemoryRegion::new(&raw const readonly_state, readonly_va),
                ],
                &Config::default(),
                SBPFVersion::V3,
            )
        }
        .unwrap();
        invoke_context
            .memory_contexts
            .mock_set_mapping_abi_v1(memory_mapping);

        for state_va in [
            // Read-only region.
            readonly_va,
            // Runs past the end of the writable region.
            KECCAK_P1600_STATE_VA + 8,
            // Unmapped.
            0x300000000,
            // `state_va + 200` overflows.
            u64::MAX - 7,
        ] {
            invoke_context.mock_set_remaining(keccak_p1600_cost(&invoke_context, 24));
            let result = SyscallKeccakP1600::rust(&mut invoke_context, state_va, 24, 0, 0, 0);
            assert_access_violation!(result, state_va, 200);
        }
        assert_eq!(state, [0u8; 200]);

        // Positive control on the same mapping.
        invoke_context.mock_set_remaining(keccak_p1600_cost(&invoke_context, 24));
        SyscallKeccakP1600::rust(&mut invoke_context, KECCAK_P1600_STATE_VA, 24, 0, 0, 0).unwrap();
        assert_eq!(state, keccak_p1600_lanes_to_bytes(&KECCAK_F1600_ZERO_STATE));
    }

    #[test]
    fn test_syscall_keccak_p1600_check_order() {
        prepare_mockup!(invoke_context, program_id, bpf_loader::id());
        let unaligned_unmapped_va = 0x300000001;

        // 1. `rounds` is validated before metering.
        invoke_context.mock_set_remaining(0);
        let result =
            SyscallKeccakP1600::rust(&mut invoke_context, unaligned_unmapped_va, 13, 0, 0, 0);
        assert_matches!(
            result,
            Result::Err(error) if error.downcast_ref::<SyscallError>().unwrap() == &SyscallError::InvalidAttribute
        );

        // 2. Metering happens before the alignment check.
        let result =
            SyscallKeccakP1600::rust(&mut invoke_context, unaligned_unmapped_va, 12, 0, 0, 0);
        assert_matches!(
            result,
            Result::Err(error) if error.downcast_ref::<InstructionError>().unwrap() == &InstructionError::ComputationalBudgetExceeded
        );

        // 3. Alignment is checked before translation.
        invoke_context.mock_set_remaining(keccak_p1600_cost(&invoke_context, 12));
        let result =
            SyscallKeccakP1600::rust(&mut invoke_context, unaligned_unmapped_va, 12, 0, 0, 0);
        assert_matches!(
            result,
            Result::Err(error) if error.downcast_ref::<SyscallError>().unwrap() == &SyscallError::UnalignedPointer
        );
    }

    #[test]
    fn test_sol_keccak_p1600_registration() {
        let compute_budget = SVMTransactionExecutionBudget::default();

        let mut feature_set = SVMFeatureSet::all_enabled();
        let env = create_program_runtime_environment(
            &feature_set,
            &compute_budget,
            /* reject_deployment_of_broken_elfs */ false,
            /* debugging_features */ false,
        )
        .unwrap();
        assert!(
            env.get_function_registry()
                .lookup_by_name(b"sol_keccak_p1600")
                .is_some()
        );

        feature_set.enable_keccak_p1600_syscall = false;
        let env = create_program_runtime_environment(
            &feature_set,
            &compute_budget,
            /* reject_deployment_of_broken_elfs */ false,
            /* debugging_features */ false,
        )
        .unwrap();
        assert!(
            env.get_function_registry()
                .lookup_by_name(b"sol_keccak_p1600")
                .is_none()
        );
    }
}
