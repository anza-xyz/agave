//! SBF virtual machine provisioning and execution.

#[cfg(feature = "svm-internal")]
use qualifier_attr::qualifiers;
use {
    crate::{
        abi::ABI,
        execution_budget::MAX_INSTRUCTION_STACK_DEPTH_SIMD_0268,
        invoke_context::{BpfAllocator, InvokeContext},
        mem_pool::VmMemoryPool,
        memory_context::{MemoryContext, SerializedAccountMetadata},
        program_cache::entry::ProgramCacheEntry,
        serialization::{self, SerializationResult},
        stable_log,
    },
    solana_instruction_error::InstructionError,
    solana_program_entrypoint::SUCCESS,
    solana_sbpf::{
        ebpf::{self, MM_BYTECODE_START, MM_HEAP_START, MM_RODATA_START, MM_STACK_START},
        elf::Executable,
        error::{EbpfError, ProgramResult},
        memory_region::{AccessType, MemoryMapping, MemoryRegion},
        vm::{ContextObject, EbpfVm, ExecutionMode},
    },
    solana_svm_log_collector::ic_logger_msg,
    solana_svm_measure::measure::Measure,
    solana_transaction_context::IndexOfAccount,
    std::{
        cell::RefCell,
        mem,
        ops::Range,
        sync::atomic::{AtomicBool, Ordering},
        time::Duration,
    },
};

thread_local! {
    pub static MEMORY_POOL: RefCell<VmMemoryPool> = RefCell::new(VmMemoryPool::new());
}

/// Only used in macro, do not use directly!
pub fn calculate_heap_cost(heap_size: u32, heap_cost: u64) -> u64 {
    const KIBIBYTE: u64 = 1024;
    const PAGE_SIZE_KB: u64 = 32;
    let mut rounded_heap_size = u64::from(heap_size);
    rounded_heap_size =
        rounded_heap_size.saturating_add(PAGE_SIZE_KB.saturating_mul(KIBIBYTE).saturating_sub(1));
    rounded_heap_size
        .checked_div(PAGE_SIZE_KB.saturating_mul(KIBIBYTE))
        .expect("PAGE_SIZE_KB * KIBIBYTE > 0")
        .saturating_sub(1)
        .saturating_mul(heap_cost)
}

/// Only used in macro, do not use directly!
///
/// # Safety
///
/// Refer to [`configure_program_regions`].
#[cfg_attr(feature = "svm-internal", qualifiers(pub))]
pub unsafe fn create_vm<'a, 'b>(
    program: &'a Executable<InvokeContext<'b, 'b>>,
    invoke_context: &'a mut InvokeContext<'b, 'b>,
    stack: *mut [u8],
    heap: *mut [u8],
) -> Result<EbpfVm<'a, InvokeContext<'b, 'b>>, Box<dyn std::error::Error>> {
    let stack_size = stack.len();
    unsafe {
        // SAFETY: invariants delegated to the caller.
        configure_program_regions(invoke_context, program, stack, heap)?;
    }
    Ok(EbpfVm::new(
        program.get_loader().clone(),
        program.get_sbpf_version(),
        invoke_context,
        stack_size,
    ))
}

/// # Safety
///
/// The `executable`, `stack` and `heap` arguments must remain allocated for at least the lifetime
/// of [`MemoryMapping`] (or until after the `MemoryMapping` is reconfigured with different
/// `executable`, `stack` and `heap`).
unsafe fn configure_program_regions<C: ContextObject>(
    invoke_context: &mut InvokeContext,
    executable: &Executable<C>,
    stack: *mut [u8],
    heap: *mut [u8],
) -> Result<(), Box<dyn std::error::Error>> {
    let mapping = invoke_context.memory_contexts.memory_mapping_mut()?;
    // SAFETY: contract delegated to the caller.
    let regions = unsafe { mapping.get_regions_mut() };
    let [first, second, third, forth, ..] = regions else {
        panic!("there must be at least four memory regions");
    };
    if executable.get_sbpf_version().enable_lower_rodata_vaddr() {
        *first = executable.get_ro_region();
        *second = MemoryRegion::new(&[0u8; 0] as *const [u8], MM_BYTECODE_START);
    } else {
        *first = MemoryRegion::new(&[0u8; 0] as *const [u8], MM_RODATA_START);
        *second = executable.get_ro_region();
    }
    *third = MemoryRegion::new(stack, MM_STACK_START);
    *forth = MemoryRegion::new(heap, MM_HEAP_START);
    mapping
        .initialize()
        .map_err(|err| Box::new(err) as Box<dyn std::error::Error>)
}

