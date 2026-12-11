use {
    super::{Error, Result},
    agave_votor::event::{CompletedBlock, VotorEvent, VotorEventSender},
    agave_votor_messages::consensus_message::BlockId,
    crossbeam_channel::Receiver,
    solana_clock::Slot,
    solana_entry::{
        block_component::BlockComponent, entry::Entry, recorder_message::RecorderMessage,
    },
    solana_hash::Hash,
    solana_ledger::{
        blockstore::Blockstore,
        shred::{self, ProcessShredsStats, get_data_shred_bytes_per_batch_typical},
    },
    solana_poh::poh_recorder::WorkingBankMessage,
    solana_runtime::bank::Bank,
    std::{
        sync::Arc,
        time::{Duration, Instant},
    },
    wincode::serialized_size,
};

const ENTRY_COALESCE_DURATION: Duration = Duration::from_millis(50);

#[derive(Debug)]
#[allow(clippy::large_enum_variant)]
pub(super) enum BroadcastItem {
    /// A channel-only signal that a new slot has started. This is never
    /// serialized into a shred.
    SlotStart,
    Component(BlockComponent),
}

pub(super) struct ReceiveResults {
    pub item: BroadcastItem,
    pub bank: Arc<Bank>,
    /// True if the last item received completes the bank's slot.
    pub is_last_in_slot: bool,
}

const fn get_target_batch_bytes_default() -> u64 {
    // Empirically discovered to be a good balance between avoiding padding and
    // not delaying broadcast.
    2 * get_data_shred_bytes_per_batch_typical()
}

const fn get_target_batch_pad_bytes() -> u64 {
    // Less than 5% padding is acceptable overhead. Let's not push our luck.
    get_data_shred_bytes_per_batch_typical() / 20
}

fn get_max_batch_byte_count(serialized_batch_byte_count: u64) -> u64 {
    let next_full_batch_byte_count = serialized_batch_byte_count
        .div_ceil(get_data_shred_bytes_per_batch_typical())
        .saturating_mul(get_data_shred_bytes_per_batch_typical());
    next_full_batch_byte_count.max(get_target_batch_bytes_default())
}

fn keep_coalescing_entries(
    is_last_in_slot: bool,
    serialized_batch_byte_count: u64,
    max_batch_byte_count: u64,
    process_stats: &mut ProcessShredsStats,
) -> bool {
    if is_last_in_slot {
        // The slot has ended.
        process_stats.coalesce_exited_slot_ended += 1;
        return false;
    } else if serialized_batch_byte_count >= max_batch_byte_count {
        // Exceeded the max batch byte count.
        process_stats.coalesce_exited_hit_max += 1;
        return false;
    }
    let typical = get_data_shred_bytes_per_batch_typical();
    let remaining_bytes = serialized_batch_byte_count % typical;
    let bytes_to_fill_erasure_batch = if remaining_bytes == 0 {
        0
    } else {
        typical - remaining_bytes
    };
    if bytes_to_fill_erasure_batch < get_target_batch_pad_bytes() {
        // We're close enough to tightly packing erasure batches. Just send it.
        process_stats.coalesce_exited_tightly_packed += 1;
        return false;
    }
    true
}

pub(super) fn recv_slot_components(
    receiver: &Receiver<WorkingBankMessage>,
    carryover_message: &mut Option<WorkingBankMessage>,
    process_stats: &mut ProcessShredsStats,
) -> Result<ReceiveResults> {
    loop {
        if let Some(result) =
            recv_slot_components_maybe_empty(receiver, carryover_message, process_stats)?
        {
            return Ok(result);
        }
    }
}

