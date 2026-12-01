//! VM syscall conformance harness.

use {
    prost::Message,
    protosol::protos::{
        InputDataRegion as ProtoInputDataRegion, SyscallContext as ProtoSyscallContext,
        SyscallEffects as ProtoSyscallEffects, SyscallInvocation as ProtoSyscallInvocation,
        VmContext as ProtoVmContext,
    },
    solana_program_runtime::{
        invoke_context::{BpfAllocator, InvokeContext},
        memory_context::MemoryContext,
        program_cache::tx_batch::ProgramCacheForTxBatch,
        solana_sbpf::{
            aligned_memory::AlignedMemory,
            ebpf::{
                HOST_ALIGN, MM_BYTECODE_START, MM_HEAP_START, MM_INPUT_START, MM_RODATA_START,
                MM_STACK_START,
            },
            error::{EbpfError, ProgramResult, StableResult},
            memory_region::{AccessViolationHandler, MemoryMapping, MemoryRegion},
            program::{BuiltinProgram, SBPFVersion},
            vm::{Config, ContextObject, EbpfVm},
        },
    },
    solana_pubkey::Pubkey,
    solana_svm::conformance::{
        callback::ConformanceCallback,
        err::{UnpackedResult, unpack_stable_result},
        fd_hash::fd_hash_or_zero,
        feature_set::feature_set_from_proto,
        instr::context::InstrContext,
        programs::{fill_program_cache_from_accounts, new_program_cache_with_builtins},
        serialization::{SerializedParameters, push_and_serialize_parameters},
        setup::{
            InvokeContextFields, compute_budget, prepare_invoke_context_fields, program_loader_key,
            program_runtime_environments, sysvar_cache_from_accounts,
        },
    },
    std::{ffi::c_int, sync::Arc},
};

const STACK_GAP_SIZE: u64 = 4_096;
const STACK_SIZE: usize = 64 * STACK_GAP_SIZE as usize;
/// Upper bound on `vm_context.heap_max` — matches Firedancer's cap so the same
/// fuzzer inputs run on either implementation.
const HEAP_MAX: usize = 256 * 1024;

