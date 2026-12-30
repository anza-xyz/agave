//! The `pubsub` module implements a threaded subscription service on client RPC request

use {
    crate::{
        filter::filter_allows,
        optimistically_confirmed_bank_tracker::OptimisticallyConfirmedBank,
        parsed_token_accounts::{get_parsed_token_account, get_parsed_token_accounts},
        rpc_notification_banks::{
            MAX_NOTIFICATION_BANKS, NotificationBank, NotificationBankChain, NotificationBanks,
        },
        rpc_pubsub_service::PubSubConfig,
        rpc_subscription_tracker::{
            AccountSubscriptionParams, BlockSubscriptionKind, BlockSubscriptionParams,
            LastNotifiedSlot, LogsSubscriptionKind, LogsSubscriptionParams,
            ProgramSubscriptionParams, SignatureSubscriptionParams, SubscriptionControl,
            SubscriptionId, SubscriptionInfo, SubscriptionParams, SubscriptionsTracker,
        },
    },
    crossbeam_channel::{Receiver, RecvTimeoutError, SendError, Sender},
    itertools::Either,
    rayon::prelude::*,
    serde::Serialize,
    solana_account::{AccountSharedData, ReadableAccount},
    solana_account_decoder::{
        UiAccount, UiAccountEncoding, encode_ui_account, parse_token::is_known_spl_token_id,
    },
    solana_clock::Slot,
    solana_commitment_config::CommitmentConfig,
    solana_ledger::{blockstore::Blockstore, get_tmp_ledger_path},
    solana_measure::measure::Measure,
    solana_pubkey::Pubkey,
    solana_rpc_client_api::response::{
        ProcessedSignatureResult, ReceivedSignatureResult, Response as RpcResponse, RpcBlockUpdate,
        RpcBlockUpdateError, RpcKeyedAccount, RpcLogsResponse, RpcResponseContext,
        RpcSignatureResult, SlotInfo, SlotUpdate,
    },
    solana_runtime::{
        bank::{Bank, TransactionLogInfo},
        bank_forks::BankForks,
        commitment::{BlockCommitmentCache, CommitmentSlots},
    },
    solana_signature::Signature,
    solana_time_utils::timestamp,
    solana_transaction_status::{
        BlockEncodingOptions, ConfirmedBlock, EncodeError, TransactionBinaryEncoding,
        VersionedConfirmedBlock,
    },
    std::{
        cell::RefCell,
        collections::{HashMap, VecDeque},
        io::Cursor,
        str,
        sync::{
            Arc, Mutex, RwLock, Weak,
            atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        },
        thread::{Builder, JoinHandle},
        time::{Duration, Instant},
    },
    tokio::sync::broadcast,
};

mod transaction {
    pub use solana_transaction_error::TransactionResult as Result;
}

const RECEIVE_DELAY_MILLIS: u64 = 100;

fn get_transaction_logs(
    bank: &NotificationBank,
    params: &LogsSubscriptionParams,
) -> Option<Vec<TransactionLogInfo>> {
    let pubkey = match &params.kind {
        LogsSubscriptionKind::All => None,
        LogsSubscriptionKind::Single(pubkey) => Some(pubkey),
    };
    bank.logs(pubkey)
}
#[derive(Debug)]
pub struct TimestampedNotificationEntry {
    pub entry: NotificationEntry,
    pub queued_at: Instant,
}

pub type RpcNotificationChannel = (
    Sender<TimestampedNotificationEntry>,
    Receiver<TimestampedNotificationEntry>,
);

#[derive(Default)]
pub struct RpcNotificationConfig {
    pub channel: Option<RpcNotificationChannel>,
    pub notifier_ready: Option<Arc<AtomicBool>>,
}

impl From<NotificationEntry> for TimestampedNotificationEntry {
    fn from(entry: NotificationEntry) -> Self {
        TimestampedNotificationEntry {
            entry,
            queued_at: Instant::now(),
        }
    }
}

pub enum NotificationEntry {
    Slot(SlotInfo),
    SlotUpdate(SlotUpdate),
    Root(Slot),
    Bank(
        CommitmentSlots,
        NotificationBankChain,
        NotificationBankChain,
    ),
    Gossip(Slot, NotificationBankChain),
    TransactionHistoryComplete(Slot),
    SignaturesReceived((Slot, Vec<Signature>)),
    Subscribed(SubscriptionParams, SubscriptionId, Option<LastNotifiedSlot>),
    Unsubscribed(SubscriptionParams, SubscriptionId),
}

impl std::fmt::Debug for NotificationEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            NotificationEntry::Root(root) => write!(f, "Root({root})"),
            NotificationEntry::Slot(slot_info) => write!(f, "Slot({slot_info:?})"),
            NotificationEntry::SlotUpdate(slot_update) => {
                write!(f, "SlotUpdate({slot_update:?})")
            }
            NotificationEntry::Bank(commitment_slots, ..) => {
                write!(f, "Bank({{slot: {:?}}})", commitment_slots.slot)
            }
            NotificationEntry::SignaturesReceived(slot_signatures) => {
                write!(f, "SignaturesReceived({slot_signatures:?})")
            }
            NotificationEntry::Gossip(slot, ..) => write!(f, "Gossip({slot:?})"),
            NotificationEntry::TransactionHistoryComplete(slot) => {
                write!(f, "TransactionHistoryComplete({slot})")
            }
            NotificationEntry::Subscribed(params, id, _) => {
                write!(f, "Subscribed({params:?}, {id:?})")
            }
            NotificationEntry::Unsubscribed(params, id) => {
                write!(f, "Unsubscribed({params:?}, {id:?})")
            }
        }
    }
}

#[allow(clippy::type_complexity)]
fn check_commitment_and_notify<P, S, B, F, X, I>(
    params: &P,
    subscription: &SubscriptionInfo,
    bank: Arc<Bank>,
    bank_method: B,
    filter_results: F,
    notifier: &RpcNotifier,
    is_final: bool,
) -> bool
where
    S: Clone + Serialize,
    B: Fn(&Bank, &P) -> X,
    F: Fn(X, &P, LastNotifiedSlot, Arc<Bank>) -> (I, LastNotifiedSlot),
    X: Clone + Default,
    I: IntoIterator<Item = S>,
{
    let mut notified = false;
    let slot = bank.slot();
    let results = bank_method(&bank, params);
    let mut w_last_notified_slot = subscription.last_notified_slot.write().unwrap();
    let (filter_results, result_slot) =
        filter_results(results, params, *w_last_notified_slot, bank);
    for result in filter_results {
        notifier.notify(
            RpcResponse::from(RpcNotificationResponse {
                context: RpcNotificationContext { slot },
                value: result,
            }),
            subscription,
            is_final,
        );
        *w_last_notified_slot = result_slot;
        notified = true;
    }

    notified
}

fn notify_bank_deltas<P, S, X, I>(
    params: &P,
    subscription: &SubscriptionInfo,
    chain: &NotificationBankChain,
    bank_method: impl Fn(&NotificationBank, &P) -> X,
    filter_results: impl Fn(X, &P, LastNotifiedSlot, Arc<Bank>) -> (I, LastNotifiedSlot),
    notifier: &RpcNotifier,
) -> bool
where
    S: Serialize,
    I: IntoIterator<Item = S>,
{
    let mut floor = subscription.last_notified_slot.write().unwrap();
    let initial_slot = floor.slot;
    let mut seen = subscription.notified_banks.write().unwrap();
    let mut notified = false;
    let tip = chain.banks.last().map(|bank| bank.slot);
    if chain.banks.is_empty() && chain.slot > initial_slot {
        notifier.notify_lagged(subscription);
        return false;
    }
    let last_seen = chain
        .banks
        .iter()
        .rposition(|reference| seen.contains_key(&reference.bank_id));
    if last_seen.is_none()
        && chain
            .banks
            .first()
            .is_some_and(|reference| reference.parent_slot > initial_slot)
    {
        notifier.notify_lagged(subscription);
        return false;
    }
    let mut previous_slot = last_seen.map_or(initial_slot, |index| chain.banks[index].slot);
    for reference in chain
        .banks
        .iter()
        .skip(last_seen.map_or(0, |index| index + 1))
    {
        if reference.slot < initial_slot
            || (reference.slot == initial_slot && Some(reference.slot) != tip)
            || seen.contains_key(&reference.bank_id)
        {
            continue;
        }
        if reference.parent_slot > previous_slot {
            notifier.notify_lagged(subscription);
            return notified;
        }
        let Some(snapshot) = reference.bank.upgrade() else {
            // The same expired-payload path used by the outbound notification
            // queue closes affected connections, rather than silently skipping data.
            notifier.notify_lagged(subscription);
            return notified;
        };
        let (results, _) = filter_results(
            bank_method(&snapshot, params),
            params,
            initial_slot.into(),
            snapshot.bank.clone(),
        );
        for value in results {
            notifier.notify(
                RpcResponse::from(RpcNotificationResponse {
                    context: RpcNotificationContext {
                        slot: reference.slot,
                    },
                    value,
                }),
                subscription,
                false,
            );
            notified = true;
        }
        if snapshot.frozen {
            seen.insert(reference.bank_id, reference.slot);
        }
        previous_slot = reference.slot;
    }
    if let Some(root) = chain.banks.iter().rev().find(|reference| reference.rooted) {
        floor.slot = floor.slot.max(root.slot);
        seen.retain(|_, slot| *slot >= floor.slot);
    }
    while seen.len() > MAX_NOTIFICATION_BANKS {
        let oldest = *seen.keys().min().unwrap();
        seen.remove(&oldest);
    }
    notified
}

#[derive(Debug, Clone)]
pub struct RpcNotification {
    pub subscription_id: SubscriptionId,
    pub is_final: bool,
    pub json: Weak<String>,
    pub created_at: Instant,
}

#[derive(Debug, Clone, PartialEq)]
struct RpcNotificationResponse<T> {
    context: RpcNotificationContext,
    value: T,
}

