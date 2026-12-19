#![cfg(feature = "agave-unstable-api")]
pub use log;
use std::{cell::RefCell, rc::Rc};

const LOG_MESSAGES_BYTES_LIMIT: usize = 10 * 1000;
/// Most program ids kept by [`LogCollector::program_id`]. A transaction rarely
/// invokes more distinct programs, and a short list keeps lookups cheap.
const MAX_CACHED_PROGRAM_IDS: usize = 8;

pub struct LogCollector {
    pub messages: Vec<String>,
    pub bytes_written: usize,
    pub bytes_limit: Option<usize>,
    pub limit_warning: bool,
    /// Program ids already encoded for log lines, with their text.
    program_ids: Vec<([u8; 32], String)>,
}

impl Default for LogCollector {
    fn default() -> Self {
        Self {
            messages: Vec::new(),
            bytes_written: 0,
            bytes_limit: Some(LOG_MESSAGES_BYTES_LIMIT),
            limit_warning: false,
            program_ids: Vec::new(),
        }
    }
}

impl LogCollector {
    pub fn log(&mut self, message: String) {
        let Some(limit) = self.bytes_limit else {
            self.messages.push(message);
            return;
        };

        let bytes_written = self.bytes_written.saturating_add(message.len());
        if bytes_written >= limit {
            if !self.limit_warning {
                self.limit_warning = true;
                self.messages.push(String::from("Log truncated"));
            }
        } else {
            self.bytes_written = bytes_written;
            self.messages.push(message);
        }
    }

    /// Returns the text of a program id, calling `encode` only the first time
    /// this collector sees the id.
    ///
    /// A program's id appears in several lines per invocation ("invoke",
    /// "consumed", "success"), and encoding it is a large part of each line's cost.
    pub fn program_id(&mut self, id: &[u8; 32], encode: impl FnOnce() -> String) -> &str {
        let index = match self.program_ids.iter().position(|(cached, _)| cached == id) {
            Some(index) => index,
            None => {
                if self.program_ids.len() >= MAX_CACHED_PROGRAM_IDS {
                    // Cache is full: replace the newest entry, so later ids still get encoded once
                    self.program_ids.pop();
                }
                self.program_ids.push((*id, encode()));
                self.program_ids.len().saturating_sub(1)
            }
        };
        &self.program_ids[index].1
    }

    pub fn get_recorded_content(&self) -> &[String] {
        self.messages.as_slice()
    }

    pub fn new_ref() -> Rc<RefCell<Self>> {
        Rc::new(RefCell::new(Self::default()))
    }

    pub fn new_ref_with_limit(bytes_limit: Option<usize>) -> Rc<RefCell<Self>> {
        Rc::new(RefCell::new(Self {
            bytes_limit,
            ..Self::default()
        }))
    }

    pub fn into_messages(self) -> Vec<String> {
        self.messages
    }
}

/// Convenience macro to log a message with an `Option<Rc<RefCell<LogCollector>>>`
#[macro_export]
macro_rules! ic_logger_msg {
    ($log_collector:expr, $message:expr) => {
        $crate::log::debug!(
            target: "solana_runtime::message_processor::stable_log",
            "{}",
            $message
        );
        if let Some(log_collector) = $log_collector.as_ref() {
            if let Ok(mut log_collector) = log_collector.try_borrow_mut() {
                log_collector.log($message.to_string());
            }
        }
    };
    ($log_collector:expr, $fmt:expr, $($arg:tt)*) => {
        $crate::log::debug!(
            target: "solana_runtime::message_processor::stable_log",
            $fmt,
            $($arg)*
        );
        if let Some(log_collector) = $log_collector.as_ref() {
            if let Ok(mut log_collector) = log_collector.try_borrow_mut() {
                log_collector.log(format!($fmt, $($arg)*));
            }
        }
    };
}

/// Convenience macro to log a message with an `InvokeContext`
#[macro_export]
macro_rules! ic_msg {
    ($invoke_context:expr, $message:expr) => {
        $crate::ic_logger_msg!($invoke_context.get_log_collector(), $message)
    };
    ($invoke_context:expr, $fmt:expr, $($arg:tt)*) => {
        $crate::ic_logger_msg!($invoke_context.get_log_collector(), $fmt, $($arg)*)
    };
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn test_log_messages_bytes_limit() {
        let mut lc = LogCollector::default();

        for _i in 0..LOG_MESSAGES_BYTES_LIMIT * 2 {
            lc.log("x".to_string());
        }

        let logs: Vec<_> = lc.into_messages();
        assert_eq!(logs.len(), LOG_MESSAGES_BYTES_LIMIT);
        for log in logs.iter().take(LOG_MESSAGES_BYTES_LIMIT - 1) {
            assert_eq!(*log, "x".to_string());
        }
        assert_eq!(logs.last(), Some(&"Log truncated".to_string()));
    }

    #[test]
    fn test_ic_logger_msg_respects_limit() {
        // The first message is 22 bytes, so the second doesn't fit in 30.
        let log_collector = LogCollector::new_ref_with_limit(Some(30));
        let maybe_log_collector = Some(log_collector.clone());
        ic_logger_msg!(&maybe_log_collector, "Program {} invoke [{}]", "abc", 1);
        ic_logger_msg!(&maybe_log_collector, "Program abc success");
        assert_eq!(
            log_collector.borrow().get_recorded_content(),
            ["Program abc invoke [1]", "Log truncated"]
        );
    }

    #[test]
    fn test_program_id_encodes_each_id_once() {
        let mut lc = LogCollector::default();
        let mut encodes = 0;
        for id in [[1u8; 32], [2u8; 32], [1u8; 32], [2u8; 32], [1u8; 32]] {
            let text = lc.program_id(&id, || {
                encodes += 1;
                format!("id-{}", id[0])
            });
            assert_eq!(text, format!("id-{}", id[0]));
        }
        assert_eq!(encodes, 2);
    }

    #[test]
    fn test_program_id_cache_is_bounded() {
        let mut lc = LogCollector::default();
        for i in 0..MAX_CACHED_PROGRAM_IDS as u8 + 4 {
            assert_eq!(
                lc.program_id(&[i; 32], || format!("id-{i}")),
                format!("id-{i}")
            );
        }
        assert_eq!(lc.program_ids.len(), MAX_CACHED_PROGRAM_IDS);

        // An id past the limit is still encoded once while it is in use
        let mut encodes = 0;
        for _ in 0..3 {
            let text = lc.program_id(&[200; 32], || {
                encodes += 1;
                "id-200".to_string()
            });
            assert_eq!(text, "id-200");
        }
        assert_eq!(encodes, 1);
    }
}