fn recv_slot_components_maybe_empty(
    receiver: &Receiver<WorkingBankMessage>,
    carryover_message: &mut Option<WorkingBankMessage>,
    process_stats: &mut ProcessShredsStats,
) -> Result<Option<ReceiveResults>> {
    let recv_start = Instant::now();

    // If there is a carryover message, use it. Else, see if there is a new message.
    let WorkingBankMessage {
        mut bank,
        message,
        mut is_last_in_slot,
    } = match carryover_message.take() {
        Some(carryover) => carryover,
        None => receiver.recv_timeout(Duration::new(1, 0))?,
    };

    let mut entries: Vec<Entry> = match message {
        RecorderMessage::SlotStart => {
            // Slot start is a channel-only control signal. Return it immediately
            // so broadcast can create and transmit the block header without
            // waiting for the first entry.
            process_stats.receive_elapsed = recv_start.elapsed().as_micros() as u64;

            return Ok(Some(ReceiveResults {
                item: BroadcastItem::SlotStart,
                bank,
                is_last_in_slot,
            }));
        }
        RecorderMessage::Marker(marker) => {
            // If the first thing is a block marker, return it immediately
            process_stats.receive_elapsed = recv_start.elapsed().as_micros() as u64;

            return Ok(Some(ReceiveResults {
                item: BroadcastItem::Component(BlockComponent::BlockMarker(marker)),
                bank,
                is_last_in_slot,
            }));
        }
        RecorderMessage::Entry { entry, .. } => {
            vec![entry]
        }
    };

    let mut serialized_batch_byte_count = serialized_size(&entries)?;

    // Determine the maximum batch size we will allow for coalescing. Normally
    // this would just be the default target batch size, but if the first entry
    // already exceeded that target, try to build towards the next batch boundary
    // to avoid excessive padding.
    let mut max_batch_byte_count = get_max_batch_byte_count(serialized_batch_byte_count);

    // Coalesce entries until one of the following conditions are hit:
    // 1. We ticked through the entire slot.
    // 2. We hit the timeout.
    // 3. We're over the max data target.
    // 4. We hit a block marker.
    // 5. We're "close enough" to tightly packing erasure batches.
    let mut coalesce_start = Instant::now();
    while keep_coalescing_entries(
        is_last_in_slot,
        serialized_batch_byte_count,
        max_batch_byte_count,
        process_stats,
    ) {
        let Ok(WorkingBankMessage {
            bank: try_bank,
            message,
            is_last_in_slot: try_is_last_in_slot,
        }) = receiver.recv_deadline(coalesce_start + ENTRY_COALESCE_DURATION)
        else {
            process_stats.coalesce_exited_rcv_timeout += 1;
            break;
        };
        // If the bank changed, that implies the previous slot was interrupted and we do not have to
        // broadcast its entries.
        if try_bank.slot() != bank.slot() {
            warn!("Broadcast for slot: {} interrupted", bank.slot());
            entries.clear();
            serialized_batch_byte_count = 8; // Vec len
            max_batch_byte_count = get_max_batch_byte_count(serialized_batch_byte_count);
            is_last_in_slot = false;
            bank = try_bank.clone();
            coalesce_start = Instant::now();
            debug_assert!(carryover_message.is_none());
        }

        match message {
            message @ (RecorderMessage::SlotStart | RecorderMessage::Marker(_)) => {
                // Control signals and block markers form component boundaries.
                // Save this item for next time and stop coalescing.
                *carryover_message = Some(WorkingBankMessage {
                    bank: try_bank,
                    message,
                    is_last_in_slot: try_is_last_in_slot,
                });
                break;
            }
            RecorderMessage::Entry { entry, ends_batch } => {
                let entry_bytes = serialized_size(&entry)?;

                if serialized_batch_byte_count + entry_bytes > max_batch_byte_count {
                    // This entry will push us over the batch byte limit. Save it for
                    // the next batch.
                    *carryover_message = Some(WorkingBankMessage {
                        bank: try_bank,
                        message: RecorderMessage::Entry { entry, ends_batch },
                        is_last_in_slot: try_is_last_in_slot,
                    });
                    process_stats.coalesce_exited_hit_max += 1;
                    break;
                }

                // Only take the entry's flag after confirming we did not
                // carry it over to the next batch.
                is_last_in_slot = try_is_last_in_slot;

                // Add the entry to the batch.
                serialized_batch_byte_count += entry_bytes;
                entries.push(entry);
            }
        }
    }
    process_stats.receive_elapsed = recv_start.elapsed().as_micros() as u64;
    process_stats.coalesce_elapsed = coalesce_start.elapsed().as_micros() as u64;

    Ok(match entries.is_empty() {
        true => None,
        false => Some(ReceiveResults {
            item: BroadcastItem::Component(BlockComponent::EntryBatch(entries)),
            bank,
            is_last_in_slot,
        }),
    })
}