impl<T> From<RpcNotificationResponse<T>> for RpcResponse<T> {
    fn from(notification: RpcNotificationResponse<T>) -> Self {
        let RpcNotificationResponse {
            context: RpcNotificationContext { slot },
            value,
        } = notification;
        Self {
            context: RpcResponseContext {
                slot,
                api_version: None,
            },
            value,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RpcNotificationContext {
    slot: Slot,
}

const RPC_NOTIFICATIONS_METRICS_SUBMISSION_INTERVAL_MS: Duration = Duration::from_millis(2_000);

struct RecentItems {
    queue: VecDeque<Arc<String>>,
    total_bytes: usize,
    max_len: usize,
    max_total_bytes: usize,
    last_metrics_submission: Instant,
}

impl RecentItems {
    fn new(max_len: usize, max_total_bytes: usize) -> Self {
        Self {
            queue: VecDeque::new(),
            total_bytes: 0,
            max_len,
            max_total_bytes,
            last_metrics_submission: Instant::now(),
        }
    }

    fn push(&mut self, item: Arc<String>) {
        self.total_bytes = self
            .total_bytes
            .checked_add(item.len())
            .expect("total bytes overflow");
        self.queue.push_back(item);

        while self.total_bytes > self.max_total_bytes || self.queue.len() > self.max_len {
            let item = self.queue.pop_front().expect("can't be empty");
            self.total_bytes = self
                .total_bytes
                .checked_sub(item.len())
                .expect("total bytes underflow");
        }

        let now = Instant::now();
        let last_metrics_ago = now.duration_since(self.last_metrics_submission);
        if last_metrics_ago > RPC_NOTIFICATIONS_METRICS_SUBMISSION_INTERVAL_MS {
            datapoint_info!(
                "rpc_subscriptions_recent_items",
                ("num", self.queue.len(), i64),
                ("total_bytes", self.total_bytes, i64),
            );
            self.last_metrics_submission = now;
        } else {
            trace!(
                "rpc_subscriptions_recent_items num={} total_bytes={}",
                self.queue.len(),
                self.total_bytes,
            );
        }
    }
}

struct RpcNotifier {
    sender: broadcast::Sender<RpcNotification>,
    recent_items: Mutex<RecentItems>,
}

thread_local! {
    static RPC_NOTIFIER_BUF: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

#[derive(Debug, Serialize)]
struct NotificationParams<T> {
    result: T,
    subscription: SubscriptionId,
}

#[derive(Debug, Serialize)]
struct Notification<T> {
    jsonrpc: Option<jsonrpc_core::Version>,
    method: &'static str,
    params: NotificationParams<T>,
}

impl RpcNotifier {
    fn notify_lagged(&self, subscription: &SubscriptionInfo) {
        let _ = self.sender.send(RpcNotification {
            subscription_id: subscription.id(),
            is_final: false,
            json: Weak::new(),
            created_at: Instant::now(),
        });
    }

    fn notify<T>(&self, value: T, subscription: &SubscriptionInfo, is_final: bool)
    where
        T: serde::Serialize,
    {
        let buf_arc = RPC_NOTIFIER_BUF.with(|buf| {
            let mut buf = buf.borrow_mut();
            buf.clear();
            let notification = Notification {
                jsonrpc: Some(jsonrpc_core::Version::V2),
                method: subscription.method(),
                params: NotificationParams {
                    result: value,
                    subscription: subscription.id(),
                },
            };
            serde_json::to_writer(Cursor::new(&mut *buf), &notification)
                .expect("serialization never fails");
            let buf_str = str::from_utf8(&buf).expect("json is always utf-8");
            Arc::new(String::from(buf_str))
        });

        let notification = RpcNotification {
            subscription_id: subscription.id(),
            json: Arc::downgrade(&buf_arc),
            is_final,
            created_at: Instant::now(),
        };
        // There is an unlikely case where this can fail: if the last subscription is closed
        // just as the notifier generates a notification for it.
        let _ = self.sender.send(notification);

        self.recent_items.lock().unwrap().push(buf_arc);
    }
}

fn filter_block_result_txs(
    mut block: VersionedConfirmedBlock,
    last_modified_slot: Slot,
    params: &BlockSubscriptionParams,
) -> Result<Option<RpcBlockUpdate>, RpcBlockUpdateError> {
    block.transactions = match params.kind {
        BlockSubscriptionKind::All => block.transactions,
        BlockSubscriptionKind::MentionsAccountOrProgram(pk) => block
            .transactions
            .into_iter()
            .filter(|tx| tx.account_keys().iter().any(|key| key == &pk))
            .collect(),
    };

    if block.transactions.is_empty()
        && let BlockSubscriptionKind::MentionsAccountOrProgram(_) = params.kind
    {
        return Ok(None);
    }

    let block = ConfirmedBlock::from(block)
        .encode_with_options(
            params.encoding,
            BlockEncodingOptions {
                instruction_data_encoding: TransactionBinaryEncoding::Base58,
                transaction_details: params.transaction_details,
                show_rewards: params.show_rewards,
                max_supported_transaction_version: params.max_supported_transaction_version,
            },
        )
        .map_err(|err| match err {
            EncodeError::UnsupportedTransactionVersion(version) => {
                RpcBlockUpdateError::UnsupportedTransactionVersion(version)
            }
        })?;

    // If last_modified_slot < last_notified_slot, then the last notif was for a fork.
    // That's the risk clients take when subscribing to non-finalized commitments.
    // This code lets the logic for dealing with forks live on the client side.
    Ok(Some(RpcBlockUpdate {
        slot: last_modified_slot,
        block: Some(block),
        err: None,
    }))
}

fn account_modified_slot(
    result: Option<&(AccountSharedData, Slot)>,
    params: &AccountSubscriptionParams,
    bank: &Bank,
) -> LastNotifiedSlot {
    let Some((_, slot)) = result else {
        return LastNotifiedSlot::default();
    };
    LastNotifiedSlot {
        slot: *slot,
        bank_id: if params.commitment.is_processed() {
            bank.ancestors.bank_id(*slot)
        } else {
            None
        },
    }
}

fn max_complete_slot_for_block_subscription(
    commitment: CommitmentConfig,
    alpenglow_enabled: bool,
    max_complete_transaction_status_slot: &AtomicU64,
    max_complete_and_rooted_transaction_status_slot: &AtomicU64,
) -> Slot {
    // Alpenglow confirmed blocks are finalized too. Only Tower confirmed subscriptions
    // can use transaction history before it is rooted.
    if alpenglow_enabled || commitment.is_finalized() {
        max_complete_and_rooted_transaction_status_slot.load(Ordering::SeqCst)
    } else {
        max_complete_transaction_status_slot.load(Ordering::SeqCst)
    }
}

struct BlockNotificationContext<'a> {
    bank_forks: &'a RwLock<BankForks>,
    blockstore: &'a Blockstore,
    alpenglow_enabled: bool,
    max_complete_transaction_status_slot: &'a AtomicU64,
    max_complete_and_rooted_transaction_status_slot: &'a AtomicU64,
    notifier: &'a RpcNotifier,
}

/// Notifies a block subscription through `slot`, stopping at the first slot whose transaction
/// history is incomplete. Returns the number of notifications sent.
fn notify_block_subscription(
    params: &BlockSubscriptionParams,
    subscription: &SubscriptionInfo,
    slot: Slot,
    context: &BlockNotificationContext,
) -> usize {
    let Some(bank) = context.bank_forks.read().unwrap().get(slot) else {
        return 0;
    };

    // Block subscriptions store the next slot awaiting notification so later notifications can
    // fill gaps left by transient errors.
    let mut last_unnotified_slot = subscription.last_notified_slot.write().unwrap();
    if last_unnotified_slot.slot > slot {
        return 0;
    }
    if last_unnotified_slot.slot == 0 {
        // Start at the current target on the first notification.
        last_unnotified_slot.slot = slot;
    }

    let mut slots_to_notify: Vec<_> = (last_unnotified_slot.slot..slot).collect();
    let ancestors = bank.proper_ancestors_set();
    slots_to_notify.retain(|slot| ancestors.contains(slot));
    slots_to_notify.push(slot);
    let max_transaction_history_slot = max_complete_slot_for_block_subscription(
        params.commitment,
        context.alpenglow_enabled,
        context.max_complete_transaction_status_slot,
        context.max_complete_and_rooted_transaction_status_slot,
    );
    let mut num_notified = 0;
    for slot in slots_to_notify {
        if slot > max_transaction_history_slot {
            // Leave this slot pending so a later completion event retries it.
            break;
        }

        let block_update_result = context
            .blockstore
            .get_complete_block(slot, false)
            .map_err(|err| {
                error!("get_complete_block error: {err}");
                RpcBlockUpdateError::BlockStoreError
            })
            .and_then(|block| filter_block_result_txs(block, slot, params));

        match block_update_result {
            Ok(block_update) => {
                if let Some(block_update) = block_update {
                    context.notifier.notify(
                        RpcResponse::from(RpcNotificationResponse {
                            context: RpcNotificationContext { slot },
                            value: block_update,
                        }),
                        subscription,
                        false,
                    );
                    num_notified += 1;
                    // Resume at the following slot on the next notification.
                    last_unnotified_slot.slot = slot + 1;
                }
            }
            Err(err) => {
                // Do not advance the cursor for this error.
                context.notifier.notify(
                    RpcResponse::from(RpcNotificationResponse {
                        context: RpcNotificationContext { slot },
                        value: RpcBlockUpdate {
                            slot,
                            block: None,
                            err: Some(err),
                        },
                    }),
                    subscription,
                    false,
                );
            }
        }
    }
    num_notified
}

fn retry_block_subscriptions(
    subscriptions: &HashMap<SubscriptionId, Arc<SubscriptionInfo>>,
    commitment: CommitmentConfig,
    slot: Slot,
    context: &BlockNotificationContext,
) {
    subscriptions.par_iter().for_each(|(_, subscription)| {
        let SubscriptionParams::Block(params) = subscription.params() else {
            return;
        };
        if params.commitment != commitment {
            return;
        }
        // A completion event may arrive after this target was already notified.
        if subscription.last_notified_slot.read().unwrap().slot <= slot {
            notify_block_subscription(params, subscription, slot, context);
        }
    });
}

fn filter_account_result(
    result: Option<(AccountSharedData, Slot)>,
    params: &AccountSubscriptionParams,
    last_notified_slot: LastNotifiedSlot,
    bank: Arc<Bank>,
) -> (Option<UiAccount>, LastNotifiedSlot) {
    // If the account is not found, `last_modified_slot` will default to zero and
    // we will notify clients that the account no longer exists if we haven't already
    let last_modified_slot = account_modified_slot(result.as_ref(), params, &bank);
    let (account, _) = result.unwrap_or_default();

    // Compare the write's bank identity too: two versions of a slot can write different values.
    // Once a write leaves the retained ancestry, resend once with no bank ID. This also corrects
    // a discarded value if notifications were delayed until the replacement had been rooted.
    let account = (last_modified_slot != last_notified_slot).then(|| {
        if is_known_spl_token_id(account.owner())
            && params.encoding == UiAccountEncoding::JsonParsed
        {
            get_parsed_token_account(&bank, &params.pubkey, account, None)
        } else {
            encode_ui_account(
                &params.pubkey,
                &account,
                params.encoding,
                None,
                params.data_slice,
            )
        }
    });
    (account, last_modified_slot)
}

fn filter_signature_result(
    result: Option<transaction::Result<()>>,
    _params: &SignatureSubscriptionParams,
    last_notified_slot: LastNotifiedSlot,
    _bank: Arc<Bank>,
) -> (Option<RpcSignatureResult>, LastNotifiedSlot) {
    (
        result.map(|result| {
            RpcSignatureResult::ProcessedSignature(ProcessedSignatureResult {
                err: result.err().map(Into::into),
            })
        }),
        last_notified_slot,
    )
}

fn filter_program_results(
    accounts: Vec<(Pubkey, AccountSharedData)>,
    params: &ProgramSubscriptionParams,
    last_notified_slot: LastNotifiedSlot,
    bank: Arc<Bank>,
) -> (
    impl Iterator<Item = RpcKeyedAccount> + use<>,
    LastNotifiedSlot,
) {
    let accounts_is_empty = accounts.is_empty();
    let encoding = params.encoding;
    let data_slice = params.data_slice;
    let filters = params.filters.clone();
    let keyed_accounts = accounts.into_iter().filter(move |(_, account)| {
        filters
            .iter()
            .all(|filter_type| filter_allows(filter_type, account))
    });
    let accounts = if is_known_spl_token_id(&params.pubkey)
        && params.encoding == UiAccountEncoding::JsonParsed
        && !accounts_is_empty
    {
        let accounts = get_parsed_token_accounts(bank, keyed_accounts);
        Either::Left(accounts)
    } else {
        let accounts = keyed_accounts.map(move |(pubkey, account)| RpcKeyedAccount {
            pubkey: pubkey.to_string(),
            account: encode_ui_account(&pubkey, &account, encoding, None, data_slice),
        });
        Either::Right(accounts)
    };
    (accounts, last_notified_slot)
}

fn filter_logs_results(
    logs: Option<Vec<TransactionLogInfo>>,
    _params: &LogsSubscriptionParams,
    last_notified_slot: LastNotifiedSlot,
    _bank: Arc<Bank>,
) -> (
    impl Iterator<Item = RpcLogsResponse> + use<>,
    LastNotifiedSlot,
) {
    let responses = logs.into_iter().flatten().map(|log| RpcLogsResponse {
        signature: log.signature.to_string(),
        err: log.result.err().map(Into::into),
        logs: log.log_messages,
    });
    (responses, last_notified_slot)
}

fn initial_last_notified_slot(
    params: &SubscriptionParams,
    bank_forks: &RwLock<BankForks>,
    block_commitment_cache: &RwLock<BlockCommitmentCache>,
    optimistically_confirmed_bank: &RwLock<OptimisticallyConfirmedBank>,
) -> Option<LastNotifiedSlot> {
    match params {
        SubscriptionParams::Program(ProgramSubscriptionParams { commitment, .. })
        | SubscriptionParams::Logs(LogsSubscriptionParams { commitment, .. }) => Some(
            if commitment.is_finalized() {
                block_commitment_cache
                    .read()
                    .unwrap()
                    .highest_super_majority_root()
            } else if commitment.is_confirmed() {
                optimistically_confirmed_bank.read().unwrap().bank.slot()
            } else {
                block_commitment_cache.read().unwrap().slot()
            }
            .into(),
        ),
        SubscriptionParams::Account(params) => {
            let commitment_slots = block_commitment_cache.read().unwrap().commitment_slots();
            let bank = if params.commitment.is_confirmed() {
                optimistically_confirmed_bank.read().unwrap().bank.clone()
            } else {
                let slot = if params.commitment.is_finalized() {
                    commitment_slots.highest_super_majority_root
                } else {
                    commitment_slots.slot
                };
                let bank = bank_forks.read().unwrap().get(slot)?;
                if params.commitment.is_processed() && bank.bank_id() != commitment_slots.bank_id {
                    return None;
                }
                bank
            };
            Some(account_modified_slot(
                bank.get_account_modified_slot(&params.pubkey).as_ref(),
                params,
                &bank,
            ))
        }
        _ => None,
    }
}

#[derive(Default)]
struct PubsubNotificationStats {
    since: Option<Instant>,
    notify_slot_count: u64,
    notify_slot_update_count: u64,
    notify_root_count: u64,
    notify_signature_count: u64,
    notification_entry_processing_count: u64,
    notification_entry_processing_time_us: u64,
}

impl PubsubNotificationStats {
    fn maybe_submit(&mut self) {
        const SUBMIT_CADENCE: Duration = RPC_NOTIFICATIONS_METRICS_SUBMISSION_INTERVAL_MS;
        let elapsed = self.since.as_ref().map(Instant::elapsed);
        if elapsed.unwrap_or(Duration::MAX) < SUBMIT_CADENCE {
            return;
        }
        datapoint_info!(
            "pubsub_notification_entries",
            ("notify_slot_count", self.notify_slot_count, i64),
            (
                "notify_slot_update_count",
                self.notify_slot_update_count,
                i64
            ),
            ("notify_root_count", self.notify_root_count, i64),
            ("notify_signature_count", self.notify_signature_count, i64),
            (
                "notification_entry_processing_count",
                self.notification_entry_processing_count,
                i64
            ),
            (
                "notification_entry_processing_time_us",
                self.notification_entry_processing_time_us,
                i64
            ),
        );
        *self = Self {
            since: Some(Instant::now()),
            ..Self::default()
        };
    }
}

pub struct RpcSubscriptions {
    notification_sender: Option<Sender<TimestampedNotificationEntry>>,
    t_cleanup: Option<JoinHandle<()>>,

    exit: Arc<AtomicBool>,
    control: SubscriptionControl,
    bank_forks: Arc<RwLock<BankForks>>,
    notification_banks: Mutex<NotificationBanks>,
}

impl Drop for RpcSubscriptions {
    fn drop(&mut self) {
        self.shutdown().unwrap_or_else(|err| {
            warn!("RPC Notification - shutdown error: {err:?}");
        });
    }
}

impl RpcSubscriptions {
    pub fn new_for_tests(
        exit: Arc<AtomicBool>,
        max_complete_transaction_status_slot: Arc<AtomicU64>,
        bank_forks: Arc<RwLock<BankForks>>,
        block_commitment_cache: Arc<RwLock<BlockCommitmentCache>>,
        optimistically_confirmed_bank: Arc<RwLock<OptimisticallyConfirmedBank>>,
    ) -> Self {
        let ledger_path = get_tmp_ledger_path!();
        let blockstore = Blockstore::open(&ledger_path).unwrap();
        let blockstore = Arc::new(blockstore);

        Self::new_for_tests_with_blockstore(
            exit,
            max_complete_transaction_status_slot,
            blockstore,
            bank_forks,
            block_commitment_cache,
            optimistically_confirmed_bank,
        )
    }

    pub fn new_for_tests_with_blockstore(
        exit: Arc<AtomicBool>,
        max_complete_transaction_status_slot: Arc<AtomicU64>,
        blockstore: Arc<Blockstore>,
        bank_forks: Arc<RwLock<BankForks>>,
        block_commitment_cache: Arc<RwLock<BlockCommitmentCache>>,
        optimistically_confirmed_bank: Arc<RwLock<OptimisticallyConfirmedBank>>,
    ) -> Self {
        let rpc_notifier_ready = Arc::new(AtomicBool::new(false));

        let rpc_subscriptions = Self::new_with_config(
            exit,
            max_complete_transaction_status_slot.clone(),
            max_complete_transaction_status_slot,
            blockstore,
            bank_forks,
            block_commitment_cache,
            optimistically_confirmed_bank,
            &PubSubConfig::default_for_tests(),
            RpcNotificationConfig {
                notifier_ready: Some(rpc_notifier_ready.clone()),
                ..RpcNotificationConfig::default()
            },
        );

        // Ensure RPC notifier is ready to receive notifications before proceeding
        let start_time = Instant::now();
        loop {
            if rpc_notifier_ready.load(Ordering::Relaxed) {
                break;
            } else if (Instant::now() - start_time).as_millis() > 5000 {
                panic!("RPC notifier thread setup took too long");
            }
        }

        rpc_subscriptions
    }

    pub fn new_with_config(
        exit: Arc<AtomicBool>,
        max_complete_transaction_status_slot: Arc<AtomicU64>,
        max_complete_and_rooted_transaction_status_slot: Arc<AtomicU64>,
        blockstore: Arc<Blockstore>,
        bank_forks: Arc<RwLock<BankForks>>,
        block_commitment_cache: Arc<RwLock<BlockCommitmentCache>>,
        optimistically_confirmed_bank: Arc<RwLock<OptimisticallyConfirmedBank>>,
        config: &PubSubConfig,
        notification_config: RpcNotificationConfig,
    ) -> Self {
        let RpcNotificationConfig {
            channel,
            notifier_ready,
        } = notification_config;
        let (notification_sender, notification_receiver) =
            channel.unwrap_or_else(crossbeam_channel::unbounded);

        let subscriptions = SubscriptionsTracker::new(bank_forks.clone());

        // Nothing sends on the broadcast queue without notification threads
        let queue_capacity_items = if config.notification_threads.is_some() {
            config.queue_capacity_items
        } else {
            1
        };
        let (broadcast_sender, _) = broadcast::channel(queue_capacity_items);

        let notifier = RpcNotifier {
            sender: broadcast_sender.clone(),
            recent_items: Mutex::new(RecentItems::new(
                config.queue_capacity_items,
                config.queue_capacity_bytes,
            )),
        };

        let control = SubscriptionControl::new_with_initial_slot(
            config.max_active_subscriptions,
            notification_sender.clone(),
            broadcast_sender,
            {
                let bank_forks = bank_forks.clone();
                let block_commitment_cache = block_commitment_cache.clone();
                let optimistically_confirmed_bank = optimistically_confirmed_bank.clone();
                move |params| {
                    // Capture delta subscriptions' starting slot before queueing them.
                    // Reading it in the worker can skip updates queued after registration
                    // if commitment has advanced while the worker was busy.
                    if matches!(
                        params,
                        SubscriptionParams::Program(_) | SubscriptionParams::Logs(_)
                    ) {
                        initial_last_notified_slot(
                            params,
                            &bank_forks,
                            &block_commitment_cache,
                            &optimistically_confirmed_bank,
                        )
                    } else {
                        None
                    }
                }
            },
        );

        let t_cleanup = config.notification_threads.map(|notification_threads| {
            let exit = exit.clone();
            let bank_forks = bank_forks.clone();
            Builder::new()
                .name("solRpcNotifier".to_string())
                .spawn(move || {
                    let pool = rayon::ThreadPoolBuilder::new()
                        .num_threads(notification_threads.get())
                        .thread_name(|i| format!("solRpcNotify{i:02}"))
                        .build()
                        .unwrap();
                    pool.install(|| {
                        if let Some(notifier_ready) = notifier_ready {
                            notifier_ready.fetch_or(true, Ordering::Relaxed);
                        }
                        Self::process_notifications(
                            exit,
                            max_complete_transaction_status_slot,
                            max_complete_and_rooted_transaction_status_slot,
                            blockstore,
                            notifier,
                            notification_receiver,
                            subscriptions,
                            bank_forks,
                            block_commitment_cache,
                            optimistically_confirmed_bank,
                        )
                    });
                })
                .unwrap()
        });

        Self {
            notification_sender: config.notification_threads.map(|_| notification_sender),
            t_cleanup,
            exit,
            control,
            bank_forks,
            notification_banks: Mutex::new(NotificationBanks::new(config.queue_capacity_bytes)),
        }
    }

    // For tests only...
    pub fn default_with_bank_forks(
        max_complete_transaction_status_slot: Arc<AtomicU64>,
        bank_forks: Arc<RwLock<BankForks>>,
    ) -> Self {
        let ledger_path = get_tmp_ledger_path!();
        let blockstore = Blockstore::open(&ledger_path).unwrap();
        let blockstore = Arc::new(blockstore);
        let optimistically_confirmed_bank =
            OptimisticallyConfirmedBank::locked_from_bank_forks_root(&bank_forks);
        Self::new_with_config(
            Arc::new(AtomicBool::new(false)),
            max_complete_transaction_status_slot.clone(),
            max_complete_transaction_status_slot,
            blockstore,
            bank_forks,
            Arc::new(RwLock::new(BlockCommitmentCache::default())),
            optimistically_confirmed_bank,
            &PubSubConfig::default_for_tests(),
            RpcNotificationConfig::default(),
        )
    }

    pub fn control(&self) -> &SubscriptionControl {
        &self.control
    }

    /// Notify subscribers of changes to any accounts or new signatures since
    /// the bank's last checkpoint.
    pub fn notify_subscribers(&self, commitment_slots: CommitmentSlots) {
        if self.notification_sender.is_none() {
            return;
        }
        let mut banks = self.notification_banks.lock().unwrap();
        let forks = self.bank_forks.read().unwrap();
        let (processed, finalized) = if self.control.has_delta_subscriptions() {
            (
                banks.processed_chain(commitment_slots.slot, commitment_slots.bank_id, &forks),
                banks.chain(commitment_slots.highest_super_majority_root, &forks),
            )
        } else {
            (
                NotificationBankChain::default(),
                NotificationBankChain::default(),
            )
        };
        self.enqueue_notification(NotificationEntry::Bank(
            commitment_slots,
            processed,
            finalized,
        ));
    }

    /// Notify Confirmed commitment-level subscribers of changes to any accounts or new
    /// signatures.
    pub fn notify_gossip_subscribers(&self, slot: Slot) {
        if self.notification_sender.is_none() {
            return;
        }
        let chain = if self.control.has_delta_subscriptions() {
            self.notification_banks
                .lock()
                .unwrap()
                .chain(slot, &self.bank_forks.read().unwrap())
        } else {
            NotificationBankChain::default()
        };
        self.enqueue_notification(NotificationEntry::Gossip(slot, chain));
    }

    /// Preserve newly rooted deltas before accounts cleaning can discard them.
    /// This does not publish finalized notifications. CommitmentService does that
    /// after the blockstore and BankForks roots have advanced.
    pub fn retain_rooted_banks(&self, banks: &[Arc<Bank>]) {
        if self.notification_sender.is_some() && self.control.has_delta_subscriptions() {
            self.notification_banks.lock().unwrap().retain_roots(banks);
        }
    }

    #[cfg(test)]
    fn notify_transaction_history_complete(&self, slot: Slot) {
        self.enqueue_notification(NotificationEntry::TransactionHistoryComplete(slot));
    }

    pub fn notify_slot_update(&self, slot_update: SlotUpdate) {
        self.enqueue_notification(NotificationEntry::SlotUpdate(slot_update));
    }

    pub fn notify_slot(&self, slot: Slot, parent: Slot, root: Slot) {
        self.enqueue_notification(NotificationEntry::Slot(SlotInfo { slot, parent, root }));
        self.enqueue_notification(NotificationEntry::SlotUpdate(SlotUpdate::CreatedBank {
            slot,
            parent,
            timestamp: timestamp(),
        }));
    }

    pub fn notify_signatures_received(&self, slot_signatures: (Slot, Vec<Signature>)) {
        self.enqueue_notification(NotificationEntry::SignaturesReceived(slot_signatures));
    }

    pub fn notify_roots(&self, mut rooted_slots: Vec<Slot>) {
        rooted_slots.sort_unstable();
        rooted_slots.into_iter().for_each(|root| {
            self.enqueue_notification(NotificationEntry::SlotUpdate(SlotUpdate::Root {
                slot: root,
                timestamp: timestamp(),
            }));
            self.enqueue_notification(NotificationEntry::Root(root));
        });
    }

    fn enqueue_notification(&self, notification_entry: NotificationEntry) {
        if let Some(ref notification_sender) = self.notification_sender {
            match notification_sender.send(notification_entry.into()) {
                Ok(()) => (),
                Err(SendError(notification)) => {
                    warn!("Dropped RPC Notification - receiver disconnected : {notification:?}");
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn process_notifications(
        exit: Arc<AtomicBool>,
        max_complete_transaction_status_slot: Arc<AtomicU64>,
        max_complete_and_rooted_transaction_status_slot: Arc<AtomicU64>,
        blockstore: Arc<Blockstore>,
        notifier: RpcNotifier,
        notification_receiver: Receiver<TimestampedNotificationEntry>,
        mut subscriptions: SubscriptionsTracker,
        bank_forks: Arc<RwLock<BankForks>>,
        block_commitment_cache: Arc<RwLock<BlockCommitmentCache>>,
        optimistically_confirmed_bank: Arc<RwLock<OptimisticallyConfirmedBank>>,
    ) {
        let mut stats = PubsubNotificationStats::default();

        loop {
            if exit.load(Ordering::Relaxed) {
                break;
            }
            match notification_receiver.recv_timeout(Duration::from_millis(RECEIVE_DELAY_MILLIS)) {
                Ok(notification_entry) => {
                    let TimestampedNotificationEntry { entry, queued_at } = notification_entry;
                    match entry {
                        NotificationEntry::Subscribed(params, id, initial_slot) => {
                            subscriptions.subscribe(params.clone(), id, || {
                                initial_slot
                                    .or_else(|| {
                                        initial_last_notified_slot(
                                            &params,
                                            &bank_forks,
                                            &block_commitment_cache,
                                            &optimistically_confirmed_bank,
                                        )
                                    })
                                    .unwrap_or_default()
                            });
                        }
                        NotificationEntry::Unsubscribed(params, id) => {
                            subscriptions.unsubscribe(params, id);
                        }
                        NotificationEntry::Slot(slot_info) => {
                            if let Some(sub) = subscriptions
                                .node_progress_watchers()
                                .get(&SubscriptionParams::Slot)
                            {
                                debug!("slot notify: {slot_info:?}");
                                stats.notify_slot_count += 1;
                                notifier.notify(slot_info, sub, false);
                            }
                        }
                        NotificationEntry::SlotUpdate(slot_update) => {
                            if let Some(sub) = subscriptions
                                .node_progress_watchers()
                                .get(&SubscriptionParams::SlotsUpdates)
                            {
                                debug!("slot update notify: {slot_update:?}");
                                stats.notify_slot_update_count += 1;
                                notifier.notify(slot_update, sub, false);
                            }
                        }
                        NotificationEntry::Root(root) => {
                            if let Some(sub) = subscriptions
                                .node_progress_watchers()
                                .get(&SubscriptionParams::Root)
                            {
                                debug!("root notify: {root:?}");
                                stats.notify_root_count += 1;
                                notifier.notify(root, sub, false);
                            }
                        }
                        NotificationEntry::Bank(commitment_slots, processed, finalized) => {
                            const SOURCE: &str = "bank";
                            RpcSubscriptions::notify_watchers(
                                max_complete_transaction_status_slot.clone(),
                                max_complete_and_rooted_transaction_status_slot.clone(),
                                subscriptions.commitment_watchers(),
                                &bank_forks,
                                &blockstore,
                                &commitment_slots,
                                &processed,
                                &finalized,
                                &notifier,
                                SOURCE,
                            );
                        }
                        NotificationEntry::Gossip(slot, chain) => {
                            let commitment_slots = CommitmentSlots {
                                highest_confirmed_slot: slot,
                                ..CommitmentSlots::default()
                            };
                            const SOURCE: &str = "gossip";
                            RpcSubscriptions::notify_watchers(
                                max_complete_transaction_status_slot.clone(),
                                max_complete_and_rooted_transaction_status_slot.clone(),
                                subscriptions.gossip_watchers(),
                                &bank_forks,
                                &blockstore,
                                &commitment_slots,
                                &chain,
                                &chain,
                                &notifier,
                                SOURCE,
                            );
                        }
                        NotificationEntry::TransactionHistoryComplete(slot) => {
                            debug!("transaction history complete through slot {slot}");
                            let alpenglow_enabled = bank_forks
                                .read()
                                .unwrap()
                                .migration_status()
                                .is_alpenglow_enabled();
                            let block_notification_context = BlockNotificationContext {
                                bank_forks: &bank_forks,
                                blockstore: &blockstore,
                                alpenglow_enabled,
                                max_complete_transaction_status_slot:
                                    &max_complete_transaction_status_slot,
                                max_complete_and_rooted_transaction_status_slot:
                                    &max_complete_and_rooted_transaction_status_slot,
                                notifier: &notifier,
                            };
                            let highest_super_majority_root = block_commitment_cache
                                .read()
                                .unwrap()
                                .highest_super_majority_root();
                            retry_block_subscriptions(
                                subscriptions.commitment_watchers(),
                                CommitmentConfig::finalized(),
                                highest_super_majority_root,
                                &block_notification_context,
                            );

                            if alpenglow_enabled {
                                let highest_confirmed_slot =
                                    optimistically_confirmed_bank.read().unwrap().bank.slot();
                                retry_block_subscriptions(
                                    subscriptions.gossip_watchers(),
                                    CommitmentConfig::confirmed(),
                                    highest_confirmed_slot,
                                    &block_notification_context,
                                );
                            }
                        }
                        NotificationEntry::SignaturesReceived((slot, slot_signatures)) => {
                            for slot_signature in &slot_signatures {
                                if let Some(subs) = subscriptions.by_signature().get(slot_signature)
                                {
                                    for subscription in subs.values() {
                                        if let SubscriptionParams::Signature(params) =
                                            subscription.params()
                                        {
                                            if params.enable_received_notification {
                                                stats.notify_signature_count += 1;
                                                notifier.notify(
                                                    RpcResponse::from(RpcNotificationResponse {
                                                        context: RpcNotificationContext { slot },
                                                        value: RpcSignatureResult::ReceivedSignature(
                                                            ReceivedSignatureResult::ReceivedSignature,
                                                        ),
                                                    }),
                                                    subscription,
                                                    false,
                                                );
                                            }
                                        } else {
                                            error!("invalid params type in visit_by_signature");
                                        }
                                    }
                                }
                            }
                        }
                    }
                    stats.notification_entry_processing_time_us +=
                        queued_at.elapsed().as_micros() as u64;
                    stats.notification_entry_processing_count += 1;
                }
                Err(RecvTimeoutError::Timeout) => {
                    // not a problem - try reading again
                }
                Err(RecvTimeoutError::Disconnected) => {
                    warn!("RPC Notification thread - sender disconnected");
                    break;
                }
            }
            stats.maybe_submit();
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn notify_watchers(
        max_complete_transaction_status_slot: Arc<AtomicU64>,
        max_complete_and_rooted_transaction_status_slot: Arc<AtomicU64>,
        subscriptions: &HashMap<SubscriptionId, Arc<SubscriptionInfo>>,
        bank_forks: &RwLock<BankForks>,
        blockstore: &Blockstore,
        commitment_slots: &CommitmentSlots,
        processed_banks: &NotificationBankChain,
        finalized_banks: &NotificationBankChain,
        notifier: &RpcNotifier,
        source: &'static str,
    ) {
        let mut total_time = Measure::start("notify_watchers");

        let num_accounts_found = AtomicUsize::new(0);
        let num_accounts_notified = AtomicUsize::new(0);

        let num_blocks_found = AtomicUsize::new(0);
        let num_blocks_notified = AtomicUsize::new(0);

        let num_logs_found = AtomicUsize::new(0);
        let num_logs_notified = AtomicUsize::new(0);

        let num_programs_found = AtomicUsize::new(0);
        let num_programs_notified = AtomicUsize::new(0);

        let num_signatures_found = AtomicUsize::new(0);
        let num_signatures_notified = AtomicUsize::new(0);

        let alpenglow_enabled = bank_forks
            .read()
            .unwrap()
            .migration_status()
            .is_alpenglow_enabled();
        let block_notification_context = BlockNotificationContext {
            bank_forks,
            blockstore,
            alpenglow_enabled,
            max_complete_transaction_status_slot: &max_complete_transaction_status_slot,
            max_complete_and_rooted_transaction_status_slot:
                &max_complete_and_rooted_transaction_status_slot,
            notifier,
        };
        let subscriptions = subscriptions.into_par_iter();
        subscriptions.for_each(|(_id, subscription)| {
            let slot = if let Some(commitment) = subscription.commitment() {
                if commitment.is_finalized() {
                    Some(commitment_slots.highest_super_majority_root)
                } else if commitment.is_confirmed() {
                    Some(commitment_slots.highest_confirmed_slot)
                } else {
                    Some(commitment_slots.slot)
                }
            } else {
                error!("missing commitment in notify_watchers");
                None
            };
            let bank = slot
                .and_then(|slot| bank_forks.read().unwrap().get(slot))
                .filter(|bank| {
                    subscription
                        .commitment()
                        .is_none_or(|commitment| !commitment.is_processed())
                        || bank.bank_id() == commitment_slots.bank_id
                });
            match subscription.params() {
                SubscriptionParams::Account(params) => {
                    num_accounts_found.fetch_add(1, Ordering::Relaxed);
                    if let Some(bank) = bank {
                        let notified = check_commitment_and_notify(
                            params,
                            subscription,
                            bank,
                            |bank, params| bank.get_account_modified_slot(&params.pubkey),
                            filter_account_result,
                            notifier,
                            false,
                        );

                        if notified {
                            num_accounts_notified.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
                SubscriptionParams::Block(params) => {
                    num_blocks_found.fetch_add(1, Ordering::Relaxed);
                    if let Some(slot) = slot {
                        let num_notified = notify_block_subscription(
                            params,
                            subscription,
                            slot,
                            &block_notification_context,
                        );
                        num_blocks_notified.fetch_add(num_notified, Ordering::Relaxed);
                    }
                }
                SubscriptionParams::Logs(params) => {
                    num_logs_found.fetch_add(1, Ordering::Relaxed);
                    if slot.is_some() {
                        let notified = notify_bank_deltas(
                            params,
                            subscription,
                            if params.commitment.is_finalized() {
                                finalized_banks
                            } else {
                                processed_banks
                            },
                            get_transaction_logs,
                            filter_logs_results,
                            notifier,
                        );

                        if notified {
                            num_logs_notified.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
                SubscriptionParams::Program(params) => {
                    num_programs_found.fetch_add(1, Ordering::Relaxed);
                    if slot.is_some() {
                        let notified = notify_bank_deltas(
                            params,
                            subscription,
                            if params.commitment.is_finalized() {
                                finalized_banks
                            } else {
                                processed_banks
                            },
                            |snapshot, params| snapshot.program_accounts(&params.pubkey),
                            filter_program_results,
                            notifier,
                        );

                        if notified {
                            num_programs_notified.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
                SubscriptionParams::Signature(params) => {
                    num_signatures_found.fetch_add(1, Ordering::Relaxed);
                    if let Some(bank) = bank {
                        let notified = check_commitment_and_notify(
                            params,
                            subscription,
                            bank,
                            |bank, params| {
                                bank.get_signature_status_processed_since_parent(&params.signature)
                            },
                            filter_signature_result,
                            notifier,
                            true, // Unsubscribe.
                        );

                        if notified {
                            num_signatures_notified.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
                _ => error!("wrong subscription type in alps map"),
            }
        });

        total_time.stop();

        let total_notified = num_accounts_notified.load(Ordering::Relaxed)
            + num_logs_notified.load(Ordering::Relaxed)
            + num_programs_notified.load(Ordering::Relaxed)
            + num_signatures_notified.load(Ordering::Relaxed);
        let total_ms = total_time.as_ms();
        if total_notified > 0 || total_ms > 10 {
            debug!(
                "notified({}): accounts: {} / {} logs: {} / {} programs: {} / {} signatures: {} / \
                 {}",
                source,
                num_accounts_found.load(Ordering::Relaxed),
                num_accounts_notified.load(Ordering::Relaxed),
                num_logs_found.load(Ordering::Relaxed),
                num_logs_notified.load(Ordering::Relaxed),
                num_programs_found.load(Ordering::Relaxed),
                num_programs_notified.load(Ordering::Relaxed),
                num_signatures_found.load(Ordering::Relaxed),
                num_signatures_notified.load(Ordering::Relaxed),
            );
            datapoint_info!(
                "rpc_subscriptions",
                ("source", source, String),
                (
                    "num_account_subscriptions",
                    num_accounts_found.load(Ordering::Relaxed),
                    i64
                ),
                (
                    "num_account_pubkeys_notified",
                    num_accounts_notified.load(Ordering::Relaxed),
                    i64
                ),
                (
                    "num_logs_subscriptions",
                    num_logs_found.load(Ordering::Relaxed),
                    i64
                ),
                (
                    "num_logs_notified",
                    num_logs_notified.load(Ordering::Relaxed),
                    i64
                ),
                (
                    "num_program_subscriptions",
                    num_programs_found.load(Ordering::Relaxed),
                    i64
                ),
                (
                    "num_programs_notified",
                    num_programs_notified.load(Ordering::Relaxed),
                    i64
                ),
                (
                    "num_signature_subscriptions",
                    num_signatures_found.load(Ordering::Relaxed),
                    i64
                ),
                (
                    "num_signatures_notified",
                    num_signatures_notified.load(Ordering::Relaxed),
                    i64
                ),
                ("notifications_time", total_time.as_us() as i64, i64),
            );
        }
    }

    fn shutdown(&mut self) -> std::thread::Result<()> {
        if self.t_cleanup.is_some() {
            info!("RPC Notification thread - shutting down");
            self.exit.store(true, Ordering::Relaxed);
            let x = self.t_cleanup.take().unwrap().join();
            info!("RPC Notification thread - shut down.");
            x
        } else {
            warn!("RPC Notification thread - already shut down.");
            Ok(())
        }
    }

    #[cfg(test)]
    fn total(&self) -> usize {
        self.control.total()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use {
        super::*,
        crate::{
            optimistically_confirmed_bank_tracker::{
                BankNotification, OptimisticallyConfirmedBank, OptimisticallyConfirmedBankTracker,
            },
            rpc::{create_test_transaction_entries, populate_blockstore_for_tests},
            rpc_pubsub::RpcSolPubSubInternal,
            rpc_pubsub_service,
        },
        serial_test::serial,
        solana_hash::Hash,
        solana_keypair::Keypair,
        solana_ledger::get_tmp_ledger_path_auto_delete,
        solana_message::Message,
        solana_rpc_client_api::config::{
            RpcAccountInfoConfig, RpcBlockSubscribeConfig, RpcBlockSubscribeFilter,
            RpcProgramAccountsConfig, RpcSignatureSubscribeConfig, RpcTransactionLogsConfig,
            RpcTransactionLogsFilter,
        },
        solana_runtime::{
            bank::SlotLeader,
            commitment::BlockCommitment,
            genesis_utils::{GenesisConfigInfo, create_genesis_config},
            prioritization_fee_cache::PrioritizationFeeCache,
        },
        solana_signer::Signer,
        solana_stake_interface as stake,
        solana_system_interface::{instruction as system_instruction, program as system_program},
        solana_system_transaction as system_transaction,
        solana_transaction::Transaction,
        solana_transaction_status::{TransactionDetails, UiTransactionEncoding},
        std::{collections::HashSet, sync::atomic::AtomicU64},
    };

    #[test]
    fn test_notification_entry_debug_slots() {
        let bank = NotificationEntry::Bank(
            CommitmentSlots {
                slot: 7,
                ..CommitmentSlots::default()
            },
            NotificationBankChain::default(),
            NotificationBankChain::default(),
        );
        assert_eq!(format!("{bank:?}"), "Bank({slot: 7})");
        let gossip = NotificationEntry::Gossip(11, NotificationBankChain::default());
        assert_eq!(format!("{gossip:?}"), "Gossip(11)");
    }

    #[test]
    fn test_disabled_notifications_do_not_lock_banks() {
        let genesis = create_genesis_config(1_000_000).genesis_config;
        let bank_forks = BankForks::new_rw_arc(Bank::new_for_tests(&genesis));
        let ledger = get_tmp_ledger_path_auto_delete!();
        let blockstore = Arc::new(Blockstore::open(ledger.path()).unwrap());
        let (sender, receiver) = crossbeam_channel::unbounded();
        let subscriptions = Arc::new(RpcSubscriptions::new_with_config(
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicU64::default()),
            Arc::new(AtomicU64::default()),
            blockstore,
            bank_forks.clone(),
            Arc::new(RwLock::new(BlockCommitmentCache::default())),
            OptimisticallyConfirmedBank::locked_from_bank_forks_root(&bank_forks),
            &PubSubConfig {
                notification_threads: None,
                ..PubSubConfig::default_for_tests()
            },
            RpcNotificationConfig {
                channel: Some((sender, receiver.clone())),
                ..RpcNotificationConfig::default()
            },
        ));
        let _token = subscriptions
            .control()
            .subscribe(SubscriptionParams::Logs(LogsSubscriptionParams {
                kind: LogsSubscriptionKind::All,
                commitment: CommitmentConfig::processed(),
            }))
            .unwrap();
        assert!(subscriptions.control().has_delta_subscriptions());
        assert!(matches!(
            receiver.try_recv().unwrap().entry,
            NotificationEntry::Subscribed(..)
        ));

        // Disabled notifications must return even while bank state is locked.
        let banks_guard = subscriptions.notification_banks.lock().unwrap();
        let forks_guard = bank_forks.write().unwrap();
        let (done_sender, done_receiver) = crossbeam_channel::bounded(1);
        let worker = std::thread::spawn({
            let subscriptions = subscriptions.clone();
            move || {
                subscriptions.notify_subscribers(CommitmentSlots::default());
                subscriptions.notify_gossip_subscribers(0);
                done_sender.send(()).unwrap();
            }
        });
        let completed_without_locks = done_receiver.recv_timeout(Duration::from_secs(5));
        drop(forks_guard);
        drop(banks_guard);
        worker.join().unwrap();
        assert!(completed_without_locks.is_ok());
        assert!(receiver.is_empty());
    }

    #[test]
    fn test_bank_delta_history_gaps_report_lag() {
        for gap_at_start in [true, false] {
            let genesis = create_genesis_config(1_000_000).genesis_config;
            let forks = BankForks::new_rw_arc(Bank::new_for_tests(&genesis));
            let owner = Pubkey::new_unique();
            let address = Pubkey::new_unique();
            let params = ProgramSubscriptionParams {
                pubkey: owner,
                encoding: UiAccountEncoding::Base64,
                data_slice: None,
                filters: Vec::new(),
                with_context: true,
                commitment: CommitmentConfig::processed(),
            };
            let id = SubscriptionId::from(0);
            let mut tracker = SubscriptionsTracker::new(forks.clone());
            tracker.subscribe(SubscriptionParams::Program(params.clone()), id, || 0.into());
            let subscription = &tracker.commitment_watchers()[&id];
            let (sender, mut receiver) = broadcast::channel(8);
            let notifier = RpcNotifier {
                sender,
                recent_items: Mutex::new(RecentItems::new(8, 1024 * 1024)),
            };
            let mut parent = forks.read().unwrap().root_bank();
            for slot in 1..=3 {
                let bank = Bank::new_from_parent(parent, SlotLeader::default(), slot);
                bank.store_account(&address, &AccountSharedData::empty(slot, &owner));
                bank.freeze();
                parent = forks
                    .write()
                    .unwrap()
                    .insert(bank)
                    .clone_without_scheduler();
            }
            let mut retained = NotificationBanks::new(usize::MAX);
            let mut chain = retained.chain(3, &forks.read().unwrap());
            chain.banks.retain(|reference| {
                if gap_at_start {
                    reference.slot >= 2
                } else {
                    reference.slot != 2
                }
            });
            let notified = notify_bank_deltas(
                &params,
                subscription,
                &chain,
                |snapshot, params| snapshot.program_accounts(&params.pubkey),
                filter_program_results,
                &notifier,
            );
            assert_eq!(notified, !gap_at_start);
            if !gap_at_start {
                let notification = receiver.try_recv().unwrap();
                let json: serde_json::Value =
                    serde_json::from_str(&notification.json.upgrade().unwrap()).unwrap();
                assert_eq!(json["params"]["result"]["context"]["slot"], 1);
            }
            let lagged = receiver.try_recv().unwrap();
            assert_eq!(lagged.subscription_id, id);
            assert!(lagged.json.upgrade().is_none());
            assert!(receiver.try_recv().is_err());
            assert!(
                !subscription
                    .notified_banks
                    .read()
                    .unwrap()
                    .contains_key(&parent.bank_id())
            );
            assert_eq!(subscription.last_notified_slot.read().unwrap().slot, 0);
        }
    }

    #[test]
    fn test_bank_delta_deduplication_stays_bounded_across_replacements() {
        let genesis = create_genesis_config(1_000_000).genesis_config;
        let forks = BankForks::new_rw_arc(Bank::new_for_tests(&genesis));
        let root = forks.read().unwrap().root_bank();
        let owner = Pubkey::new_unique();
        let address = Pubkey::new_unique();
        let params = ProgramSubscriptionParams {
            pubkey: owner,
            encoding: UiAccountEncoding::Base64,
            data_slice: None,
            filters: Vec::new(),
            with_context: true,
            commitment: CommitmentConfig::processed(),
        };
        let id = SubscriptionId::from(0);
        let mut tracker = SubscriptionsTracker::new(forks.clone());
        tracker.subscribe(SubscriptionParams::Program(params.clone()), id, || 0.into());
        let subscription = &tracker.commitment_watchers()[&id];
        let (sender, mut receiver) = broadcast::channel(8);
        let notifier = RpcNotifier {
            sender,
            recent_items: Mutex::new(RecentItems::new(8, 1024 * 1024)),
        };
        let mut retained = NotificationBanks::new(usize::MAX);
        let mut first_id = None;
        for round in 0..=MAX_NOTIFICATION_BANKS {
            let bank = Bank::new_from_parent(root.clone(), SlotLeader::default(), 1);
            bank.store_account(
                &address,
                &AccountSharedData::empty(round as u64 + 1, &owner),
            );
            bank.freeze();
            let bank_id = bank.bank_id();
            first_id.get_or_insert(bank_id);
            forks.write().unwrap().insert(bank);
            let chain = retained.chain(1, &forks.read().unwrap());
            for expected in [true, false] {
                assert_eq!(
                    notify_bank_deltas(
                        &params,
                        subscription,
                        &chain,
                        |snapshot, params| snapshot.program_accounts(&params.pubkey),
                        filter_program_results,
                        &notifier
                    ),
                    expected
                );
                if expected {
                    let notification = receiver.try_recv().unwrap();
                    let json: serde_json::Value =
                        serde_json::from_str(&notification.json.upgrade().unwrap()).unwrap();
                    assert_eq!(
                        json["params"]["result"]["value"]["account"]["lamports"],
                        round as u64 + 1
                    );
                }
                assert!(receiver.try_recv().is_err());
            }
            let seen = subscription.notified_banks.read().unwrap();
            assert!(seen.len() <= MAX_NOTIFICATION_BANKS);
            assert!(seen.contains_key(&bank_id));
            drop(seen);
            forks.write().unwrap().clear_bank(1, false);
        }
        let seen = subscription.notified_banks.read().unwrap();
        assert_eq!(seen.len(), MAX_NOTIFICATION_BANKS);
        assert!(!seen.contains_key(&first_id.unwrap()));
    }

    #[test]
    #[serial]
    fn test_pubsub_delivers_skipped_commitment_deltas() {
        for commitment in [
            CommitmentConfig::processed(),
            CommitmentConfig::confirmed(),
            CommitmentConfig::finalized(),
        ] {
            for skip in [false, true] {
                let GenesisConfigInfo {
                    genesis_config,
                    mint_keypair,
                    ..
                } = create_genesis_config(1_000_000);
                let bank_forks = BankForks::new_rw_arc(Bank::new_for_tests(&genesis_config));
                let subscriptions = Arc::new(RpcSubscriptions::new_for_tests(
                    Arc::new(AtomicBool::new(false)),
                    Arc::new(AtomicU64::default()),
                    bank_forks.clone(),
                    Arc::new(RwLock::new(BlockCommitmentCache::new_for_tests())),
                    OptimisticallyConfirmedBank::locked_from_bank_forks_root(&bank_forks),
                ));
                let (rpc, mut receiver) = rpc_pubsub_service::test_connection(&subscriptions);
                let account = Keypair::new();
                let owner = Pubkey::new_unique();
                rpc.program_subscribe(
                    owner.to_string(),
                    Some(RpcProgramAccountsConfig {
                        account_config: RpcAccountInfoConfig {
                            commitment: Some(commitment),
                            ..Default::default()
                        },
                        ..Default::default()
                    }),
                )
                .unwrap();
                rpc.account_subscribe(
                    account.pubkey().to_string(),
                    Some(RpcAccountInfoConfig {
                        commitment: Some(commitment),
                        ..Default::default()
                    }),
                )
                .unwrap();
                rpc.logs_subscribe(
                    RpcTransactionLogsFilter::Mentions(vec![account.pubkey().to_string()]),
                    Some(RpcTransactionLogsConfig {
                        commitment: Some(commitment),
                    }),
                )
                .unwrap();
                rpc.block_until_processed(&subscriptions);
                let bank0 = bank_forks.read().unwrap().get(0).unwrap();
                let bank1 = Bank::new_from_parent(bank0, SlotLeader::default(), 1);
                bank_forks.write().unwrap().insert(bank1);
                let bank1 = bank_forks.read().unwrap().get(1).unwrap();
                let tx = system_transaction::create_account(
                    &mint_keypair,
                    &account,
                    bank1.last_blockhash(),
                    1,
                    16,
                    &owner,
                );
                bank1.process_transaction_with_metadata(tx.clone()).unwrap();
                assert_eq!(
                    bank1
                        .get_program_accounts_modified_since_parent(&owner)
                        .len(),
                    1
                );
                assert_eq!(
                    bank1
                        .get_transaction_logs(Some(&account.pubkey()))
                        .unwrap()
                        .len(),
                    1
                );
                let notify = |slot| {
                    if commitment.is_confirmed() {
                        subscriptions.notify_gossip_subscribers(slot);
                    } else {
                        let bank_id = bank_forks.read().unwrap().get(slot).unwrap().bank_id();
                        subscriptions.notify_subscribers(CommitmentSlots {
                            slot,
                            bank_id,
                            root: slot,
                            highest_confirmed_slot: slot,
                            highest_super_majority_root: slot,
                        });
                    }
                };
                bank1.freeze();
                if !skip {
                    notify(1);
                }
                let bank2 = Bank::new_from_parent(bank1.clone(), SlotLeader::default(), 2);
                bank_forks.write().unwrap().insert(bank2);
                if commitment.is_finalized() {
                    bank_forks.read().unwrap().get(2).unwrap().freeze();
                    let bank2 = bank_forks.read().unwrap().get(2).unwrap();
                    subscriptions.retain_rooted_banks(&[bank1.clone(), bank2]);
                    bank_forks.write().unwrap().set_root(2, None, None);
                }
                assert!(
                    bank_forks
                        .read()
                        .unwrap()
                        .get(2)
                        .unwrap()
                        .get_account(&account.pubkey())
                        .is_some(),
                    "account vanished: {commitment:?}"
                );
                notify(2);
                notify(2);
                rpc.block_until_processed(&subscriptions);
                let mut methods = Vec::new();
                while let Ok(raw) = receiver.recv_timeout(Duration::from_millis(30)) {
                    let value: serde_json::Value = serde_json::from_str(&raw).unwrap();
                    if value["method"] != "accountNotification" {
                        assert_eq!(value["params"]["result"]["context"]["slot"], 1);
                    }
                    methods.push(value["method"].as_str().unwrap().to_string());
                }
                methods.sort();
                assert_eq!(
                    methods
                        .iter()
                        .filter(|m| m.as_str() == "accountNotification")
                        .count(),
                    1
                );
                for method in ["programNotification", "logsNotification"] {
                    assert_eq!(methods.iter().filter(|m| m.as_str() == method).count(), 1);
                }
            }
        }
    }

    #[test]
    #[serial]
    fn test_program_notifications_follow_bank_identity() {
        let genesis = create_genesis_config(1_000_000).genesis_config;
        let forks = BankForks::new_rw_arc(Bank::new_for_tests(&genesis));
        let subscriptions = Arc::new(RpcSubscriptions::default_with_bank_forks(
            Arc::new(AtomicU64::default()),
            forks.clone(),
        ));
        let (rpc, mut receiver) = rpc_pubsub_service::test_connection(&subscriptions);
        let owner = Pubkey::new_unique();
        let address = Pubkey::new_unique();
        rpc.program_subscribe(
            owner.to_string(),
            Some(RpcProgramAccountsConfig {
                account_config: RpcAccountInfoConfig {
                    commitment: Some(CommitmentConfig::processed()),
                    ..Default::default()
                },
                ..Default::default()
            }),
        )
        .unwrap();
        rpc.block_until_processed(&subscriptions);
        // Switch forks, then replay a different bank at an already notified slot.
        for (slot, balance) in [(1, 10), (2, 20), (1, 30)] {
            let parent = forks.read().unwrap().get(0).unwrap();
            let bank = Bank::new_from_parent(parent, SlotLeader::default(), slot);
            bank.store_account(&address, &AccountSharedData::empty(balance, &owner));
            bank.freeze();
            forks.write().unwrap().remove(slot);
            forks.write().unwrap().insert(bank);
            let bank_id = forks.read().unwrap().get(slot).unwrap().bank_id();
            subscriptions.notify_subscribers(CommitmentSlots {
                slot,
                bank_id,
                ..CommitmentSlots::default()
            });
            let notification: serde_json::Value = serde_json::from_str(&receiver.recv()).unwrap();
            assert_eq!(notification["params"]["result"]["context"]["slot"], slot);
            assert_eq!(
                notification["params"]["result"]["value"]["account"]["lamports"],
                balance
            );
            let bank_id = forks.read().unwrap().get(slot).unwrap().bank_id();
            subscriptions.notify_subscribers(CommitmentSlots {
                slot,
                bank_id,
                ..CommitmentSlots::default()
            });
            rpc.block_until_processed(&subscriptions);
            assert!(receiver.recv_timeout(Duration::from_millis(30)).is_err());
        }
    }

    #[test]
    #[serial]
    fn test_program_subscription_does_not_replay_old_ancestors() {
        let genesis = create_genesis_config(1_000_000).genesis_config;
        let forks = BankForks::new_rw_arc(Bank::new_for_tests(&genesis));
        let owner = Pubkey::new_unique();
        let address = Pubkey::new_unique();
        for slot in 1..=2 {
            let parent = forks.read().unwrap().get(slot - 1).unwrap();
            let bank = Bank::new_from_parent(parent, SlotLeader::default(), slot);
            bank.store_account(&address, &AccountSharedData::empty(slot, &owner));
            bank.freeze();
            forks.write().unwrap().insert(bank);
        }
        let subscriptions = Arc::new(RpcSubscriptions::new_for_tests(
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicU64::default()),
            forks.clone(),
            Arc::new(RwLock::new(BlockCommitmentCache::new_for_tests_with_slots(
                2, 0,
            ))),
            OptimisticallyConfirmedBank::locked_from_bank_forks_root(&forks),
        ));
        let (rpc, mut receiver) = rpc_pubsub_service::test_connection(&subscriptions);
        rpc.program_subscribe(
            owner.to_string(),
            Some(RpcProgramAccountsConfig {
                account_config: RpcAccountInfoConfig {
                    commitment: Some(CommitmentConfig::processed()),
                    ..Default::default()
                },
                ..Default::default()
            }),
        )
        .unwrap();
        rpc.block_until_processed(&subscriptions);
        for slot in 3..=4 {
            let parent = forks.read().unwrap().get(slot - 1).unwrap();
            let bank = Bank::new_from_parent(parent, SlotLeader::default(), slot);
            if slot == 4 {
                bank.store_account(&address, &AccountSharedData::empty(4, &owner));
            }
            bank.freeze();
            forks.write().unwrap().insert(bank);
            let bank_id = forks.read().unwrap().get(slot).unwrap().bank_id();
            subscriptions.notify_subscribers(CommitmentSlots {
                slot,
                bank_id,
                ..CommitmentSlots::default()
            });
            rpc.block_until_processed(&subscriptions);
            if slot == 4 {
                let notification: serde_json::Value =
                    serde_json::from_str(&receiver.recv()).unwrap();
                assert_eq!(notification["params"]["result"]["context"]["slot"], 4);
            }
            assert!(receiver.recv_timeout(Duration::from_millis(30)).is_err());
        }
    }

    #[test]
    #[serial]
    fn test_pubsub_reports_expired_bank_deltas() {
        for expire in [true, false] {
            let genesis = create_genesis_config(1_000_000).genesis_config;
            let forks = BankForks::new_rw_arc(Bank::new_for_tests(&genesis));
            let subscriptions = Arc::new(RpcSubscriptions::default_with_bank_forks(
                Arc::new(AtomicU64::default()),
                forks.clone(),
            ));
            if expire {
                *subscriptions.notification_banks.lock().unwrap() = NotificationBanks::new(0);
            }
            let (rpc, _receiver) = rpc_pubsub_service::test_connection(&subscriptions);
            let mut raw = subscriptions.control().broadcast_receiver();
            let owner = Pubkey::new_unique();
            let id = rpc
                .program_subscribe(
                    owner.to_string(),
                    Some(RpcProgramAccountsConfig {
                        account_config: RpcAccountInfoConfig {
                            commitment: Some(CommitmentConfig::confirmed()),
                            ..Default::default()
                        },
                        ..Default::default()
                    }),
                )
                .unwrap();
            rpc.block_until_processed(&subscriptions);
            let parent = forks.read().unwrap().get(0).unwrap();
            let bank = Bank::new_from_parent(parent, SlotLeader::default(), 1);
            bank.store_account(&Pubkey::new_unique(), &AccountSharedData::empty(1, &owner));
            bank.freeze();
            forks.write().unwrap().insert(bank);
            if !expire {
                forks.write().unwrap().remove(1);
            }
            subscriptions.notify_gossip_subscribers(1);
            rpc.block_until_processed(&subscriptions);
            let mut expired = false;
            while let Ok(notification) = raw.try_recv() {
                if notification.subscription_id == id {
                    assert!(notification.json.upgrade().is_none());
                    expired = true;
                }
            }
            assert!(expired);
        }
    }

    fn test_notification_chains(
        slots: &CommitmentSlots,
        forks: &RwLock<BankForks>,
        retained: &Mutex<NotificationBanks>,
    ) -> (NotificationBankChain, NotificationBankChain) {
        let mut retained = retained.lock().unwrap();
        let forks = forks.read().unwrap();
        (
            retained.processed_chain(slots.slot, slots.bank_id, &forks),
            retained.chain(slots.highest_super_majority_root, &forks),
        )
    }

    #[test]
    fn test_processed_account_replacement_and_delayed_descendant() {
        for root_before_notification in [false, true] {
            let genesis = create_genesis_config(1_000_000_000);
            let account = Pubkey::new_unique();
            let owner = Pubkey::new_unique();
            let root = Bank::new_for_tests(&genesis.genesis_config);
            root.store_account(&account, &AccountSharedData::empty(10, &owner));
            let forks = BankForks::new_rw_arc(root);
            let root = forks.read().unwrap().root_bank();
            root.freeze();
            let cache = RwLock::new(BlockCommitmentCache::default());
            let confirmed = RwLock::new(OptimisticallyConfirmedBank { bank: root.clone() });
            let params = AccountSubscriptionParams {
                pubkey: account,
                encoding: UiAccountEncoding::Base64,
                data_slice: None,
                commitment: CommitmentConfig::processed(),
            };
            let subscription = SubscriptionParams::Account(params.clone());
            let mut tracker = SubscriptionsTracker::new(forks.clone());
            tracker.subscribe(subscription.clone(), 0.into(), || {
                initial_last_notified_slot(&subscription, &forks, &cache, &confirmed).unwrap()
            });
            let (sender, mut receiver) = broadcast::channel(16);
            let notifier = RpcNotifier {
                sender,
                recent_items: Mutex::new(RecentItems::new(16, 1_000_000)),
            };
            let ledger = get_tmp_ledger_path_auto_delete!();
            let blockstore = Blockstore::open(ledger.path()).unwrap();
            let retained = Mutex::new(NotificationBanks::new(usize::MAX));
            let notify = |slots: &CommitmentSlots| {
                let (processed, finalized) = test_notification_chains(slots, &forks, &retained);
                RpcSubscriptions::notify_watchers(
                    Arc::new(AtomicU64::default()),
                    Arc::new(AtomicU64::default()),
                    tracker.commitment_watchers(),
                    &forks,
                    &blockstore,
                    slots,
                    &processed,
                    &finalized,
                    &notifier,
                    "test",
                );
            };
            let original = forks
                .write()
                .unwrap()
                .insert(Bank::new_from_parent(root.clone(), *root.leader(), 1))
                .clone_without_scheduler();
            original.store_account(&account, &AccountSharedData::empty(20, &owner));
            original.freeze();
            cache.write().unwrap().set_slot(1, original.bank_id());
            let queued = cache.read().unwrap().commitment_slots();
            notify(&queued);
            let value: serde_json::Value =
                serde_json::from_str(&receiver.try_recv().unwrap().json.upgrade().unwrap())
                    .unwrap();
            assert_eq!(value["params"]["result"]["value"]["lamports"], 20);
            notify(&queued);
            assert!(receiver.try_recv().is_err());

            forks.write().unwrap().dump_slots([1].iter(), false);
            notify(&queued);
            assert!(receiver.try_recv().is_err());
            assert!(
                initial_last_notified_slot(&subscription, &forks, &cache, &confirmed).is_none()
            );
            let replacement = forks
                .write()
                .unwrap()
                .insert(Bank::new_from_parent(root.clone(), *root.leader(), 1))
                .clone_without_scheduler();
            replacement.store_account(&account, &AccountSharedData::empty(30, &owner));
            assert_ne!(original.bank_id(), replacement.bank_id());
            notify(&queued);
            assert!(receiver.try_recv().is_err());
            assert!(
                initial_last_notified_slot(&subscription, &forks, &cache, &confirmed).is_none()
            );
            replacement.freeze();
            let child = forks
                .write()
                .unwrap()
                .insert(Bank::new_from_parent(replacement, *root.leader(), 2))
                .clone_without_scheduler();
            child.freeze();
            let bank = if root_before_notification {
                forks.write().unwrap().set_root(child.slot(), None, None);
                let bank = forks
                    .write()
                    .unwrap()
                    .insert(Bank::new_from_parent(child, *root.leader(), 3))
                    .clone_without_scheduler();
                bank.freeze();
                assert_eq!(bank.ancestors.bank_id(1), None);
                bank
            } else {
                child
            };
            cache.write().unwrap().set_slot(bank.slot(), bank.bank_id());
            // A newer cache cannot make an old queued notification refer to the replacement.
            notify(&queued);
            assert!(receiver.try_recv().is_err());
            notify(&cache.read().unwrap().commitment_slots());
            let value: serde_json::Value =
                serde_json::from_str(&receiver.try_recv().unwrap().json.upgrade().unwrap())
                    .unwrap();
            assert_eq!(value["params"]["result"]["value"]["lamports"], 30);
            assert_eq!(value["params"]["result"]["context"]["slot"], bank.slot());
            let next = forks
                .write()
                .unwrap()
                .insert(Bank::new_from_parent(
                    bank.clone(),
                    *root.leader(),
                    bank.slot() + 1,
                ))
                .clone_without_scheduler();
            next.freeze();
            cache.write().unwrap().set_slot(next.slot(), next.bank_id());
            notify(&cache.read().unwrap().commitment_slots());
            assert!(
                receiver.try_recv().is_err(),
                "unchanged account on the same fork"
            );
            assert_eq!(
                initial_last_notified_slot(&subscription, &forks, &cache, &confirmed),
                Some(
                    *tracker
                        .commitment_watchers()
                        .get(&0.into())
                        .unwrap()
                        .last_notified_slot
                        .read()
                        .unwrap()
                )
            );
        }
    }

    #[test]
    fn test_processed_deltas_follow_replacement_ancestors() {
        let genesis = create_genesis_config(1_000_000_000);
        let forks = BankForks::new_rw_arc(Bank::new_for_tests(&genesis.genesis_config));
        let root = forks.read().unwrap().root_bank();
        let account = Pubkey::new_unique();
        let owner = Pubkey::new_unique();
        let mut tracker = SubscriptionsTracker::new(forks.clone());
        tracker.subscribe(
            SubscriptionParams::Program(ProgramSubscriptionParams {
                pubkey: owner,
                commitment: CommitmentConfig::processed(),
                encoding: UiAccountEncoding::Base64,
                data_slice: None,
                filters: vec![],
                with_context: true,
            }),
            0.into(),
            LastNotifiedSlot::default,
        );
        tracker.subscribe(
            SubscriptionParams::Logs(LogsSubscriptionParams {
                kind: LogsSubscriptionKind::All,
                commitment: CommitmentConfig::processed(),
            }),
            1.into(),
            LastNotifiedSlot::default,
        );
        let (sender, mut receiver) = broadcast::channel(16);
        let notifier = RpcNotifier {
            sender,
            recent_items: Mutex::new(RecentItems::new(16, 1_000_000)),
        };
        let ledger = get_tmp_ledger_path_auto_delete!();
        let blockstore = Blockstore::open(ledger.path()).unwrap();
        let retained = Mutex::new(NotificationBanks::new(usize::MAX));
        let notify = |slots: &CommitmentSlots| {
            let (processed, finalized) = test_notification_chains(slots, &forks, &retained);
            RpcSubscriptions::notify_watchers(
                Arc::new(AtomicU64::default()),
                Arc::new(AtomicU64::default()),
                tracker.commitment_watchers(),
                &forks,
                &blockstore,
                slots,
                &processed,
                &finalized,
                &notifier,
                "test",
            );
        };
        let mut stale = None;
        for lamports in [20, 30, 40] {
            if stale.is_some() {
                forks.write().unwrap().dump_slots([1, 2].iter(), false);
            }
            let bank = forks
                .write()
                .unwrap()
                .insert(Bank::new_from_parent(root.clone(), *root.leader(), 1))
                .clone_without_scheduler();
            bank.store_account(&account, &AccountSharedData::empty(lamports, &owner));
            let tx = system_transaction::transfer(
                &genesis.mint_keypair,
                &Pubkey::new_unique(),
                root.get_minimum_balance_for_rent_exemption(0),
                root.last_blockhash(),
            );
            bank.process_transaction_with_metadata(tx.clone()).unwrap();
            bank.freeze();
            let queued = CommitmentSlots {
                slot: 1,
                bank_id: bank.bank_id(),
                ..CommitmentSlots::default()
            };
            let tip = forks
                .write()
                .unwrap()
                .insert(Bank::new_from_parent(bank, *root.leader(), 2))
                .clone_without_scheduler();
            tip.freeze();
            if let Some(stale) = &stale {
                notify(stale);
                assert!(receiver.try_recv().is_err());
            }
            let current = CommitmentSlots {
                slot: 2,
                bank_id: tip.bank_id(),
                ..CommitmentSlots::default()
            };
            notify(&current);
            let mut notifications = Vec::new();
            while let Ok(notification) = receiver.try_recv() {
                let value: serde_json::Value =
                    serde_json::from_str(&notification.json.upgrade().unwrap()).unwrap();
                assert_eq!(value["params"]["result"]["context"]["slot"], 1);
                notifications.push(value);
            }
            notifications.sort_by(|a, b| {
                a["method"]
                    .as_str()
                    .unwrap()
                    .cmp(b["method"].as_str().unwrap())
            });
            assert_eq!(notifications.len(), 2);
            let logs = &notifications[0];
            let program = &notifications[1];
            assert_eq!(logs["method"], "logsNotification");
            assert_eq!(program["method"], "programNotification");
            assert_eq!(
                logs["params"]["result"]["value"]["signature"],
                tx.signatures[0].to_string()
            );
            assert_eq!(
                program["params"]["result"]["value"]["account"]["lamports"],
                lamports
            );
            notify(&current);
            assert!(
                receiver.try_recv().is_err(),
                "same bank must not replay its deltas"
            );
            for subscription in tracker.commitment_watchers().values() {
                assert!(
                    subscription.notified_banks.read().unwrap().len() <= MAX_NOTIFICATION_BANKS,
                    "retained bank identities must stay bounded"
                );
            }
            stale = Some(queued);
        }
    }

    #[test]
    fn test_processed_bank_identity_gates_all_bank_watchers() {
        let genesis = create_genesis_config(1_000_000_000);
        let root = Bank::new_for_tests(&genesis.genesis_config);
        let forks = BankForks::new_rw_arc(root);
        let root = forks.read().unwrap().root_bank();
        let pubkey = Pubkey::new_unique();
        let owner = Pubkey::new_unique();
        let tx = system_transaction::transfer(
            &genesis.mint_keypair,
            &Pubkey::new_unique(),
            root.get_minimum_balance_for_rent_exemption(0),
            root.last_blockhash(),
        );
        let processed = CommitmentConfig::processed();
        let mut tracker = SubscriptionsTracker::new(forks.clone());
        let params = [
            SubscriptionParams::Account(AccountSubscriptionParams {
                pubkey,
                commitment: processed,
                encoding: UiAccountEncoding::Base64,
                data_slice: None,
            }),
            SubscriptionParams::Program(ProgramSubscriptionParams {
                pubkey: owner,
                commitment: processed,
                encoding: UiAccountEncoding::Base64,
                data_slice: None,
                filters: vec![],
                with_context: true,
            }),
            SubscriptionParams::Logs(LogsSubscriptionParams {
                kind: LogsSubscriptionKind::All,
                commitment: processed,
            }),
            SubscriptionParams::Signature(SignatureSubscriptionParams {
                signature: tx.signatures[0],
                commitment: processed,
                enable_received_notification: false,
            }),
        ];
        for (id, params) in params.into_iter().enumerate() {
            tracker.subscribe(params, (id as u64).into(), LastNotifiedSlot::default);
        }
        let (sender, mut receiver) = broadcast::channel(16);
        let notifier = RpcNotifier {
            sender,
            recent_items: Mutex::new(RecentItems::new(16, 1_000_000)),
        };
        let ledger = get_tmp_ledger_path_auto_delete!();
        let blockstore = Blockstore::open(ledger.path()).unwrap();
        let original = forks
            .write()
            .unwrap()
            .insert(Bank::new_from_parent(root.clone(), *root.leader(), 1))
            .clone_without_scheduler();
        original.freeze();
        let mut cache = BlockCommitmentCache::default();
        cache.set_slot(1, original.bank_id());
        let queued = cache.commitment_slots();
        forks.write().unwrap().dump_slots([1].iter(), false);
        let replacement = forks
            .write()
            .unwrap()
            .insert(Bank::new_from_parent(root.clone(), *root.leader(), 1))
            .clone_without_scheduler();
        replacement.store_account(&pubkey, &AccountSharedData::empty(30, &owner));
        replacement
            .process_transaction_with_metadata(tx.clone())
            .unwrap();
        replacement.freeze();
        let retained = Mutex::new(NotificationBanks::new(usize::MAX));
        let notify = |slots: &CommitmentSlots| {
            let (processed, finalized) = test_notification_chains(slots, &forks, &retained);
            RpcSubscriptions::notify_watchers(
                Arc::new(AtomicU64::default()),
                Arc::new(AtomicU64::default()),
                tracker.commitment_watchers(),
                &forks,
                &blockstore,
                slots,
                &processed,
                &finalized,
                &notifier,
                "test",
            );
        };
        notify(&queued);
        assert!(receiver.try_recv().is_err());
        cache.set_slot(1, replacement.bank_id());
        notify(&cache.commitment_slots());
        let mut methods = Vec::new();
        while let Ok(notification) = receiver.try_recv() {
            let value: serde_json::Value =
                serde_json::from_str(&notification.json.upgrade().unwrap()).unwrap();
            assert_eq!(value["params"]["result"]["context"]["slot"], 1);
            methods.push(value["method"].as_str().unwrap().to_owned());
        }
        methods.sort();
        assert_eq!(
            methods,
            [
                "accountNotification",
                "logsNotification",
                "programNotification",
                "signatureNotification"
            ]
        );
    }

    #[test]
    fn test_block_subscription_retries_incomplete_block() {
        let genesis = create_genesis_config(1_000_000_000);
        let forks = BankForks::new_rw_arc(Bank::new_for_tests(&genesis.genesis_config));
        let root = forks.read().unwrap().root_bank();
        let bank = forks
            .write()
            .unwrap()
            .insert(Bank::new_from_parent(root.clone(), *root.leader(), 1))
            .clone_without_scheduler();
        let mut tracker = SubscriptionsTracker::new(forks.clone());
        tracker.subscribe(
            SubscriptionParams::Block(BlockSubscriptionParams {
                kind: BlockSubscriptionKind::All,
                commitment: CommitmentConfig::confirmed(),
                encoding: UiTransactionEncoding::Json,
                transaction_details: TransactionDetails::Signatures,
                show_rewards: false,
                max_supported_transaction_version: None,
            }),
            0.into(),
            LastNotifiedSlot::default,
        );
        let (sender, mut receiver) = broadcast::channel(16);
        let notifier = RpcNotifier {
            sender,
            recent_items: Mutex::new(RecentItems::new(16, 1_000_000)),
        };
        let ledger = get_tmp_ledger_path_auto_delete!();
        let blockstore = Arc::new(Blockstore::open(ledger.path()).unwrap());
        let complete_slot = Arc::new(AtomicU64::new(0));
        let slots = CommitmentSlots {
            highest_confirmed_slot: 1,
            ..CommitmentSlots::default()
        };
        let notify = || {
            RpcSubscriptions::notify_watchers(
                complete_slot.clone(),
                complete_slot.clone(),
                tracker.gossip_watchers(),
                &forks,
                &blockstore,
                &slots,
                &NotificationBankChain::default(),
                &NotificationBankChain::default(),
                &notifier,
                "test",
            );
        };
        let next_slot = || {
            tracker.gossip_watchers()[&0.into()]
                .last_notified_slot
                .read()
                .unwrap()
                .slot
        };

        // Commitment can arrive before transaction status has finished writing.
        notify();
        assert!(receiver.try_recv().is_err());
        assert_eq!(next_slot(), 1);

        complete_slot.store(1, Ordering::SeqCst);
        notify();
        let response: serde_json::Value =
            serde_json::from_str(&receiver.try_recv().unwrap().json.upgrade().unwrap()).unwrap();
        let update: RpcBlockUpdate =
            serde_json::from_value(response["params"]["result"]["value"].clone()).unwrap();
        assert_eq!(update.slot, 1);
        assert!(update.block.is_none());
        assert_eq!(update.err, Some(RpcBlockUpdateError::BlockStoreError));
        assert_eq!(next_slot(), 1);

        let keypairs = [Keypair::new(), Keypair::new(), Keypair::new()];
        bank.transfer(
            bank.get_minimum_balance_for_rent_exemption(0),
            &genesis.mint_keypair,
            &keypairs[1].pubkey(),
        )
        .unwrap();
        let (entries, signatures) = create_test_transaction_entries(
            vec![
                &genesis.mint_keypair,
                &keypairs[0],
                &keypairs[1],
                &keypairs[2],
            ],
            bank.clone(),
        );
        populate_blockstore_for_tests(
            entries,
            bank.clone(),
            blockstore.clone(),
            complete_slot.clone(),
        );
        bank.freeze();
        notify();
        let response: serde_json::Value =
            serde_json::from_str(&receiver.try_recv().unwrap().json.upgrade().unwrap()).unwrap();
        let update: RpcBlockUpdate =
            serde_json::from_value(response["params"]["result"]["value"].clone()).unwrap();
        assert_eq!(update.slot, 1);
        assert_eq!(update.err, None);
        assert_eq!(
            update.block.unwrap().signatures.unwrap(),
            signatures
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
        );
        assert_eq!(next_slot(), 2);
        assert!(receiver.try_recv().is_err());
    }

    struct AccountResult {
        lamports: u64,
        subscription: u64,
        data: &'static str,
        space: usize,
    }

    fn make_account_result(account_result: AccountResult) -> serde_json::Value {
        json!({
           "jsonrpc": "2.0",
           "method": "accountNotification",
           "params": {
               "result": {
                   "context": { "slot": 1 },
                   "value": {
                       "data": account_result.data,
                       "executable": false,
                       "lamports": account_result.lamports,
                       "owner": "11111111111111111111111111111111",
                       "rentEpoch": u64::MAX,
                       "space": account_result.space,
                    },
               },
               "subscription": account_result.subscription,
           }
        })
    }

    #[test]
    fn test_account_and_program_notifications_honor_data_slice() {
        use {
            solana_account_decoder::UiDataSliceConfig,
            solana_rpc_client_api::filter::{Memcmp, RpcFilterType},
        };
        let GenesisConfigInfo { genesis_config, .. } = create_genesis_config(100);
        let bank = Arc::new(Bank::new_for_tests(&genesis_config));
        let pubkey = Pubkey::new_unique();
        let owner = Pubkey::new_unique();
        let data = b"0123456789abcdef";
        let account = AccountSharedData::new_with_data(42, data.to_vec(), &owner);
        let filtered_out = AccountSharedData::new_with_data(42, vec![0; 15], &owner);

        for encoding in [
            UiAccountEncoding::Binary,
            UiAccountEncoding::Base58,
            UiAccountEncoding::Base64,
            UiAccountEncoding::Base64Zstd,
            UiAccountEncoding::JsonParsed,
        ] {
            for (data_slice, expected) in [
                (None, data.as_slice()),
                (
                    Some(UiDataSliceConfig {
                        offset: 3,
                        length: 4,
                    }),
                    b"3456".as_slice(),
                ),
                (
                    Some(UiDataSliceConfig {
                        offset: 14,
                        length: 8,
                    }),
                    b"ef".as_slice(),
                ),
                (
                    Some(UiDataSliceConfig {
                        offset: 0,
                        length: 0,
                    }),
                    b"".as_slice(),
                ),
                (
                    Some(UiDataSliceConfig {
                        offset: usize::MAX,
                        length: 0,
                    }),
                    b"".as_slice(),
                ),
                (
                    Some(UiDataSliceConfig {
                        offset: 16,
                        length: 1,
                    }),
                    b"".as_slice(),
                ),
            ] {
                let account_params = AccountSubscriptionParams {
                    pubkey,
                    encoding,
                    data_slice,
                    commitment: CommitmentConfig::processed(),
                };
                let (ui_account, slot) = filter_account_result(
                    Some((account.clone(), 1)),
                    &account_params,
                    0.into(),
                    bank.clone(),
                );
                assert_eq!(slot.slot, 1);

                let program_params = ProgramSubscriptionParams {
                    pubkey: owner,
                    filters: vec![
                        RpcFilterType::DataSize(16),
                        RpcFilterType::Memcmp(Memcmp::new_raw_bytes(10, b"abc".to_vec())),
                    ],
                    encoding,
                    data_slice,
                    commitment: CommitmentConfig::processed(),
                    with_context: false,
                };
                let (accounts, slot) = filter_program_results(
                    vec![
                        (pubkey, account.clone()),
                        (Pubkey::new_unique(), filtered_out.clone()),
                    ],
                    &program_params,
                    1.into(),
                    bank.clone(),
                );
                assert_eq!(slot.slot, 1);
                let accounts: Vec<_> = accounts.collect();
                assert_eq!(accounts.len(), 1);
                assert_eq!(accounts[0].pubkey, pubkey.to_string());
                for ui_account in [ui_account.unwrap(), accounts[0].account.clone()] {
                    assert_eq!(
                        ui_account.data.decode().unwrap(),
                        expected,
                        "{encoding:?}, {data_slice:?}"
                    );
                    assert_eq!(ui_account.space, Some(16));
                    assert_eq!(ui_account.lamports, 42);
                    assert_eq!(ui_account.owner, owner.to_string());
                }
            }
        }
    }

    #[test]
    #[serial]
    fn test_check_account_subscribe() {
        let GenesisConfigInfo {
            genesis_config,
            mint_keypair,
            ..
        } = create_genesis_config(100);
        let bank = Bank::new_for_tests(&genesis_config);
        let blockhash = bank.last_blockhash();
        let bank_forks = BankForks::new_rw_arc(bank);
        let bank0 = bank_forks.read().unwrap().get(0).unwrap();
        let bank1 = Bank::new_from_parent(bank0, SlotLeader::default(), 1);
        bank_forks.write().unwrap().insert(bank1);
        let alice = Keypair::new();

        let exit = Arc::new(AtomicBool::new(false));
        let max_complete_transaction_status_slot = Arc::new(AtomicU64::default());
        let mut cache = BlockCommitmentCache::new_for_tests_with_slots(1, 1);
        cache.set_slot(1, bank_forks.read().unwrap().get(1).unwrap().bank_id());
        let subscriptions = Arc::new(RpcSubscriptions::new_for_tests(
            exit,
            max_complete_transaction_status_slot,
            bank_forks.clone(),
            Arc::new(RwLock::new(cache)),
            OptimisticallyConfirmedBank::locked_from_bank_forks_root(&bank_forks),
        ));

        let tx0 = system_transaction::create_account(
            &mint_keypair,
            &alice,
            blockhash,
            1,
            0,
            &system_program::id(),
        );
        let expected0 = make_account_result(AccountResult {
            lamports: 1,
            subscription: 0,
            space: 0,
            data: "",
        });

        let tx1 = {
            let instruction =
                system_instruction::transfer(&alice.pubkey(), &mint_keypair.pubkey(), 1);
            let message = Message::new(&[instruction], Some(&mint_keypair.pubkey()));
            Transaction::new(&[&alice, &mint_keypair], message, blockhash)
        };
        let expected1 = make_account_result(AccountResult {
            lamports: 0,
            subscription: 2,
            space: 0,
            data: "",
        });

        let tx2 = system_transaction::create_account(
            &mint_keypair,
            &alice,
            blockhash,
            1,
            1024,
            &system_program::id(),
        );
        let expected2 = make_account_result(AccountResult {
            lamports: 1,
            subscription: 4,
            space: 1024,
            data: "error: data too large for bs58 encoding",
        });

        let subscribe_cases = vec![
            (alice.pubkey(), tx0, expected0),
            (alice.pubkey(), tx1, expected1),
            (alice.pubkey(), tx2, expected2),
        ];

        for (pubkey, tx, expected) in subscribe_cases {
            let (rpc, mut receiver) = rpc_pubsub_service::test_connection(&subscriptions);

            let sub_id = rpc
                .account_subscribe(
                    pubkey.to_string(),
                    Some(RpcAccountInfoConfig {
                        commitment: Some(CommitmentConfig::processed()),
                        encoding: None,
                        data_slice: None,
                        min_context_slot: None,
                    }),
                )
                .unwrap();

            subscriptions
                .control
                .assert_subscribed(&SubscriptionParams::Account(AccountSubscriptionParams {
                    pubkey,
                    commitment: CommitmentConfig::processed(),
                    data_slice: None,
                    encoding: UiAccountEncoding::Binary,
                }));

            rpc.block_until_processed(&subscriptions);

            bank_forks
                .read()
                .unwrap()
                .get(1)
                .unwrap()
                .process_transaction(&tx)
                .unwrap();
            let commitment_slots = CommitmentSlots {
                slot: 1,
                bank_id: bank_forks.read().unwrap().get(1).unwrap().bank_id(),
                ..CommitmentSlots::default()
            };
            subscriptions.notify_subscribers(commitment_slots);
            let response = receiver.recv();

            assert_eq!(
                expected,
                serde_json::from_str::<serde_json::Value>(&response).unwrap(),
            );
            rpc.account_unsubscribe(sub_id).unwrap();

            subscriptions
                .control
                .assert_unsubscribed(&SubscriptionParams::Account(AccountSubscriptionParams {
                    pubkey,
                    commitment: CommitmentConfig::processed(),
                    data_slice: None,
                    encoding: UiAccountEncoding::Binary,
                }));
        }
    }

    #[test]
    #[serial]
    fn test_check_confirmed_block_subscribe() {
        let exit = Arc::new(AtomicBool::new(false));
        let GenesisConfigInfo {
            genesis_config,
            mint_keypair,
            ..
        } = create_genesis_config(10_000);
        let bank = Bank::new_for_tests(&genesis_config);
        let rent_exempt_amount = bank.get_minimum_balance_for_rent_exemption(0);
        let bank_forks = BankForks::new_rw_arc(bank);
        let bank = Bank::new_from_parent(
            bank_forks.read().unwrap().working_bank(),
            SlotLeader::default(),
            1,
        );
        bank_forks.write().unwrap().insert(bank);
        assert!(
            bank_forks
                .read()
                .unwrap()
                .migration_status()
                .is_alpenglow_enabled()
        );
        let optimistically_confirmed_bank =
            OptimisticallyConfirmedBank::locked_from_bank_forks_root(&bank_forks);
        let ledger_path = get_tmp_ledger_path_auto_delete!();
        let blockstore = Blockstore::open(ledger_path.path()).unwrap();
        let blockstore = Arc::new(blockstore);
        let max_complete_transaction_status_slot = Arc::new(AtomicU64::default());
        let subscriptions = Arc::new(RpcSubscriptions::new_for_tests_with_blockstore(
            exit,
            max_complete_transaction_status_slot.clone(),
            blockstore.clone(),
            bank_forks.clone(),
            Arc::new(RwLock::new(BlockCommitmentCache::new_for_tests())),
            optimistically_confirmed_bank.clone(),
        ));
        let (rpc, mut receiver) = rpc_pubsub_service::test_connection(&subscriptions);
        let filter = RpcBlockSubscribeFilter::All;
        let config = RpcBlockSubscribeConfig {
            commitment: Some(CommitmentConfig::confirmed()),
            encoding: Some(UiTransactionEncoding::Json),
            transaction_details: Some(TransactionDetails::Signatures),
            show_rewards: None,
            max_supported_transaction_version: None,
        };
        let params = BlockSubscriptionParams {
            kind: BlockSubscriptionKind::All,
            commitment: config.commitment.unwrap(),
            encoding: config.encoding.unwrap(),
            transaction_details: config.transaction_details.unwrap(),
            show_rewards: config.show_rewards.unwrap_or_default(),
            max_supported_transaction_version: config.max_supported_transaction_version,
        };
        let sub_id = rpc.block_subscribe(filter, Some(config)).unwrap();

        subscriptions
            .control
            .assert_subscribed(&SubscriptionParams::Block(params.clone()));

        let bank = bank_forks.read().unwrap().working_bank();
        optimistically_confirmed_bank.write().unwrap().bank = bank.clone();
        let keypair1 = Keypair::new();
        let keypair2 = Keypair::new();
        let keypair3 = Keypair::new();
        let blockstore_max_complete_slot = Arc::new(AtomicU64::new(blockstore.max_root()));
        bank.transfer(rent_exempt_amount, &mint_keypair, &keypair2.pubkey())
            .unwrap();
        populate_blockstore_for_tests(
            create_test_transaction_entries(
                vec![&mint_keypair, &keypair1, &keypair2, &keypair3],
                bank.clone(),
            )
            .0,
            bank,
            blockstore.clone(),
            blockstore_max_complete_slot,
        );

        let slot = 1;
        subscriptions.notify_gossip_subscribers(slot);
        assert!(receiver.recv_timeout(Duration::from_millis(300)).is_err());

        max_complete_transaction_status_slot.store(slot, Ordering::SeqCst);
        subscriptions.notify_transaction_history_complete(slot);
        let actual_resp = receiver.recv();
        let actual_resp = serde_json::from_str::<serde_json::Value>(&actual_resp).unwrap();

        let confirmed_block =
            ConfirmedBlock::from(blockstore.get_complete_block(slot, false).unwrap());
        let block = confirmed_block
            .encode_with_options(
                params.encoding,
                BlockEncodingOptions {
                    instruction_data_encoding: TransactionBinaryEncoding::Base58,
                    transaction_details: params.transaction_details,
                    show_rewards: false,
                    max_supported_transaction_version: None,
                },
            )
            .unwrap();
        let expected_resp = RpcBlockUpdate {
            slot,
            block: Some(block),
            err: None,
        };
        let expected_resp = json!({
           "jsonrpc": "2.0",
           "method": "blockNotification",
           "params": {
               "result": {
                   "context": { "slot": slot },
                   "value": expected_resp,
               },
               "subscription": 0,
           }
        });
        assert_eq!(expected_resp, actual_resp);

        subscriptions.notify_transaction_history_complete(slot);
        assert!(receiver.recv_timeout(Duration::from_millis(300)).is_err());

        // should not trigger since commitment NOT set to finalized
        subscriptions.notify_subscribers(CommitmentSlots {
            slot,
            root: slot,
            highest_confirmed_slot: slot,
            highest_super_majority_root: slot,
            ..CommitmentSlots::default()
        });
        let should_err = receiver.recv_timeout(Duration::from_millis(300));
        assert!(should_err.is_err());

        rpc.slot_unsubscribe(sub_id).unwrap();
        subscriptions
            .control
            .assert_unsubscribed(&SubscriptionParams::Block(params));
    }

    #[test]
    #[serial]
    fn test_check_confirmed_block_subscribe_with_mentions() {
        let exit = Arc::new(AtomicBool::new(false));
        let GenesisConfigInfo {
            genesis_config,
            mint_keypair,
            ..
        } = create_genesis_config(10_000);
        let bank = Bank::new_for_tests(&genesis_config);
        let rent_exempt_amount = bank.get_minimum_balance_for_rent_exemption(0);
        let bank_forks = BankForks::new_rw_arc(bank);
        let optimistically_confirmed_bank =
            OptimisticallyConfirmedBank::locked_from_bank_forks_root(&bank_forks);
        let ledger_path = get_tmp_ledger_path_auto_delete!();
        let blockstore = Blockstore::open(ledger_path.path()).unwrap();
        let blockstore = Arc::new(blockstore);
        let max_complete_transaction_status_slot = Arc::new(AtomicU64::default());
        let subscriptions = Arc::new(RpcSubscriptions::new_for_tests_with_blockstore(
            exit,
            max_complete_transaction_status_slot,
            blockstore.clone(),
            bank_forks.clone(),
            Arc::new(RwLock::new(BlockCommitmentCache::new_for_tests())),
            optimistically_confirmed_bank,
        ));
        let (rpc, mut receiver) = rpc_pubsub_service::test_connection(&subscriptions);
        let keypair1 = Keypair::new();
        let filter =
            RpcBlockSubscribeFilter::MentionsAccountOrProgram(keypair1.pubkey().to_string());
        let config = RpcBlockSubscribeConfig {
            commitment: Some(CommitmentConfig::confirmed()),
            encoding: Some(UiTransactionEncoding::Json),
            transaction_details: Some(TransactionDetails::Signatures),
            show_rewards: None,
            max_supported_transaction_version: None,
        };
        let params = BlockSubscriptionParams {
            kind: BlockSubscriptionKind::MentionsAccountOrProgram(keypair1.pubkey()),
            commitment: config.commitment.unwrap(),
            encoding: config.encoding.unwrap(),
            transaction_details: config.transaction_details.unwrap(),
            show_rewards: config.show_rewards.unwrap_or_default(),
            max_supported_transaction_version: config.max_supported_transaction_version,
        };
        let sub_id = rpc.block_subscribe(filter, Some(config)).unwrap();

        subscriptions
            .control
            .assert_subscribed(&SubscriptionParams::Block(params.clone()));

        let bank = bank_forks.read().unwrap().working_bank();
        let keypair2 = Keypair::new();
        let keypair3 = Keypair::new();
        let max_complete_transaction_status_slot = Arc::new(AtomicU64::new(blockstore.max_root()));
        bank.transfer(rent_exempt_amount, &mint_keypair, &keypair2.pubkey())
            .unwrap();
        populate_blockstore_for_tests(
            create_test_transaction_entries(
                vec![&mint_keypair, &keypair1, &keypair2, &keypair3],
                bank.clone(),
            )
            .0,
            bank,
            blockstore.clone(),
            max_complete_transaction_status_slot,
        );

        let slot = 0;
        subscriptions.notify_gossip_subscribers(slot);
        let actual_resp = receiver.recv();
        let actual_resp = serde_json::from_str::<serde_json::Value>(&actual_resp).unwrap();

        // make sure it filtered out the other keypairs
        let mut confirmed_block =
            ConfirmedBlock::from(blockstore.get_complete_block(slot, false).unwrap());
        confirmed_block.transactions.retain(|tx_with_meta| {
            tx_with_meta
                .account_keys()
                .iter()
                .any(|key| key == &keypair1.pubkey())
        });
        let block = confirmed_block
            .encode_with_options(
                params.encoding,
                BlockEncodingOptions {
                    instruction_data_encoding: TransactionBinaryEncoding::Base58,
                    transaction_details: params.transaction_details,
                    show_rewards: false,
                    max_supported_transaction_version: None,
                },
            )
            .unwrap();
        let expected_resp = RpcBlockUpdate {
            slot,
            block: Some(block),
            err: None,
        };
        let expected_resp = json!({
           "jsonrpc": "2.0",
           "method": "blockNotification",
           "params": {
               "result": {
                   "context": { "slot": slot },
                   "value": expected_resp,
               },
               "subscription": 0,
           }
        });
        assert_eq!(expected_resp, actual_resp);

        rpc.slot_unsubscribe(sub_id).unwrap();
        subscriptions
            .control
            .assert_unsubscribed(&SubscriptionParams::Block(params));
    }

    #[test]
    #[serial]
    fn test_check_finalized_block_subscribe() {
        let exit = Arc::new(AtomicBool::new(false));
        let GenesisConfigInfo {
            genesis_config,
            mint_keypair,
            ..
        } = create_genesis_config(10_000);
        let bank = Bank::new_for_tests(&genesis_config);
        let rent_exempt_amount = bank.get_minimum_balance_for_rent_exemption(0);
        let bank_forks = BankForks::new_rw_arc(bank);
        let bank = Bank::new_from_parent(
            bank_forks.read().unwrap().working_bank(),
            SlotLeader::default(),
            1,
        );
        bank_forks.write().unwrap().insert(bank);
        let optimistically_confirmed_bank =
            OptimisticallyConfirmedBank::locked_from_bank_forks_root(&bank_forks);
        let ledger_path = get_tmp_ledger_path_auto_delete!();
        let blockstore = Blockstore::open(ledger_path.path()).unwrap();
        let blockstore = Arc::new(blockstore);
        let max_complete_transaction_status_slot = Arc::new(AtomicU64::default());
        let subscriptions = Arc::new(RpcSubscriptions::new_for_tests_with_blockstore(
            exit,
            max_complete_transaction_status_slot.clone(),
            blockstore.clone(),
            bank_forks.clone(),
            Arc::new(RwLock::new(BlockCommitmentCache::new_for_tests_with_slots(
                1, 1,
            ))),
            optimistically_confirmed_bank,
        ));
        let (rpc, mut receiver) = rpc_pubsub_service::test_connection(&subscriptions);
        let filter = RpcBlockSubscribeFilter::All;
        let config = RpcBlockSubscribeConfig {
            commitment: Some(CommitmentConfig::finalized()),
            encoding: Some(UiTransactionEncoding::Json),
            transaction_details: Some(TransactionDetails::Signatures),
            show_rewards: None,
            max_supported_transaction_version: None,
        };
        let params = BlockSubscriptionParams {
            kind: BlockSubscriptionKind::All,
            commitment: config.commitment.unwrap(),
            encoding: config.encoding.unwrap(),
            transaction_details: config.transaction_details.unwrap(),
            show_rewards: config.show_rewards.unwrap_or_default(),
            max_supported_transaction_version: config.max_supported_transaction_version,
        };
        let sub_id = rpc.block_subscribe(filter, Some(config)).unwrap();
        subscriptions
            .control
            .assert_subscribed(&SubscriptionParams::Block(params.clone()));

        let bank = bank_forks.read().unwrap().working_bank();
        let keypair1 = Keypair::new();
        let keypair2 = Keypair::new();
        let keypair3 = Keypair::new();
        let blockstore_max_complete_slot = Arc::new(AtomicU64::new(blockstore.max_root()));
        bank.transfer(rent_exempt_amount, &mint_keypair, &keypair2.pubkey())
            .unwrap();
        populate_blockstore_for_tests(
            create_test_transaction_entries(
                vec![&mint_keypair, &keypair1, &keypair2, &keypair3],
                bank.clone(),
            )
            .0,
            bank,
            blockstore.clone(),
            blockstore_max_complete_slot,
        );

        let slot = 1;
        subscriptions.notify_subscribers(CommitmentSlots {
            slot,
            root: slot,
            highest_confirmed_slot: slot,
            highest_super_majority_root: slot,
            ..CommitmentSlots::default()
        });
        assert!(receiver.recv_timeout(Duration::from_millis(300)).is_err());

        max_complete_transaction_status_slot.store(slot, Ordering::SeqCst);
        subscriptions.notify_transaction_history_complete(slot);
        let actual_resp = receiver.recv();
        let actual_resp = serde_json::from_str::<serde_json::Value>(&actual_resp).unwrap();

        let confirmed_block =
            ConfirmedBlock::from(blockstore.get_complete_block(slot, false).unwrap());
        let block = confirmed_block
            .encode_with_options(
                params.encoding,
                BlockEncodingOptions {
                    instruction_data_encoding: TransactionBinaryEncoding::Base58,
                    transaction_details: params.transaction_details,
                    show_rewards: false,
                    max_supported_transaction_version: None,
                },
            )
            .unwrap();
        let expected_resp = RpcBlockUpdate {
            slot,
            block: Some(block),
            err: None,
        };
        let expected_resp = json!({
           "jsonrpc": "2.0",
           "method": "blockNotification",
           "params": {
               "result": {
                   "context": { "slot": slot },
                   "value": expected_resp,
               },
               "subscription": 0,
           }
        });
        assert_eq!(expected_resp, actual_resp);

        subscriptions.notify_transaction_history_complete(slot);
        assert!(receiver.recv_timeout(Duration::from_millis(300)).is_err());

        // should not trigger since commitment set to finalized
        subscriptions.notify_gossip_subscribers(slot);
        let should_err = receiver.recv_timeout(Duration::from_millis(300));
        assert!(should_err.is_err());

        rpc.slot_unsubscribe(sub_id).unwrap();
        subscriptions
            .control
            .assert_unsubscribed(&SubscriptionParams::Block(params));
    }

    #[test]
    #[serial]
    fn test_check_program_subscribe() {
        let GenesisConfigInfo {
            genesis_config,
            mint_keypair,
            ..
        } = create_genesis_config(100);
        let bank = Bank::new_for_tests(&genesis_config);
        let blockhash = bank.last_blockhash();
        let bank_forks = BankForks::new_rw_arc(bank);
        let alice = Keypair::new();
        let tx = system_transaction::create_account(
            &mint_keypair,
            &alice,
            blockhash,
            1,
            16,
            &stake::program::id(),
        );
        bank_forks
            .read()
            .unwrap()
            .get(0)
            .unwrap()
            .process_transaction(&tx)
            .unwrap();

        let exit = Arc::new(AtomicBool::new(false));
        let optimistically_confirmed_bank =
            OptimisticallyConfirmedBank::locked_from_bank_forks_root(&bank_forks);
        let max_complete_transaction_status_slot = Arc::new(AtomicU64::default());
        let subscriptions = Arc::new(RpcSubscriptions::new_for_tests(
            exit,
            max_complete_transaction_status_slot,
            bank_forks,
            Arc::new(RwLock::new(BlockCommitmentCache::new_for_tests())),
            optimistically_confirmed_bank,
        ));
        let (rpc, mut receiver) = rpc_pubsub_service::test_connection(&subscriptions);
        let sub_id = rpc
            .program_subscribe(
                stake::program::id().to_string(),
                Some(RpcProgramAccountsConfig {
                    account_config: RpcAccountInfoConfig {
                        commitment: Some(CommitmentConfig::processed()),
                        ..RpcAccountInfoConfig::default()
                    },
                    ..RpcProgramAccountsConfig::default()
                }),
            )
            .unwrap();

        subscriptions
            .control
            .assert_subscribed(&SubscriptionParams::Program(ProgramSubscriptionParams {
                pubkey: stake::program::id(),
                filters: Vec::new(),
                commitment: CommitmentConfig::processed(),
                data_slice: None,
                encoding: UiAccountEncoding::Binary,
                with_context: false,
            }));

        subscriptions.notify_subscribers(CommitmentSlots::default());
        let response = receiver.recv();
        let expected = json!({
           "jsonrpc": "2.0",
           "method": "programNotification",
           "params": {
               "result": {
                   "context": { "slot": 0 },
                   "value": {
                       "account": {
                          "data": "1111111111111111",
                          "executable": false,
                          "lamports": 1,
                          "owner": "Stake11111111111111111111111111111111111111",
                          "rentEpoch": u64::MAX,
                          "space": 16,
                       },
                       "pubkey": alice.pubkey().to_string(),
                    },
               },
               "subscription": 0,
           }
        });
        assert_eq!(
            expected,
            serde_json::from_str::<serde_json::Value>(&response).unwrap(),
        );

        rpc.program_unsubscribe(sub_id).unwrap();
        subscriptions
            .control
            .assert_unsubscribed(&SubscriptionParams::Program(ProgramSubscriptionParams {
                pubkey: stake::program::id(),
                filters: Vec::new(),
                commitment: CommitmentConfig::processed(),
                data_slice: None,
                encoding: UiAccountEncoding::Binary,
                with_context: false,
            }));
    }

    #[test]
    #[serial]
    fn test_check_program_subscribe_for_missing_optimistically_confirmed_slot() {
        // Testing if we can get the pubsub notification if a slot does not
        // receive OptimisticallyConfirmed but its descendant slot get the confirmed
        // notification.
        let GenesisConfigInfo {
            genesis_config,
            mint_keypair,
            ..
        } = create_genesis_config(100);
        let bank = Bank::new_for_tests(&genesis_config);

        let blockhash = bank.last_blockhash();
        let bank_forks = BankForks::new_rw_arc(bank);

        let bank0 = bank_forks.read().unwrap().get(0).unwrap();
        let bank1 = Bank::new_from_parent(bank0, SlotLeader::default(), 1);
        bank_forks.write().unwrap().insert(bank1);
        let bank1 = bank_forks.read().unwrap().get(1).unwrap();

        // add account for alice and process the transaction at bank1
        let alice = Keypair::new();
        let tx = system_transaction::create_account(
            &mint_keypair,
            &alice,
            blockhash,
            1,
            16,
            &stake::program::id(),
        );

        bank1.process_transaction(&tx).unwrap();

        let bank2 = Bank::new_from_parent(bank1, SlotLeader::default(), 2);
        bank_forks.write().unwrap().insert(bank2);

        // add account for bob and process the transaction at bank2
        let bob = Keypair::new();
        let tx = system_transaction::create_account(
            &mint_keypair,
            &bob,
            blockhash,
            2,
            16,
            &stake::program::id(),
        );
        let bank2 = bank_forks.read().unwrap().get(2).unwrap();

        bank2.process_transaction(&tx).unwrap();

        let bank3 = Bank::new_from_parent(bank2, SlotLeader::default(), 3);
        bank_forks.write().unwrap().insert(bank3);

        // add account for joe and process the transaction at bank3
        let joe = Keypair::new();
        let tx = system_transaction::create_account(
            &mint_keypair,
            &joe,
            blockhash,
            3,
            16,
            &stake::program::id(),
        );
        let bank3 = bank_forks.read().unwrap().get(3).unwrap();

        bank3.process_transaction(&tx).unwrap();
        let bank3_pending_hash = Hash::new_unique();

        // now add programSubscribe at the "confirmed" commitment level
        let exit = Arc::new(AtomicBool::new(false));
        let optimistically_confirmed_bank =
            OptimisticallyConfirmedBank::locked_from_bank_forks_root(&bank_forks);
        let mut pending_optimistically_confirmed_banks = HashSet::new();
        let max_complete_transaction_status_slot = Arc::new(AtomicU64::default());
        let subscriptions = Arc::new(RpcSubscriptions::new_for_tests(
            exit,
            max_complete_transaction_status_slot,
            bank_forks.clone(),
            Arc::new(RwLock::new(BlockCommitmentCache::new_for_tests_with_slots(
                1, 1,
            ))),
            optimistically_confirmed_bank.clone(),
        ));

        let (rpc, mut receiver) = rpc_pubsub_service::test_connection(&subscriptions);

        let sub_id = rpc
            .program_subscribe(
                stake::program::id().to_string(),
                Some(RpcProgramAccountsConfig {
                    account_config: RpcAccountInfoConfig {
                        commitment: Some(CommitmentConfig::confirmed()),
                        ..RpcAccountInfoConfig::default()
                    },
                    ..RpcProgramAccountsConfig::default()
                }),
            )
            .unwrap();

        subscriptions
            .control
            .assert_subscribed(&SubscriptionParams::Program(ProgramSubscriptionParams {
                pubkey: stake::program::id(),
                filters: Vec::new(),
                encoding: UiAccountEncoding::Binary,
                data_slice: None,
                commitment: CommitmentConfig::confirmed(),
                with_context: false,
            }));

        let mut highest_confirmed_slot: Slot = 0;
        let mut highest_root_slot: Slot = 0;
        let mut last_notified_confirmed_slot: Slot = 0;
        let prioritization_fee_cache_inner: Option<Arc<PrioritizationFeeCache>> = None;
        let prioritization_fee_cache = prioritization_fee_cache_inner.as_deref();
        // Optimistically notifying slot 3 without notifying slot 1 and 2, bank3 is unfrozen.
        // Notifications are deferred until bank3 is frozen.
        OptimisticallyConfirmedBankTracker::process_notification(
            (
                BankNotification::OptimisticallyConfirmed(3, bank3_pending_hash),
                None, /* no dependency work */
            ),
            &bank_forks,
            &optimistically_confirmed_bank,
            &subscriptions,
            &mut pending_optimistically_confirmed_banks,
            &mut last_notified_confirmed_slot,
            &mut highest_confirmed_slot,
            &mut highest_root_slot,
            &None,
            prioritization_fee_cache,
            &None, // no dependency tracker
        );

        // a closure to reduce code duplications in building expected responses:
        let build_expected_resp = |slot: Slot, lamports: u64, pubkey: &str, subscription: i32| {
            json!({
               "jsonrpc": "2.0",
               "method": "programNotification",
               "params": {
                   "result": {
                       "context": { "slot": slot },
                       "value": {
                           "account": {
                              "data": "1111111111111111",
                              "executable": false,
                              "lamports": lamports,
                              "owner": "Stake11111111111111111111111111111111111111",
                              "rentEpoch": u64::MAX,
                              "space": 16,
                           },
                           "pubkey": pubkey,
                        },
                   },
                   "subscription": subscription,
               }
            })
        };

        bank3.freeze();
        assert!(pending_optimistically_confirmed_banks.remove(&(3, bank3_pending_hash)));
        pending_optimistically_confirmed_banks.insert((3, bank3.hash()));
        OptimisticallyConfirmedBankTracker::process_notification(
            (
                BankNotification::Frozen(bank3),
                None, /* no dependency work */
            ),
            &bank_forks,
            &optimistically_confirmed_bank,
            &subscriptions,
            &mut pending_optimistically_confirmed_banks,
            &mut last_notified_confirmed_slot,
            &mut highest_confirmed_slot,
            &mut highest_root_slot,
            &None,
            prioritization_fee_cache,
            &None, // no dependency tracker
        );

        let response = receiver.recv();
        let expected = build_expected_resp(1, 1, &alice.pubkey().to_string(), 0);
        assert_eq!(
            expected,
            serde_json::from_str::<serde_json::Value>(&response).unwrap(),
        );

        let response = receiver.recv();
        let expected = build_expected_resp(2, 2, &bob.pubkey().to_string(), 0);
        assert_eq!(
            expected,
            serde_json::from_str::<serde_json::Value>(&response).unwrap(),
        );

        let response = receiver.recv();
        let expected = build_expected_resp(3, 3, &joe.pubkey().to_string(), 0);
        assert_eq!(
            expected,
            serde_json::from_str::<serde_json::Value>(&response).unwrap(),
        );
        rpc.program_unsubscribe(sub_id).unwrap();
    }

    #[test]
    #[serial]
    #[should_panic]
    fn test_check_program_subscribe_for_missing_optimistically_confirmed_slot_with_no_banks_no_notifications()
     {
        // Testing if we can get the pubsub notification if a slot does not
        // receive OptimisticallyConfirmed but its descendant slot get the confirmed
        // notification with a bank in the BankForks. We are not expecting to receive any notifications -- should panic.
        let GenesisConfigInfo {
            genesis_config,
            mint_keypair,
            ..
        } = create_genesis_config(100);
        let bank = Bank::new_for_tests(&genesis_config);

        let blockhash = bank.last_blockhash();
        let bank_forks = BankForks::new_rw_arc(bank);

        let bank0 = bank_forks.read().unwrap().get(0).unwrap();
        let bank1 = Bank::new_from_parent(bank0, SlotLeader::default(), 1);
        bank_forks.write().unwrap().insert(bank1);
        let bank1 = bank_forks.read().unwrap().get(1).unwrap();

        // add account for alice and process the transaction at bank1
        let alice = Keypair::new();
        let tx = system_transaction::create_account(
            &mint_keypair,
            &alice,
            blockhash,
            1,
            16,
            &stake::program::id(),
        );

        bank1.process_transaction(&tx).unwrap();

        let bank2 = Bank::new_from_parent(bank1, SlotLeader::default(), 2);
        bank_forks.write().unwrap().insert(bank2);

        // add account for bob and process the transaction at bank2
        let bob = Keypair::new();
        let tx = system_transaction::create_account(
            &mint_keypair,
            &bob,
            blockhash,
            2,
            16,
            &stake::program::id(),
        );
        let bank2 = bank_forks.read().unwrap().get(2).unwrap();

        bank2.process_transaction(&tx).unwrap();

        // now add programSubscribe at the "confirmed" commitment level
        let exit = Arc::new(AtomicBool::new(false));
        let optimistically_confirmed_bank =
            OptimisticallyConfirmedBank::locked_from_bank_forks_root(&bank_forks);
        let mut pending_optimistically_confirmed_banks = HashSet::new();
        let max_complete_transaction_status_slot = Arc::new(AtomicU64::default());
        let subscriptions = Arc::new(RpcSubscriptions::new_for_tests(
            exit,
            max_complete_transaction_status_slot,
            bank_forks.clone(),
            Arc::new(RwLock::new(BlockCommitmentCache::new_for_tests_with_slots(
                1, 1,
            ))),
            optimistically_confirmed_bank.clone(),
        ));
        let (rpc, mut receiver) = rpc_pubsub_service::test_connection(&subscriptions);
        rpc.program_subscribe(
            stake::program::id().to_string(),
            Some(RpcProgramAccountsConfig {
                account_config: RpcAccountInfoConfig {
                    commitment: Some(CommitmentConfig::confirmed()),
                    ..RpcAccountInfoConfig::default()
                },
                ..RpcProgramAccountsConfig::default()
            }),
        )
        .unwrap();

        subscriptions
            .control
            .assert_subscribed(&SubscriptionParams::Program(ProgramSubscriptionParams {
                pubkey: stake::program::id(),
                filters: Vec::new(),
                encoding: UiAccountEncoding::Binary,
                data_slice: None,
                commitment: CommitmentConfig::confirmed(),
                with_context: false,
            }));

        let mut highest_confirmed_slot: Slot = 0;
        let mut highest_root_slot: Slot = 0;
        let mut last_notified_confirmed_slot: Slot = 0;
        let prioritization_fee_cache_inner: Option<Arc<PrioritizationFeeCache>> = None;
        let prioritization_fee_cache = prioritization_fee_cache_inner.as_deref();
        // Optimistically notifying slot 3 without notifying slot 1 and 2, bank3 is not in the bankforks, we do not
        // expect to see any RPC notifications.
        OptimisticallyConfirmedBankTracker::process_notification(
            (
                BankNotification::OptimisticallyConfirmed(3, Hash::new_unique()),
                None, /* no dependency work */
            ),
            &bank_forks,
            &optimistically_confirmed_bank,
            &subscriptions,
            &mut pending_optimistically_confirmed_banks,
            &mut last_notified_confirmed_slot,
            &mut highest_confirmed_slot,
            &mut highest_root_slot,
            &None,
            prioritization_fee_cache,
            &None, // no dependency tracker
        );

        // The following should panic
        let _response = receiver.recv();
    }

    #[test]
    #[serial]
    fn test_check_program_subscribe_for_missing_optimistically_confirmed_slot_with_no_banks() {
        // Testing if we can get the pubsub notification if a slot does not
        // receive OptimisticallyConfirmed but its descendant slot get the confirmed
        // notification. It differs from the test_check_program_subscribe_for_missing_optimistically_confirmed_slot
        // test in that when the descendant get confirmed, the descendant does not have a bank yet.
        let GenesisConfigInfo {
            genesis_config,
            mint_keypair,
            ..
        } = create_genesis_config(100);
        let bank = Bank::new_for_tests(&genesis_config);

        let blockhash = bank.last_blockhash();
        let bank_forks = BankForks::new_rw_arc(bank);

        let bank0 = bank_forks.read().unwrap().get(0).unwrap();
        let bank1 = Bank::new_from_parent(bank0, SlotLeader::default(), 1);
        bank_forks.write().unwrap().insert(bank1);
        let bank1 = bank_forks.read().unwrap().get(1).unwrap();

        // add account for alice and process the transaction at bank1
        let alice = Keypair::new();
        let tx = system_transaction::create_account(
            &mint_keypair,
            &alice,
            blockhash,
            1,
            16,
            &stake::program::id(),
        );

        bank1.process_transaction(&tx).unwrap();

        let bank2 = Bank::new_from_parent(bank1, SlotLeader::default(), 2);
        bank_forks.write().unwrap().insert(bank2);

        // add account for bob and process the transaction at bank2
        let bob = Keypair::new();
        let tx = system_transaction::create_account(
            &mint_keypair,
            &bob,
            blockhash,
            2,
            16,
            &stake::program::id(),
        );
        let bank2 = bank_forks.read().unwrap().get(2).unwrap();

        bank2.process_transaction(&tx).unwrap();

        // Prepare bank3 and its final hash, but do not insert it into BankForks until after
        // the optimistic confirmation notification.
        let joe = Keypair::new();
        let tx = system_transaction::create_account(
            &mint_keypair,
            &joe,
            blockhash,
            3,
            16,
            &stake::program::id(),
        );
        let bank3 = Bank::new_from_parent(bank2, SlotLeader::default(), 3);
        bank3.process_transaction(&tx).unwrap();
        bank3.freeze();
        let bank3_hash = bank3.hash();

        // now add programSubscribe at the "confirmed" commitment level
        let exit = Arc::new(AtomicBool::new(false));
        let optimistically_confirmed_bank =
            OptimisticallyConfirmedBank::locked_from_bank_forks_root(&bank_forks);

        let mut pending_optimistically_confirmed_banks = HashSet::new();
        let max_complete_transaction_status_slot = Arc::new(AtomicU64::default());
        // Hold the notifier's input until confirmation advances to slot 3. The
        // subscription must keep its starting slot from registration time.
        let (notification_sender, pending_notifications) = crossbeam_channel::unbounded();
        let (forward_sender, notification_receiver) = crossbeam_channel::unbounded();
        let ledger = get_tmp_ledger_path_auto_delete!();
        let blockstore = Arc::new(Blockstore::open(ledger.path()).unwrap());
        let subscriptions = Arc::new(RpcSubscriptions::new_with_config(
            exit,
            max_complete_transaction_status_slot.clone(),
            max_complete_transaction_status_slot,
            blockstore,
            bank_forks.clone(),
            Arc::new(RwLock::new(BlockCommitmentCache::new_for_tests_with_slots(
                1, 1,
            ))),
            optimistically_confirmed_bank.clone(),
            &PubSubConfig::default_for_tests(),
            RpcNotificationConfig {
                channel: Some((notification_sender, notification_receiver)),
                ..RpcNotificationConfig::default()
            },
        ));
        let (rpc, mut receiver) = rpc_pubsub_service::test_connection(&subscriptions);
        let sub_id = rpc
            .program_subscribe(
                stake::program::id().to_string(),
                Some(RpcProgramAccountsConfig {
                    account_config: RpcAccountInfoConfig {
                        commitment: Some(CommitmentConfig::confirmed()),
                        ..RpcAccountInfoConfig::default()
                    },
                    ..RpcProgramAccountsConfig::default()
                }),
            )
            .unwrap();

        subscriptions
            .control
            .assert_subscribed(&SubscriptionParams::Program(ProgramSubscriptionParams {
                pubkey: stake::program::id(),
                filters: Vec::new(),
                encoding: UiAccountEncoding::Binary,
                data_slice: None,
                commitment: CommitmentConfig::confirmed(),
                with_context: false,
            }));

        let mut highest_confirmed_slot: Slot = 0;
        let mut highest_root_slot: Slot = 0;
        let mut last_notified_confirmed_slot: Slot = 0;
        let prioritization_fee_cache_inner: Option<Arc<PrioritizationFeeCache>> = None;
        let prioritization_fee_cache = prioritization_fee_cache_inner.as_deref();
        // Optimistically notifying slot 3 without notifying slot 1 and 2, bank3 is not in the bankforks, we expect
        // to see transaction for alice and bob to be notified only when bank3 is added to the fork and
        // frozen. The notifications should be in the increasing order of the slot.
        OptimisticallyConfirmedBankTracker::process_notification(
            (
                BankNotification::OptimisticallyConfirmed(3, bank3_hash),
                None, /* no dependency work */
            ),
            &bank_forks,
            &optimistically_confirmed_bank,
            &subscriptions,
            &mut pending_optimistically_confirmed_banks,
            &mut last_notified_confirmed_slot,
            &mut highest_confirmed_slot,
            &mut highest_root_slot,
            &None,
            prioritization_fee_cache,
            &None, // no dependency tracker
        );

        // a closure to reduce code duplications in building expected responses:
        let build_expected_resp = |slot: Slot, lamports: u64, pubkey: &str, subscription: i32| {
            json!({
               "jsonrpc": "2.0",
               "method": "programNotification",
               "params": {
                   "result": {
                       "context": { "slot": slot },
                       "value": {
                           "account": {
                              "data": "1111111111111111",
                              "executable": false,
                              "lamports": lamports,
                              "owner": "Stake11111111111111111111111111111111111111",
                              "rentEpoch": u64::MAX,
                              "space": 16,
                           },
                           "pubkey": pubkey,
                        },
                   },
                   "subscription": subscription,
               }
            })
        };

        bank_forks.write().unwrap().insert(bank3);
        let bank3 = bank_forks.read().unwrap().get(3).unwrap();
        OptimisticallyConfirmedBankTracker::process_notification(
            (
                BankNotification::Frozen(bank3),
                None, /* no dependency work */
            ),
            &bank_forks,
            &optimistically_confirmed_bank,
            &subscriptions,
            &mut pending_optimistically_confirmed_banks,
            &mut last_notified_confirmed_slot,
            &mut highest_confirmed_slot,
            &mut highest_root_slot,
            &None,
            prioritization_fee_cache,
            &None, // no dependency tracker
        );

        for notification in pending_notifications.try_iter() {
            forward_sender.send(notification).unwrap();
        }

        let response = receiver.recv();
        let expected = build_expected_resp(1, 1, &alice.pubkey().to_string(), 0);
        assert_eq!(
            expected,
            serde_json::from_str::<serde_json::Value>(&response).unwrap(),
        );

        let response = receiver.recv();
        let expected = build_expected_resp(2, 2, &bob.pubkey().to_string(), 0);
        assert_eq!(
            expected,
            serde_json::from_str::<serde_json::Value>(&response).unwrap(),
        );

        let response = receiver.recv();
        let expected = build_expected_resp(3, 3, &joe.pubkey().to_string(), 0);
        assert_eq!(
            expected,
            serde_json::from_str::<serde_json::Value>(&response).unwrap(),
        );
        rpc.program_unsubscribe(sub_id).unwrap();
    }

    #[test]
    #[serial]
    fn test_check_signature_subscribe() {
        let GenesisConfigInfo {
            genesis_config,
            mint_keypair,
            ..
        } = create_genesis_config(100);
        let bank = Bank::new_for_tests(&genesis_config);
        let blockhash = bank.last_blockhash();
        let bank_forks = BankForks::new_rw_arc(bank);
        let alice = Keypair::new();

        let past_bank_tx =
            system_transaction::transfer(&mint_keypair, &alice.pubkey(), 1, blockhash);
        let unprocessed_tx =
            system_transaction::transfer(&mint_keypair, &alice.pubkey(), 2, blockhash);
        let processed_tx =
            system_transaction::transfer(&mint_keypair, &alice.pubkey(), 3, blockhash);

        bank_forks
            .read()
            .unwrap()
            .get(0)
            .unwrap()
            .process_transaction(&past_bank_tx)
            .unwrap();

        let next_bank = Bank::new_from_parent(
            bank_forks.read().unwrap().get(0).unwrap(),
            SlotLeader::new_unique(),
            1,
        );
        bank_forks.write().unwrap().insert(next_bank);

        bank_forks
            .read()
            .unwrap()
            .get(1)
            .unwrap()
            .process_transaction(&processed_tx)
            .unwrap();
        let bank1 = bank_forks.read().unwrap().get(1).unwrap().clone();

        let mut cache0 = BlockCommitment::default();
        cache0.increase_confirmation_stake(1, 10);
        let cache1 = BlockCommitment::default();

        let mut block_commitment = HashMap::new();
        block_commitment.entry(0).or_insert(cache0);
        block_commitment.entry(1).or_insert(cache1);
        let block_commitment_cache = BlockCommitmentCache::new(
            block_commitment,
            10,
            CommitmentSlots {
                slot: bank1.slot(),
                ..CommitmentSlots::default()
            },
            bank1.bank_id(),
        );

        let exit = Arc::new(AtomicBool::new(false));
        let optimistically_confirmed_bank =
            OptimisticallyConfirmedBank::locked_from_bank_forks_root(&bank_forks);
        let max_complete_transaction_status_slot = Arc::new(AtomicU64::default());
        let subscriptions = Arc::new(RpcSubscriptions::new_for_tests(
            exit,
            max_complete_transaction_status_slot,
            bank_forks,
            Arc::new(RwLock::new(block_commitment_cache)),
            optimistically_confirmed_bank,
        ));

        let (past_bank_rpc1, mut past_bank_receiver1) =
            rpc_pubsub_service::test_connection(&subscriptions);
        let (past_bank_rpc2, mut past_bank_receiver2) =
            rpc_pubsub_service::test_connection(&subscriptions);
        let (processed_rpc, mut processed_receiver) =
            rpc_pubsub_service::test_connection(&subscriptions);
        let (another_rpc, _another_receiver) = rpc_pubsub_service::test_connection(&subscriptions);
        let (processed_rpc3, mut processed_receiver3) =
            rpc_pubsub_service::test_connection(&subscriptions);

        let past_bank_sub_id1 = past_bank_rpc1
            .signature_subscribe(
                past_bank_tx.signatures[0].to_string(),
                Some(RpcSignatureSubscribeConfig {
                    commitment: Some(CommitmentConfig::processed()),
                    enable_received_notification: Some(false),
                }),
            )
            .unwrap();
        let past_bank_sub_id2 = past_bank_rpc2
            .signature_subscribe(
                past_bank_tx.signatures[0].to_string(),
                Some(RpcSignatureSubscribeConfig {
                    commitment: Some(CommitmentConfig::finalized()),
                    enable_received_notification: Some(false),
                }),
            )
            .unwrap();
        let processed_sub_id = processed_rpc
            .signature_subscribe(
                processed_tx.signatures[0].to_string(),
                Some(RpcSignatureSubscribeConfig {
                    commitment: Some(CommitmentConfig::processed()),
                    enable_received_notification: Some(false),
                }),
            )
            .unwrap();
        another_rpc
            .signature_subscribe(
                unprocessed_tx.signatures[0].to_string(),
                Some(RpcSignatureSubscribeConfig {
                    commitment: Some(CommitmentConfig::processed()),
                    enable_received_notification: Some(false),
                }),
            )
            .unwrap();

        // Add a subscription that gets `received` notifications
        let processed_sub_id3 = processed_rpc3
            .signature_subscribe(
                unprocessed_tx.signatures[0].to_string(),
                Some(RpcSignatureSubscribeConfig {
                    commitment: Some(CommitmentConfig::processed()),
                    enable_received_notification: Some(true),
                }),
            )
            .unwrap();

        assert!(
            subscriptions
                .control
                .signature_subscribed(&unprocessed_tx.signatures[0])
        );
        assert!(
            subscriptions
                .control
                .signature_subscribed(&processed_tx.signatures[0])
        );

        let mut commitment_slots = CommitmentSlots::default();
        let received_slot = 1;
        commitment_slots.slot = received_slot;
        commitment_slots.bank_id = bank1.bank_id();
        subscriptions
            .notify_signatures_received((received_slot, vec![unprocessed_tx.signatures[0]]));
        subscriptions.notify_subscribers(commitment_slots);
        let expected_res =
            RpcSignatureResult::ProcessedSignature(ProcessedSignatureResult { err: None });
        let received_expected_res =
            RpcSignatureResult::ReceivedSignature(ReceivedSignatureResult::ReceivedSignature);
        struct Notification {
            slot: Slot,
            id: u64,
        }

        let expected_notification =
            |exp: Notification, expected_res: &RpcSignatureResult| -> String {
                let json = json!({
                    "jsonrpc": "2.0",
                    "method": "signatureNotification",
                    "params": {
                        "result": {
                            "context": { "slot": exp.slot },
                            "value": expected_res,
                        },
                        "subscription": exp.id,
                    }
                });
                serde_json::to_string(&json).unwrap()
            };

        // Expect to receive a notification from bank 1 because this subscription is
        // looking for 0 confirmations and so checks the current bank
        let expected = expected_notification(
            Notification {
                slot: 1,
                id: past_bank_sub_id1.into(),
            },
            &expected_res,
        );
        let response = past_bank_receiver1.recv();
        assert_eq!(expected, response);

        // Expect to receive a notification from bank 0 because this subscription is
        // looking for 1 confirmation and so checks the past bank
        let expected = expected_notification(
            Notification {
                slot: 0,
                id: past_bank_sub_id2.into(),
            },
            &expected_res,
        );
        let response = past_bank_receiver2.recv();
        assert_eq!(expected, response);

        let expected = expected_notification(
            Notification {
                slot: 1,
                id: processed_sub_id.into(),
            },
            &expected_res,
        );
        let response = processed_receiver.recv();
        assert_eq!(expected, response);

        // Expect a "received" notification
        let expected = expected_notification(
            Notification {
                slot: received_slot,
                id: processed_sub_id3.into(),
            },
            &received_expected_res,
        );
        let response = processed_receiver3.recv();
        assert_eq!(expected, response);

        // Subscription should be automatically removed after notification

        assert!(
            !subscriptions
                .control
                .signature_subscribed(&processed_tx.signatures[0])
        );
        assert!(
            !subscriptions
                .control
                .signature_subscribed(&past_bank_tx.signatures[0])
        );

        // Unprocessed signature subscription should not be removed
        assert!(
            subscriptions
                .control
                .signature_subscribed(&unprocessed_tx.signatures[0])
        );
    }

    #[test]
    #[serial]
    fn test_check_slot_subscribe() {
        let exit = Arc::new(AtomicBool::new(false));
        let GenesisConfigInfo { genesis_config, .. } = create_genesis_config(10_000);
        let bank = Bank::new_for_tests(&genesis_config);
        let bank_forks = BankForks::new_rw_arc(bank);
        let optimistically_confirmed_bank =
            OptimisticallyConfirmedBank::locked_from_bank_forks_root(&bank_forks);
        let max_complete_transaction_status_slot = Arc::new(AtomicU64::default());
        let subscriptions = Arc::new(RpcSubscriptions::new_for_tests(
            exit,
            max_complete_transaction_status_slot,
            bank_forks,
            Arc::new(RwLock::new(BlockCommitmentCache::new_for_tests())),
            optimistically_confirmed_bank,
        ));
        let (rpc, mut receiver) = rpc_pubsub_service::test_connection(&subscriptions);
        let sub_id = rpc.slot_subscribe().unwrap();

        subscriptions
            .control
            .assert_subscribed(&SubscriptionParams::Slot);

        subscriptions.notify_slot(0, 0, 0);
        let response = receiver.recv();

        let expected_res = SlotInfo {
            parent: 0,
            slot: 0,
            root: 0,
        };
        let expected_res_str = serde_json::to_string(&expected_res).unwrap();

        let expected = format!(
            r#"{{"jsonrpc":"2.0","method":"slotNotification","params":{{"result":{expected_res_str},"subscription":0}}}}"#
        );
        assert_eq!(expected, response);

        rpc.slot_unsubscribe(sub_id).unwrap();
        subscriptions
            .control
            .assert_unsubscribed(&SubscriptionParams::Slot);
    }

    #[test]
    #[serial]
    fn test_check_root_subscribe() {
        let exit = Arc::new(AtomicBool::new(false));
        let GenesisConfigInfo { genesis_config, .. } = create_genesis_config(10_000);
        let bank = Bank::new_for_tests(&genesis_config);
        let bank_forks = BankForks::new_rw_arc(bank);
        let optimistically_confirmed_bank =
            OptimisticallyConfirmedBank::locked_from_bank_forks_root(&bank_forks);
        let max_complete_transaction_status_slot = Arc::new(AtomicU64::default());
        let subscriptions = Arc::new(RpcSubscriptions::new_for_tests(
            exit,
            max_complete_transaction_status_slot,
            bank_forks,
            Arc::new(RwLock::new(BlockCommitmentCache::new_for_tests())),
            optimistically_confirmed_bank,
        ));
        let (rpc, mut receiver) = rpc_pubsub_service::test_connection(&subscriptions);
        let sub_id = rpc.root_subscribe().unwrap();

        subscriptions
            .control
            .assert_subscribed(&SubscriptionParams::Root);

        subscriptions.notify_roots(vec![2, 1, 3]);

        for expected_root in 1..=3 {
            let response = receiver.recv();

            let expected_res_str =
                serde_json::to_string(&serde_json::to_value(expected_root).unwrap()).unwrap();
            let expected = format!(
                r#"{{"jsonrpc":"2.0","method":"rootNotification","params":{{"result":{expected_res_str},"subscription":0}}}}"#
            );
            assert_eq!(expected, response);
        }

        rpc.root_unsubscribe(sub_id).unwrap();
        subscriptions
            .control
            .assert_unsubscribed(&SubscriptionParams::Root);
    }

    #[test]
    #[serial]
    fn test_gossip_separate_account_notifications() {
        let GenesisConfigInfo {
            genesis_config,
            mint_keypair,
            ..
        } = create_genesis_config(100);
        let bank = Bank::new_for_tests(&genesis_config);
        let blockhash = bank.last_blockhash();
        let bank_forks = BankForks::new_rw_arc(bank);
        let bank0 = bank_forks.read().unwrap().get(0).unwrap();
        let bank1 = Bank::new_from_parent(bank0.clone(), SlotLeader::default(), 1);
        bank_forks.write().unwrap().insert(bank1);
        let bank2 = Bank::new_from_parent(bank0, SlotLeader::default(), 2);
        bank_forks.write().unwrap().insert(bank2);

        let alice = Keypair::from_base58_string(
            "sfLnS4rZ5a8gXke3aGxCgM6usFAVPxLUaBSRdssGY9uS5eoiEWQ41CqDcpXbcekpKsie8Lyy3LNFdhEvjUE1wd9",
        );

        let optimistically_confirmed_bank =
            OptimisticallyConfirmedBank::locked_from_bank_forks_root(&bank_forks);
        let mut pending_optimistically_confirmed_banks = HashSet::new();

        let exit = Arc::new(AtomicBool::new(false));
        let max_complete_transaction_status_slot = Arc::new(AtomicU64::default());
        let subscriptions = Arc::new(RpcSubscriptions::new_for_tests(
            exit,
            max_complete_transaction_status_slot,
            bank_forks.clone(),
            Arc::new(RwLock::new(BlockCommitmentCache::new_for_tests_with_slots(
                1, 1,
            ))),
            optimistically_confirmed_bank.clone(),
        ));
        let (rpc0, mut receiver0) = rpc_pubsub_service::test_connection(&subscriptions);
        let (rpc1, mut receiver1) = rpc_pubsub_service::test_connection(&subscriptions);
        let sub_id0 = rpc0
            .account_subscribe(
                alice.pubkey().to_string(),
                Some(RpcAccountInfoConfig {
                    commitment: Some(CommitmentConfig::confirmed()),
                    encoding: None,
                    data_slice: None,
                    min_context_slot: None,
                }),
            )
            .unwrap();

        assert!(subscriptions.control.account_subscribed(&alice.pubkey()));
        rpc0.block_until_processed(&subscriptions);

        let tx = system_transaction::create_account(
            &mint_keypair,
            &alice,
            blockhash,
            1,
            16,
            &stake::program::id(),
        );

        // Add the transaction to the 1st bank and then freeze the bank
        let bank1 = bank_forks.write().unwrap().get(1).unwrap();
        bank1.process_transaction(&tx).unwrap();
        bank1.freeze();
        let bank1_hash = bank1.hash();

        // Add the same transaction to the unfrozen 2nd bank
        bank_forks
            .read()
            .unwrap()
            .get(2)
            .unwrap()
            .process_transaction(&tx)
            .unwrap();
        let bank2_pending_hash = Hash::new_unique();

        // First, notify the unfrozen bank first to queue pending notification
        let mut highest_confirmed_slot: Slot = 0;
        let mut highest_root_slot: Slot = 0;
        let mut last_notified_confirmed_slot: Slot = 0;
        let prioritization_fee_cache_inner: Option<Arc<PrioritizationFeeCache>> = None;
        let prioritization_fee_cache = prioritization_fee_cache_inner.as_deref();

        OptimisticallyConfirmedBankTracker::process_notification(
            (
                BankNotification::OptimisticallyConfirmed(2, bank2_pending_hash),
                None,
            ),
            &bank_forks,
            &optimistically_confirmed_bank,
            &subscriptions,
            &mut pending_optimistically_confirmed_banks,
            &mut last_notified_confirmed_slot,
            &mut highest_confirmed_slot,
            &mut highest_root_slot,
            &None,
            prioritization_fee_cache,
            &None, // no dependency tracker
        );

        // Now, notify the frozen bank and ensure its notifications are processed
        highest_confirmed_slot = 0;
        OptimisticallyConfirmedBankTracker::process_notification(
            (
                BankNotification::OptimisticallyConfirmed(1, bank1_hash),
                None, /* no dependency work */
            ),
            &bank_forks,
            &optimistically_confirmed_bank,
            &subscriptions,
            &mut pending_optimistically_confirmed_banks,
            &mut last_notified_confirmed_slot,
            &mut highest_confirmed_slot,
            &mut highest_root_slot,
            &None,
            prioritization_fee_cache,
            &None, // no dependency tracker
        );

        let response = receiver0.recv();
        let expected = json!({
           "jsonrpc": "2.0",
           "method": "accountNotification",
           "params": {
               "result": {
                   "context": { "slot": 1 },
                   "value": {
                       "data": "1111111111111111",
                       "executable": false,
                       "lamports": 1,
                       "owner": "Stake11111111111111111111111111111111111111",
                       "rentEpoch": u64::MAX,
                       "space": 16,
                    },
               },
               "subscription": 0,
           }
        });
        assert_eq!(
            expected,
            serde_json::from_str::<serde_json::Value>(&response).unwrap(),
        );
        rpc0.account_unsubscribe(sub_id0).unwrap();
        rpc0.block_until_processed(&subscriptions);

        let sub_id1 = rpc1
            .account_subscribe(
                alice.pubkey().to_string(),
                Some(RpcAccountInfoConfig {
                    commitment: Some(CommitmentConfig::confirmed()),
                    encoding: None,
                    data_slice: None,
                    min_context_slot: None,
                }),
            )
            .unwrap();
        rpc1.block_until_processed(&subscriptions);

        let bank2 = bank_forks.read().unwrap().get(2).unwrap();
        bank2.freeze();
        assert!(pending_optimistically_confirmed_banks.remove(&(2, bank2_pending_hash)));
        pending_optimistically_confirmed_banks.insert((2, bank2.hash()));
        highest_confirmed_slot = 0;
        OptimisticallyConfirmedBankTracker::process_notification(
            (
                BankNotification::Frozen(bank2),
                None, /* no dependency work */
            ),
            &bank_forks,
            &optimistically_confirmed_bank,
            &subscriptions,
            &mut pending_optimistically_confirmed_banks,
            &mut last_notified_confirmed_slot,
            &mut highest_confirmed_slot,
            &mut highest_root_slot,
            &None,
            prioritization_fee_cache,
            &None, // no dependency tracker
        );
        let response = receiver1.recv();
        let expected = json!({
           "jsonrpc": "2.0",
           "method": "accountNotification",
           "params": {
               "result": {
                   "context": { "slot": 2 },
                   "value": {
                       "data": "1111111111111111",
                       "executable": false,
                       "lamports": 1,
                       "owner": "Stake11111111111111111111111111111111111111",
                       "rentEpoch": u64::MAX,
                       "space": 16,
                    },
               },
               "subscription": 3,
           }
        });
        assert_eq!(
            expected,
            serde_json::from_str::<serde_json::Value>(&response).unwrap(),
        );
        rpc1.account_unsubscribe(sub_id1).unwrap();

        assert!(!subscriptions.control.account_subscribed(&alice.pubkey()));
    }

    fn make_logs_result(signature: &str, subscription_id: u64) -> serde_json::Value {
        json!({
            "jsonrpc": "2.0",
            "method": "logsNotification",
            "params": {
                "result": {
                    "context": {
                        "slot": 0
                    },
                    "value": {
                        "signature": signature,
                        "err": null,
                        "logs": [
                            "Program 11111111111111111111111111111111 invoke [1]",
                            "Program 11111111111111111111111111111111 success"
                        ]
                    }
                },
                "subscription": subscription_id
            }
        })
    }

    #[test]
    #[serial]
    fn test_logs_subscribe() {
        let GenesisConfigInfo {
            genesis_config,
            mint_keypair,
            ..
        } = create_genesis_config(100);
        let bank = Bank::new_for_tests(&genesis_config);
        let blockhash = bank.last_blockhash();
        let bank_forks = BankForks::new_rw_arc(bank);

        let alice = Keypair::new();

        let exit = Arc::new(AtomicBool::new(false));
        let max_complete_transaction_status_slot = Arc::new(AtomicU64::default());
        let optimistically_confirmed_bank =
            OptimisticallyConfirmedBank::locked_from_bank_forks_root(&bank_forks);
        let subscriptions = Arc::new(RpcSubscriptions::new_for_tests(
            exit,
            max_complete_transaction_status_slot,
            bank_forks.clone(),
            Arc::new(RwLock::new(BlockCommitmentCache::new_for_tests())),
            optimistically_confirmed_bank,
        ));

        let sub_config = RpcTransactionLogsConfig {
            commitment: Some(CommitmentConfig::processed()),
        };

        let (rpc_all, mut receiver_all) = rpc_pubsub_service::test_connection(&subscriptions);
        let sub_id_for_all = rpc_all
            .logs_subscribe(RpcTransactionLogsFilter::All, Some(sub_config.clone()))
            .unwrap();
        assert!(subscriptions.control.logs_subscribed(None));

        let (rpc_alice, mut receiver_alice) = rpc_pubsub_service::test_connection(&subscriptions);
        let sub_id_for_alice = rpc_alice
            .logs_subscribe(
                RpcTransactionLogsFilter::Mentions(vec![alice.pubkey().to_string()]),
                Some(sub_config),
            )
            .unwrap();
        assert!(subscriptions.control.logs_subscribed(Some(&alice.pubkey())));
        rpc_alice.block_until_processed(&subscriptions);

        let tx = system_transaction::create_account(
            &mint_keypair,
            &alice,
            blockhash,
            1,
            0,
            &system_program::id(),
        );

        assert!(
            bank_forks
                .read()
                .unwrap()
                .get(0)
                .unwrap()
                .process_transaction_with_metadata(tx.clone())
                .is_ok()
        );

        subscriptions.notify_subscribers(CommitmentSlots::new_from_slot(0));

        let expected_response_all =
            make_logs_result(&tx.signatures[0].to_string(), u64::from(sub_id_for_all));
        let response_all = receiver_all.recv();
        assert_eq!(
            expected_response_all,
            serde_json::from_str::<serde_json::Value>(&response_all).unwrap(),
        );
        let expected_response_alice =
            make_logs_result(&tx.signatures[0].to_string(), u64::from(sub_id_for_alice));
        let response_alice = receiver_alice.recv();
        assert_eq!(
            expected_response_alice,
            serde_json::from_str::<serde_json::Value>(&response_alice).unwrap(),
        );

        rpc_all.logs_unsubscribe(sub_id_for_all).unwrap();
        assert!(!subscriptions.control.logs_subscribed(None));
        rpc_alice.logs_unsubscribe(sub_id_for_alice).unwrap();
        assert!(!subscriptions.control.logs_subscribed(Some(&alice.pubkey())));
    }

    #[test]
    fn test_total_subscriptions() {
        let GenesisConfigInfo { genesis_config, .. } = create_genesis_config(100);
        let bank = Bank::new_for_tests(&genesis_config);
        let max_complete_transaction_status_slot = Arc::new(AtomicU64::default());
        let bank_forks = BankForks::new_rw_arc(bank);
        let subscriptions = Arc::new(RpcSubscriptions::default_with_bank_forks(
            max_complete_transaction_status_slot,
            bank_forks,
        ));

        let (rpc1, _receiver1) = rpc_pubsub_service::test_connection(&subscriptions);
        let sub_id1 = rpc1
            .account_subscribe(Pubkey::default().to_string(), None)
            .unwrap();

        assert_eq!(subscriptions.total(), 1);

        let (rpc2, _receiver2) = rpc_pubsub_service::test_connection(&subscriptions);
        let sub_id2 = rpc2
            .program_subscribe(Pubkey::default().to_string(), None)
            .unwrap();

        assert_eq!(subscriptions.total(), 2);

        let (rpc3, _receiver3) = rpc_pubsub_service::test_connection(&subscriptions);
        let sub_id3 = rpc3
            .logs_subscribe(RpcTransactionLogsFilter::All, None)
            .unwrap();
        assert_eq!(subscriptions.total(), 3);

        let (rpc4, _receiver4) = rpc_pubsub_service::test_connection(&subscriptions);
        let sub_id4 = rpc4
            .signature_subscribe(Signature::default().to_string(), None)
            .unwrap();

        assert_eq!(subscriptions.total(), 4);

        let (rpc5, _receiver5) = rpc_pubsub_service::test_connection(&subscriptions);
        let sub_id5 = rpc5.slot_subscribe().unwrap();

        assert_eq!(subscriptions.total(), 5);

        let (rpc6, _receiver6) = rpc_pubsub_service::test_connection(&subscriptions);
        let sub_id6 = rpc6.root_subscribe().unwrap();

        assert_eq!(subscriptions.total(), 6);

        // Add duplicate account subscription, but it shouldn't increment the count.
        let (rpc7, _receiver7) = rpc_pubsub_service::test_connection(&subscriptions);
        let sub_id7 = rpc7
            .account_subscribe(Pubkey::default().to_string(), None)
            .unwrap();
        assert_eq!(subscriptions.total(), 6);

        rpc1.account_unsubscribe(sub_id1).unwrap();
        assert_eq!(subscriptions.total(), 6);

        rpc7.account_unsubscribe(sub_id7).unwrap();
        assert_eq!(subscriptions.total(), 5);

        rpc2.program_unsubscribe(sub_id2).unwrap();
        assert_eq!(subscriptions.total(), 4);

        rpc3.logs_unsubscribe(sub_id3).unwrap();
        assert_eq!(subscriptions.total(), 3);

        rpc4.signature_unsubscribe(sub_id4).unwrap();
        assert_eq!(subscriptions.total(), 2);

        rpc5.slot_unsubscribe(sub_id5).unwrap();
        assert_eq!(subscriptions.total(), 1);

        rpc6.root_unsubscribe(sub_id6).unwrap();
        assert_eq!(subscriptions.total(), 0);
    }
}
