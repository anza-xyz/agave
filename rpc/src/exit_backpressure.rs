//! Lets services delay the forced process exit that follows an admin `exit` request.
//!
//! Each participating service owns one bit. The bit is set when the service is created and
//! cleared when its thread finishes, including when it panics. The exit handler waits for all
//! bits to clear before starting its exit timeout.

use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

#[repr(u64)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExitBackpressureService {
    SnapshotPackager = 1 << 0,
    TransactionStatus = 1 << 1,
}

impl ExitBackpressureService {
    const ALL: [Self; 2] = [Self::SnapshotPackager, Self::TransactionStatus];

    pub const fn name(self) -> &'static str {
        match self {
            Self::SnapshotPackager => "SnapshotPackagerService",
            Self::TransactionStatus => "TransactionStatusService",
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct ExitBackpressure(Arc<AtomicU64>);

impl ExitBackpressure {
    /// Marks `service` as running until the returned guard is dropped.
    ///
    /// Call this before spawning the service's thread, and move the guard into the thread, so
    /// the bit is already set if an exit request arrives before the thread starts.
    #[must_use]
    pub fn register(&self, service: ExitBackpressureService) -> ExitBackpressureGuard {
        self.0.fetch_or(service as u64, Ordering::Relaxed);
        ExitBackpressureGuard {
            flags: self.0.clone(),
            bit: service as u64,
        }
    }

    pub fn is_pending(&self, service: ExitBackpressureService) -> bool {
        self.0.load(Ordering::Relaxed) & service as u64 != 0
    }

    /// Services that are still running.
    pub fn pending(&self) -> Vec<ExitBackpressureService> {
        let flags = self.0.load(Ordering::Relaxed);
        ExitBackpressureService::ALL
            .into_iter()
            .filter(|service| flags & *service as u64 != 0)
            .collect()
    }
}

/// Clears its service's bit when dropped.
pub struct ExitBackpressureGuard {
    flags: Arc<AtomicU64>,
    bit: u64,
}

impl Drop for ExitBackpressureGuard {
    fn drop(&mut self) {
        self.flags.fetch_and(!self.bit, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_register_and_drop() {
        let exit_backpressure = ExitBackpressure::default();
        assert!(exit_backpressure.pending().is_empty());

        let snapshot = exit_backpressure.register(ExitBackpressureService::SnapshotPackager);
        let tss = exit_backpressure.register(ExitBackpressureService::TransactionStatus);
        assert_eq!(
            exit_backpressure.pending(),
            ExitBackpressureService::ALL.to_vec()
        );

        drop(snapshot);
        assert_eq!(
            exit_backpressure.pending(),
            vec![ExitBackpressureService::TransactionStatus]
        );

        drop(tss);
        assert!(exit_backpressure.pending().is_empty());
    }

    #[test]
    fn test_guard_clears_on_panic() {
        let exit_backpressure = ExitBackpressure::default();
        let guard = exit_backpressure.register(ExitBackpressureService::SnapshotPackager);
        let result = std::thread::spawn(move || {
            let _guard = guard;
            panic!("service panicked");
        })
        .join();
        assert!(result.is_err());
        assert!(exit_backpressure.pending().is_empty());
    }
}