// Returns the Merkle root of the last erasure batch of the parent slot.
pub(super) fn get_chained_merkle_root_from_parent(
    slot: Slot,
    parent: Slot,
    blockstore: &Blockstore,
) -> Result<Hash> {
    if slot == parent {
        debug_assert_eq!(slot, 0u64);
        return Ok(Hash::default());
    }
    debug_assert!(parent < slot, "parent: {parent} >= slot: {slot}");
    let index = blockstore
        .meta(parent)?
        .ok_or(Error::UnknownSlotMeta(parent))?
        .last_index
        .ok_or(Error::UnknownLastIndex(parent))?;
    let shred = blockstore
        .get_data_shred(parent, index)?
        .ok_or(Error::ShredNotFound {
            slot: parent,
            index,
        })?;
    shred::layout::get_merkle_root(&shred).ok_or(Error::InvalidMerkleRoot {
        slot: parent,
        index,
    })
}

/// Set the block id on the bank and send it for consideration in voting
pub(super) fn set_block_id_and_send(
    votor_event_sender: &VotorEventSender,
    bank: Arc<Bank>,
    block_id: Hash,
) -> Result<()> {
    bank.set_block_id(Some(BlockId::from(block_id)));
    if bank.is_frozen() {
        votor_event_sender.send(VotorEvent::Block(CompletedBlock {
            slot: bank.slot(),
            bank,
        }))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crossbeam_channel::bounded,
        solana_entry::recorder_message::RecorderMessage,
        solana_genesis_config::GenesisConfig,
        solana_ledger::genesis_utils::{GenesisConfigInfo, create_genesis_config},
        solana_runtime::bank::SlotLeader,
        solana_system_transaction as system_transaction,
        solana_transaction::Transaction,
    };

    fn setup_test() -> (
        GenesisConfig,
        Arc<Bank>,
        Arc<std::sync::RwLock<solana_runtime::bank_forks::BankForks>>,
        Transaction,
    ) {
        let GenesisConfigInfo {
            genesis_config,
            mint_keypair,
            ..
        } = create_genesis_config(2);
        let (bank0, bank_forks) =
            Bank::new_for_tests(&genesis_config).wrap_with_bank_forks_for_tests();
        let tx = system_transaction::transfer(
            &mint_keypair,
            &solana_pubkey::new_rand(),
            1,
            genesis_config.hash(),
        );

        (genesis_config, bank0, bank_forks, tx)
    }

    fn oversized_entry(last_hash: &mut Hash, tx: &Transaction) -> Entry {
        let mut num_transactions = 1;
        loop {
            let entry = Entry::new(last_hash, 1, vec![tx.clone(); num_transactions]);
            if serialized_size(&vec![entry.clone()]).unwrap() > get_target_batch_bytes_default() {
                *last_hash = entry.hash;
                return entry;
            }
            num_transactions *= 2;
        }
    }

    fn working_bank_message(
        bank: &Arc<Bank>,
        message: RecorderMessage,
        is_last_in_slot: bool,
    ) -> WorkingBankMessage {
        WorkingBankMessage {
            bank: bank.clone(),
            message,
            is_last_in_slot,
        }
    }

    #[test]
    fn test_recv_slot_components_1() {
        let (genesis_config, bank0, bank_forks, tx) = setup_test();

        let bank1 = Bank::new_from_parent_with_bank_forks(
            bank_forks.as_ref(),
            bank0,
            SlotLeader::default(),
            1,
        );
        let (s, r) = bounded(1024);
        let mut last_hash = genesis_config.hash();

        assert!(bank1.max_tick_height() > 1);
        let entries: Vec<_> = (1..bank1.max_tick_height() + 1)
            .map(|i| {
                let entry = Entry::new(&last_hash, 1, vec![tx.clone()]);
                last_hash = entry.hash;
                let is_last_in_slot = i == bank1.max_tick_height();
                s.send(working_bank_message(
                    &bank1,
                    RecorderMessage::Entry {
                        entry: entry.clone(),
                        ends_batch: false,
                    },
                    is_last_in_slot,
                ))
                .unwrap();
                entry
            })
            .collect();

        let mut res_entries = vec![];
        let mut is_last_in_slot = false;
        while let Ok(result) =
            recv_slot_components(&r, &mut None, &mut ProcessShredsStats::default())
        {
            assert_eq!(result.bank.slot(), bank1.slot());
            is_last_in_slot = result.is_last_in_slot;
            if let BroadcastItem::Component(BlockComponent::EntryBatch(entries)) = result.item {
                res_entries.extend(entries);
            }
        }
        assert!(is_last_in_slot);
        assert_eq!(res_entries, entries);
    }

    #[test]
    fn test_recv_slot_components_does_not_pre_drain_queue() {
        let (genesis_config, bank0, _bank_forks, tx) = setup_test();
        let bank1 = Arc::new(Bank::new_from_parent(bank0, SlotLeader::default(), 1));
        let (s, r) = bounded(1024);
        let mut last_hash = genesis_config.hash();
        let entries: Vec<_> = (1..=3)
            .map(|_| {
                let entry = oversized_entry(&mut last_hash, &tx);
                s.send(working_bank_message(
                    &bank1,
                    RecorderMessage::Entry {
                        entry: entry.clone(),
                        ends_batch: false,
                    },
                    false,
                ))
                .unwrap();
                entry
            })
            .collect();

        let mut carryover = None;
        let result =
            recv_slot_components(&r, &mut carryover, &mut ProcessShredsStats::default()).unwrap();

        assert!(!result.is_last_in_slot);
        assert!(matches!(
            result.item,
            BroadcastItem::Component(BlockComponent::EntryBatch(ref batch))
                if batch == &entries[..1]
        ));
        assert!(carryover.is_some() || !r.is_empty());
    }

    #[test]
    fn test_recv_slot_components_2() {
        let (genesis_config, bank0, bank_forks, tx) = setup_test();

        let bank1 = Bank::new_from_parent_with_bank_forks(
            bank_forks.as_ref(),
            bank0,
            SlotLeader::default(),
            1,
        );
        let bank2 = Bank::new_from_parent_with_bank_forks(
            bank_forks.as_ref(),
            bank1.clone(),
            SlotLeader::default(),
            2,
        );
        let (s, r) = bounded(1024);

        let mut last_hash = genesis_config.hash();
        assert!(bank1.max_tick_height() > 1);
        // Simulate slot 2 interrupting slot 1's transmission
        let last_tick_height = bank1.max_tick_height();
        let last_entry = (1..=last_tick_height)
            .map(|tick_height| {
                let entry = Entry::new(&last_hash, 1, vec![tx.clone()]);
                last_hash = entry.hash;
                // Interrupt slot 1 right before its last entry. Slot 2's entry completes slot 2,
                // so its flag must survive the bank change.
                if tick_height == last_tick_height {
                    s.send(working_bank_message(
                        &bank2,
                        RecorderMessage::Entry {
                            entry: entry.clone(),
                            ends_batch: false,
                        },
                        true,
                    ))
                    .unwrap();
                    Some(entry)
                } else {
                    s.send(working_bank_message(
                        &bank1,
                        RecorderMessage::Entry {
                            entry,
                            ends_batch: false,
                        },
                        false,
                    ))
                    .unwrap();
                    None
                }
            })
            .next_back()
            .unwrap()
            .unwrap();

        let mut res_entries = vec![];
        let mut is_last_in_slot = false;
        let mut bank_slot = 0;
        while let Ok(result) =
            recv_slot_components(&r, &mut None, &mut ProcessShredsStats::default())
        {
            bank_slot = result.bank.slot();
            is_last_in_slot = result.is_last_in_slot;
            if let BroadcastItem::Component(BlockComponent::EntryBatch(entries)) = result.item {
                res_entries = entries;
            }
        }
        assert_eq!(bank_slot, bank2.slot());
        assert!(is_last_in_slot);
        assert_eq!(res_entries, vec![last_entry]);
    }

    #[test]
    fn test_marker_carryover_does_not_mark_batch_last_in_slot() {
        let (genesis_config, bank0, _bank_forks, tx) = setup_test();
        let bank1 = Arc::new(Bank::new_from_parent(bank0, SlotLeader::default(), 1));
        let (s, r) = bounded(1024);

        let mut last_hash = genesis_config.hash();
        for _ in 1..=2 {
            let entry = Entry::new(&last_hash, 1, vec![tx.clone()]);
            last_hash = entry.hash;
            s.send(working_bank_message(
                &bank1,
                RecorderMessage::Entry {
                    entry,
                    ends_batch: false,
                },
                false,
            ))
            .unwrap();
        }

        let marker = solana_entry::block_component::VersionedBlockMarker::from_block_header(
            solana_entry::block_component::BlockHeaderV1 {
                parent_slot: 0,
                parent_block_id: BlockId::default(),
            },
        );
        s.send(working_bank_message(
            &bank1,
            RecorderMessage::Marker(marker),
            true,
        ))
        .unwrap();

        let mut carryover = None;
        let result =
            recv_slot_components(&r, &mut carryover, &mut ProcessShredsStats::default()).unwrap();

        assert!(matches!(
            result.item,
            BroadcastItem::Component(BlockComponent::EntryBatch(ref e)) if e.len() == 2
        ));
        assert!(!result.is_last_in_slot);
        assert!(carryover.is_some());

        let result =
            recv_slot_components(&r, &mut carryover, &mut ProcessShredsStats::default()).unwrap();
        assert!(matches!(
            result.item,
            BroadcastItem::Component(BlockComponent::BlockMarker(_))
        ));
        assert!(result.is_last_in_slot);
    }

    #[test]
    fn test_marker_preserves_entry_ordering() {
        let (genesis_config, bank0, _bank_forks, tx) = setup_test();
        let bank1 = Arc::new(Bank::new_from_parent(bank0, SlotLeader::default(), 1));
        let (s, r) = bounded(1024);

        let mut last_hash = genesis_config.hash();

        let entry1 = Entry::new(&last_hash, 1, vec![tx.clone()]);
        last_hash = entry1.hash;
        s.send(working_bank_message(
            &bank1,
            RecorderMessage::Entry {
                entry: entry1.clone(),
                ends_batch: false,
            },
            false,
        ))
        .unwrap();

        let marker = solana_entry::block_component::VersionedBlockMarker::from_block_header(
            solana_entry::block_component::BlockHeaderV1 {
                parent_slot: 0,
                parent_block_id: BlockId::default(),
            },
        );
        s.send(working_bank_message(
            &bank1,
            RecorderMessage::Marker(marker),
            false,
        ))
        .unwrap();

        let entry2 = Entry::new(&last_hash, 1, vec![tx.clone()]);
        s.send(working_bank_message(
            &bank1,
            RecorderMessage::Entry {
                entry: entry2.clone(),
                ends_batch: false,
            },
            true,
        ))
        .unwrap();

        let mut carryover = None;

        // First call should return only entry1
        let result =
            recv_slot_components(&r, &mut carryover, &mut ProcessShredsStats::default()).unwrap();
        assert!(matches!(
            result.item,
            BroadcastItem::Component(BlockComponent::EntryBatch(ref e)) if e.len() == 1
        ));
        if let BroadcastItem::Component(BlockComponent::EntryBatch(ref entries)) = result.item {
            assert_eq!(entries[0], entry1);
        }
        assert!(!result.is_last_in_slot);

        // Second call should return the marker
        let result =
            recv_slot_components(&r, &mut carryover, &mut ProcessShredsStats::default()).unwrap();
        assert!(matches!(
            result.item,
            BroadcastItem::Component(BlockComponent::BlockMarker(_))
        ));
        assert!(!result.is_last_in_slot);

        // Third call should return entry2
        let result =
            recv_slot_components(&r, &mut carryover, &mut ProcessShredsStats::default()).unwrap();
        assert!(matches!(
            result.item,
            BroadcastItem::Component(BlockComponent::EntryBatch(ref e)) if e.len() == 1
        ));
        if let BroadcastItem::Component(BlockComponent::EntryBatch(ref entries)) = result.item {
            assert_eq!(entries[0], entry2);
        }
        assert!(result.is_last_in_slot);
    }

    #[test]
    fn test_bank_change_then_marker_skips_empty_entry_batch() {
        let (genesis_config, bank0, _bank_forks, tx) = setup_test();
        let bank1 = Arc::new(Bank::new_from_parent(
            bank0.clone(),
            SlotLeader::default(),
            1,
        ));
        let bank2 = Arc::new(Bank::new_from_parent(
            bank1.clone(),
            SlotLeader::default(),
            2,
        ));
        let (s, r) = bounded(1024);

        let mut last_hash = genesis_config.hash();

        // Send one entry for bank1.
        let entry = Entry::new(&last_hash, 1, vec![tx.clone()]);
        last_hash = entry.hash;
        s.send(working_bank_message(
            &bank1,
            RecorderMessage::Entry {
                entry,
                ends_batch: false,
            },
            false,
        ))
        .unwrap();

        // Bank changes to bank2, but the next item is a marker. This should leave entries empty
        // after the clear. The marker keeps its own is_last_in_slot flag through the carryover.
        let marker = solana_entry::block_component::VersionedBlockMarker::from_block_header(
            solana_entry::block_component::BlockHeaderV1 {
                parent_slot: 1,
                parent_block_id: BlockId::default(),
            },
        );
        s.send(working_bank_message(
            &bank2,
            RecorderMessage::Marker(marker),
            true,
        ))
        .unwrap();

        // Ensure that the inner function returns None when the channel has no more items after the
        // bank change + marker.
        let mut carryover = None;
        let result = recv_slot_components_maybe_empty(
            &r,
            &mut carryover,
            &mut ProcessShredsStats::default(),
        )
        .unwrap();
        assert!(result.is_none());
        assert!(carryover.is_some());

        // Now send a real entry for bank2 so recv_slot_components has something to return after
        // skipping the empty batch.
        let entry2 = Entry::new(&last_hash, 1, vec![tx.clone()]);
        s.send(working_bank_message(
            &bank2,
            RecorderMessage::Entry {
                entry: entry2.clone(),
                ends_batch: false,
            },
            false,
        ))
        .unwrap();

        // Verify that the outer function skips the empty batch and returns the carried-over marker
        // with the marker's own flag.
        let result =
            recv_slot_components(&r, &mut carryover, &mut ProcessShredsStats::default()).unwrap();
        assert!(matches!(
            result.item,
            BroadcastItem::Component(BlockComponent::BlockMarker(_))
        ));
        assert!(result.is_last_in_slot);
    }

    #[test]
    fn test_keep_coalescing_exact_boundary_exits() {
        let typical = get_data_shred_bytes_per_batch_typical();
        let mut stats = ProcessShredsStats::default();
        let serialized = typical * 2; // exact boundary
        let max_batch = typical * 4; // still below max
        let keep = keep_coalescing_entries(false, serialized, max_batch, &mut stats);
        assert!(!keep);
        assert_eq!(stats.coalesce_exited_tightly_packed, 1);
    }

    #[test]
    fn test_keep_coalescing_near_boundary_exits() {
        let typical = get_data_shred_bytes_per_batch_typical();
        let pad = get_target_batch_pad_bytes();
        assert!(pad > 0);
        let mut stats = ProcessShredsStats::default();
        // bytes_to_fill = pad - 1 -> ensure early exit
        let rem = typical - (pad - 1);
        let serialized = typical * 3 + rem;
        let keep = keep_coalescing_entries(false, serialized, typical * 10, &mut stats);
        assert!(!keep);
        assert_eq!(stats.coalesce_exited_tightly_packed, 1);
    }

    #[test]
    fn test_keep_coalescing_not_close_enough_continues() {
        let typical = get_data_shred_bytes_per_batch_typical();
        let pad = get_target_batch_pad_bytes();
        let mut stats = ProcessShredsStats::default();
        // bytes_to_fill = pad -> should continue
        let rem = typical - pad;
        let serialized = typical + rem;
        let keep = keep_coalescing_entries(false, serialized, typical * 10, &mut stats);
        assert!(keep);
        assert_eq!(stats.coalesce_exited_tightly_packed, 0);
    }

    #[test]
    fn test_keep_coalescing_hit_max() {
        let typical = get_data_shred_bytes_per_batch_typical();
        let mut stats = ProcessShredsStats::default();
        let serialized = typical * 4;
        let max_batch = typical * 4; // >= triggers hit_max
        let keep = keep_coalescing_entries(false, serialized, max_batch, &mut stats);
        assert!(!keep);
        assert_eq!(stats.coalesce_exited_hit_max, 1);
    }

    #[test]
    fn test_keep_coalescing_slot_ended() {
        let mut stats = ProcessShredsStats::default();
        let keep = keep_coalescing_entries(true, 0, 1_000_000, &mut stats);
        assert!(!keep);
        assert_eq!(stats.coalesce_exited_slot_ended, 1);
    }
}
