use {
    super::{Error, Result},
    agave_votor::event::{CompletedBlock, VotorEvent, VotorEventSender},
    agave_votor_messages::consensus_message::BlockId,
    crossbeam_channel::Receiver,
    solana_clock::Slot,
    solana_entry::{block_component::BlockComponent, recorder_message::RecorderMessage},
    solana_hash::Hash,
    solana_ledger::{
        blockstore::Blockstore,
        shred::{self, ProcessShredsStats},
    },
    solana_poh::poh_recorder::WorkingBankMessage,
    solana_runtime::bank::Bank,
    std::{sync::Arc, time::Instant},
};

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
    pub last_tick_height: u64,
}

pub(super) fn recv_slot_components(
    receiver: &Receiver<WorkingBankMessage>,
    carryover_message: &mut Option<WorkingBankMessage>,
    process_stats: &mut ProcessShredsStats,
) -> Result<ReceiveResults> {
    let recv_start = Instant::now();
    let (mut bank, (mut message, mut tick_height)) = match carryover_message.take() {
        Some(message) => message,
        None => receiver.recv()?,
    };
    let mut entries = Vec::new();
    let item = loop {
        assert!(tick_height <= bank.max_tick_height());
        match message {
            RecorderMessage::EndBatch => {} // A flush with no preceding entries.
            RecorderMessage::SlotStart => break BroadcastItem::SlotStart,
            RecorderMessage::Marker(marker) => {
                break BroadcastItem::Component(BlockComponent::BlockMarker(marker));
            }
            RecorderMessage::Entry { entry, ends_batch } => {
                entries.push(entry);
                if ends_batch {
                    break BroadcastItem::Component(BlockComponent::EntryBatch(entries));
                }
            }
        }

        let (next_bank, (next_message, next_height)) = receiver.recv()?;
        if next_bank.slot() != bank.slot() {
            warn!("Broadcast for slot: {} interrupted", bank.slot());
            entries.clear();
        } else if !entries.is_empty() && !matches!(next_message, RecorderMessage::Entry { .. }) {
            // Consume the flush. Other control messages follow the batch as separate items.
            if !matches!(next_message, RecorderMessage::EndBatch) {
                *carryover_message = Some((next_bank, (next_message, next_height)));
            }
            break BroadcastItem::Component(BlockComponent::EntryBatch(entries));
        }
        (bank, message, tick_height) = (next_bank, next_message, next_height);
    };

    process_stats.receive_elapsed = recv_start.elapsed().as_micros() as u64;
    Ok(ReceiveResults {
        item,
        bank,
        last_tick_height: tick_height,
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
        solana_entry::entry::Entry,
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

    #[test]
    fn test_recv_slot_components_respects_ends_batch() {
        let (genesis_config, bank, _bank_forks, tx) = setup_test();
        let (sender, receiver) = bounded(5);
        sender
            .send((bank.clone(), (RecorderMessage::EndBatch, 1)))
            .unwrap();
        let mut hash = genesis_config.hash();
        // A large entry can leave a batch open, and a small one can close it.
        let entries = [(512, false), (1, true), (1, false)].map(|(num_txs, ends_batch)| {
            let entry = Entry::new(&hash, 1, vec![tx.clone(); num_txs]);
            hash = entry.hash;
            let message = RecorderMessage::Entry {
                entry: entry.clone(),
                ends_batch,
            };
            sender.send((bank.clone(), (message, 1))).unwrap();
            entry
        });
        sender.send((bank, (RecorderMessage::EndBatch, 2))).unwrap();
        drop(sender);

        for expected in [&entries[..2], &entries[2..]] {
            let result =
                recv_slot_components(&receiver, &mut None, &mut ProcessShredsStats::default())
                    .unwrap();
            assert_eq!(result.last_tick_height, 1);
            assert!(
                matches!(result.item, BroadcastItem::Component(BlockComponent::EntryBatch(batch)) if batch == expected)
            );
        }
    }

    #[test]
    fn test_slot_change_discards_open_batch() {
        let (genesis_config, bank0, _bank_forks, tx) = setup_test();
        let bank1 = Arc::new(Bank::new_from_parent(
            bank0.clone(),
            SlotLeader::default(),
            1,
        ));
        let (sender, receiver) = bounded(2);
        let first = Entry::new(&genesis_config.hash(), 1, vec![tx.clone()]);
        let second = Entry::new(&first.hash, 1, vec![tx]);
        sender
            .send((
                bank0,
                (
                    RecorderMessage::Entry {
                        entry: first,
                        ends_batch: false,
                    },
                    1,
                ),
            ))
            .unwrap();
        sender
            .send((
                bank1.clone(),
                (
                    RecorderMessage::Entry {
                        entry: second.clone(),
                        ends_batch: true,
                    },
                    2,
                ),
            ))
            .unwrap();
        drop(sender);

        let result =
            recv_slot_components(&receiver, &mut None, &mut ProcessShredsStats::default()).unwrap();
        assert_eq!(result.bank.slot(), bank1.slot());
        assert_eq!(result.last_tick_height, 2);
        assert!(
            matches!(result.item, BroadcastItem::Component(BlockComponent::EntryBatch(batch)) if batch == [second])
        );
    }

    #[test]
    fn test_marker_carryover_does_not_advance_last_tick_height() {
        let (genesis_config, bank0, _bank_forks, tx) = setup_test();
        let bank1 = Arc::new(Bank::new_from_parent(bank0, SlotLeader::default(), 1));
        let (s, r) = bounded(1024);
        let max_tick = bank1.max_tick_height();

        let mut last_hash = genesis_config.hash();
        for tick in 1..=2 {
            let entry = Entry::new(&last_hash, 1, vec![tx.clone()]);
            last_hash = entry.hash;
            let message = RecorderMessage::Entry {
                entry,
                ends_batch: false,
            };
            s.send((bank1.clone(), (message, tick))).unwrap();
        }

        let marker = solana_entry::block_component::VersionedBlockMarker::from_block_header(
            solana_entry::block_component::BlockHeaderV1 {
                parent_slot: 0,
                parent_block_id: BlockId::default(),
            },
        );
        s.send((bank1.clone(), (RecorderMessage::Marker(marker), max_tick)))
            .unwrap();

        let mut carryover = None;
        let result =
            recv_slot_components(&r, &mut carryover, &mut ProcessShredsStats::default()).unwrap();

        assert!(matches!(
            result.item,
            BroadcastItem::Component(BlockComponent::EntryBatch(ref e)) if e.len() == 2
        ));
        assert_eq!(result.last_tick_height, 2);
        assert!(carryover.is_some());

        let result =
            recv_slot_components(&r, &mut carryover, &mut ProcessShredsStats::default()).unwrap();
        assert!(matches!(
            result.item,
            BroadcastItem::Component(BlockComponent::BlockMarker(_))
        ));
        assert_eq!(result.last_tick_height, max_tick);
    }

    #[test]
    fn test_marker_preserves_entry_ordering() {
        let (genesis_config, bank0, _bank_forks, tx) = setup_test();
        let bank1 = Arc::new(Bank::new_from_parent(bank0, SlotLeader::default(), 1));
        let (s, r) = bounded(1024);

        let mut last_hash = genesis_config.hash();

        let entry1 = Entry::new(&last_hash, 1, vec![tx.clone()]);
        last_hash = entry1.hash;
        let message = RecorderMessage::Entry {
            entry: entry1.clone(),
            ends_batch: false,
        };
        s.send((bank1.clone(), (message, 1))).unwrap();

        let marker = solana_entry::block_component::VersionedBlockMarker::from_block_header(
            solana_entry::block_component::BlockHeaderV1 {
                parent_slot: 0,
                parent_block_id: BlockId::default(),
            },
        );
        s.send((bank1.clone(), (RecorderMessage::Marker(marker), 2)))
            .unwrap();

        let entry2 = Entry::new(&last_hash, 1, vec![tx.clone()]);
        let message = RecorderMessage::Entry {
            entry: entry2.clone(),
            ends_batch: true,
        };
        s.send((bank1.clone(), (message, 3))).unwrap();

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
        assert_eq!(result.last_tick_height, 1);

        // Second call should return the marker
        let result =
            recv_slot_components(&r, &mut carryover, &mut ProcessShredsStats::default()).unwrap();
        assert!(matches!(
            result.item,
            BroadcastItem::Component(BlockComponent::BlockMarker(_))
        ));
        assert_eq!(result.last_tick_height, 2);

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
        assert_eq!(result.last_tick_height, 3);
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

        let last_hash = genesis_config.hash();

        // Send one entry for bank1 with tick_height=5
        let entry = Entry::new(&last_hash, 1, vec![tx.clone()]);
        let message = RecorderMessage::Entry {
            entry,
            ends_batch: false,
        };
        s.send((bank1.clone(), (message, 5))).unwrap();

        // Bank changes to bank2, but the next item is a marker with tick_height=3 — this should
        // leave entries empty after the clear. The stale last_tick_height (5, from bank1) must not
        // leak into subsequent results.
        let marker = solana_entry::block_component::VersionedBlockMarker::from_block_header(
            solana_entry::block_component::BlockHeaderV1 {
                parent_slot: 1,
                parent_block_id: BlockId::default(),
            },
        );
        s.send((bank2.clone(), (RecorderMessage::Marker(marker), 3)))
            .unwrap();

        let mut carryover = None;
        let result =
            recv_slot_components(&r, &mut carryover, &mut ProcessShredsStats::default()).unwrap();
        assert!(matches!(
            result.item,
            BroadcastItem::Component(BlockComponent::BlockMarker(_))
        ));
        assert_eq!(result.last_tick_height, 3);
    }
}
