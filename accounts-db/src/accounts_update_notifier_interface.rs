use {
    crate::bank_id::BankId,
    solana_account::{AccountSharedData, ReadableAccount},
    solana_clock::{Epoch, Slot},
    solana_pubkey::Pubkey,
    solana_transaction::sanitized::SanitizedTransaction,
    std::sync::Arc,
};

pub trait AccountsUpdateNotifierInterface: std::fmt::Debug {
    /// Whether any loaded plugin needs runtime account updates.
    /// If plugins only need transaction or bank notifications, this is false so AccountsDb
    /// skips collecting account updates while still announcing bank creation.
    fn account_notifications_enabled(&self) -> bool {
        true
    }

    /// Whether to receive the expected account-update count when a bank freezes.
    fn account_update_count_notifications_enabled(&self) -> bool {
        false
    }

    /// Called once after a bank's final writes and account-update callbacks.
    fn notify_account_update_count(&self, _slot: Slot, _bank_id: BankId, _count: u64) {}

    /// Called before the bank can produce account updates or other bank-scoped notifications.
    fn notify_bank_creation(&self, slot: Slot, parent: Option<Slot>, bank_id: BankId);

    /// Enable account notifications from snapshot
    fn snapshot_notifications_enabled(&self) -> bool;

    /// Notified when an account is updated at runtime, due to transaction activities
    fn notify_account_update(
        &self,
        slot: Slot,
        bank_id: BankId,
        account: &AccountSharedData,
        txn: &Option<&SanitizedTransaction>,
        pubkey: &Pubkey,
        write_version: u64,
    );

    /// Notified when the AccountsDb is initialized at start when restored
    /// from a snapshot.
    fn notify_account_restore_from_snapshot(
        &self,
        slot: Slot,
        write_version: u64,
        account: &AccountForGeyser<'_>,
    );

    /// Notified when all accounts have been notified when restoring from a snapshot.
    fn notify_end_of_restore_from_snapshot(&self);
}

pub type AccountsUpdateNotifier = Arc<dyn AccountsUpdateNotifierInterface + Sync + Send>;

/// Account type with only the fields necessary for Geyser
#[derive(Debug, Clone)]
pub struct AccountForGeyser<'a> {
    pub pubkey: &'a Pubkey,
    pub lamports: u64,
    pub owner: &'a Pubkey,
    pub executable: bool,
    pub data: &'a [u8],
}

impl ReadableAccount for AccountForGeyser<'_> {
    fn lamports(&self) -> u64 {
        self.lamports
    }
    fn data(&self) -> &[u8] {
        self.data
    }
    fn owner(&self) -> &Pubkey {
        self.owner
    }
    fn executable(&self) -> bool {
        self.executable
    }
    fn rent_epoch(&self) -> Epoch {
        // AccountForGeyser does not contain a rent_epoch field
        Epoch::MAX
    }
}
