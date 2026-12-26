//! Program deployment functionality.

#[cfg(feature = "metrics")]
use {crate::program_cache::metrics::LoadProgramMetrics, solana_svm_measure::measure::Measure};
use {
    crate::{
        invoke_context::InvokeContext,
        program_cache::{
            entry::ProgramCacheEntry, env::ProgramRuntimeEnvironment,
            owner::ProgramCacheEntryOwner, tx_batch::ProgramCacheForTxBatch,
        },
    },
    solana_clock::Slot,
    solana_instruction_error::InstructionError,
    solana_pubkey::Pubkey,
    solana_sbpf::{
        elf::{ElfError, Executable},
        program::{BuiltinProgram, SBPFVersion},
        verifier::RequisiteVerifier,
    },
    solana_svm_log_collector::{LogCollector, ic_logger_msg},
    solana_svm_type_overrides::sync::Arc,
    std::{cell::RefCell, rc::Rc},
};

/// Derives the stricter environment that programs are verified against at
/// deployment.
pub fn morph_into_deployment_environment(
    from: ProgramRuntimeEnvironment,
    disable_sbpf_v0_v1_v2_deployment: bool,
    reject_unregistered_static_syscalls: bool,
) -> Result<BuiltinProgram<InvokeContext<'static, 'static>>, ElfError> {
    let mut config = (*from).get_config().clone();
    config.reject_broken_elfs = true;
    config.reject_unregistered_static_syscalls = reject_unregistered_static_syscalls;
    if disable_sbpf_v0_v1_v2_deployment {
        config.enabled_sbpf_versions = SBPFVersion::V3..=*config.enabled_sbpf_versions.end();
    }

    let mut result = BuiltinProgram::new_loader(config);

    for (_key, (name, value)) in (*from).get_function_registry().iter() {
        // Deployment of programs with sol_alloc_free is disabled. So do not register the syscall.
        if name != *b"sol_alloc_free_" {
            result.register_function(unsafe { std::str::from_utf8_unchecked(name) }, value)?;
        }
    }

    Ok(result)
}

/// Directly deploy a program using a provided invoke context.
/// This function should only be invoked from the runtime, since it does not
/// provide any account loads or checks.
#[allow(clippy::too_many_arguments)]
pub fn deploy_program(
    log_collector: Option<Rc<RefCell<LogCollector>>>,
    #[cfg(feature = "metrics")] load_program_metrics: &mut LoadProgramMetrics,
    program_cache_for_tx_batch: &mut ProgramCacheForTxBatch,
    program_runtime_environment: ProgramRuntimeEnvironment,
    disable_sbpf_v0_v1_v2_deployment: bool,
    reject_unregistered_static_syscalls: bool,
    program_id: &Pubkey,
    loader_key: &Pubkey,
    programdata: &[u8],
    deployment_slot: Slot,
) -> Result<(), InstructionError> {
    #[cfg(feature = "metrics")]
    let mut register_syscalls_time = Measure::start("register_syscalls_time");
    let deployment_program_runtime_environment = morph_into_deployment_environment(
        ProgramRuntimeEnvironment::clone(&program_runtime_environment),
        disable_sbpf_v0_v1_v2_deployment,
        reject_unregistered_static_syscalls,
    )
    .map_err(|e| {
        ic_logger_msg!(log_collector, "Failed to register syscalls: {}", e);
        InstructionError::ProgramEnvironmentSetupFailure
    })?;
    #[cfg(feature = "metrics")]
    {
        register_syscalls_time.stop();
        load_program_metrics.register_syscalls_us = register_syscalls_time.as_us();
    }
    // Verify using stricter deployment_program_runtime_environment
    #[cfg(feature = "metrics")]
    let mut load_elf_time = Measure::start("load_elf_time");
    let executable = Executable::<InvokeContext>::load(
        programdata,
        Arc::new(deployment_program_runtime_environment),
    )
    .map_err(|err| {
        ic_logger_msg!(log_collector, "{}", err);
        InstructionError::InvalidAccountData
    })?;
    #[cfg(feature = "metrics")]
    {
        load_elf_time.stop();
        load_program_metrics.load_elf_us = load_elf_time.as_us();
    }
    #[cfg(feature = "metrics")]
    let mut verify_code_time = Measure::start("verify_code_time");
    executable.verify::<RequisiteVerifier>().map_err(|err| {
        ic_logger_msg!(log_collector, "{}", err);
        InstructionError::InvalidAccountData
    })?;
    #[cfg(feature = "metrics")]
    {
        verify_code_time.stop();
        load_program_metrics.verify_code_us = verify_code_time.as_us();
    }
    // Insert but with program_runtime_environment
    let program_cache_entry = ProgramCacheEntry::new_unloaded(
        deployment_slot,
        ProgramCacheEntryOwner::try_from(loader_key)
            .map_err(|_| InstructionError::InvalidAccountData)?,
        program_runtime_environment,
    );
    if let Some(old_entry) = program_cache_for_tx_batch.find(program_id) {
        program_cache_entry.stats.merge_from(&old_entry.stats);
    }
    #[cfg(feature = "metrics")]
    {
        load_program_metrics.program_id = program_id.to_string();
    }
    program_cache_for_tx_batch.store_modified_entry(*program_id, Arc::new(program_cache_entry));
    Ok(())
}

