//! Bounded, nonblocking delivery of local leader execution observations.
use {
    crate::transaction_with_meta::StaticTransactionWithMeta,
    crossbeam_channel::{Receiver, Sender, TrySendError, bounded},
    solana_clock::{BankId, Slot},
    solana_transaction_error::TransactionResult,
    std::{
        ops::Range,
        sync::{
            Arc,
            atomic::{AtomicU64, Ordering},
        },
    },
};

/// One copy of transaction wire bytes per execution batch. Construct before taking
/// the bank freeze lock, then enqueue only after recording succeeds.
#[derive(Debug)]
pub struct LeaderTransactionBatch {
    pub slot: Slot,
    pub bank_id: BankId,
    pub starting_index: usize,
    bytes: Vec<u8>,
    transactions: Vec<(Range<usize>, TransactionResult<()>)>,
}

impl LeaderTransactionBatch {
    pub fn new(slot: Slot, bank_id: BankId, count: usize, bytes: usize) -> Self {
        Self {
            slot,
            bank_id,
            starting_index: 0,
            bytes: Vec::with_capacity(bytes),
            transactions: Vec::with_capacity(count),
        }
    }

    pub fn push(
        &mut self,
        transaction: &impl StaticTransactionWithMeta,
        status: TransactionResult<()>,
    ) -> wincode::WriteResult<()> {
        let start = self.bytes.len();
        if let Err(err) = transaction.append_transaction_bytes(&mut self.bytes) {
            self.bytes.truncate(start);
            return Err(err);
        }
        self.transactions.push((start..self.bytes.len(), status));
        Ok(())
    }

    pub fn len(&self) -> usize {
        self.transactions.len()
    }

    pub fn is_empty(&self) -> bool {
        self.transactions.is_empty()
    }