/// Create the SBF virtual machine
#[macro_export]
macro_rules! create_vm {
    ($vm:ident, $program:expr, $invoke_context:expr $(,)?) => {
        let invoke_context = &*$invoke_context;
        let stack_size = $program.get_config().stack_size();
        let heap_size = invoke_context.get_compute_budget().heap_size;
        let heap_cost_result =
            invoke_context.consume_checked($crate::__private::calculate_heap_cost(
                heap_size,
                invoke_context.get_execution_cost().heap_cost,
            ));
        let $vm = heap_cost_result.and_then(|_| {
            let (mut stack, mut heap) = $crate::__private::MEMORY_POOL
                .with_borrow_mut(|pool| (pool.get_stack(stack_size), pool.get_heap(heap_size)));
            let vm = $crate::__private::create_vm(
                $program,
                $invoke_context,
                stack
                    .as_slice_mut()
                    .get_mut(..stack_size)
                    .expect("invalid stack size"),
                heap.as_slice_mut()
                    .get_mut(..heap_size as usize)
                    .expect("invalid heap size"),
            );
            vm.map(|vm| (vm, stack, heap))
        });
    };
}

/// # Safety
///
/// The [`MemoryRegion`]s must satisfy the safety preconditions for
/// [`MemoryMapping::get_regions_mut`].
unsafe fn set_memory_context<'b>(
    additional_initialized_regions: Vec<MemoryRegion>,
    accounts_metadata: Vec<SerializedAccountMetadata>,
    invoke_context: &mut InvokeContext<'b, 'b>,
    executable: &Executable<InvokeContext<'b, 'b>>,
) -> Result<(), Box<dyn std::error::Error>> {
    let heap_size = invoke_context.get_compute_budget().heap_size;
    // MemoryMapping::new already creates empty slots. configure_program_regions
    // fills the first four (rodata, bytecode, stack, heap) before initialization.
    const PROGRAM_REGIONS: usize = 4;
    let mut memory_mapping = MemoryMapping::new(
        PROGRAM_REGIONS.saturating_add(additional_initialized_regions.len()),
        executable.get_config(),
        executable.get_sbpf_version(),
    );
    // SAFETY: all memory regions are empty (and thus implicitly valid) or valid by delegating the
    // safety invariant upon the caller. The mapping is left uninitialized, it is initialized by
    // `configure_program_regions`.
    for (slot, region) in unsafe { memory_mapping.get_regions_mut() }
        .iter_mut()
        .skip(PROGRAM_REGIONS)
        .zip(additional_initialized_regions)
    {
        *slot = region;
    }

    invoke_context
        .memory_contexts
        .set_memory_context_abi_v1(MemoryContext::new(
            BpfAllocator::new(heap_size as u64),
            accounts_metadata,
            memory_mapping,
        ))
        .map_err(|err| Box::new(err) as Box<dyn std::error::Error>)
}

/// Find the first account reserving this address. Duplicates share a range, and a CPI
/// can change the current data length without changing the caller's reserved range.
fn find_account_region(
    accounts_metadata: &[SerializedAccountMetadata],
    abi: ABI,
    vm_addr: u64,
) -> Option<(IndexOfAccount, Range<u64>)> {
    accounts_metadata
        .iter()
        .enumerate()
        .find_map(|(index, metadata)| {
            let end = metadata
                .vm_data_addr
                .saturating_add(metadata.original_data_len as u64)
                .saturating_add(abi.account_realloc_padding() as u64);
            let range = metadata.vm_data_addr..end;
            range
                .contains(&vm_addr)
                .then_some((index as IndexOfAccount, range))
        })
}

static PARROT_JIT: AtomicBool = AtomicBool::new(false);
static PARROT_INTERPRETER: AtomicBool = AtomicBool::new(false);

const PARROT_WARNING: &str = "This run is using the experimental Parrot backend! Feel free to \
                              experiment, but avoid running on staked nodes yet!";

/// Compile programs with the experimental parrot JIT.
///
/// Must be called before any program is loaded or executed.
pub fn enable_parrot_jit() {
    log::warn!("--experimental-parrot-jit: {PARROT_WARNING}");
    PARROT_JIT.store(true, Ordering::Relaxed);
}

/// Run programs with the experimental parrot interpreter without compiling them. Takes precedence
/// over [`enable_parrot_jit`].
///
/// Must be called before any program is loaded or executed.
pub fn enable_parrot_interpreter() {
    log::warn!("--experimental-parrot-interpreter: {PARROT_WARNING}");
    PARROT_INTERPRETER.store(true, Ordering::Relaxed);
}