#[macro_export]
macro_rules! deploy_program {
    ($invoke_context:expr,
     $program_id:expr,
     $loader_key:expr,
     $programdata:expr,
     $deployment_slot:expr,
     $disable_sbpf_v0_v1_v2_deployment:expr,
     $reject_unregistered_static_syscalls:expr $(,)?) => {
        assert_eq!(
            $deployment_slot,
            $invoke_context.program_cache_for_tx_batch.slot()
        );
        #[cfg(feature = "metrics")]
        let mut load_program_metrics =
            $crate::program_cache::metrics::LoadProgramMetrics::default();
        $crate::deploy::deploy_program(
            $invoke_context.get_log_collector(),
            #[cfg(feature = "metrics")]
            &mut load_program_metrics,
            $invoke_context.program_cache_for_tx_batch,
            $invoke_context
                .get_program_runtime_environment_for_deployment()
                .clone(),
            $disable_sbpf_v0_v1_v2_deployment,
            $reject_unregistered_static_syscalls,
            $program_id,
            $loader_key,
            $programdata,
            $deployment_slot,
        )?;
        #[cfg(feature = "metrics")]
        load_program_metrics.submit_datapoint(&mut $invoke_context.timings);
    };
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::program_cache::{
            entry::ProgramCacheEntryType, env::get_mock_program_runtime_environment,
            metrics::ProgramStatistics,
        },
        solana_sdk_ids::bpf_loader_upgradeable,
        solana_svm_type_overrides::sync::atomic::{AtomicU64, Ordering},
        std::{fs::File, io::Read},
    };

    fn deploy_test_program(
        program_cache: &mut ProgramCacheForTxBatch,
        program_id: Pubkey,
    ) -> Result<(), InstructionError> {
        let mut file = File::open("../programs/bpf_loader/test_elfs/out/sbpfv3_return_ok.so")
            .expect("file open failed");
        let mut elf = Vec::new();
        file.read_to_end(&mut elf).unwrap();
        deploy_program(
            /* log_collector */ None,
            #[cfg(feature = "metrics")]
            &mut LoadProgramMetrics::default(),
            program_cache,
            get_mock_program_runtime_environment(),
            true, // disable_sbpf_v0_v1_v2_deployment
            true, // reject_unregistered_static_syscalls
            &program_id,
            &bpf_loader_upgradeable::id(),
            &elf,
            2_u64,
        )
    }

    // Concurrency rationale: these tests construct `ProgramCacheEntry` instances
    // directly. The struct's `latest_access_slot: AtomicU64` field is defined in
    // `solana-program-runtime`; under the `shuttle-test` feature
    // `solana-svm-type-overrides` swaps `std::sync::atomic::AtomicU64` for
    // `shuttle::sync::atomic::AtomicU64`, whose Shuttle-backed operations
    // (load, fetch_max, and similar) must run inside an active Shuttle
    // scheduler. We therefore extract the test bodies into `do_test_*` helpers
    // and drive them via `shuttle::check_random` stubs when the feature is on.
    // We use `check_random` only (no `check_dfs` companion) because the test
    // bodies spawn no Shuttle threads, so DFS gives no meaningful interleaving
    // coverage; `check_random` is enough to provide the scheduler context.
    // This matches the single-scheduler pattern used in
    // `net-utils/src/token_bucket.rs` and `core/src/record_channels.rs`.
    //
    // 100 iterations is intentionally low: the test bodies are single-threaded
    // (no `shuttle::thread::spawn`), so additional iterations validate only
    // the harness wiring, not concurrent interleavings. Bump this if a future
    // refactor introduces real concurrency in the test bodies.
    #[cfg(feature = "shuttle-test")]
    const PROGRAM_USAGE_COUNT_RANDOM_ITERATIONS: usize = 100;

    #[test]
    fn test_program_usage_count_on_upgrade() {
        #[cfg(feature = "shuttle-test")]
        shuttle::check_random(
            do_test_program_usage_count_on_upgrade,
            PROGRAM_USAGE_COUNT_RANDOM_ITERATIONS,
        );
        #[cfg(not(feature = "shuttle-test"))]
        do_test_program_usage_count_on_upgrade();
    }

    fn do_test_program_usage_count_on_upgrade() {
        let program_id = Pubkey::new_unique();
        let env = ProgramRuntimeEnvironment::from(BuiltinProgram::new_mock());
        let stats = ProgramStatistics {
            uses: 100.into(),
            ..Default::default()
        };
        let program = ProgramCacheEntry {
            program: ProgramCacheEntryType::Unloaded(env),
            account_owner: ProgramCacheEntryOwner::LoaderV2,
            deployment_slot: 0,
            stats: stats.into(),
            latest_access_slot: AtomicU64::new(0),
        };
        let mut program_cache = ProgramCacheForTxBatch::default();
        program_cache.replenish(program_id, Arc::new(program));
        program_cache.set_slot_for_tests(2);

        assert_eq!(deploy_test_program(&mut program_cache, program_id), Ok(()));

        let updated_program = program_cache
            .find(&program_id)
            .expect("Didn't find upgraded program in the cache");

        assert_eq!(updated_program.deployment_slot, 2);
        assert_eq!(updated_program.stats.uses.load(Ordering::Relaxed), 100);
    }

    #[test]
    fn test_program_usage_count_on_non_upgrade() {
        #[cfg(feature = "shuttle-test")]
        shuttle::check_random(
            do_test_program_usage_count_on_non_upgrade,
            PROGRAM_USAGE_COUNT_RANDOM_ITERATIONS,
        );
        #[cfg(not(feature = "shuttle-test"))]
        do_test_program_usage_count_on_non_upgrade();
    }

    fn do_test_program_usage_count_on_non_upgrade() {
        let program_id = Pubkey::new_unique();
        let env = ProgramRuntimeEnvironment::from(BuiltinProgram::new_mock());
        let stats = ProgramStatistics {
            uses: 100.into(),
            ..Default::default()
        };
        let program = ProgramCacheEntry {
            program: ProgramCacheEntryType::Unloaded(env),
            account_owner: ProgramCacheEntryOwner::LoaderV2,
            deployment_slot: 0,
            stats: stats.into(),
            latest_access_slot: AtomicU64::new(0),
        };
        let mut program_cache = ProgramCacheForTxBatch::default();
        program_cache.replenish(program_id, Arc::new(program));
        program_cache.set_slot_for_tests(2);

        let program_id2 = Pubkey::new_unique();
        assert_eq!(deploy_test_program(&mut program_cache, program_id2), Ok(()));

        let program2 = program_cache
            .find(&program_id2)
            .expect("Didn't find upgraded program in the cache");

        assert_eq!(program2.deployment_slot, 2);
        assert_eq!(program2.stats.uses.load(Ordering::Relaxed), 0);
    }
}