pub fn execute_vm_syscall(input: ProtoSyscallContext) -> ProtoSyscallEffects {
    let proto_instr_context = input.instr_ctx.expect("missing instr context");
    let precompile_feature_set = proto_instr_context
        .features
        .as_ref()
        .map(feature_set_from_proto)
        .unwrap_or_default();
    let instr_context = InstrContext::from(proto_instr_context);
    let mut vm_context = input.vm_ctx.expect("missing vm context");
    let syscall_invocation = input.syscall_invocation.unwrap_or_default();
    let registers = get_registers(&vm_context);
    let sbpf_version = match vm_context.sbpf_version {
        0 => SBPFVersion::V0,
        1 => SBPFVersion::V1,
        2 => SBPFVersion::V2,
        3 => SBPFVersion::V3,
        v => panic!("unsupported sbpf_version {v}"),
    };

    let feature_set = instr_context.feature_set;
    let virtual_address_space_adjustments = feature_set.virtual_address_space_adjustments;
    let account_data_direct_mapping = feature_set.account_data_direct_mapping;

    let mut compute_budget = compute_budget(&feature_set);
    compute_budget.compute_unit_limit = instr_context.cu_avail; // Clamp budget for execution by cu_avail

    let sysvar_cache = sysvar_cache_from_accounts(&instr_context.accounts);

    let program_id = instr_context.instruction.program_id;
    let loader_key = program_loader_key(&instr_context.accounts, &program_id);

    let program_runtime_environments = program_runtime_environments(&feature_set, &compute_budget);
    let deployment_environment = program_runtime_environments.get_env_for_deployment();
    let execution_environment = program_runtime_environments.get_env_for_execution();
    let config = execution_environment.get_config().clone();

    // Only build out the program cache if the syscall is CPI.
    let mut program_cache = if contains_cpi(&syscall_invocation) {
        let slot = sysvar_cache
            .get_clock()
            .map(|clock| clock.slot)
            .unwrap_or_default();
        let mut cache = new_program_cache_with_builtins(slot);
        fill_program_cache_from_accounts(
            &mut cache,
            deployment_environment,
            &instr_context.accounts,
            slot,
        );
        cache
    } else {
        ProgramCacheForTxBatch::default()
    };

    let callback = ConformanceCallback {
        feature_set: precompile_feature_set,
        ..ConformanceCallback::default()
    };
    let InvokeContextFields {
        sanitized_message,
        mut transaction_context,
        environment_config,
        execution_budget,
        execution_cost,
        ..
    } = prepare_invoke_context_fields(
        &instr_context,
        &callback,
        &loader_key,
        &sysvar_cache,
        &compute_budget,
        &program_runtime_environments,
    );

    // Replay any prior return data the fuzzer wants in scope before the syscall.
    if let Some(return_data) = vm_context.return_data.take() {
        let return_program_id =
            Pubkey::try_from(return_data.program_id).expect("invalid return data program id");
        transaction_context
            .set_return_data(return_program_id, return_data.data)
            .expect("failed to set return data");
    }

    let access_violation_handler = transaction_context.access_violation_handler(
        virtual_address_space_adjustments,
        account_data_direct_mapping,
    );

    let mut invoke_context = InvokeContext::new(
        &mut transaction_context,
        &mut program_cache,
        environment_config,
        None,
        execution_budget,
        execution_cost,
    );

    let SerializedParameters {
        aligned_memory: _input_memory, // <-- Keep bound
        input_memory_regions,
        account_metadata,
    } = push_and_serialize_parameters(&mut invoke_context, &sanitized_message, &feature_set)
        .expect("failed to serialize parameters");

    let [rodata, mut stack, mut heap] = allocate_memory(&vm_context, &syscall_invocation);
    let memory_mapping = unsafe {
        create_memory_mapping(
            &rodata,
            &mut stack,
            &mut heap,
            input_memory_regions,
            &config,
            sbpf_version,
            access_violation_handler,
        )
    };
    let memory_context = MemoryContext::new(
        BpfAllocator::new(vm_context.heap_max),
        account_metadata,
        memory_mapping,
    );
    invoke_context
        .memory_contexts
        .set_memory_context_abi_v1(memory_context)
        .expect("failed to set memory context");

    let syscall_function = execution_environment
        .get_function_registry()
        .lookup_by_name(&syscall_invocation.function_name)
        .expect("syscall function not registered")
        .1
        .0;

    let (program_result, call_depth) = {
        // Invoke the syscall with a `&'static` InvokeContext, then take the
        // result, dropping the VM. Avoids dangling memory.
        let loader = Arc::new(BuiltinProgram::new_loader(config));
        let invoke_context_static: &mut InvokeContext<'static, 'static> =
            unsafe { std::mem::transmute(&mut invoke_context) };

        let mut vm = EbpfVm::new(loader, sbpf_version, invoke_context_static, STACK_SIZE);
        vm.registers = registers;

        vm.invoke_function(syscall_function);

        let program_result = std::mem::replace(&mut vm.program_result, ProgramResult::Ok(0));
        let call_depth = vm.call_depth;
        (program_result, call_depth)
    };

    let input_data_regions = extract_input_data_regions(
        &invoke_context,
        &program_result,
        virtual_address_space_adjustments,
    );

    let cu_avail = invoke_context.get_remaining();
    let mut program_result = program_result;
    if let Err(pop_err) = invoke_context.pop()
        && matches!(program_result, StableResult::Ok(_))
    {
        program_result = StableResult::Err(EbpfError::SyscallError(Box::new(pop_err)));
    }

    let UnpackedResult {
        error,
        error_kind,
        r0,
    } = unpack_stable_result(program_result);

    ProtoSyscallEffects {
        error,
        error_kind,
        r0,
        cu_avail,
        heap_hash: fd_hash_or_zero(heap.as_slice()),
        stack_hash: fd_hash_or_zero(stack.as_slice()),
        input_data_regions,
        frame_count: call_depth,
        rodata_hash: fd_hash_or_zero(rodata.as_slice()),
        pc: 0,
        ..Default::default()
    }
}

fn get_registers(vm_context: &ProtoVmContext) -> [u64; 12] {
    [
        vm_context.r0,
        vm_context.r1,
        vm_context.r2,
        vm_context.r3,
        vm_context.r4,
        vm_context.r5,
        vm_context.r6,
        vm_context.r7,
        vm_context.r8,
        vm_context.r9,
        vm_context.r10,
        vm_context.r11,
    ]
}

fn contains_cpi(syscall_invocation: &ProtoSyscallInvocation) -> bool {
    syscall_invocation.function_name == b"sol_invoke_signed_c"
        || syscall_invocation.function_name == b"sol_invoke_signed_rust"
}

