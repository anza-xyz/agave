use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryBytesReserveError {
    ExceedsBankLimit,
}

#[derive(Debug)]
pub struct EntryBytesBudget {
    consumed: AtomicU64,
    bank_limit: u64,
}

impl EntryBytesBudget {
    pub const fn new(bank_limit: u64) -> Self {
        Self {
            consumed: AtomicU64::new(0),
            bank_limit,
        }
    }

    pub const fn bank_limit(&self) -> u64 {
        self.bank_limit
    }

    pub fn consumed(&self) -> u64 {
        self.consumed.load(Ordering::Acquire)
    }

    /// Refund bytes from a successful reservation that will not be recorded.
    /// The caller must refund each reservation at most once.
    pub fn refund(&self, bytes: u64) {
        self.consumed.fetch_sub(bytes, Ordering::AcqRel);
    }

    pub fn reserve(&self, bytes: u64) -> std::result::Result<(), EntryBytesReserveError> {
        let mut current = self.consumed.load(Ordering::Acquire);
        loop {
            let next = current.saturating_add(bytes);
            if next > self.bank_limit {
                return Err(EntryBytesReserveError::ExceedsBankLimit);
            }

            match self.consumed.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Ok(()),
                Err(actual) => current = actual,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const TEST_BANK_LIMIT: u64 = 1_000;

    #[test]
    fn test_load_new() {
        let budget = EntryBytesBudget::new(TEST_BANK_LIMIT);
        assert_eq!(budget.consumed(), 0);
        assert_eq!(budget.bank_limit(), TEST_BANK_LIMIT);
    }

    #[test]
    fn test_reserve() {
        let budget = EntryBytesBudget::new(TEST_BANK_LIMIT);

        assert!(budget.reserve(100).is_ok());
        assert_eq!(budget.consumed(), 100);
    }

    #[test]
    fn test_reserve_rejects_over_limit() {
        let budget = EntryBytesBudget::new(TEST_BANK_LIMIT);

        assert!(budget.reserve(TEST_BANK_LIMIT - 1).is_ok());
        assert_eq!(
            budget.reserve(2),
            Err(EntryBytesReserveError::ExceedsBankLimit)
        );
        assert_eq!(budget.consumed(), TEST_BANK_LIMIT - 1);
    }

    #[test]
    fn test_refund() {
        let budget = EntryBytesBudget::new(TEST_SLOT_LIMIT);
        budget.reserve(400).unwrap();
        budget.reserve(600).unwrap();

        budget.refund(400);
        assert_eq!(budget.consumed(), 600);
        budget.reserve(400).unwrap();
        assert_eq!(budget.consumed(), TEST_SLOT_LIMIT);
    }
}
