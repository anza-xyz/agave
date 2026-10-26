//! Fast-leader-handover replay helpers.

use {
    super::{
        ProcessActiveBanksContext, ReplayStage, ReplayStageError,
        dead_slots::{
            DeadSlotLogLevel, DeadSlotNotifications, mark_hard_dead_slot,
            mark_hard_dead_slot_notifications,
        },
        events::SlotEvent,
    },
    crate::consensus::progress_map::{DeadSlotReason, ProgressMap},
    agave_event_system::publisher::Publisher,
    agave_votor_messages::consensus_message::BlockId,
    solana_clock::Slot,
    solana_entry::block_component::VersionedUpdateParent,
    solana_ledger::{
        blockstore::{Blockstore, UpdateParentReceiver},
        blockstore_meta::{SlotMeta, UpdateParentInfo},
        blockstore_processor::AsyncVerificationProgress,
        entry_notifier_interface::EntryUpdateParentInfo,
        entry_notifier_service::{EntryNotification, EntryNotifierSender},
    },
    solana_pubkey::Pubkey,
    solana_runtime::{
        bank::Bank,
        bank_forks::BankForks,
        leader_schedule_utils::leader_slot_index,
        transaction_execution::{
            TransactionHistoryPurgeInput, TransactionHistoryPurgeSource, TransactionStatusSender,
        },
    },
    std::sync::{Arc, RwLock},
};

/// Replay-start decision for a child bank discovered from blockstore metadata.
pub(super) enum ChildBankReplayStart {
    /// Create the bank and replay from shred zero.
    FromStart,
    /// Create the bank and begin replay at the `UpdateParent` FEC-set boundary.
    FromUpdateParent(u64),
    /// Do not create the bank yet. The local parent information is not
    /// coherent enough to safely choose a replay start.
    Defer,
}

/// Return the UpdateParent replay offset recorded in SlotMeta, if it is
/// usable from the currently rooted fork.
fn update_parent_replay_offset(slot: Slot, slot_meta: &SlotMeta, root: Slot) -> Option<u64> {
    if !slot_meta.has_update_parent() || leader_slot_index(slot) != 0 {
        return None;
    }
    let parent_slot = slot_meta.parent_slot?;
    (root <= parent_slot && parent_slot < slot).then_some(u64::from(slot_meta.replay_fec_set_index))
}

/// Whether `bank` was created on the parent that the UpdateParent recorded in
/// `slot_meta` switches to, i.e. it was already restarted from the UpdateParent.
fn is_restarted_from_update_parent(bank: &Bank, slot_meta: &SlotMeta) -> bool {
    let parent_slot = bank.parent_slot();

    slot_meta.has_update_parent()
        && slot_meta.parent_slot == Some(parent_slot)
        // Genesis doesn't have a block id.
        && (parent_slot == 0 || bank.parent_block_id() == Some(slot_meta.parent_block_id))
}

/// Whether replay still has to restart `bank` from the UpdateParent recorded in
/// blockstore: the UpdateParent is usable and `bank` was not yet recreated on
/// its parent.
pub(super) fn awaits_update_parent_restart(
    blockstore: &Blockstore,
    bank: &Bank,
    root: Slot,
) -> bool {
    let slot = bank.slot();
    let Some(slot_meta) = blockstore.meta(slot).expect("Blockstore should not fail") else {
        return false;
    };
    update_parent_replay_offset(slot, &slot_meta, root).is_some()
        && !is_restarted_from_update_parent(bank, &slot_meta)
}

/// Decide whether a newly discovered child bank should replay from the
/// beginning, from an `UpdateParent` FEC set, or wait for coherent metadata.
pub(super) fn child_bank_replay_start(
    blockstore: &Blockstore,
    parent_bank: &Bank,
    parent_slot: Slot,
    child_slot: Slot,
) -> ChildBankReplayStart {
    let Some(slot_meta) = blockstore
        .meta(child_slot)
        .expect("Blockstore should not fail")
    else {
        return ChildBankReplayStart::Defer;
    };

    // No lock is held between get_slots_since and fetching the slot meta, so
    // SlotMeta could have been updated in between. If so, continue and the
    // next iteration of generate_new_bank_forks will have consistent values.
    if slot_meta.parent_slot != Some(parent_slot) {
        return ChildBankReplayStart::Defer;
    }

    // Genesis doesn't have a block id.
    if parent_slot != 0 && parent_bank.block_id() != Some(slot_meta.parent_block_id) {
        // There were duplicate blocks in this slot and we have the wrong one
        // replayed. Do not continue down this fork. If this fork ends up
        // being ParentReady, votor will repair the duplicate parent block and
        // perform the switch so replay can continue.
        return ChildBankReplayStart::Defer;
    }

    let num_shreds = u64::from(slot_meta.replay_fec_set_index);
    if !slot_meta.has_update_parent() {
        return ChildBankReplayStart::FromStart;
    }

    info!(
        "slot {child_slot}: replay offset {} shreds from parent {:?}",
        num_shreds, slot_meta.parent_slot
    );
    ChildBankReplayStart::FromUpdateParent(num_shreds)
}