fn allocate_memory(
    vm_context: &ProtoVmContext,
    syscall_invocation: &ProtoSyscallInvocation,
) -> [AlignedMemory<HOST_ALIGN>; 3] {
    assert!(
        vm_context.heap_max as usize <= HEAP_MAX,
        "vm_context.heap_max ({}) exceeds HEAP_MAX ({HEAP_MAX})",
        vm_context.heap_max,
    );
    let rodata = AlignedMemory::from(&vm_context.rodata);
    let mut stack = AlignedMemory::from(&vec![0; STACK_SIZE]);
    let mut heap = AlignedMemory::from(&vec![0; vm_context.heap_max as usize]);

    copy_memory_prefix(heap.as_slice_mut(), &syscall_invocation.heap_prefix);
    copy_memory_prefix(stack.as_slice_mut(), &syscall_invocation.stack_prefix);

    [rodata, stack, heap]
}

fn copy_memory_prefix(dst: &mut [u8], src: &[u8]) {
    let size = dst.len().min(src.len());
    dst[..size].copy_from_slice(&src[..size]);
}

// SAFETY: The backing memory for rodata/stack/heap should live at least as
// long as this function's returned `MemoryMapping`.
unsafe fn create_memory_mapping(
    rodata: &AlignedMemory<HOST_ALIGN>,
    stack: &mut AlignedMemory<HOST_ALIGN>,
    heap: &mut AlignedMemory<HOST_ALIGN>,
    input_memory_regions: Vec<MemoryRegion>,
    config: &Config,
    sbpf_version: SBPFVersion,
    acces_violation_handler: AccessViolationHandler,
) -> MemoryMapping {
    let stack_frame_gap = if sbpf_version.stack_frame_gaps() && config.enable_stack_frame_gaps {
        config.stack_frame_size as u64
    } else {
        0
    };
    // V3 maps rodata at vaddr 0, earlier versions at 0x100000000.
    let rodata_start = if sbpf_version.enable_lower_rodata_vaddr() {
        MM_RODATA_START
    } else {
        MM_BYTECODE_START
    };
    let regions = [
        MemoryRegion::new(rodata.as_slice() as *const [u8], rodata_start),
        MemoryRegion::new_gapped(
            stack.as_slice_mut() as *mut [u8],
            MM_STACK_START,
            stack_frame_gap,
        ),
        MemoryRegion::new(heap.as_slice_mut() as *mut [u8], MM_HEAP_START),
    ]
    .into_iter()
    .chain(input_memory_regions)
    .collect();
    unsafe {
        MemoryMapping::new_with_access_violation_handler(
            regions,
            config,
            sbpf_version,
            acces_violation_handler,
        )
        .expect("failed to create memory mapping")
    }
}

fn extract_input_data_regions(
    invoke_context: &InvokeContext,
    program_result: &ProgramResult,
    virtual_address_space_adjustments: bool,
) -> Vec<ProtoInputDataRegion> {
    // When virtual_address_space_adjustments is enabled, Agave calls
    // update_caller_account_region only after a _successful_ CPI execution, so
    // on failure the input regions can hold stale data — return empty instead.
    if virtual_address_space_adjustments && matches!(program_result, StableResult::Err(_)) {
        return Vec::new();
    }
    invoke_context
        .memory_contexts
        .memory_mapping()
        .ok()
        .map(|mapping| {
            let mut regions: Vec<ProtoInputDataRegion> = mapping
                .get_regions()
                .iter()
                .filter(|region| region.vm_addr_range().start >= MM_INPUT_START)
                .map(mem_region_to_input_data_region)
                .collect();
            regions.sort_by_key(|region| region.offset);
            regions
        })
        .unwrap_or_default()
}

fn mem_region_to_input_data_region(region: &MemoryRegion) -> ProtoInputDataRegion {
    let host_buffer = region.host_buffer();
    ProtoInputDataRegion {
        content_hash: fd_hash_or_zero(unsafe { host_buffer.ptr().as_ref_unchecked() }),
        offset: region.vm_addr_range().start.saturating_sub(MM_INPUT_START),
        is_writable: host_buffer.is_mutable(),
    }
}