    pub fn transactions(&self) -> impl ExactSizeIterator<Item = (&[u8], &TransactionResult<()>)> {
        self.transactions
            .iter()
            .map(|(range, status)| (&self.bytes[range.clone()], status))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LeaderBankStatus {
    Created,
    Frozen { transaction_count: u64 },
    Abandoned { transaction_count: u64 },
}

#[derive(Debug)]
pub struct LeaderBankNotification {
    pub slot: Slot,
    pub parent: Slot,
    pub bank_id: BankId,
    pub status: LeaderBankStatus,
}

#[derive(Debug)]
pub enum LeaderNotification {
    Transactions(LeaderTransactionBatch),
    Bank(LeaderBankNotification),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DroppedLeaderNotifications {
    pub transactions: u64,
    pub bank_statuses: u64,
}

#[derive(Clone, Debug)]
pub struct LeaderTransactionNotifier {
    sender: Sender<LeaderNotification>,
    dropped: Arc<LeaderNotificationDropCounters>,
}

impl LeaderTransactionNotifier {
    /// Capacity is measured in batches and bank notifications.
    pub fn channel(capacity: usize) -> (Self, Receiver<LeaderNotification>) {
        let (sender, receiver) = bounded(capacity);
        (
            Self {
                sender,
                dropped: Arc::default(),
            },
            receiver,
        )
    }

    pub fn dropped(&self) -> DroppedLeaderNotifications {
        DroppedLeaderNotifications {
            transactions: self.dropped.transactions.load(Ordering::Relaxed),
            bank_statuses: self.dropped.bank_statuses.load(Ordering::Relaxed),
        }
    }

    /// Counts recorded transactions that could not be included in the feed.
    pub fn record_dropped_transactions(&self, count: u64) {
        self.dropped
            .transactions
            .fetch_add(count, Ordering::Relaxed);
    }

    /// A full or disconnected channel drops the whole batch and counts its transactions.
    pub fn notify_transactions(
        &self,
        batch: LeaderTransactionBatch,
    ) -> Result<(), TrySendError<LeaderNotification>> {
        if batch.is_empty() {
            return Ok(());
        }
        let count = batch.len() as u64;
        self.sender
            .try_send(LeaderNotification::Transactions(batch))
            .inspect_err(|_| self.record_dropped_transactions(count))
    }

    pub fn notify_bank(
        &self,
        bank: LeaderBankNotification,
    ) -> Result<(), TrySendError<LeaderNotification>> {
        self.sender
            .try_send(LeaderNotification::Bank(bank))
            .inspect_err(|_| {
                self.dropped.bank_statuses.fetch_add(1, Ordering::Relaxed);
            })
    }
}

#[derive(Debug, Default)]
struct LeaderNotificationDropCounters {
    transactions: AtomicU64,
    bank_statuses: AtomicU64,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bank(bank_id: BankId, parent: Slot, status: LeaderBankStatus) -> LeaderBankNotification {
        LeaderBankNotification {
            slot: 42,
            parent,
            bank_id,
            status,
        }
    }

    fn batch(count: usize) -> LeaderTransactionBatch {
        LeaderTransactionBatch {
            slot: 42,
            bank_id: 7,
            starting_index: 0,
            bytes: vec![1; count],
            transactions: (0..count).map(|i| (i..i + 1, Ok(()))).collect(),
        }
    }

    #[test]
    fn full_queue_counts_whole_batch_and_lifecycle_loss() {
        let (notifier, receiver) = LeaderTransactionNotifier::channel(1);
        notifier
            .notify_bank(bank(7, 41, LeaderBankStatus::Created))
            .unwrap();
        assert!(
            notifier
                .notify_transactions(batch(3))
                .unwrap_err()
                .is_full()
        );
        let frozen = bank(
            7,
            41,
            LeaderBankStatus::Frozen {
                transaction_count: 3,
            },
        );
        assert!(notifier.notify_bank(frozen).unwrap_err().is_full());
        let expected = DroppedLeaderNotifications {
            transactions: 3,
            bank_statuses: 1,
        };
        assert_eq!(notifier.dropped(), expected);
        assert!(matches!(
            receiver.recv().unwrap(),
            LeaderNotification::Bank(LeaderBankNotification {
                bank_id: 7,
                status: LeaderBankStatus::Created,
                ..
            })
        ));
        let mut next_batch = batch(2);
        next_batch.starting_index = 3;
        notifier.notify_transactions(next_batch).unwrap();
        assert!(matches!(
            receiver.recv().unwrap(),
            LeaderNotification::Transactions(batch)
                if batch.starting_index == 3 && batch.transactions().count() == 2
        ));
        assert_eq!(notifier.dropped(), expected);
    }

    #[test]
    fn disconnected_queue_and_empty_batches() {
        let (notifier, receiver) = LeaderTransactionNotifier::channel(1);
        drop(receiver);
        notifier.notify_transactions(batch(0)).unwrap();
        assert!(
            notifier
                .notify_transactions(batch(4))
                .unwrap_err()
                .is_disconnected()
        );
        let abandoned = bank(
            7,
            41,
            LeaderBankStatus::Abandoned {
                transaction_count: 4,
            },
        );
        assert!(
            notifier
                .notify_bank(abandoned)
                .unwrap_err()
                .is_disconnected()
        );
        assert_eq!(
            notifier.dropped(),
            DroppedLeaderNotifications {
                transactions: 4,
                bank_statuses: 1
            }
        );
    }

    #[test]
    fn replacement_bank_has_distinct_lifecycle() {
        let (notifier, receiver) = LeaderTransactionNotifier::channel(4);
        notifier
            .notify_bank(bank(7, 41, LeaderBankStatus::Created))
            .unwrap();
        notifier
            .notify_bank(bank(
                7,
                41,
                LeaderBankStatus::Abandoned {
                    transaction_count: 0,
                },
            ))
            .unwrap();
        notifier
            .notify_bank(bank(8, 40, LeaderBankStatus::Created))
            .unwrap();
        let events: Vec<_> = receiver.try_iter().collect();
        assert!(matches!(
            events[0],
            LeaderNotification::Bank(LeaderBankNotification {
                bank_id: 7,
                status: LeaderBankStatus::Created,
                ..
            })
        ));
        assert!(matches!(
            events[1],
            LeaderNotification::Bank(LeaderBankNotification {
                bank_id: 7,
                status: LeaderBankStatus::Abandoned { .. },
                ..
            })
        ));
        assert!(matches!(
            events[2],
            LeaderNotification::Bank(LeaderBankNotification {
                bank_id: 8,
                parent: 40,
                status: LeaderBankStatus::Created,
                ..
            })
        ));
    }
}
