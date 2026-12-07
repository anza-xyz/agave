//! The program log lines one transaction writes, with a new `LogCollector` per
//! transaction, as when logs are recorded (simulation, or an RPC node with the
//! transaction status service on).
use {
    criterion::{Criterion, criterion_group, criterion_main},
    solana_program_runtime::stable_log,
    solana_pubkey::Pubkey,
    solana_svm_log_collector::{LogCollector, ic_logger_msg},
    std::{cell::RefCell, hint::black_box, rc::Rc},
};

type Logger = Option<Rc<RefCell<LogCollector>>>;

/// The "consumed" line, as `vm.rs` writes it after an SBF program returns.
fn program_consumed(logger: &Logger, program_id: &Pubkey, consumed: u64, budget: u64) {
    ic_logger_msg!(
        logger,
        "Program {} consumed {} of {} compute units",
        program_id,
        consumed,
        budget
    );
}

/// The lines around one SBF program call.
fn sbf_call(logger: &Logger, program_id: &Pubkey, invoke_depth: usize) {
    stable_log::program_invoke(logger, program_id, invoke_depth);
    program_consumed(logger, program_id, 1_234, 200_000);
    stable_log::program_success(logger, program_id);
}

fn bench_stable_log(c: &mut Criterion) {
    let mut group = c.benchmark_group("stable_log");
    let programs: Vec<Pubkey> = (0..5).map(|_| Pubkey::new_unique()).collect();

    group.bench_function("5_sbf_calls", |b| {
        b.iter(|| {
            let logger = Some(LogCollector::new_ref());
            for program_id in &programs {
                sbf_call(&logger, program_id, 1);
            }
            black_box(logger)
        })
    });

    // A program that makes two CPIs to the same program, e.g. two token transfers
    let (outer, inner) = (Pubkey::new_unique(), Pubkey::new_unique());
    group.bench_function("sbf_call_with_2_cpis", |b| {
        b.iter(|| {
            let logger = Some(LogCollector::new_ref());
            stable_log::program_invoke(&logger, &outer, 1);
            sbf_call(&logger, &inner, 2);
            sbf_call(&logger, &inner, 2);
            program_consumed(&logger, &outer, 9_000, 200_000);
            stable_log::program_success(&logger, &outer);
            black_box(logger)
        })
    });

    // A builtin such as a system transfer writes no "consumed" line
    let system_program = Pubkey::default();
    group.bench_function("builtin_call", |b| {
        b.iter(|| {
            let logger = Some(LogCollector::new_ref());
            stable_log::program_invoke(&logger, &system_program, 1);
            stable_log::program_success(&logger, &system_program);
            black_box(logger)
        })
    });

    // Logs not recorded, as on most validators
    group.bench_function("5_sbf_calls_no_collector", |b| {
        b.iter(|| {
            let logger: Logger = None;
            for program_id in &programs {
                sbf_call(&logger, program_id, 1);
            }
            black_box(logger)
        })
    });

    group.finish();
}

criterion_group!(benches, bench_stable_log);
criterion_main!(benches);