/// # Safety
///
/// `in_ptr` must point to `in_sz` initialized bytes. `out_ptr` must point
/// to a writable buffer of at least `*out_psz` bytes. On return, `*out_psz`
/// is updated to the number of bytes written.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sol_compat_vm_syscall_execute_v1(
    out_ptr: *mut u8,
    out_psz: *mut u64,
    in_ptr: *mut u8,
    in_sz: u64,
) -> c_int {
    let in_slice = unsafe { std::slice::from_raw_parts(in_ptr, in_sz as usize) };
    let Ok(syscall_context) = ProtoSyscallContext::decode(in_slice) else {
        return 0;
    };

    let syscall_effects = execute_vm_syscall(syscall_context);
    let out_slice = unsafe { std::slice::from_raw_parts_mut(out_ptr, (*out_psz) as usize) };
    let out_vec = syscall_effects.encode_to_vec();
    if out_vec.len() > out_slice.len() {
        return 0;
    }
    out_slice[..out_vec.len()].copy_from_slice(&out_vec);
    unsafe { *out_psz = out_vec.len() as u64 };

    1
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        protosol::protos::{
            AcctState as ProtoAcctState, InstrContext as ProtoInstrContext,
            SyscallInvocation as ProtoSyscallInvocation, VmContext as ProtoVmContext,
            acct_state::DataRepr,
        },
        solana_rent::Rent,
        solana_sdk_ids::sysvar,
    };

    const PROGRAM_ID: [u8; 32] = [7; 32];

    fn syscall_context(
        function_name: &[u8],
        r1: u64,
        r2: u64,
        r3: u64,
        r4: u64,
        heap_prefix: Vec<u8>,
    ) -> ProtoSyscallContext {
        let program_account = ProtoAcctState {
            address: PROGRAM_ID.to_vec(),
            lamports: 0,
            data_repr: Some(DataRepr::Data(vec![])),
            executable: true,
            owner: Pubkey::default().to_bytes().to_vec(),
        };
        let rent_sysvar = ProtoAcctState {
            address: sysvar::rent::id().to_bytes().to_vec(),
            lamports: 1,
            data_repr: Some(DataRepr::Data(
                wincode::serialize(&Rent::default()).unwrap(),
            )),
            executable: false,
            owner: sysvar::id().to_bytes().to_vec(),
        };
        ProtoSyscallContext {
            instr_ctx: Some(ProtoInstrContext {
                program_id: PROGRAM_ID.to_vec(),
                accounts: vec![program_account, rent_sysvar],
                instr_accounts: vec![],
                data: vec![],
                cu_avail: 200_000,
                features: None,
            }),
            vm_ctx: Some(ProtoVmContext {
                heap_max: 1024,
                r1,
                r2,
                r3,
                r4,
                ..Default::default()
            }),
            syscall_invocation: Some(ProtoSyscallInvocation {
                function_name: function_name.to_vec(),
                heap_prefix,
                stack_prefix: vec![],
            }),
        }
    }

    #[test]
    fn test_sol_log() {
        let msg = b"hello";
        let effects = execute_vm_syscall(syscall_context(
            b"sol_log_",
            MM_HEAP_START,    // r1: msg address in heap
            msg.len() as u64, // r2: length
            0,
            0,
            msg.to_vec(),
        ));

        assert_eq!(effects.error, 0);
        // Logs are no longer collected (the harness runs without a log
        // collector), so the syscall succeeding is all we assert here.
        assert!(effects.cu_avail < 200_000, "syscall should consume compute");
    }

    #[test]
    fn test_sol_memset() {
        let effects = execute_vm_syscall(syscall_context(
            b"sol_memset_",
            MM_HEAP_START, // r1: dst
            0x42,          // r2: byte
            8,             // r3: count
            0,
            vec![0u8; 16],
        ));

        assert_eq!(effects.error, 0);
        // Effects carry only a hash, so rebuild the heap image the syscall
        // should have produced: 0x42 for the requested 8 bytes, zero after.
        let mut expected_heap = vec![0u8; 1024];
        expected_heap[..8].fill(0x42);
        assert_eq!(effects.heap_hash, fd_hash_or_zero(&expected_heap));
    }

    #[test]
    fn test_sol_panic_surfaces_error() {
        let effects = execute_vm_syscall(syscall_context(
            b"sol_panic_",
            MM_HEAP_START, // r1: file address
            1,             // r2: file length
            10,            // r3: line
            5,             // r4: column
            b"x".to_vec(),
        ));

        assert_ne!(effects.error, 0);
    }
}