fn notify_entry_update_parent(
    sender: Option<&EntryNotifierSender>,
    update_parent: EntryUpdateParentInfo,
) {
    if let Some(sender) = sender
        && let Err(err) = sender.send(EntryNotification::UpdateParent(update_parent))
    {
        warn!("UpdateParent entry notification send failed: {err:?}");
    }
}

/// Clear an in-progress bank so the next replay iteration recreates it from
/// the current UpdateParent parent and FEC-set offset recorded in `SlotMeta`.
#[allow(clippy::too_many_arguments)]
fn try_restart_slot_from_update_parent(
    my_pubkey: &Pubkey,
    blockstore: &Blockstore,
    bank_forks: &RwLock<BankForks>,
    progress: &mut ProgressMap,
    async_verification_freelist: &mut Vec<AsyncVerificationProgress>,
    slot: Slot,
    source: TransactionHistoryPurgeSource,
    entry_notification_sender: Option<&EntryNotifierSender>,
    transaction_status_sender: Option<&TransactionStatusSender>,
    slot_event_publisher: &mut Publisher<SlotEvent>,
) -> Result<bool, ReplayStageError> {
    if blockstore.is_dead(slot) {
        return Ok(false);
    }
    let Some(slot_meta) = blockstore.meta(slot).expect("Blockstore should not fail") else {
        return Ok(false);
    };
    let Some(replay_fec_set_index) =
        update_parent_replay_offset(slot, &slot_meta, bank_forks.read().unwrap().root())
    else {
        return Ok(false);
    };

    // Skip if neither replay bank nor progress exists. If progress exists
    // without a bank, clear it as stale state so the next replay iteration
    // can recreate the bank from the updated SlotMeta.
    let bank = bank_forks.read().unwrap().get(slot);
    if bank.is_none() && !progress.contains_key(&slot) {
        return Ok(false);
    }
    // A bank whose replay was cancelled is cleared too: its cancellation was decided from its
    // parent before the UpdateParent, so the bank recreated on the new parent is decided again.
    // Clearing waits for its in-flight execution, which is rare enough to accept.
    if bank.as_ref().is_some_and(|bank| {
        !bank.should_replay_from_blockstore()
            || !bank.feature_set.snapshot().alpenglow_fast_leader_handover
    }) {
        return Ok(false);
    }
    let dead_reason = progress
        .get(&slot)
        .and_then(|progress| progress.dead_reason.clone());
    if dead_reason.as_ref().is_some_and(|reason| {
        !matches!(
            reason,
            DeadSlotReason::ReplayFailureBeforeUpdateParent
                | DeadSlotReason::ReplayFailureAtUpdateParent(_)
        )
    }) {
        return Ok(false);
    }

    // Check if we've already replayed past the UpdateParent marker.
    let current_num_shreds = progress
        .get(&slot)
        .map(|p| p.replay_progress.read().unwrap().num_shreds)
        .unwrap_or(0);
    let failed_at_replay_fec_set_index = matches!(
        dead_reason,
        Some(DeadSlotReason::ReplayFailureAtUpdateParent(failed_index))
            if failed_index == replay_fec_set_index
    );

    // Replay normally restarts a bank that is at the boundary when it reaches the UpdateParent
    // marker, but a cancelled bank is never replayed again. So unless it is the bank already
    // recreated on the new parent, it is restarted here.
    let cancelled_before_restart = bank.as_ref().is_some_and(|bank| {
        bank.is_replay_cancel_requested() && !is_restarted_from_update_parent(bank, &slot_meta)
    });
    if current_num_shreds > replay_fec_set_index
        || (current_num_shreds == replay_fec_set_index
            && !failed_at_replay_fec_set_index
            && !cancelled_before_restart)
    {
        return Ok(false);
    }

    // Clear and let generate_new_bank_forks restart from replay_fec_set_index.
    info!(
        "{my_pubkey}: restarting slot {slot} from replay_fec_set_index {replay_fec_set_index} via \
         {} (was at {current_num_shreds} shreds)",
        source.as_str(),
    );
    let cleared_bank_id = bank.map(|bank| bank.bank_id());
    ReplayStage::clear_slots(
        [slot],
        bank_forks,
        progress,
        async_verification_freelist,
        transaction_status_sender.map(|transaction_status_sender| {
            (
                transaction_status_sender,
                source,
                TransactionHistoryPurgeInput::ReplayStage,
            )
        }),
        slot_event_publisher,
    )?;
    if let Some(cleared_bank_id) = cleared_bank_id {
        let update_parent = UpdateParentInfo::from_slot_meta(slot, &slot_meta)
            .expect("UpdateParent metadata must include a parent slot");
        notify_entry_update_parent(
            entry_notification_sender,
            EntryUpdateParentInfo {
                slot,
                cleared_bank_id,
                parent_slot: update_parent.parent_slot,
                parent_block_id: BlockId::from(update_parent.parent_block_id),
            },
        );
    }
    Ok(true)
}

