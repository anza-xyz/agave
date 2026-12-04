//! Stable program log messages
//!
//! The format of these log messages should not be modified to avoid breaking downstream consumers
//! of program logging
use {
    base64::{Engine, prelude::BASE64_STANDARD},
    itertools::Itertools,
    solana_pubkey::Pubkey,
    solana_svm_log_collector::{LogCollector, ic_logger_msg, log::debug},
    std::{cell::RefCell, rc::Rc},
};

/// Log a line that contains a program id, encoding the id once per collector.
///
/// Same output as `ic_logger_msg!`, but the base58 id comes from
/// [`LogCollector::program_id`] instead of being encoded for every line.
fn log_with_program_id(
    log_collector: &Option<Rc<RefCell<LogCollector>>>,
    program_id: &Pubkey,
    message: impl FnOnce(&str) -> String,
) {
    let collector = log_collector
        .as_ref()
        .and_then(|log_collector| log_collector.try_borrow_mut().ok());
    match collector {
        Some(mut collector) => {
            let message =
                message(collector.program_id(program_id.as_array(), || program_id.to_string()));
            debug!(target: "solana_runtime::message_processor::stable_log", "{message}");
            collector.log(message);
        }
        None => {
            debug!(
                target: "solana_runtime::message_processor::stable_log",
                "{}",
                message(&program_id.to_string())
            );
        }
    }
}

/// Log a program invoke.
///
/// The general form is:
///
/// ```notrust
/// "Program <address> invoke [<depth>]"
/// ```
pub fn program_invoke(
    log_collector: &Option<Rc<RefCell<LogCollector>>>,
    program_id: &Pubkey,
    invoke_depth: usize,
) {
    log_with_program_id(log_collector, program_id, |program_id| {
        format!("Program {program_id} invoke [{invoke_depth}]")
    });
}

/// Log the compute units an SBF program consumed.
///
/// The general form is:
///
/// ```notrust
/// "Program <address> consumed <consumed> of <budget> compute units"
/// ```
pub fn program_consumed(
    log_collector: &Option<Rc<RefCell<LogCollector>>>,
    program_id: &Pubkey,
    consumed: u64,
    budget: u64,
) {
    log_with_program_id(log_collector, program_id, |program_id| {
        format!("Program {program_id} consumed {consumed} of {budget} compute units")
    });
}

/// Log a message from the program itself.
///
/// The general form is:
///
/// ```notrust
/// "Program log: <program-generated output>"
/// ```
///
/// That is, any program-generated output is guaranteed to be prefixed by "Program log: "
pub fn program_log(log_collector: &Option<Rc<RefCell<LogCollector>>>, message: &str) {
    ic_logger_msg!(log_collector, "Program log: {}", message);
}

/// Emit a program data.
///
/// The general form is:
///
/// ```notrust
/// "Program data: <binary-data-in-base64>*"
/// ```
///
/// That is, any program-generated output is guaranteed to be prefixed by "Program data: "
pub fn program_data(log_collector: &Option<Rc<RefCell<LogCollector>>>, data: &[&[u8]]) {
    ic_logger_msg!(
        log_collector,
        "Program data: {}",
        data.iter().map(|v| BASE64_STANDARD.encode(v)).join(" ")
    );
}

/// Log return data as from the program itself. This line will not be present if no return
/// data was set, or if the return data was set to zero length.
///
/// The general form is:
///
/// ```notrust
/// "Program return: <program-id> <program-generated-data-in-base64>"
/// ```
///
/// That is, any program-generated output is guaranteed to be prefixed by "Program return: "
pub fn program_return(
    log_collector: &Option<Rc<RefCell<LogCollector>>>,
    program_id: &Pubkey,
    data: &[u8],
) {
    log_with_program_id(log_collector, program_id, |program_id| {
        format!(
            "Program return: {program_id} {}",
            BASE64_STANDARD.encode(data)
        )
    });
}

/// Log successful program execution.
///
/// The general form is:
///
/// ```notrust
/// "Program <address> success"
/// ```
pub fn program_success(log_collector: &Option<Rc<RefCell<LogCollector>>>, program_id: &Pubkey) {
    log_with_program_id(log_collector, program_id, |program_id| {
        format!("Program {program_id} success")
    });
}

/// Log program execution failure
///
/// The general form is:
///
/// ```notrust
/// "Program <address> failed: <program error details>"
/// ```
pub fn program_failure<E: std::fmt::Display>(
    log_collector: &Option<Rc<RefCell<LogCollector>>>,
    program_id: &Pubkey,
    err: &E,
) {
    log_with_program_id(log_collector, program_id, |program_id| {
        format!("Program {program_id} failed: {err}")
    });
}

#[cfg(test)]
mod tests {
    use {super::*, solana_instruction_error::InstructionError};

    fn recorded(log_collector: &Rc<RefCell<LogCollector>>) -> Vec<String> {
        log_collector.borrow().get_recorded_content().to_vec()
    }

    #[test]
    fn test_program_id_lines_are_unchanged() {
        // A program that makes a CPI, so ids alternate as they would in a transaction
        let outer = Pubkey::new_unique();
        let inner = Pubkey::new_unique();
        let log_collector = LogCollector::new_ref();
        let logger = Some(log_collector.clone());

        program_invoke(&logger, &outer, 1);
        program_invoke(&logger, &inner, 2);
        program_consumed(&logger, &inner, 150, 1_000);
        program_return(&logger, &inner, &[1, 2, 3]);
        program_success(&logger, &inner);
        program_consumed(&logger, &outer, 600, 1_400);
        program_failure(&logger, &outer, &InstructionError::Custom(7));

        assert_eq!(
            recorded(&log_collector),
            [
                format!("Program {outer} invoke [1]"),
                format!("Program {inner} invoke [2]"),
                format!("Program {inner} consumed 150 of 1000 compute units"),
                format!("Program return: {inner} AQID"),
                format!("Program {inner} success"),
                format!("Program {outer} consumed 600 of 1400 compute units"),
                format!("Program {outer} failed: custom program error: 0x7"),
            ]
        );
    }

    #[test]
    fn test_program_id_lines_with_many_programs() {
        // More distinct programs than the collector caches
        let program_ids: Vec<Pubkey> = (0..20).map(|_| Pubkey::new_unique()).collect();
        let log_collector = LogCollector::new_ref();
        let logger = Some(log_collector.clone());
        for program_id in program_ids.iter().chain(program_ids.iter().rev()) {
            program_success(&logger, program_id);
        }

        let expected: Vec<String> = program_ids
            .iter()
            .chain(program_ids.iter().rev())
            .map(|program_id| format!("Program {program_id} success"))
            .collect();
        assert_eq!(recorded(&log_collector), expected);
    }

    #[test]
    fn test_program_id_lines_without_collector() {
        let program_id = Pubkey::new_unique();
        program_invoke(&None, &program_id, 1);
        program_success(&None, &program_id);
    }

    #[test]
    fn test_program_id_lines_while_collector_is_borrowed() {
        // Like ic_logger_msg!, a line is dropped rather than panicking
        let log_collector = LogCollector::new_ref();
        let logger = Some(log_collector.clone());
        let borrow = log_collector.borrow();
        program_success(&logger, &Pubkey::new_unique());
        drop(borrow);
        assert!(recorded(&log_collector).is_empty());
    }
}