/// Whether programs should be compiled with the parrot JIT.
pub fn parrot_jit_enabled() -> bool {
    PARROT_JIT.load(Ordering::Relaxed) && !parrot_interpreter_enabled()
}

/// Whether programs should be run with the parrot interpreter (and not compiled at all).
pub fn parrot_interpreter_enabled() -> bool {
    PARROT_INTERPRETER.load(Ordering::Relaxed)
}

pub fn execute<'a, 'b: 'a>(
    executable: &'a Executable<InvokeContext<'static, 'static>>,
    invoke_context: &'a mut InvokeContext<'b, 'b>,
    cache_entry: &ProgramCacheEntry,
) -> Result<(), Box<dyn std::error::Error>> {
    // We dropped the lifetime tracking in the Executor by setting it to 'static,
    // thus we need to reintroduce the correct lifetime of InvokeContext here again.
    let executable = unsafe {
        mem::transmute::<
            &'a Executable<InvokeContext<'static, 'static>>,
            &'a Executable<InvokeContext<'b, 'b>>,
        >(executable)
    };
    let log_collector = invoke_context.get_log_collector();
    let abi = invoke_context.abi();
    let transaction_context = &invoke_context.transaction_context;
    let instruction_context = transaction_context.get_current_instruction_context()?;
    let program_id = *instruction_context.get_program_key()?;
    let direct_account_pointers_in_program_input = invoke_context
        .get_feature_set()
        .direct_account_pointers_in_program_input;
    let pass_input_metadata_in_vm_r3_r5 = invoke_context
        .get_feature_set()
        .pass_input_metadata_in_vm_r3_r5;

    let mut serialize_time = Measure::start("serialize");
    let SerializationResult {
        parameter_bytes,
        regions,
        accounts_metadata,
        instruction_data_offset,
        account_pointers_offset,
    } = serialization::serialize_parameters(
        &instruction_context,
        abi,
        direct_account_pointers_in_program_input,
    )?;
    serialize_time.stop();

    let instruction_data_len = instruction_context.get_instruction_data().len();
    let number_of_instruction_accounts = instruction_context.get_number_of_instruction_accounts();

    #[cfg(feature = "sbpf-debugger")]
    let (debug_port, debug_metadata) = if invoke_context.debug_port.is_some() {
        (
            invoke_context.debug_port,
            Some(format!(
                "program_id={};cpi_level={};caller={}",
                program_id,
                instruction_context.get_stack_height().saturating_sub(1),
                invoke_context
                    .get_stack_height()
                    .checked_sub(2)
                    .and_then(|nesting_level| {
                        transaction_context
                            .get_instruction_context_at_nesting_level(nesting_level)
                            .ok()
                    })
                    .and_then(|ctx| ctx.get_program_key().ok())
                    .map(|key| key.to_string())
                    .unwrap_or_else(|| "none".into())
            )),
        )
    } else {
        (None, None)
    };

    let mut create_vm_time = Measure::start("create_vm");
    unsafe {
        // SAFETY: The memory pointed to by regions is valid for the useful lifetime of
        // `invoke_context`, which in turn contains the `MemoryMapping` that allows access to this
        // memory.
        set_memory_context(regions, accounts_metadata, invoke_context, executable)?
    };

    let execution_result = {
        let mut execution_mode = if parrot_interpreter_enabled() {
            ExecutionMode::ParrotInterpreted
        } else {
            // `PreferJit` runs whichever JIT compiled the program.
            ExecutionMode::PreferJit
        };

        #[cfg(feature = "sbpf-debugger")]
        if invoke_context.debug_port.is_some() {
            execution_mode = ExecutionMode::Interpreted;
        }

        let compute_meter_prev = invoke_context.get_remaining();
        let mapped_heap_len = invoke_context.get_compute_budget().heap_size as usize;
        let (mut vm, stack, heap) = unsafe {
            // SAFETY: The `stack`, `heap` and `executable` live past the lifetime of
            // `invoke_context`.
            create_vm!(vm, executable, invoke_context);
            match vm {
                Ok(info) => info,
                Err(e) => {
                    ic_logger_msg!(log_collector, "Failed to create SBF VM: {}", e);
                    return Err(Box::new(InstructionError::ProgramEnvironmentSetupFailure));
                }
            }
        };

        create_vm_time.stop();
        #[cfg(feature = "sbpf-debugger")]
        {
            vm.debug_port = debug_port;
            vm.debug_metadata = debug_metadata;
        }

        let execute_time = Measure::start("execute");
        let prev_nested_exec_time = vm.context().total_nested_exec_time;

        vm.registers[1] = ebpf::MM_INPUT_START;
        vm.registers[2] = instruction_data_offset as u64;

        // SIMD-0683: Pass ABIv1 input metadata via registers r3–r5.
        if abi == ABI::V1 && pass_input_metadata_in_vm_r3_r5 {
            vm.registers[3] = instruction_data_len as u64;
            vm.registers[4] = if let Some(account_pointers_offset) = account_pointers_offset {
                account_pointers_offset as u64
            } else {
                // SIMD-0683 depends on SIMD-0449, which provides the account
                // pointers array. Since this path only handles ABIv1, the offset
                // should always be present when SIMD-0683 is enabled so this error
                // should never happen.
                ic_logger_msg!(
                    log_collector,
                    "Failed to create SBF VM: cannot determine account pointers offset"
                );
                return Err(Box::new(InstructionError::ProgramEnvironmentSetupFailure));
            };
            vm.registers[5] = number_of_instruction_accounts as u64;
        }

        let mut call_frames =
            MEMORY_POOL.with_borrow_mut(|memory_pool| memory_pool.get_call_frames());
        let (compute_units_consumed, result) =
            vm.execute_program(executable, &mut execution_mode, &mut call_frames);
        let register_trace = std::mem::take(&mut vm.register_trace);
        MEMORY_POOL.with_borrow_mut(|memory_pool| {
            memory_pool.put_stack(stack);
            memory_pool.put_heap(heap, mapped_heap_len);
            memory_pool.put_call_frames(call_frames);
            debug_assert!(memory_pool.stack_len() <= MAX_INSTRUCTION_STACK_DEPTH_SIMD_0268);
            debug_assert!(memory_pool.heap_len() <= MAX_INSTRUCTION_STACK_DEPTH_SIMD_0268);
        });
        drop(vm);
        invoke_context.insert_register_trace(register_trace);

        // This section is a little convoluted due to the nested and sibling (CPI) invocations.
        let total_execute_ns = execute_time.end_as_ns();
        let nested_execution_time_delta = invoke_context
            .total_nested_exec_time
            .saturating_sub(prev_nested_exec_time);
        let this_call_ns =
            total_execute_ns.saturating_sub(nested_execution_time_delta.as_nanos() as u64);
        invoke_context.total_nested_exec_time = invoke_context
            .total_nested_exec_time
            .saturating_add(Duration::from_nanos(this_call_ns));
        let this_call_us = this_call_ns / 1000;
        invoke_context.timings.execute_us += this_call_us;
        match execution_mode {
            ExecutionMode::Interpreted | ExecutionMode::ParrotInterpreted => {
                cache_entry.stats.interpreter_executed(this_call_us)
            }
            ExecutionMode::Jit => cache_entry.stats.jit_executed(this_call_us),
            ExecutionMode::PreferJit => { /* not actually executed? */ }
        }

        ic_logger_msg!(
            log_collector,
            "Program {} consumed {} of {} compute units",
            &program_id,
            compute_units_consumed,
            compute_meter_prev
        );
        let (_returned_from_program_id, return_data) =
            invoke_context.transaction_context.get_return_data();
        if !return_data.is_empty() {
            stable_log::program_return(&log_collector, &program_id, return_data);
        }
        match result {
            ProgramResult::Ok(status) if status != SUCCESS => {
                let error: InstructionError = status.into();
                Err(Box::new(error) as Box<dyn std::error::Error>)
            }
            ProgramResult::Err(mut error) => {
                if !matches!(error, EbpfError::SyscallError(_)) {
                    // SIMD-0182 charges the full CU budget on a VM fault.
                    // Record the remaining units before draining the meter.
                    let remaining = invoke_context.get_remaining();
                    #[cfg(feature = "conformance")]
                    {
                        invoke_context.timings.depleted_units += remaining;
                    }
                    invoke_context.consume(remaining);
                }

                if let EbpfError::SyscallError(err) = error {
                    error = err
                        .downcast::<EbpfError>()
                        .map(|err| *err)
                        .unwrap_or_else(EbpfError::SyscallError);
                }
                if let EbpfError::AccessViolation(access_type, vm_addr, len, _section_name) = error
                    && let Ok(memory_context) =
                        invoke_context.memory_contexts.memory_context_abi_v1()
                {
                    // Only compute account ranges on a fault, using this frame's original metadata.
                    let accounts_metadata = &memory_context.accounts_metadata;
                    if let Some((instruction_account_index, vm_addr_range)) =
                        find_account_region(accounts_metadata, abi, vm_addr)
                    {
                        let transaction_context = &invoke_context.transaction_context;
                        let instruction_context =
                            transaction_context.get_current_instruction_context()?;
                        let account = instruction_context
                            .try_borrow_instruction_account(instruction_account_index)?;
                        if vm_addr.saturating_add(len) <= vm_addr_range.end {
                            // The access was within the range of the accounts address space,
                            // but it might not be within the range of the actual data.
                            let is_access_outside_of_data = vm_addr
                                .saturating_add(len)
                                .saturating_sub(vm_addr_range.start)
                                as usize
                                > account.get_data().len();
                            error = EbpfError::SyscallError(Box::new(match access_type {
                                AccessType::Store => {
                                    if let Err(err) = account.can_data_be_changed() {
                                        err
                                    } else {
                                        // The store was allowed but failed,
                                        // thus it must have been an attempt to grow the account.
                                        debug_assert!(is_access_outside_of_data);
                                        InstructionError::InvalidRealloc
                                    }
                                }
                                AccessType::Load => {
                                    // Loads should only fail when they are outside of the account data.
                                    debug_assert!(is_access_outside_of_data);
                                    if account.can_data_be_changed().is_err() {
                                        // Load beyond readonly account data happened because the program
                                        // expected more data than there actually is.
                                        InstructionError::AccountDataTooSmall
                                    } else {
                                        // Load beyond writable account data also attempted to grow.
                                        InstructionError::InvalidRealloc
                                    }
                                }
                            }));
                        }
                    }
                }
                Err(if let EbpfError::SyscallError(err) = error {
                    err
                } else {
                    error.into()
                })
            }
            _ => Ok(()),
        }
    };

    fn deserialize_parameters(
        invoke_context: &mut InvokeContext,
        abi: ABI,
        parameter_bytes: &[u8],
    ) -> Result<(), InstructionError> {
        serialization::deserialize_parameters(
            &invoke_context
                .transaction_context
                .get_current_instruction_context()?,
            abi,
            parameter_bytes,
            &invoke_context
                .memory_contexts
                .memory_context_abi_v1()?
                .accounts_metadata,
        )
    }

    let mut deserialize_time = Measure::start("deserialize");
    let execute_or_deserialize_result = execution_result.and_then(|_| {
        deserialize_parameters(invoke_context, abi, parameter_bytes.as_slice())
            .map_err(|error| Box::new(error) as Box<dyn std::error::Error>)
    });
    deserialize_time.stop();

    // Update the timings
    invoke_context.timings.serialize_us += serialize_time.as_us();
    invoke_context.timings.create_vm_us += create_vm_time.as_us();
    invoke_context.timings.deserialize_us += deserialize_time.as_us();

    execute_or_deserialize_result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_find_account_region() {
        const EMPTY_ADDR: u64 = 20_000;
        const PADDED_END: u64 = EMPTY_ADDR + ABI::V1.account_realloc_padding() as u64;
        let metadata = |vm_data_addr, original_data_len| SerializedAccountMetadata {
            vm_addr: 0,
            original_data_len,
            vm_data_addr,
            vm_key_addr: 0,
            vm_lamports_addr: 0,
            vm_owner_addr: 0,
        };
        let accounts = [
            metadata(100, 10),
            metadata(105, 10),
            metadata(105, 10),
            metadata(EMPTY_ADDR, 0),
            metadata(u64::MAX - 1, 2),
        ];
        let find = |abi, addr| find_account_region(&accounts, abi, addr);
        assert_eq!(find(ABI::V0, 99), None);
        assert_eq!(find(ABI::V0, 100), Some((0, 100..110)));
        assert_eq!(find(ABI::V0, 109), Some((0, 100..110)));
        assert_eq!(find(ABI::V0, 110), Some((1, 105..115)));
        assert_eq!(find(ABI::V0, 115), None);
        assert_eq!(find(ABI::V0, EMPTY_ADDR), None);
        assert_eq!(find(ABI::V1, EMPTY_ADDR), Some((3, EMPTY_ADDR..PADDED_END)));
        assert_eq!(find(ABI::V1, PADDED_END), None);
        assert_eq!(
            find(ABI::V1, u64::MAX - 1),
            Some((4, u64::MAX - 1..u64::MAX))
        );
        assert_eq!(find(ABI::V1, u64::MAX), None);
    }
}