/// Revisit soft-dead slots as more shreds arrive.
///
/// If an UpdateParent marker is now visible in SlotMeta, replay is restarted
/// from the marker's FEC set. If the slot completes without a marker, the
/// soft-dead state is promoted to a durable hard-dead slot. Returns whether a
/// slot was restarted.
#[allow(clippy::too_many_arguments)]
pub(super) fn process_soft_dead_slots(
    my_pubkey: &Pubkey,
    blockstore: &Arc<Blockstore>,
    bank_forks: &RwLock<BankForks>,
    rpc_subscriptions: &Option<Arc<solana_rpc::rpc_subscriptions::RpcSubscriptions>>,
    slot_status_notifier: &Option<solana_rpc::slot_status_notifier::SlotStatusNotifier>,
    progress: &mut ProgressMap,
    async_verification_freelist: &mut Vec<AsyncVerificationProgress>,
    entry_notification_sender: Option<&EntryNotifierSender>,
    transaction_status_sender: Option<&TransactionStatusSender>,
    slot_event_publisher: &mut Publisher<SlotEvent>,
) -> Result<bool, ReplayStageError> {
    let soft_dead_slots = progress
        .iter()
        .filter_map(|(&slot, progress)| {
            matches!(
                progress.dead_reason,
                Some(
                    DeadSlotReason::ReplayFailureBeforeUpdateParent
                        | DeadSlotReason::ReplayFailureAtUpdateParent(_)
                )
            )
            .then_some(slot)
        })
        .collect::<Vec<_>>();

    let mut restarted = false;
    for slot in soft_dead_slots {
        if blockstore.is_dead(slot) {
            if let Some(progress) = progress.get_mut(&slot) {
                progress.mark_dead(DeadSlotReason::Hard);
            }
            continue;
        }

        let Some(slot_meta) = blockstore.meta(slot).expect("Blockstore should not fail") else {
            continue;
        };
        let replay_offset =
            update_parent_replay_offset(slot, &slot_meta, bank_forks.read().unwrap().root());

        if replay_offset.is_some() {
            restarted |= try_restart_slot_from_update_parent(
                my_pubkey,
                blockstore.as_ref(),
                bank_forks,
                progress,
                async_verification_freelist,
                slot,
                TransactionHistoryPurgeSource::SoftDeadSlot,
                entry_notification_sender,
                transaction_status_sender,
                slot_event_publisher,
            )?;
            continue;
        }

        if slot_meta.has_update_parent() || slot_meta.is_full() {
            let (err, log_level) = if slot_meta.has_update_parent() {
                (
                    "error: replay failed before UpdateParent, and the UpdateParent metadata is \
                     invalid"
                        .to_string(),
                    DeadSlotLogLevel::Error,
                )
            } else {
                (
                    "error: replay failed before a usable UpdateParent marker, and the completed \
                     slot cannot replay from UpdateParent"
                        .to_string(),
                    DeadSlotLogLevel::Info,
                )
            };
            let bank = bank_forks.read().unwrap().get(slot);
            if let Some(bank) = bank {
                let notifications = DeadSlotNotifications {
                    blockstore: blockstore.clone(),
                    rpc_subscriptions: rpc_subscriptions.clone(),
                    slot_status_notifier: slot_status_notifier.clone(),
                };
                mark_hard_dead_slot_notifications(&bank, err, log_level, progress, &notifications);
            }
        }
    }
    Ok(restarted)
}

/// Handles UpdateParent signals by clearing slot state so replay restarts from
/// the new parent. Skips live own-leader banks, slots replay has not started,
/// and slots that already replayed past the UpdateParent marker.
#[allow(clippy::too_many_arguments)]
pub(super) fn handle_update_parent_interrupts(
    my_pubkey: &Pubkey,
    blockstore: &Blockstore,
    bank_forks: &RwLock<BankForks>,
    progress: &mut ProgressMap,
    async_verification_freelist: &mut Vec<AsyncVerificationProgress>,
    update_parent_receiver: &UpdateParentReceiver,
    entry_notification_sender: Option<&EntryNotifierSender>,
    transaction_status_sender: Option<&TransactionStatusSender>,
    slot_event_publisher: &mut Publisher<SlotEvent>,
) -> Result<(), ReplayStageError> {
    while let Ok(signal) = update_parent_receiver.try_recv() {
        try_restart_slot_from_update_parent(
            my_pubkey,
            blockstore,
            bank_forks,
            progress,
            async_verification_freelist,
            signal.slot,
            TransactionHistoryPurgeSource::UpdateParentSignal,
            entry_notification_sender,
            transaction_status_sender,
            slot_event_publisher,
        )?;
    }
    Ok(())
}

/// Restart an obsolete optimistic-parent bank after replay reaches the
/// `UpdateParent` marker itself. Returns whether the bank was cleared.
#[allow(clippy::too_many_arguments)]
pub(super) fn handle_abandoned_bank(
    process_active_banks_context: &ProcessActiveBanksContext,
    bank: &Arc<Bank>,
    bank_slot: Slot,
    update_parent: &VersionedUpdateParent,
    bank_forks: &RwLock<BankForks>,
    progress: &mut ProgressMap,
    async_verification_freelist: &mut Vec<AsyncVerificationProgress>,
    slot_event_publisher: &mut Publisher<SlotEvent>,
) -> Result<bool, ReplayStageError> {
    bank.clear_accounts_lt_hash_async_progress_is_at_end();
    // Handle UpdateParent marker during fast leader handover. The leader
    // built on an optimistic parent that didn't match the ParentReady event.
    //
    // We clear the bank and remove the progress entry. The bank will be
    // recreated with the correct parent by generate_new_bank_forks, which
    // reads slot meta to determine both the new parent and the correct
    // replay offset (replay_fec_set_index).
    let (new_parent_slot, new_parent_block_id) = match update_parent {
        VersionedUpdateParent::V1(update_parent) => (
            update_parent.new_parent_slot,
            update_parent.new_parent_block_id,
        ),
    };

    datapoint_info!(
        "replay-stage-update-parent",
        ("slot", bank_slot, i64),
        ("old_parent_slot", bank.parent_slot(), i64),
        ("new_parent_slot", new_parent_slot, i64),
    );

    info!(
        "AbandonedBank at slot {bank_slot}: switching parent from {} to {new_parent_slot}",
        bank.parent_slot()
    );

    let update_parent_ready = !process_active_banks_context.blockstore.is_dead(bank_slot)
        && process_active_banks_context
            .blockstore
            .meta(bank_slot)
            .expect("Blockstore operations must succeed")
            .is_some_and(|slot_meta| {
                update_parent_replay_offset(
                    bank_slot,
                    &slot_meta,
                    bank_forks.read().unwrap().root(),
                )
                .is_some()
            });
    if !update_parent_ready {
        let dead_slot_context = process_active_banks_context.dead_slot_context();
        mark_hard_dead_slot(
            bank,
            "error: replay abandoned bank for an unusable UpdateParent".to_string(),
            DeadSlotLogLevel::Error,
            progress,
            &dead_slot_context,
        );
        let _ = slot_event_publisher.publish(&SlotEvent::execution_finished(
            bank_slot,
            bank.bank_id().into(),
            false,
        ));
        return Ok(false);
    }

    // Clear the bank from bank_forks. It will be recreated with the correct
    // parent by generate_new_bank_forks on the next iteration.
    ReplayStage::clear_slots(
        [bank_slot],
        bank_forks,
        progress,
        async_verification_freelist,
        process_active_banks_context
            .transaction_status_sender
            .as_ref()
            .map(|transaction_status_sender| {
                (
                    transaction_status_sender,
                    TransactionHistoryPurgeSource::AbandonedBank,
                    TransactionHistoryPurgeInput::ReplayStage,
                )
            }),
        slot_event_publisher,
    )?;

    notify_entry_update_parent(
        process_active_banks_context
            .entry_notification_sender
            .as_ref(),
        EntryUpdateParentInfo {
            slot: bank_slot,
            cleared_bank_id: bank.bank_id(),
            parent_slot: new_parent_slot,
            parent_block_id: new_parent_block_id,
        },
    );
    Ok(true)
}
