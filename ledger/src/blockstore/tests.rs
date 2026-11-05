use {
    super::*,
    crate::{
        genesis_utils::{GenesisConfigInfo, create_genesis_config},
        shred::{
            MAX_DATA_SHREDS_PER_SLOT, ShredFlags,
            filter::{new_dummy_retransmit_sender, new_test_retransmit_sender},
            max_ticks_per_n_shreds,
            merkle::{
                finish_erasure_batch_for_tests, sign_with_duplicate_coding_index_for_tests,
                sign_with_flipped_resigned_for_tests, sign_with_invalid_parity_for_tests,
            },
            merkle_tree::{get_proof_size, hash_as_merkle_proof_entry, verify_merkle_proof},
        },
    },
    agave_shred_wire_format::constants::{
        CODING_SHREDS_PER_FEC_BLOCK, DATA_SHREDS_PER_FEC_BLOCK, SIZE_OF_MERKLE_PROOF_ENTRY,
    },
    agave_votor_messages::consensus_message::BlockId,
    rand::{Rng, rng, seq::SliceRandom},
    rand_chacha::{ChaChaRng, rand_core::SeedableRng},
    solana_entry::entry::{
        entries_to_verification_data, entry_views_to_verification_data, next_entry_mut,
    },
    solana_genesis_utils::{MAX_GENESIS_ARCHIVE_UNPACKED_SIZE, open_genesis_config},
    solana_hash::Hash,
    solana_leader_schedule::SlotLeader,
    solana_message::{compiled_instruction::CompiledInstruction, v0::LoadedAddresses},
    solana_packet::PACKET_DATA_SIZE,
    solana_pubkey::Pubkey,
    solana_runtime::bank::Bank,
    solana_sha256_hasher::hash,
    solana_shred_version::version_from_hash,
    solana_signature::Signature,
    solana_transaction::Transaction,
    solana_transaction_context::transaction::TransactionReturnData,
    solana_transaction_error::TransactionError,
    solana_transaction_status::{InnerInstruction, InnerInstructions},
    std::{
        assert_matches,
        cell::RefCell,
        cmp::Ordering,
        ops::{Deref, Range},
        time::Duration,
    },
    test_case::{test_case, test_matrix},
};

// used for tests only
pub(crate) fn make_slot_entries_with_transactions(num_entries: u64) -> Vec<Entry> {
    let mut entries: Vec<Entry> = Vec::new();
    for x in 0..num_entries {
        let transaction = Transaction::new_with_compiled_instructions(
            &[&Keypair::new()],
            &[solana_pubkey::new_rand()],
            Hash::default(),
            vec![solana_pubkey::new_rand()],
            vec![CompiledInstruction::new(1, &(), vec![0])],
        );
        entries.push(next_entry_mut(&mut Hash::default(), 0, vec![transaction]));
        let mut tick = create_ticks(1, 0, hash(&wincode::serialize(&x).unwrap()));
        entries.append(&mut tick);
    }
    entries
}

fn make_and_insert_slot(blockstore: &Blockstore, slot: Slot, parent_slot: Slot) {
    let (shreds, _) = make_slot_entries(
        slot,
        parent_slot,
        100, // num_entries
    );
    blockstore.insert_shreds(shreds, true).unwrap();

    let meta = blockstore.meta(slot).unwrap().unwrap();
    assert_eq!(slot, meta.slot);
    assert!(meta.is_full());
    assert!(meta.next_slots.is_empty());
}

fn create_update_parent_shreds_with_shred_parent(
    slot: Slot,
    shred_parent_slot: Slot,
    parent_slot: Slot,
    parent_block_id: BlockId,
    shred_index: u32,
    is_last_in_slot: bool,
) -> Vec<Shred> {
    use solana_entry::block_component::UpdateParentV1;
    let component = VersionedBlockMarker::from_update_parent(UpdateParentV1 {
        new_parent_slot: parent_slot,
        new_parent_block_id: parent_block_id,
    });
    let component = BlockComponent::new_block_marker(component);

    Shredder::new(slot, shred_parent_slot, 0, 0)
        .unwrap()
        .make_merkle_shreds_from_component(
            &Keypair::new(),
            &component,
            is_last_in_slot,
            Hash::new_unique(),
            shred_index,
            shred_index,
            &mut ProcessShredsStats::default(),
        )
}

fn create_block_header_shreds(
    slot: Slot,
    parent_slot: Slot,
    parent_block_id: BlockId,
) -> Vec<Shred> {
    create_block_header_shreds_with_shred_parent(slot, parent_slot, parent_slot, parent_block_id)
}

fn create_block_header_shreds_with_shred_parent(
    slot: Slot,
    shred_parent_slot: Slot,
    parent_slot: Slot,
    parent_block_id: BlockId,
) -> Vec<Shred> {
    use solana_entry::block_component::BlockHeaderV1;
    let component = VersionedBlockMarker::from_block_header(BlockHeaderV1 {
        parent_slot,
        parent_block_id,
    });
    let component = BlockComponent::new_block_marker(component);

    Shredder::new(slot, shred_parent_slot, 0, 0)
        .unwrap()
        .make_merkle_shreds_from_component(
            &Keypair::new(),
            &component,
            false,
            Hash::new_unique(),
            0,
            0,
            &mut ProcessShredsStats::default(),
        )
}

fn verify_next_slots(blockstore: &Blockstore, parent_slot: Slot, expected: &[Slot]) {
    let meta = blockstore.meta(parent_slot).unwrap();
    let actual = meta.as_ref().map(|m| {
        let mut slots = m.next_slots.clone();
        slots.sort_unstable();
        slots
    });

    let mut expected = expected.to_vec();
    expected.sort_unstable();

    match (actual, expected.is_empty()) {
        (Some(actual), _) => assert_eq!(
            actual.as_slice(),
            expected.as_slice(),
            "Parent slot {parent_slot} next_slots mismatch",
        ),
        (None, false) => panic!("Slot {parent_slot} meta doesn't exist"),
        (None, true) => {} // OK - no meta and no expected children
    }
}

fn create_block_footer_shreds(slot: Slot, parent_slot: Slot, shred_index: u32) -> Vec<Shred> {
    create_block_footer_shreds_with_last(slot, parent_slot, shred_index, true)
}

fn create_block_footer_shreds_with_last(
    slot: Slot,
    parent_slot: Slot,
    shred_index: u32,
    is_last_in_slot: bool,
) -> Vec<Shred> {
    use solana_entry::block_component::BlockFooterV1;
    let footer = BlockFooterV1 {
        bank_hash: Hash::new_unique(),
        block_producer_time_nanos: 0,
        block_user_agent: vec![],
        block_final_cert: None,
        skip_reward_cert: None,
        notar_reward_cert: None,
    };
    let component = VersionedBlockMarker::from_block_footer(footer);
    let component = BlockComponent::new_block_marker(component);

    Shredder::new(slot, parent_slot, 0, 0)
        .unwrap()
        .make_merkle_shreds_from_component(
            &Keypair::new(),
            &component,
            is_last_in_slot,
            Hash::new_unique(),
            shred_index,
            shred_index,
            &mut ProcessShredsStats::default(),
        )
}

fn create_entry_batch_shreds(
    slot: Slot,
    parent_slot: Slot,
    entries: Vec<Entry>,
    shred_index: u32,
    is_last_in_slot: bool,
) -> Vec<Shred> {
    let component = BlockComponent::new_entry_batch(entries).unwrap();

    Shredder::new(slot, parent_slot, 0, 0)
        .unwrap()
        .make_merkle_shreds_from_component(
            &Keypair::new(),
            &component,
            is_last_in_slot,
            Hash::new_unique(),
            shred_index,
            shred_index,
            &mut ProcessShredsStats::default(),
        )
}

fn data_shreds(shreds: Vec<Shred>) -> Vec<Shred> {
    shreds.into_iter().filter(Shred::is_data).collect()
}

#[test]
fn test_create_new_ledger() {
    agave_logger::setup();
    let mint_total = 1_000_000_000_000;
    let GenesisConfigInfo { genesis_config, .. } = create_genesis_config(mint_total);
    let (ledger_path, _blockhash) = create_new_tmp_ledger_auto_delete!(&genesis_config);
    let blockstore = Blockstore::open(ledger_path.path()).unwrap(); //FINDME

    let ticks = create_ticks(genesis_config.ticks_per_slot, 0, genesis_config.hash());
    let entries = blockstore.get_slot_entries(0, 0).unwrap();

    assert_eq!(ticks, entries);
    assert!(
        Path::new(ledger_path.path())
            .join(BLOCKSTORE_DIRECTORY_ROCKS_LEVEL)
            .exists()
    );

    assert_eq!(
        genesis_config,
        open_genesis_config(ledger_path.path(), MAX_GENESIS_ARCHIVE_UNPACKED_SIZE).unwrap()
    );
    // Remove DEFAULT_GENESIS_FILE to force extraction of DEFAULT_GENESIS_ARCHIVE
    std::fs::remove_file(ledger_path.path().join(DEFAULT_GENESIS_FILE)).unwrap();
    assert_eq!(
        genesis_config,
        open_genesis_config(ledger_path.path(), MAX_GENESIS_ARCHIVE_UNPACKED_SIZE).unwrap()
    );
}

#[test]
fn test_insert_get_bytes() {
    // Create enough entries to ensure there are at least two shreds created
    let num_entries = max_ticks_per_n_shreds(1, None) + 1;
    assert!(num_entries > 1);

    let (mut shreds, _) = make_slot_entries(
        0, // slot
        0, // parent_slot
        num_entries,
    );

    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    // Insert last shred, test we can retrieve it
    let last_shred = shreds.pop().unwrap();
    assert!(last_shred.index() > 0);
    blockstore
        .insert_shreds(vec![last_shred.clone()], false)
        .unwrap();

    let serialized_shred = blockstore
        .data_shred_cf
        .get_bytes((0, last_shred.index() as u64))
        .unwrap()
        .unwrap();
    let deserialized_shred = Shred::new_from_serialized_shred(serialized_shred).unwrap();

    assert_eq!(last_shred, deserialized_shred);
}

#[test]
fn test_write_entries() {
    agave_logger::setup();
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    let ticks_per_slot = 10;
    let num_slots = 10;
    let mut ticks = vec![];
    //let mut shreds_per_slot = 0 as u64;
    let mut shreds_per_slot = vec![];

    for i in 0..num_slots {
        let mut new_ticks = create_ticks(ticks_per_slot, 0, Hash::default());
        let num_shreds = blockstore
            .write_entries(
                i,
                0,
                0,
                ticks_per_slot,
                Some(i.saturating_sub(1)),
                true,
                &Arc::new(Keypair::new()),
                new_ticks.clone(),
                0,
            )
            .unwrap() as u64;
        shreds_per_slot.push(num_shreds);
        ticks.append(&mut new_ticks);
    }

    for i in 0..num_slots {
        let meta = blockstore.meta(i).unwrap().unwrap();
        let num_shreds = shreds_per_slot[i as usize];
        assert_eq!(meta.consumed, num_shreds);
        assert_eq!(meta.received, num_shreds);
        assert_eq!(meta.last_index, Some(num_shreds - 1));
        if i == num_slots - 1 {
            assert!(meta.next_slots.is_empty());
        } else {
            assert_eq!(meta.next_slots.as_slice(), &[i + 1]);
        }
        if i == 0 {
            assert_eq!(meta.parent_slot, Some(0));
        } else {
            assert_eq!(meta.parent_slot, Some(i - 1));
        }

        assert_eq!(
            &ticks[(i * ticks_per_slot) as usize..((i + 1) * ticks_per_slot) as usize],
            &blockstore.get_slot_entries(i, 0).unwrap()[..]
        );
    }
}

#[test]
fn test_put_get_simple() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    // Test meta column family
    let meta = SlotMeta::new(0, Some(1));
    blockstore.meta_cf.put(0, &meta).unwrap();
    let result = blockstore
        .meta_cf
        .get(0)
        .unwrap()
        .expect("Expected meta object to exist");

    assert_eq!(result, meta);

    // Test erasure column family
    let erasure = vec![1u8; 16];
    let erasure_key = (0, 0);
    blockstore
        .code_shred_cf
        .put_bytes(erasure_key, &erasure)
        .unwrap();

    let result = blockstore
        .code_shred_cf
        .get_bytes(erasure_key)
        .unwrap()
        .expect("Expected erasure object to exist");

    assert_eq!(result, erasure);

    // Test data column family
    let data = vec![2u8; 16];
    let data_key = (0, 0);
    blockstore.data_shred_cf.put_bytes(data_key, &data).unwrap();

    let result = blockstore
        .data_shred_cf
        .get_bytes(data_key)
        .unwrap()
        .expect("Expected data object to exist");

    assert_eq!(result, data);
}

#[test]
fn test_multi_get() {
    const TEST_PUT_ENTRY_COUNT: usize = 100;
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    // Test meta column family
    for i in 0..TEST_PUT_ENTRY_COUNT {
        let k = u64::try_from(i).unwrap();
        let meta = SlotMeta::new(k, Some(k + 1));
        blockstore.meta_cf.put(k, &meta).unwrap();
        let result = blockstore
            .meta_cf
            .get(k)
            .unwrap()
            .expect("Expected meta object to exist");
        assert_eq!(result, meta);
    }
    let keys = blockstore
        .meta_cf
        .multi_get_keys(0..TEST_PUT_ENTRY_COUNT as Slot);
    let values = blockstore.meta_cf.multi_get(&keys);
    for (i, value) in values.enumerate().take(TEST_PUT_ENTRY_COUNT) {
        let k = u64::try_from(i).unwrap();
        assert_eq!(
            value.as_ref().unwrap().as_ref().unwrap(),
            &SlotMeta::new(k, Some(k + 1))
        );
    }
}

#[test]
fn test_read_shred_bytes() {
    let slot = 0;
    let (shreds, _) = make_slot_entries(slot, 0, 100);
    let num_shreds = shreds.len() as u64;
    let shred_bufs: Vec<_> = shreds.iter().map(Shred::payload).cloned().collect();

    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();
    blockstore.insert_shreds(shreds, false).unwrap();

    let mut buf = [0; 4096];
    let (_, bytes) = blockstore.get_data_shreds(slot, 0, 1, &mut buf).unwrap();
    assert_eq!(buf[..bytes], shred_bufs[0][..bytes]);

    let (last_index, bytes2) = blockstore.get_data_shreds(slot, 0, 2, &mut buf).unwrap();
    assert_eq!(last_index, 1);
    assert!(bytes2 > bytes);
    {
        let shred_data_1 = &buf[..bytes];
        assert_eq!(shred_data_1, &shred_bufs[0][..bytes]);

        let shred_data_2 = &buf[bytes..bytes2];
        assert_eq!(shred_data_2, &shred_bufs[1][..bytes2 - bytes]);
    }

    // buf size part-way into shred[1], should just return shred[0]
    let mut buf = vec![0; bytes + 1];
    let (last_index, bytes3) = blockstore.get_data_shreds(slot, 0, 2, &mut buf).unwrap();
    assert_eq!(last_index, 0);
    assert_eq!(bytes3, bytes);

    let mut buf = vec![0; bytes2 - 1];
    let (last_index, bytes4) = blockstore.get_data_shreds(slot, 0, 2, &mut buf).unwrap();
    assert_eq!(last_index, 0);
    assert_eq!(bytes4, bytes);

    let mut buf = vec![0; bytes * 2];
    let (last_index, bytes6) = blockstore
        .get_data_shreds(slot, num_shreds - 1, num_shreds, &mut buf)
        .unwrap();
    assert_eq!(last_index, num_shreds - 1);

    {
        let shred_data = &buf[..bytes6];
        assert_eq!(shred_data, &shred_bufs[(num_shreds - 1) as usize][..bytes6]);
    }

    // Read out of range
    let (last_index, bytes6) = blockstore
        .get_data_shreds(slot, num_shreds, num_shreds + 2, &mut buf)
        .unwrap();
    assert_eq!(last_index, 0);
    assert_eq!(bytes6, 0);
}

#[test]
fn test_shred_cleanup_check() {
    let slot = 1;
    let (shreds, _) = make_slot_entries(slot, 0, 100);

    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();
    blockstore.insert_shreds(shreds, false).unwrap();

    let mut buf = [0; 4096];
    assert!(blockstore.get_data_shreds(slot, 0, 1, &mut buf).is_ok());

    let max_purge_slot = 1;
    blockstore
        .purge_slots(0, max_purge_slot, PurgeType::Exact)
        .unwrap();
    *blockstore.lowest_cleanup_slot.write().unwrap() = max_purge_slot;

    let mut buf = [0; 4096];
    assert!(blockstore.get_data_shreds(slot, 0, 1, &mut buf).is_err());
}

#[test]
fn test_insert_data_shreds_basic() {
    // Create enough entries to ensure there are at least two shreds created
    let num_entries = max_ticks_per_n_shreds(1, None) + 1;
    assert!(num_entries > 1);

    let (mut shreds, entries) = make_slot_entries(
        0, // slot
        0, // parent_slot
        num_entries,
    );
    let num_shreds = shreds.len() as u64;

    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    // Insert last shred, we're missing the other shreds, so no consecutive
    // shreds starting from slot 0, index 0 should exist.
    assert!(shreds.len() > 1);
    let last_shred = shreds.pop().unwrap();
    blockstore.insert_shreds(vec![last_shred], false).unwrap();
    assert!(blockstore.get_slot_entries(0, 0).unwrap().is_empty());

    let meta = blockstore
        .meta(0)
        .unwrap()
        .expect("Expected new metadata object to be created");
    assert!(meta.consumed == 0 && meta.received == num_shreds);

    // Insert the other shreds, check for consecutive returned entries
    blockstore.insert_shreds(shreds, false).unwrap();
    let result = blockstore.get_slot_entries(0, 0).unwrap();

    assert_eq!(result, entries);

    let meta = blockstore
        .meta(0)
        .unwrap()
        .expect("Expected new metadata object to exist");
    assert_eq!(meta.consumed, num_shreds);
    assert_eq!(meta.received, num_shreds);
    assert_eq!(meta.parent_slot, Some(0));
    assert_eq!(meta.last_index, Some(num_shreds - 1));
    assert!(meta.next_slots.is_empty());
    assert!(meta.is_connected());
}

#[test]
fn test_insert_data_shreds_reverse() {
    let num_shreds = 10;
    let num_entries = max_ticks_per_n_shreds(num_shreds, None);
    let (mut shreds, entries) = make_slot_entries(
        0, // slot
        0, // parent_slot
        num_entries,
    );
    let num_shreds = shreds.len() as u64;

    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    // Insert shreds in reverse, check for consecutive returned shreds
    for i in (0..num_shreds).rev() {
        let shred = shreds.pop().unwrap();
        blockstore.insert_shreds(vec![shred], false).unwrap();
        let result = blockstore.get_slot_entries(0, 0).unwrap();

        let meta = blockstore
            .meta(0)
            .unwrap()
            .expect("Expected metadata object to exist");
        assert_eq!(meta.last_index, Some(num_shreds - 1));
        if i != 0 {
            assert_eq!(result.len(), 0);
            assert!(meta.consumed == 0 && meta.received == num_shreds);
        } else {
            assert_eq!(meta.parent_slot, Some(0));
            assert_eq!(result, entries);
            assert!(meta.consumed == num_shreds && meta.received == num_shreds);
        }
    }
}

#[test]
fn test_insert_slots() {
    test_insert_data_shreds_slots(false);
    test_insert_data_shreds_slots(true);
}

#[test]
fn test_get_slot_entries1() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();
    let entries = create_ticks(8, 0, Hash::default());
    let shreds = entries_to_test_shreds(&entries[0..4], 1, 0, false, 0);
    blockstore
        .insert_shreds(shreds, false)
        .expect("Expected successful write of shreds");

    assert_eq!(
        blockstore.get_slot_entries(1, 0).unwrap()[2..4],
        entries[2..4],
    );
}

#[test]
fn test_get_slot_entries3() {
    // Test inserting/fetching shreds which contain multiple entries per shred
    let ledger_path = get_tmp_ledger_path_auto_delete!();

    let blockstore = Blockstore::open(ledger_path.path()).unwrap();
    let num_slots = 5_u64;
    let shreds_per_slot = 5_u64;
    let entry_serialized_size =
        wincode::serialized_size(&create_ticks(1, 0, Hash::default())).unwrap();
    let entries_per_slot = (shreds_per_slot * PACKET_DATA_SIZE as u64) / entry_serialized_size;

    // Write entries
    for slot in 0..num_slots {
        let entries = create_ticks(entries_per_slot, 0, Hash::default());
        let shreds = entries_to_test_shreds(&entries, slot, slot.saturating_sub(1), false, 0);
        assert!(shreds.len() as u64 >= shreds_per_slot);
        blockstore
            .insert_shreds(shreds, false)
            .expect("Expected successful write of shreds");
        assert_eq!(blockstore.get_slot_entries(slot, 0).unwrap(), entries);
    }
}

#[test]
fn test_insert_data_shreds_consecutive() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();
    // Create enough entries to ensure there are at least two shreds created
    let min_entries = max_ticks_per_n_shreds(1, None) + 1;
    for i in 0..4 {
        let slot = i;
        let parent_slot = if i == 0 { 0 } else { i - 1 };
        // Write entries
        let num_entries = min_entries * (i + 1);
        let (shreds, original_entries) = make_slot_entries(slot, parent_slot, num_entries);

        let num_shreds = shreds.len() as u64;
        assert!(num_shreds > 1);
        let mut even_shreds = vec![];
        let mut odd_shreds = vec![];

        for (i, shred) in shreds.into_iter().enumerate() {
            if i % 2 == 0 {
                even_shreds.push(shred);
            } else {
                odd_shreds.push(shred);
            }
        }

        blockstore.insert_shreds(odd_shreds, false).unwrap();

        assert_eq!(blockstore.get_slot_entries(slot, 0).unwrap(), vec![]);

        let meta = blockstore.meta(slot).unwrap().unwrap();
        if num_shreds.is_multiple_of(2) {
            assert_eq!(meta.received, num_shreds);
        } else {
            trace!("got here");
            assert_eq!(meta.received, num_shreds - 1);
        }
        assert_eq!(meta.consumed, 0);
        if num_shreds.is_multiple_of(2) {
            assert_eq!(meta.last_index, Some(num_shreds - 1));
        } else {
            assert_eq!(meta.last_index, None);
        }

        blockstore.insert_shreds(even_shreds, false).unwrap();

        assert_eq!(
            blockstore.get_slot_entries(slot, 0).unwrap(),
            original_entries,
        );

        let meta = blockstore.meta(slot).unwrap().unwrap();
        assert_eq!(meta.received, num_shreds);
        assert_eq!(meta.consumed, num_shreds);
        assert_eq!(meta.parent_slot, Some(parent_slot));
        assert_eq!(meta.last_index, Some(num_shreds - 1));
    }
}

#[test]
fn test_data_set_completed_on_insert() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let BlockstoreSignals { blockstore, .. } =
        Blockstore::open_with_signal(ledger_path.path(), BlockstoreOptions::default()).unwrap();

    // Create enough entries to fill 2 shreds, only the later one is data complete
    let slot = 0;
    let num_entries = max_ticks_per_n_shreds(1, None) + 1;
    let entries = create_ticks(num_entries, slot, Hash::default());
    let shreds = entries_to_test_shreds(&entries, slot, 0, true, 0);
    let num_shreds = shreds.len();
    assert!(num_shreds > 1);
    assert!(
        blockstore
            .insert_shreds(shreds[1..].to_vec(), false)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        blockstore
            .insert_shreds(vec![shreds[0].clone()], false)
            .unwrap(),
        vec![CompletedDataSetInfo {
            slot,
            indices: 0..num_shreds as u32,
        }]
    );
    // Inserting shreds again doesn't trigger notification
    assert!(blockstore.insert_shreds(shreds, false).unwrap().is_empty());
}

#[test]
fn test_shred_progress_signal() {
    // Initialize blockstore
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let BlockstoreSignals {
        blockstore,
        shred_progress_receiver: recvr,
        ..
    } = Blockstore::open_with_signal(ledger_path.path(), BlockstoreOptions::default()).unwrap();

    let entries_per_slot = 50;
    // Create entries for slot 0
    let (mut shreds, _) = make_slot_entries(
        0, // slot
        0, // parent_slot
        entries_per_slot,
    );
    let shreds_per_slot = shreds.len() as u64;

    // Insert second shred, but we're missing the first shred, so no consecutive
    // shreds starting from slot 0, index 0 should exist.
    blockstore
        .insert_shreds(vec![shreds.remove(1)], false)
        .unwrap();
    let timer = Duration::from_secs(1);
    assert!(recvr.recv_timeout(timer).is_err());
    // Insert first shred, now we've made a consecutive block
    blockstore
        .insert_shreds(vec![shreds.remove(0)], false)
        .unwrap();
    // Wait to get notified of update, should only be one update
    assert!(recvr.recv_timeout(timer).is_ok());
    assert!(recvr.try_recv().is_err());
    // Insert the rest of the ticks
    blockstore.insert_shreds(shreds, false).unwrap();
    // Wait to get notified of update, should only be one update
    assert!(recvr.recv_timeout(timer).is_ok());
    assert!(recvr.try_recv().is_err());

    // Create some other slots, and send batches of ticks for each slot such that each slot
    // is missing the tick at shred index == slot index - 1. Thus, no consecutive blocks
    // will be formed
    let num_slots = shreds_per_slot;
    let mut shreds = vec![];
    let mut missing_shreds = vec![];
    for slot in 1..num_slots + 1 {
        let (mut slot_shreds, _) = make_slot_entries(
            slot,
            slot - 1, // parent_slot
            entries_per_slot,
        );
        let missing_shred = slot_shreds.remove(slot as usize - 1);
        shreds.extend(slot_shreds);
        missing_shreds.push(missing_shred);
    }

    // Should be no updates, since no new chains from block 0 were formed
    blockstore.insert_shreds(shreds, false).unwrap();
    assert!(recvr.recv_timeout(timer).is_err());

    // For slots 1..num_slots/2, fill in the holes in one batch insertion,
    // so we should only get one signal
    let missing_shreds2 = missing_shreds
        .drain((num_slots / 2) as usize..)
        .collect_vec();
    blockstore.insert_shreds(missing_shreds, false).unwrap();
    assert!(recvr.recv_timeout(timer).is_ok());
    assert!(recvr.try_recv().is_err());

    // Fill in the holes for each of the remaining slots,
    // we should get a single update
    blockstore.insert_shreds(missing_shreds2, false).unwrap();

    assert!(recvr.recv_timeout(timer).is_ok());
    assert!(recvr.try_recv().is_err());
}

#[test]
fn test_completed_shreds_signal() {
    // Initialize blockstore
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let BlockstoreSignals {
        blockstore,
        completed_slots_receiver: recvr,
        ..
    } = Blockstore::open_with_signal(ledger_path.path(), BlockstoreOptions::default()).unwrap();

    let entries_per_slot = 10;

    // Create shreds for slot 0
    let (mut shreds, _) = make_slot_entries(0, 0, entries_per_slot);

    let shred0 = shreds.remove(0);
    // Insert all but the first shred in the slot, should not be considered complete
    blockstore.insert_shreds(shreds, false).unwrap();
    assert!(recvr.try_recv().is_err());

    // Insert first shred, slot should now be considered complete
    blockstore.insert_shreds(vec![shred0], false).unwrap();
    assert_eq!(recvr.try_recv().unwrap(), vec![0]);
}

#[test]
fn test_completed_shreds_signal_orphans() {
    // Initialize blockstore
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let BlockstoreSignals {
        blockstore,
        completed_slots_receiver: recvr,
        ..
    } = Blockstore::open_with_signal(ledger_path.path(), BlockstoreOptions::default()).unwrap();

    let entries_per_slot = 10;
    let slots = [2, 5, 10];
    let mut all_shreds = make_chaining_slot_entries(&slots[..], entries_per_slot, 0);

    // Get the shreds for slot 10, chaining to slot 5
    let (mut orphan_child, _) = all_shreds.remove(2);

    // Get the shreds for slot 5 chaining to slot 2
    let (mut orphan_shreds, _) = all_shreds.remove(1);

    // Insert all but the first shred in the slot, should not be considered complete
    let orphan_child0 = orphan_child.remove(0);
    blockstore.insert_shreds(orphan_child, false).unwrap();
    assert!(recvr.try_recv().is_err());

    // Insert first shred, slot should now be considered complete
    blockstore
        .insert_shreds(vec![orphan_child0], false)
        .unwrap();
    assert_eq!(recvr.try_recv().unwrap(), vec![slots[2]]);

    // Insert the shreds for the orphan_slot
    let orphan_shred0 = orphan_shreds.remove(0);
    blockstore.insert_shreds(orphan_shreds, false).unwrap();
    assert!(recvr.try_recv().is_err());

    // Insert first shred, slot should now be considered complete
    blockstore
        .insert_shreds(vec![orphan_shred0], false)
        .unwrap();
    assert_eq!(recvr.try_recv().unwrap(), vec![slots[1]]);
}

#[test]
fn test_completed_shreds_signal_many() {
    // Initialize blockstore
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let BlockstoreSignals {
        blockstore,
        completed_slots_receiver: recvr,
        ..
    } = Blockstore::open_with_signal(ledger_path.path(), BlockstoreOptions::default()).unwrap();

    let entries_per_slot = 10;
    let mut slots = vec![2, 5, 10];
    let mut all_shreds = make_chaining_slot_entries(&slots[..], entries_per_slot, 0);
    let disconnected_slot = 4;

    let (shreds0, _) = all_shreds.remove(0);
    let (shreds1, _) = all_shreds.remove(0);
    let (shreds2, _) = all_shreds.remove(0);
    let (shreds3, _) = make_slot_entries(
        disconnected_slot,
        1, // parent_slot
        entries_per_slot,
    );

    let mut all_shreds: Vec<_> = vec![shreds0, shreds1, shreds2, shreds3]
        .into_iter()
        .flatten()
        .collect();

    all_shreds.shuffle(&mut rng());
    blockstore.insert_shreds(all_shreds, false).unwrap();
    let mut result = recvr.try_recv().unwrap();
    result.sort_unstable();
    slots.push(disconnected_slot);
    slots.sort_unstable();
    assert_eq!(result, slots);
}

#[test]
fn test_handle_chaining_basic() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();
    let mut slot_meta_topology_generation = blockstore.slot_meta_topology_generation();

    let entries_per_slot = 5;
    let num_slots = 3;

    // Construct the shreds
    let (mut shreds, _) = make_many_slot_entries(0, num_slots, entries_per_slot);
    let shreds_per_slot = shreds.len() / num_slots as usize;

    // 1) Write to the first slot
    let shreds1 = shreds
        .drain(shreds_per_slot..2 * shreds_per_slot)
        .collect_vec();
    blockstore.insert_shreds(shreds1, false).unwrap();
    assert_ne!(
        slot_meta_topology_generation,
        blockstore.slot_meta_topology_generation()
    );
    slot_meta_topology_generation = blockstore.slot_meta_topology_generation();
    let meta1 = blockstore.meta(1).unwrap().unwrap();
    assert!(meta1.next_slots.is_empty());
    // Slot 1 is not connected because slot 0 hasn't been inserted yet
    assert!(!meta1.is_connected());
    assert_eq!(meta1.parent_slot, Some(0));
    assert_eq!(meta1.last_index, Some(shreds_per_slot as u64 - 1));

    // 2) Write to the second slot
    let shreds2 = shreds
        .drain(shreds_per_slot..2 * shreds_per_slot)
        .collect_vec();
    blockstore.insert_shreds(shreds2, false).unwrap();
    assert_ne!(
        slot_meta_topology_generation,
        blockstore.slot_meta_topology_generation()
    );
    slot_meta_topology_generation = blockstore.slot_meta_topology_generation();
    let meta2 = blockstore.meta(2).unwrap().unwrap();
    assert!(meta2.next_slots.is_empty());
    // Slot 2 is not connected because slot 0 hasn't been inserted yet
    assert!(!meta2.is_connected());
    assert_eq!(meta2.parent_slot, Some(1));
    assert_eq!(meta2.last_index, Some(shreds_per_slot as u64 - 1));

    // Check the first slot again, it should chain to the second slot,
    // but still isn't connected.
    let meta1 = blockstore.meta(1).unwrap().unwrap();
    assert_eq!(meta1.next_slots.as_slice(), &[2]);
    assert!(!meta1.is_connected());
    assert_eq!(meta1.parent_slot, Some(0));
    assert_eq!(meta1.last_index, Some(shreds_per_slot as u64 - 1));

    // 3) Write to the zeroth slot, check that every slot
    // is now part of the trunk
    blockstore.insert_shreds(shreds, false).unwrap();
    assert_eq!(
        slot_meta_topology_generation,
        blockstore.slot_meta_topology_generation()
    );
    for slot in 0..3 {
        let meta = blockstore.meta(slot).unwrap().unwrap();
        // The last slot will not chain to any other slots
        if slot != 2 {
            assert_eq!(meta.next_slots.as_slice(), &[slot + 1]);
        }
        if slot == 0 {
            assert_eq!(meta.parent_slot, Some(0));
        } else {
            assert_eq!(meta.parent_slot, Some(slot - 1));
        }
        assert_eq!(meta.last_index, Some(shreds_per_slot as u64 - 1));
        assert!(meta.is_connected());
    }
}

#[test]
fn test_handle_chaining_missing_slots() {
    agave_logger::setup();
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    let num_slots = 30;
    let entries_per_slot = 5;
    // Make some shreds and split based on whether the slot is odd or even.
    let (shreds, _) = make_many_slot_entries(0, num_slots, entries_per_slot);
    let shreds_per_slot = shreds.len() as u64 / num_slots;
    let (even_slots, odd_slots): (Vec<_>, Vec<_>) =
        shreds.into_iter().partition(|shred| shred.slot() % 2 == 0);

    // Write the odd slot shreds
    blockstore.insert_shreds(odd_slots, false).unwrap();

    for slot in 0..num_slots {
        // The slots that were inserted (the odds) will ...
        // - Know who their parent is (parent encoded in the shreds)
        // - Have empty next_slots since next_slots would be evens
        // The slots that were not inserted (the evens) will ...
        // - Still have a meta since their child linked back to them
        // - Have next_slots link to child because of the above
        // - Have an unknown parent since no shreds to indicate
        let meta = blockstore.meta(slot).unwrap().unwrap();
        if slot % 2 == 0 {
            assert_eq!(meta.next_slots.as_slice(), &[slot + 1]);
            assert_eq!(meta.parent_slot, None);
        } else {
            assert!(meta.next_slots.is_empty());
            assert_eq!(meta.parent_slot, Some(slot - 1));
        }

        // None of the slot should be connected, but since slot 0 is
        // the special case, it will have parent_connected as true.
        assert!(!meta.is_connected());
        assert!(!meta.is_parent_connected() || slot == 0);
    }

    // Write the even slot shreds that we did not earlier
    blockstore.insert_shreds(even_slots, false).unwrap();

    for slot in 0..num_slots {
        let meta = blockstore.meta(slot).unwrap().unwrap();
        // All slots except the last one should have a slot in next_slots
        if slot != num_slots - 1 {
            assert_eq!(meta.next_slots.as_slice(), &[slot + 1]);
        } else {
            assert!(meta.next_slots.is_empty());
        }
        // All slots should have the link back to their parent
        if slot == 0 {
            assert_eq!(meta.parent_slot, Some(0));
        } else {
            assert_eq!(meta.parent_slot, Some(slot - 1));
        }
        // All inserted slots were full and should be connected
        assert_eq!(meta.last_index, Some(shreds_per_slot - 1));
        assert!(meta.is_full());
        assert!(meta.is_connected());
    }
}

#[test]
#[allow(clippy::cognitive_complexity)]
pub fn test_forward_chaining_is_connected() {
    agave_logger::setup();
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    let num_slots = 15;
    // Create enough entries to ensure there are at least two shreds created
    let entries_per_slot = max_ticks_per_n_shreds(1, None) + 1;
    assert!(entries_per_slot > 1);

    let (mut shreds, _) = make_many_slot_entries(0, num_slots, entries_per_slot);
    let shreds_per_slot = shreds.len() / num_slots as usize;
    assert!(shreds_per_slot > 1);

    // Write the shreds such that every 3rd slot has a gap in the beginning
    let mut missing_shreds = vec![];
    for slot in 0..num_slots {
        let mut shreds_for_slot = shreds.drain(..shreds_per_slot).collect_vec();
        if slot % 3 == 0 {
            let shred0 = shreds_for_slot.remove(0);
            missing_shreds.push(shred0);
        }
        blockstore.insert_shreds(shreds_for_slot, false).unwrap();
    }

    // Check metadata
    for slot in 0..num_slots {
        let meta = blockstore.meta(slot).unwrap().unwrap();
        // The last slot will not chain to any other slots
        if slot != num_slots - 1 {
            assert_eq!(meta.next_slots.as_slice(), &[slot + 1]);
        } else {
            assert!(meta.next_slots.is_empty());
        }

        // Ensure that each slot has their parent correct
        if slot == 0 {
            assert_eq!(meta.parent_slot, Some(0));
        } else {
            assert_eq!(meta.parent_slot, Some(slot - 1));
        }
        // No slots should be connected yet, not even slot 0
        // as slot 0 is still not full yet
        assert!(!meta.is_connected());

        assert_eq!(meta.last_index, Some(shreds_per_slot as u64 - 1));
    }

    // Iteratively finish every 3rd slot, and check that all slots up to and including
    // slot_index + 3 become part of the trunk
    for slot_index in 0..num_slots {
        if slot_index % 3 == 0 {
            let shred = missing_shreds.remove(0);
            blockstore.insert_shreds(vec![shred], false).unwrap();

            for slot in 0..num_slots {
                let meta = blockstore.meta(slot).unwrap().unwrap();

                if slot != num_slots - 1 {
                    assert_eq!(meta.next_slots.as_slice(), &[slot + 1]);
                } else {
                    assert!(meta.next_slots.is_empty());
                }

                if slot < slot_index + 3 {
                    assert!(meta.is_full());
                    assert!(meta.is_connected());
                } else {
                    assert!(!meta.is_connected());
                }

                assert_eq!(meta.last_index, Some(shreds_per_slot as u64 - 1));
            }
        }
    }
}

#[test]
fn test_scan_and_fix_roots() {
    fn blockstore_roots(blockstore: &Blockstore) -> Vec<Slot> {
        blockstore
            .rooted_slot_iterator(0)
            .unwrap()
            .collect::<Vec<_>>()
    }

    agave_logger::setup();
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    let entries_per_slot = max_ticks_per_n_shreds(5, None);
    let start_slot: Slot = 0;
    let num_slots = 18;

    // Produce the following chains and insert shreds into Blockstore
    // 0 -> 2 -> 4 -> 6 -> 8 -> 10 -> 12 -> 14 -> 16 -> 18
    //  \
    //   -> 1 -> 3 -> 5 -> 7 ->  9 -> 11 -> 13 -> 15 -> 17
    let shreds: Vec<_> = (start_slot..=num_slots)
        .flat_map(|slot| {
            let parent_slot = if slot % 2 == 0 {
                slot.saturating_sub(2)
            } else {
                slot.saturating_sub(1)
            };
            let (shreds, _) = make_slot_entries(slot, parent_slot, entries_per_slot);
            shreds.into_iter()
        })
        .collect();
    blockstore.insert_shreds(shreds, false).unwrap();

    // Start slot must be a root
    let (start, end) = (Some(16), None);
    assert_matches!(
        blockstore.scan_and_fix_roots(start, end, &AtomicBool::new(false)),
        Err(BlockstoreError::SlotNotRooted)
    );

    // Mark several roots
    let new_roots = vec![6, 12];
    blockstore.set_roots(new_roots.iter()).unwrap();
    assert_eq!(&new_roots, &blockstore_roots(&blockstore));

    // Specify both a start root and end slot
    let (start, end) = (Some(12), Some(8));
    let roots = vec![6, 8, 10, 12];
    blockstore
        .scan_and_fix_roots(start, end, &AtomicBool::new(false))
        .unwrap();
    assert_eq!(&roots, &blockstore_roots(&blockstore));

    // Specify only an end slot
    let (start, end) = (None, Some(4));
    let roots = vec![4, 6, 8, 10, 12];
    blockstore
        .scan_and_fix_roots(start, end, &AtomicBool::new(false))
        .unwrap();
    assert_eq!(&roots, &blockstore_roots(&blockstore));

    // Specify only a start slot
    let (start, end) = (Some(12), None);
    let roots = vec![0, 2, 4, 6, 8, 10, 12];
    blockstore
        .scan_and_fix_roots(start, end, &AtomicBool::new(false))
        .unwrap();
    assert_eq!(&roots, &blockstore_roots(&blockstore));

    // Mark additional root
    let new_roots = [16];
    let roots = vec![0, 2, 4, 6, 8, 10, 12, 16];
    blockstore.set_roots(new_roots.iter()).unwrap();
    assert_eq!(&roots, &blockstore_roots(&blockstore));

    // Leave both start and end unspecified
    let (start, end) = (None, None);
    let roots = vec![0, 2, 4, 6, 8, 10, 12, 14, 16];
    blockstore
        .scan_and_fix_roots(start, end, &AtomicBool::new(false))
        .unwrap();
    assert_eq!(&roots, &blockstore_roots(&blockstore));

    // Subsequent calls should have no effect and return without error
    blockstore
        .scan_and_fix_roots(start, end, &AtomicBool::new(false))
        .unwrap();
    assert_eq!(&roots, &blockstore_roots(&blockstore));
}

#[test]
fn test_set_and_chain_connected_on_root_and_next_slots() {
    agave_logger::setup();
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    // Create enough entries to ensure 5 shreds result
    let entries_per_slot = max_ticks_per_n_shreds(5, None);

    let mut start_slot = 5;
    // Start a chain from a slot not in blockstore, this is the case when
    // node starts with no blockstore and downloads a snapshot. In this
    // scenario, the slot will be marked connected despite its' parent not
    // being connected (or existing) and not being full.
    blockstore
        .set_and_chain_connected_on_root_and_next_slots(start_slot)
        .unwrap();
    let slot_meta5 = blockstore.meta(start_slot).unwrap().unwrap();
    assert!(!slot_meta5.is_full());
    assert!(slot_meta5.is_parent_connected());
    assert!(slot_meta5.is_connected());

    let num_slots = 5;
    // Insert some new slots and ensure they connect to the root correctly
    start_slot += 1;
    let (shreds, _) = make_many_slot_entries(start_slot, num_slots, entries_per_slot);
    blockstore.insert_shreds(shreds, false).unwrap();
    for slot in start_slot..start_slot + num_slots {
        info!("Evaluating slot {slot}");
        let meta = blockstore.meta(slot).unwrap().unwrap();
        assert!(meta.is_parent_connected());
        assert!(meta.is_connected());
    }

    // Chain connected on slots that are already connected, should just noop
    blockstore
        .set_and_chain_connected_on_root_and_next_slots(start_slot)
        .unwrap();
    for slot in start_slot..start_slot + num_slots {
        let meta = blockstore.meta(slot).unwrap().unwrap();
        assert!(meta.is_parent_connected());
        assert!(meta.is_connected());
    }

    // Start another chain that is disconnected from previous chain. But, insert
    // a non-full slot and ensure this slot (and its' children) are not marked
    // as connected.
    start_slot += 2 * num_slots;
    let (shreds, _) = make_many_slot_entries(start_slot, num_slots, entries_per_slot);
    // Insert all shreds except for the shreds with index > 0 from non_full_slot
    let non_full_slot = start_slot + num_slots / 2;
    let (shreds, missing_shreds): (Vec<_>, Vec<_>) = shreds
        .into_iter()
        .partition(|shred| shred.slot() != non_full_slot || shred.index() == 0);
    blockstore.insert_shreds(shreds, false).unwrap();
    // Chain method hasn't been called yet, so none of these connected yet
    for slot in start_slot..start_slot + num_slots {
        let meta = blockstore.meta(slot).unwrap().unwrap();
        assert!(!meta.is_parent_connected());
        assert!(!meta.is_connected());
    }
    // Now chain from the new starting point
    blockstore
        .set_and_chain_connected_on_root_and_next_slots(start_slot)
        .unwrap();
    for slot in start_slot..start_slot + num_slots {
        let meta = blockstore.meta(slot).unwrap().unwrap();
        match slot.cmp(&non_full_slot) {
            Ordering::Less => {
                // These are fully connected as expected
                assert!(meta.is_parent_connected());
                assert!(meta.is_connected());
            }
            Ordering::Equal => {
                // Parent will be connected, but this slot not connected itself
                assert!(meta.is_parent_connected());
                assert!(!meta.is_connected());
            }
            Ordering::Greater => {
                // All children are not connected either
                assert!(!meta.is_parent_connected());
                assert!(!meta.is_connected());
            }
        }
    }

    // Insert the missing shreds and ensure all slots connected now
    blockstore.insert_shreds(missing_shreds, false).unwrap();
    for slot in start_slot..start_slot + num_slots {
        let meta = blockstore.meta(slot).unwrap().unwrap();
        assert!(meta.is_parent_connected());
        assert!(meta.is_connected());
    }
}

#[test]
fn test_slot_range_connected_chain() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    let num_slots = 3;
    for slot in 1..=num_slots {
        make_and_insert_slot(&blockstore, slot, slot.saturating_sub(1));
    }

    assert!(blockstore.slot_range_connected(1, 3));
    assert!(!blockstore.slot_range_connected(1, 4)); // slot 4 does not exist
}

#[test]
fn test_slot_range_connected_disconnected() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    make_and_insert_slot(&blockstore, 1, 0);
    make_and_insert_slot(&blockstore, 2, 1);
    make_and_insert_slot(&blockstore, 4, 2);

    assert!(blockstore.slot_range_connected(1, 3)); // Slot 3 does not exist, but we can still replay this range to slot 4
    assert!(blockstore.slot_range_connected(1, 4));
}

#[test]
fn test_slot_range_connected_same_slot() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    assert!(blockstore.slot_range_connected(54, 54));
}

#[test]
fn test_slot_range_connected_starting_slot_not_full() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    make_and_insert_slot(&blockstore, 5, 4);
    make_and_insert_slot(&blockstore, 6, 5);

    assert!(!blockstore.meta(4).unwrap().unwrap().is_full());
    assert!(blockstore.slot_range_connected(4, 6));
}

#[test]
fn test_get_slots_since() {
    use smallvec::{SmallVec, smallvec};
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    // Slot doesn't exist
    assert!(blockstore.get_slots_since(&[0]).unwrap().is_empty());

    let mut meta0 = SlotMeta::new(0, Some(0));
    blockstore.meta_cf.put(0, &meta0).unwrap();

    // Slot exists, chains to nothing
    let expected: HashMap<u64, SmallVec<[Slot; 2]>> = vec![(0, smallvec![])].into_iter().collect();
    assert_eq!(blockstore.get_slots_since(&[0]).unwrap(), expected);
    meta0.next_slots = smallvec![1, 2];
    blockstore.meta_cf.put(0, &meta0).unwrap();

    // Slot exists, chains to some other slots
    let expected: HashMap<u64, SmallVec<[Slot; 2]>> =
        vec![(0, smallvec![1, 2])].into_iter().collect();
    assert_eq!(blockstore.get_slots_since(&[0]).unwrap(), expected);
    assert_eq!(blockstore.get_slots_since(&[0, 1]).unwrap(), expected);

    let mut meta3 = SlotMeta::new(3, Some(1));
    meta3.next_slots = smallvec![10, 5];
    blockstore.meta_cf.put(3, &meta3).unwrap();
    let expected: HashMap<u64, SmallVec<[Slot; 2]>> =
        vec![(0, smallvec![1, 2]), (3, smallvec![10, 5])]
            .into_iter()
            .collect();
    assert_eq!(blockstore.get_slots_since(&[0, 1, 3]).unwrap(), expected);
}

#[test]
fn test_orphans() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    // Create shreds and entries
    let entries_per_slot = 1;
    let (mut shreds, _) = make_many_slot_entries(0, 3, entries_per_slot);
    let shreds_per_slot = shreds.len() / 3;

    // Write slot 2, which chains to slot 1. We're missing slot 0,
    // so slot 1 is the orphan
    let shreds_for_slot = shreds.drain((shreds_per_slot * 2)..).collect_vec();
    blockstore.insert_shreds(shreds_for_slot, false).unwrap();
    let meta = blockstore
        .meta(1)
        .expect("Expect database get to succeed")
        .unwrap();
    assert!(meta.is_orphan());
    assert_eq!(
        blockstore.orphans_iterator(0).unwrap().collect::<Vec<_>>(),
        vec![1]
    );

    // Write slot 1 which chains to slot 0, so now slot 0 is the
    // orphan, and slot 1 is no longer the orphan.
    let shreds_for_slot = shreds.drain(shreds_per_slot..).collect_vec();
    blockstore.insert_shreds(shreds_for_slot, false).unwrap();
    let meta = blockstore
        .meta(1)
        .expect("Expect database get to succeed")
        .unwrap();
    assert!(!meta.is_orphan());
    let meta = blockstore
        .meta(0)
        .expect("Expect database get to succeed")
        .unwrap();
    assert!(meta.is_orphan());
    assert_eq!(
        blockstore.orphans_iterator(0).unwrap().collect::<Vec<_>>(),
        vec![0]
    );

    // Write some slot that also chains to existing slots and orphan,
    // nothing should change
    let (shred4, _) = make_slot_entries(4, 0, 1);
    let (shred5, _) = make_slot_entries(5, 1, 1);
    blockstore.insert_shreds(shred4, false).unwrap();
    blockstore.insert_shreds(shred5, false).unwrap();
    assert_eq!(
        blockstore.orphans_iterator(0).unwrap().collect::<Vec<_>>(),
        vec![0]
    );

    // Write zeroth slot, no more orphans
    blockstore.insert_shreds(shreds, false).unwrap();
    for i in 0..3 {
        let meta = blockstore
            .meta(i)
            .expect("Expect database get to succeed")
            .unwrap();
        assert!(!meta.is_orphan());
    }
    // Orphans cf is empty
    assert!(blockstore.orphans_cf.is_empty().unwrap());
}

fn test_insert_data_shreds_slots(should_bulk_write: bool) {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    // Create shreds and entries
    let num_slots = 20_u64;
    let mut entries = vec![];
    let mut shreds = vec![];
    for slot in 0..num_slots {
        let parent_slot = slot.saturating_sub(1);
        let (slot_shreds, entry) = make_slot_entries(slot, parent_slot, 1);
        shreds.extend(slot_shreds);
        entries.extend(entry);
    }

    let num_shreds = shreds.len();
    // Write shreds to the database
    if should_bulk_write {
        blockstore.insert_shreds(shreds, false).unwrap();
    } else {
        for _ in 0..num_shreds {
            let shred = shreds.remove(0);
            blockstore.insert_shreds(vec![shred], false).unwrap();
        }
    }

    for i in 0..num_slots - 1 {
        assert_eq!(
            blockstore.get_slot_entries(i, 0).unwrap()[0],
            entries[i as usize]
        );

        let meta = blockstore.meta(i).unwrap().unwrap();
        assert_eq!(meta.received, DATA_SHREDS_PER_FEC_BLOCK as u64);
        assert_eq!(meta.last_index, Some(DATA_SHREDS_PER_FEC_BLOCK as u64 - 1));
        assert_eq!(meta.parent_slot, Some(i.saturating_sub(1)));
        assert_eq!(meta.consumed, DATA_SHREDS_PER_FEC_BLOCK as u64);
    }
}

#[test]
fn test_find_missing_data_indexes() {
    let slot = 0;
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    // Write entries
    let gap: u64 = 10;
    assert!(gap > 3);
    // Create enough entries to ensure there are at least two shreds created
    let entries = create_ticks(1, 0, Hash::default());
    let mut shreds = entries_to_test_shreds(&entries, slot, 0, true, 0);
    shreds.retain(|s| (s.index() % gap as u32) == 0);
    let num_shreds = 2;
    shreds.truncate(num_shreds);
    blockstore.insert_shreds(shreds, false).unwrap();

    // Index of the first shred is 0
    // Index of the second shred is "gap"
    // Thus, the missing indexes should then be [1, gap - 1] for the input index
    // range of [0, gap)
    let expected: Vec<u64> = (1..gap).collect();
    assert_eq!(
        blockstore.find_missing_data_indexes(
            slot,
            0,            // start_index
            gap,          // end_index
            gap as usize, // max_missing
        ),
        expected
    );
    assert_eq!(
        blockstore.find_missing_data_indexes(
            slot,
            1,                  // start_index
            gap,                // end_index
            (gap - 1) as usize, // max_missing
        ),
        expected,
    );
    assert_eq!(
        blockstore.find_missing_data_indexes(
            slot,
            0,                  // start_index
            gap - 1,            // end_index
            (gap - 1) as usize, // max_missing
        ),
        &expected[..expected.len() - 1],
    );
    assert_eq!(
        blockstore.find_missing_data_indexes(
            slot,
            gap - 2,      // start_index
            gap,          // end_index
            gap as usize, // max_missing
        ),
        vec![gap - 2, gap - 1],
    );
    assert_eq!(
        blockstore.find_missing_data_indexes(
            slot,    // slot
            gap - 2, // start_index
            gap,     // end_index
            1,       // max_missing
        ),
        vec![gap - 2],
    );
    assert_eq!(
        blockstore.find_missing_data_indexes(
            slot, // slot
            0,    // start_index
            gap,  // end_index
            1,    // max_missing
        ),
        vec![1],
    );

    // Test with a range that encompasses a shred with index == gap which was
    // already inserted.
    let mut expected: Vec<u64> = (1..gap).collect();
    expected.push(gap + 1);
    assert_eq!(
        blockstore.find_missing_data_indexes(
            slot,
            0,                  // start_index
            gap + 2,            // end_index
            (gap + 2) as usize, // max_missing
        ),
        expected,
    );
    assert_eq!(
        blockstore.find_missing_data_indexes(
            slot,
            0,                  // start_index
            gap + 2,            // end_index
            (gap - 1) as usize, // max_missing
        ),
        &expected[..expected.len() - 1],
    );

    for i in 0..num_shreds as u64 {
        for j in 0..i {
            let expected: Vec<u64> = (j..i)
                .flat_map(|k| {
                    let begin = k * gap + 1;
                    let end = (k + 1) * gap;
                    begin..end
                })
                .collect();
            assert_eq!(
                blockstore.find_missing_data_indexes(
                    slot,
                    j * gap,                  // start_index
                    i * gap,                  // end_index
                    ((i - j) * gap) as usize, // max_missing
                ),
                expected,
            );
        }
    }
}

#[test]
fn test_find_missing_data_indexes_sanity() {
    let slot = 0;

    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    // Early exit conditions
    let empty: Vec<u64> = vec![];
    assert_eq!(
        blockstore.find_missing_data_indexes(
            slot, // slot
            0,    // start_index
            0,    // end_index
            1,    // max_missing
        ),
        empty
    );
    assert_eq!(
        blockstore.find_missing_data_indexes(
            slot, // slot
            5,    // start_index
            5,    // end_index
            1,    // max_missing
        ),
        empty
    );
    assert_eq!(
        blockstore.find_missing_data_indexes(
            slot, // slot
            4,    // start_index
            3,    // end_index
            1,    // max_missing
        ),
        empty
    );
    assert_eq!(
        blockstore.find_missing_data_indexes(
            slot, // slot
            1,    // start_index
            2,    // end_index
            0,    // max_missing
        ),
        empty
    );

    let entries = create_ticks(100, 0, Hash::default());
    let mut shreds = entries_to_test_shreds(&entries, slot, 0, true, 0);

    const ONE: u64 = 1;
    const OTHER: u64 = 4;
    assert!(shreds.len() > OTHER as usize);

    let shreds = vec![shreds.remove(OTHER as usize), shreds.remove(ONE as usize)];

    // Insert one shred at index = first_index
    blockstore.insert_shreds(shreds, false).unwrap();

    const STARTS: u64 = OTHER * 2;
    const END: u64 = OTHER * 3;
    const MAX: usize = 10;
    // The first shred has index = first_index. Thus, for i < first_index,
    // given the input range of [i, first_index], the missing indexes should be
    // [i, first_index - 1]
    for start in 0..STARTS {
        let result = blockstore.find_missing_data_indexes(
            slot,  // slot
            start, // start_index
            END,   // end_index
            MAX,   // max_missing
        );
        let expected: Vec<u64> = (start..END).filter(|i| *i != ONE && *i != OTHER).collect();
        assert_eq!(result, expected);
    }
}

#[test]
fn test_no_missing_shred_indexes() {
    let slot = 0;
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    // Write entries
    let num_entries = 10;
    let entries = create_ticks(num_entries, 0, Hash::default());
    let shreds = entries_to_test_shreds(&entries, slot, 0, true, 0);
    let num_shreds = shreds.len();

    blockstore.insert_shreds(shreds, false).unwrap();

    let empty: Vec<u64> = vec![];
    for i in 0..num_shreds as u64 {
        for j in 0..i {
            assert_eq!(
                blockstore.find_missing_data_indexes(
                    slot,
                    j,                // start_index
                    i,                // end_index
                    (i - j) as usize, // max_missing
                ),
                empty
            );
        }
    }
}

#[test]
fn test_verify_shred_slots() {
    // verify_shred_slots(slot, parent, root)
    assert!(verify_shred_slots(0, 0, 0));
    assert!(verify_shred_slots(2, 1, 0));
    assert!(verify_shred_slots(2, 1, 1));
    assert!(!verify_shred_slots(2, 3, 0));
    assert!(!verify_shred_slots(2, 2, 0));
    assert!(!verify_shred_slots(2, 3, 3));
    assert!(!verify_shred_slots(2, 2, 2));
    assert!(!verify_shred_slots(2, 1, 3));
    assert!(!verify_shred_slots(2, 3, 4));
    assert!(!verify_shred_slots(2, 2, 3));
}

#[test]
fn test_should_insert_data_shred() {
    agave_logger::setup();
    let entries = create_ticks(2000, 1, Hash::new_unique());
    let shredder = Shredder::new(0, 0, 1, 0).unwrap();
    let keypair = Keypair::new();
    let shreds = shredder
        .entries_to_merkle_shreds_for_tests(
            &keypair,
            &entries,
            true,
            Hash::default(), // merkle_root
            0,
            0,
            &mut ProcessShredsStats::default(),
        )
        .0;
    assert!(
        shreds.len() > DATA_SHREDS_PER_FEC_BLOCK,
        "we want multiple fec sets",
    );
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();
    let max_root = 0;

    // Insert the first 5 shreds, we don't have a "is_last" shred yet
    blockstore
        .insert_shreds(shreds[0..5].to_vec(), false)
        .unwrap();

    let slot_meta = blockstore.meta(0).unwrap().unwrap();

    // make a "blank" FEC set that would normally be used to terminate the block
    let terminator = shredder
        .entries_to_merkle_shreds_for_tests(
            &keypair,
            &[],
            true,
            Hash::default(), // merkle_root
            32,              // next_shred_index,
            32,              // next_code_index
            &mut ProcessShredsStats::default(),
        )
        .0;

    let terminator_shred = terminator.last().unwrap().clone();
    assert!(terminator_shred.last_in_slot());
    assert!(blockstore.should_insert_data_shred(
        &terminator_shred,
        BlockLocation::Original,
        &slot_meta,
        &HashMap::new(),
        max_root,
        ShredSource::Repaired,
        &mut Vec::new(),
    ));
    let term_last_idx = terminator.last().unwrap().index() as usize;
    // Trying to insert another "is_last" shred with index < the received index should fail
    // so we insert some shreds that are beyond where terminator block is in index space
    blockstore
        .insert_shreds(
            shreds[term_last_idx + 2..term_last_idx + 3].iter().cloned(),
            false,
        )
        .unwrap();
    let slot_meta = blockstore.meta(0).unwrap().unwrap();
    assert_eq!(slot_meta.received, term_last_idx as u64 + 3);
    let mut duplicate_shreds = vec![];
    // Now we check if terminator is eligible to be inserted
    assert!(
        !blockstore.should_insert_data_shred(
            &terminator_shred,
            BlockLocation::Original,
            &slot_meta,
            &HashMap::new(),
            max_root,
            ShredSource::Repaired,
            &mut duplicate_shreds,
        ),
        "Should not insert shred with 'last' flag set and index less than already existing shreds"
    );
    assert!(blockstore.has_duplicate_shreds_in_slot(0));
    assert_eq!(duplicate_shreds.len(), 1);
    assert_matches!(
        duplicate_shreds[0],
        PossibleDuplicateShred::LastIndexConflict(_, _)
    );
    assert_eq!(duplicate_shreds[0].slot(), 0);
    let last_idx = shreds.last().unwrap().index();
    // Insert all pending shreds
    blockstore.insert_shreds(shreds, false).unwrap();
    let slot_meta = blockstore.meta(0).unwrap().unwrap();

    let past_tail_shreds = shredder
        .entries_to_merkle_shreds_for_tests(
            &Keypair::new(),
            &entries,
            true,
            Hash::default(), // merkle_root
            last_idx + 1,    // next_shred_index,
            last_idx + 1,    // next_code_index
            &mut ProcessShredsStats::default(),
        )
        .0;

    // Trying to insert a shred with index > the "is_last" shred should fail
    duplicate_shreds.clear();
    blockstore.duplicate_slots_cf.delete(0).unwrap();
    assert!(!blockstore.has_duplicate_shreds_in_slot(0));
    assert!(
        !blockstore.should_insert_data_shred(
            &past_tail_shreds[5], // 5 is not magic, could be any shred from this set
            BlockLocation::Original,
            &slot_meta,
            &HashMap::new(),
            max_root,
            ShredSource::Repaired,
            &mut duplicate_shreds,
        ),
        "Shreds past end of block should fail to insert"
    );

    assert_eq!(duplicate_shreds.len(), 1);
    assert_matches!(
        duplicate_shreds[0],
        PossibleDuplicateShred::LastIndexConflict(_, _)
    );
    assert_eq!(duplicate_shreds[0].slot(), 0);
    assert!(blockstore.has_duplicate_shreds_in_slot(0));
}

/// A shred arriving at an occupied index is a duplicate only if its Merkle root
/// differs: then the proof is stored and the not-full slot is marked dead.
#[test]
fn test_existing_shred_index_with_different_merkle_root() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();
    let (shreds, _) = make_many_slot_entries(5, 1, 10);
    let original_shred = shreds[0].clone();
    let duplicate_shred = {
        let (mut shreds, _) = make_many_slot_entries(5, 1, 10);
        shreds.swap_remove(0)
    };
    let slot = original_shred.slot();
    assert_eq!(duplicate_shred.id(), original_shred.id());
    assert_ne!(
        duplicate_shred.merkle_root().unwrap(),
        original_shred.merkle_root().unwrap()
    );
    blockstore
        .insert_shreds(vec![original_shred.clone()], false)
        .unwrap();

    blockstore
        .insert_shreds(vec![original_shred.clone()], false)
        .unwrap();
    assert!(
        !blockstore.has_duplicate_shreds_in_slot(slot),
        "same Merkle root is not a duplicate"
    );
    assert!(!blockstore.is_dead(slot));

    blockstore
        .insert_shreds(vec![duplicate_shred.clone()], false)
        .unwrap();
    let duplicate_proof = blockstore.get_duplicate_slot(slot).unwrap();
    assert_eq!(duplicate_proof.shred1, *original_shred.payload());
    assert_eq!(duplicate_proof.shred2, *duplicate_shred.payload());
    assert!(
        blockstore.is_dead(slot),
        "duplicate slot that is not full must be marked dead at insert time"
    );
}

#[test]
fn test_is_data_shred_present() {
    let (shreds, _) = make_slot_entries(0, 0, 200);
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();
    let index_cf = &blockstore.index_cf;

    blockstore
        .insert_shreds(shreds[0..5].to_vec(), false)
        .unwrap();
    // Insert a shred less than `slot_meta.consumed`, check that
    // it already exists
    let slot_meta = blockstore.meta(0).unwrap().unwrap();
    let index = index_cf.get(0).unwrap().unwrap();
    assert_eq!(slot_meta.consumed, 5);
    assert!(Blockstore::is_data_shred_present(
        &shreds[1],
        &slot_meta,
        index.data(),
    ));

    // Insert a shred, check that it already exists
    blockstore
        .insert_shreds(shreds[6..7].to_vec(), false)
        .unwrap();
    let slot_meta = blockstore.meta(0).unwrap().unwrap();
    let index = index_cf.get(0).unwrap().unwrap();
    assert!(Blockstore::is_data_shred_present(
        &shreds[6],
        &slot_meta,
        index.data()
    ));
}

#[test]
fn test_merkle_root_metas_coding() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();
    let mut pinnable_slice = blockstore.new_pinnable_slice();

    let parent_slot = 0;
    let slot = 1;
    let index = 0;
    let (_, coding_shreds) = setup_erasure_shreds(slot, parent_slot, 10);
    let coding_shred = coding_shreds[index as usize].clone();

    let mut write_batch = blockstore.get_write_batch();
    let mut shred_insertion_tracker =
        ShredInsertionTracker::new(coding_shreds.len(), &mut write_batch);
    blockstore
        .check_insert_coding_shred(
            coding_shred.clone(),
            &mut shred_insertion_tracker,
            false,
            ShredSource::Turbine,
            None,
            &mut pinnable_slice,
        )
        .unwrap();
    let ShredInsertionTracker {
        merkle_root_metas,
        write_batch,
        ..
    } = shred_insertion_tracker;

    assert_eq!(merkle_root_metas.len(), 1);
    assert_eq!(
        merkle_root_metas
            .get(&(BlockLocation::Original, coding_shred.erasure_set()))
            .unwrap()
            .as_ref()
            .merkle_root(),
        coding_shred.merkle_root().ok(),
    );
    assert_eq!(
        merkle_root_metas
            .get(&(BlockLocation::Original, coding_shred.erasure_set()))
            .unwrap()
            .as_ref()
            .first_received_shred_index(),
        index
    );
    assert_eq!(
        merkle_root_metas
            .get(&(BlockLocation::Original, coding_shred.erasure_set()))
            .unwrap()
            .as_ref()
            .first_received_shred_type(),
        ShredType::Code,
    );

    for ((location, erasure_set), working_merkle_root_meta) in merkle_root_metas {
        assert_eq!(location, BlockLocation::Original);
        blockstore
            .merkle_root_meta_cf
            .put(erasure_set.store_key(), working_merkle_root_meta.as_ref())
            .unwrap();
    }
    blockstore.write_batch(write_batch).unwrap();

    // Add a shred with different merkle root and index
    let (_, coding_shreds) = setup_erasure_shreds(slot, parent_slot, 10);
    let new_coding_shred = coding_shreds[(index + 1) as usize].clone();

    let mut write_batch = blockstore.get_write_batch();
    let mut shred_insertion_tracker =
        ShredInsertionTracker::new(coding_shreds.len(), &mut write_batch);

    assert!(matches!(
        blockstore.check_insert_coding_shred(
            new_coding_shred,
            &mut shred_insertion_tracker,
            false,
            ShredSource::Turbine,
            None,
            &mut pinnable_slice,
        ),
        Err(InsertCodingShredError::InvalidShred)
    ));

    let ShredInsertionTracker {
        ref merkle_root_metas,
        ref duplicate_shreds,
        ..
    } = shred_insertion_tracker;

    // No insert, notify duplicate
    assert_eq!(duplicate_shreds.len(), 1);
    match &duplicate_shreds[0] {
        PossibleDuplicateShred::MerkleRootConflict(shred, _) if shred.slot() == slot => (),
        _ => panic!("No merkle root conflict"),
    }

    // Verify that we still have the merkle root meta from the original shred
    assert_eq!(merkle_root_metas.len(), 1);
    assert_eq!(
        merkle_root_metas
            .get(&(BlockLocation::Original, coding_shred.erasure_set()))
            .unwrap()
            .as_ref()
            .merkle_root(),
        coding_shred.merkle_root().ok()
    );
    assert_eq!(
        merkle_root_metas
            .get(&(BlockLocation::Original, coding_shred.erasure_set()))
            .unwrap()
            .as_ref()
            .first_received_shred_index(),
        index
    );

    // Blockstore should also have the merkle root meta of the original shred
    assert_eq!(
        blockstore
            .merkle_root_meta(coding_shred.erasure_set())
            .unwrap()
            .unwrap()
            .merkle_root(),
        coding_shred.merkle_root().ok()
    );
    assert_eq!(
        blockstore
            .merkle_root_meta(coding_shred.erasure_set())
            .unwrap()
            .unwrap()
            .first_received_shred_index(),
        index
    );

    // Add a shred from different fec set
    let new_index = index + 32;
    let (_, coding_shreds) = setup_erasure_shreds_with_index(slot, parent_slot, 10, new_index);
    let new_coding_shred = coding_shreds[0].clone();

    blockstore
        .check_insert_coding_shred(
            new_coding_shred.clone(),
            &mut shred_insertion_tracker,
            false,
            ShredSource::Turbine,
            None,
            &mut pinnable_slice,
        )
        .unwrap();

    let ShredInsertionTracker {
        ref merkle_root_metas,
        ..
    } = shred_insertion_tracker;

    // Verify that we still have the merkle root meta for the original shred
    // and the new shred
    assert_eq!(merkle_root_metas.len(), 2);
    assert_eq!(
        merkle_root_metas
            .get(&(BlockLocation::Original, coding_shred.erasure_set()))
            .unwrap()
            .as_ref()
            .merkle_root(),
        coding_shred.merkle_root().ok()
    );
    assert_eq!(
        merkle_root_metas
            .get(&(BlockLocation::Original, coding_shred.erasure_set()))
            .unwrap()
            .as_ref()
            .first_received_shred_index(),
        index
    );
    assert_eq!(
        merkle_root_metas
            .get(&(BlockLocation::Original, new_coding_shred.erasure_set()))
            .unwrap()
            .as_ref()
            .merkle_root(),
        new_coding_shred.merkle_root().ok()
    );
    assert_eq!(
        merkle_root_metas
            .get(&(BlockLocation::Original, new_coding_shred.erasure_set()))
            .unwrap()
            .as_ref()
            .first_received_shred_index(),
        new_index
    );
}

#[test]
fn test_merkle_root_metas_data() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();
    let mut pinnable_slice = blockstore.new_pinnable_slice();

    let parent_slot = 0;
    let slot = 1;
    let index = 32;
    let fec_set_index = 32;
    let (data_shreds, _) = setup_erasure_shreds_with_index(slot, parent_slot, 10, fec_set_index);
    let data_shred = data_shreds[0].clone();

    let mut write_batch = blockstore.get_write_batch();
    let mut shred_insertion_tracker =
        ShredInsertionTracker::new(data_shreds.len(), &mut write_batch);
    blockstore
        .check_insert_data_shred(
            data_shred.clone(),
            BlockLocation::Original,
            &mut shred_insertion_tracker,
            false,
            ShredSource::Turbine,
            None,
            &mut pinnable_slice,
        )
        .unwrap();
    let ShredInsertionTracker {
        merkle_root_metas,
        write_batch,
        ..
    } = shred_insertion_tracker;
    assert_eq!(merkle_root_metas.len(), 1);
    assert_eq!(
        merkle_root_metas
            .get(&(BlockLocation::Original, data_shred.erasure_set()))
            .unwrap()
            .as_ref()
            .merkle_root(),
        data_shred.merkle_root().ok()
    );
    assert_eq!(
        merkle_root_metas
            .get(&(BlockLocation::Original, data_shred.erasure_set()))
            .unwrap()
            .as_ref()
            .first_received_shred_index(),
        index
    );
    assert_eq!(
        merkle_root_metas
            .get(&(BlockLocation::Original, data_shred.erasure_set()))
            .unwrap()
            .as_ref()
            .first_received_shred_type(),
        ShredType::Data,
    );

    for ((location, erasure_set), working_merkle_root_meta) in merkle_root_metas {
        assert_eq!(location, BlockLocation::Original);
        blockstore
            .merkle_root_meta_cf
            .put(erasure_set.store_key(), working_merkle_root_meta.as_ref())
            .unwrap();
    }
    blockstore.write_batch(write_batch).unwrap();

    // Add a shred with different merkle root and index
    let (data_shreds, _) = setup_erasure_shreds_with_index(slot, parent_slot, 10, fec_set_index);
    let new_data_shred = data_shreds[1].clone();

    let mut write_batch = blockstore.get_write_batch();
    let mut shred_insertion_tracker =
        ShredInsertionTracker::new(data_shreds.len(), &mut write_batch);

    let insert_result = blockstore.check_insert_data_shred(
        new_data_shred,
        BlockLocation::Original,
        &mut shred_insertion_tracker,
        false,
        ShredSource::Turbine,
        None,
        &mut pinnable_slice,
    );
    assert_matches!(
        insert_result.unwrap_err(),
        InsertDataShredError::InvalidShred
    );
    blockstore
        .dead_slots_cf
        .put_in_batch(shred_insertion_tracker.write_batch, slot, &true)
        .unwrap();
    let ShredInsertionTracker {
        merkle_root_metas,
        duplicate_shreds,
        write_batch,
        ..
    } = shred_insertion_tracker;

    // No insert, notify duplicate, and block is dead
    assert_eq!(duplicate_shreds.len(), 1);
    assert_matches!(
        duplicate_shreds[0],
        PossibleDuplicateShred::MerkleRootConflict(_, _)
    );

    // Verify that we still have the merkle root meta from the original shred
    assert_eq!(merkle_root_metas.len(), 1);
    assert_eq!(
        merkle_root_metas
            .get(&(BlockLocation::Original, data_shred.erasure_set()))
            .unwrap()
            .as_ref()
            .merkle_root(),
        data_shred.merkle_root().ok()
    );
    assert_eq!(
        merkle_root_metas
            .get(&(BlockLocation::Original, data_shred.erasure_set()))
            .unwrap()
            .as_ref()
            .first_received_shred_index(),
        index
    );

    // Block is now dead
    blockstore.write_batch(write_batch).unwrap();
    assert!(blockstore.is_dead(slot));
    blockstore.remove_dead_slot(slot).unwrap();

    // Blockstore should also have the merkle root meta of the original shred
    assert_eq!(
        blockstore
            .merkle_root_meta(data_shred.erasure_set())
            .unwrap()
            .unwrap()
            .merkle_root(),
        data_shred.merkle_root().ok()
    );
    assert_eq!(
        blockstore
            .merkle_root_meta(data_shred.erasure_set())
            .unwrap()
            .unwrap()
            .first_received_shred_index(),
        index
    );

    let shredder = Shredder::new(slot, slot.saturating_sub(1), 0, 0).unwrap();
    let keypair = Keypair::new();
    let new_index = fec_set_index + 32;
    // Add a shred from different fec set
    let new_data_shred = shredder
        .make_shreds_from_data_slice(
            &keypair,
            &[3, 3, 3],
            false,
            Hash::default(),
            new_index,
            new_index,
            &mut ProcessShredsStats::default(),
        )
        .unwrap()
        .into_iter()
        .next()
        .unwrap();

    let mut write_batch = blockstore.get_write_batch();
    let mut shred_insertion_tracker =
        ShredInsertionTracker::new(data_shreds.len(), &mut write_batch);
    blockstore
        .check_insert_data_shred(
            new_data_shred.clone(),
            BlockLocation::Original,
            &mut shred_insertion_tracker,
            false,
            ShredSource::Turbine,
            None,
            &mut pinnable_slice,
        )
        .unwrap();
    let ShredInsertionTracker {
        merkle_root_metas,
        write_batch,
        ..
    } = shred_insertion_tracker;
    blockstore.write_batch(write_batch).unwrap();

    // Verify that we still have the merkle root meta for the original shred
    // and the new shred
    assert_eq!(
        blockstore
            .merkle_root_meta(data_shred.erasure_set())
            .unwrap()
            .as_ref()
            .unwrap()
            .merkle_root(),
        data_shred.merkle_root().ok()
    );
    assert_eq!(
        blockstore
            .merkle_root_meta(data_shred.erasure_set())
            .unwrap()
            .as_ref()
            .unwrap()
            .first_received_shred_index(),
        index
    );
    assert_eq!(
        merkle_root_metas
            .get(&(BlockLocation::Original, new_data_shred.erasure_set()))
            .unwrap()
            .as_ref()
            .merkle_root(),
        new_data_shred.merkle_root().ok()
    );
    assert_eq!(
        merkle_root_metas
            .get(&(BlockLocation::Original, new_data_shred.erasure_set()))
            .unwrap()
            .as_ref()
            .first_received_shred_index(),
        new_index
    );
}

#[test]
fn test_check_insert_coding_shred() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();
    let mut pinnable_slice = blockstore.new_pinnable_slice();

    let slot = 1;
    let (_data_shreds, code_shreds) =
        setup_erasure_shreds_with_index_and_chained_merkle_and_last_in_slot(
            slot,
            0,
            10,
            0,
            Hash::default(),
            true,
        );
    let coding_shred = code_shreds[0].clone();

    let mut write_batch = blockstore.get_write_batch();
    let mut shred_insertion_tracker = ShredInsertionTracker::new(1, &mut write_batch);
    blockstore
        .check_insert_coding_shred(
            coding_shred.clone(),
            &mut shred_insertion_tracker,
            false,
            ShredSource::Turbine,
            None,
            &mut pinnable_slice,
        )
        .unwrap();

    // insert again fails on dupe
    assert!(matches!(
        blockstore.check_insert_coding_shred(
            coding_shred.clone(),
            &mut shred_insertion_tracker,
            false,
            ShredSource::Turbine,
            None,
            &mut pinnable_slice,
        ),
        Err(InsertCodingShredError::Exists)
    ));
    assert!(shred_insertion_tracker.duplicate_shreds.is_empty());
}

/// A shred at an occupied index with the same Merkle root but a different leader
/// signature is a duplicate until SIMD-0504 is effective for the slot: the proof is
/// stored and the insert fails with `InvalidShred`.
#[test_case(None, true; "before activation")]
#[test_case(Some(1), false; "after activation")]
fn test_existing_shred_index_with_different_signature(
    stricter_shred_validation_from: Option<Slot>,
    is_treated_as_duplicate: bool,
) {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();
    let mut pinnable_slice = blockstore.new_pinnable_slice();

    let slot = 1;
    let (_data_shreds, code_shreds) =
        setup_erasure_shreds_with_index_and_chained_merkle_and_last_in_slot(
            slot,
            0,
            10,
            0,
            Hash::default(),
            true,
        );
    let original_shred = code_shreds[0].clone();
    let conflicting_shred = {
        let mut payload = original_shred.payload().clone();
        payload.as_mut()[0] ^= 1;
        Shred::new_from_serialized_shred(payload).unwrap()
    };
    assert_eq!(conflicting_shred.id(), original_shred.id());
    assert_eq!(
        conflicting_shred.merkle_root().unwrap(),
        original_shred.merkle_root().unwrap()
    );
    assert_ne!(conflicting_shred.signature(), original_shred.signature());

    let mut write_batch = blockstore.get_write_batch();
    let mut shred_insertion_tracker = ShredInsertionTracker::new(1, &mut write_batch);
    shred_insertion_tracker.stricter_shred_validation_from = stricter_shred_validation_from;
    let is_trusted = false;
    blockstore
        .check_insert_coding_shred(
            original_shred.clone(),
            &mut shred_insertion_tracker,
            is_trusted,
            ShredSource::Turbine,
            None,
            &mut pinnable_slice,
        )
        .unwrap();
    let insert_result = blockstore.check_insert_coding_shred(
        conflicting_shred.clone(),
        &mut shred_insertion_tracker,
        is_trusted,
        ShredSource::Turbine,
        None,
        &mut pinnable_slice,
    );

    if !is_treated_as_duplicate {
        assert_matches!(
            insert_result,
            Err(InsertCodingShredError::Exists),
            "The newly inserted shred should be recognized as already present."
        );
        assert!(
            shred_insertion_tracker.duplicate_shreds.is_empty(),
            "No duplicate should be tracked"
        );
        assert!(
            !blockstore.has_duplicate_shreds_in_slot(slot),
            "Slot should not be marked as containing duplicates"
        );
        return;
    }
    assert_matches!(
        insert_result,
        Err(InsertCodingShredError::InvalidShred),
        "The newly inserted shred should be recognized as a duplicate."
    );
    assert_eq!(
        shred_insertion_tracker.duplicate_shreds,
        vec![PossibleDuplicateShred::PayloadConflict(
            conflicting_shred.clone(),
            original_shred.payload().clone(),
        )]
    );
    let duplicate_proof = blockstore.get_duplicate_slot(slot).unwrap();
    assert_eq!(duplicate_proof.shred1, *original_shred.payload());
    assert_eq!(duplicate_proof.shred2, *conflicting_shred.payload());
    assert!(
        !blockstore.is_dead(slot),
        "the caller of check_insert_coding_shred marks the slot dead"
    );
}

/// A byzantine leader may sign an erasure batch in which two coding shreds at
/// different erasure positions share an index. Both pass sigverify and share the
/// Merkle root and the signature, yet their payloads differ, so the second one
/// to arrive is a duplicate: the proof is stored and the insert fails with `InvalidShred`.
#[test_case(false; "honest shred first")]
#[test_case(true; "relabeled shred first")]
fn test_existing_coding_shred_index_with_different_position(relabeled_first: bool) {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();
    let mut pinnable_slice = blockstore.new_pinnable_slice();

    let slot = 1;
    let (data_shreds, code_shreds, leader_keypair) =
        setup_erasure_shreds_with_index_and_chained_merkle_and_last_in_slot_and_keypair(
            slot,
            0,
            10,
            0,
            Hash::default(),
            true,
        );
    let mut batch: Vec<_> = data_shreds
        .into_iter()
        .chain(code_shreds)
        .filter(|shred| shred.fec_set_index() == 0)
        .collect();
    batch.sort_unstable_by_key(|shred| (shred.is_code(), shred.index()));
    assert_eq!(batch.len(), 2 * DATA_SHREDS_PER_FEC_BLOCK);
    sign_with_duplicate_coding_index_for_tests(&leader_keypair, &mut batch);

    let relabeled_shred = batch[DATA_SHREDS_PER_FEC_BLOCK].clone();
    let honest_shred = batch[DATA_SHREDS_PER_FEC_BLOCK + 1].clone();
    for shred in [&relabeled_shred, &honest_shred] {
        assert!(
            shred.verify(&leader_keypair.pubkey()),
            "the leader signed the erasure batch"
        );
        let deserialized_shred = Shred::new_from_serialized_shred(shred.payload().clone())
            .expect("the shred should deserialize and sanitize");
        assert_eq!(&deserialized_shred, shred);
    }
    assert_eq!(relabeled_shred.id(), honest_shred.id());
    assert_eq!(
        relabeled_shred.merkle_root().unwrap(),
        honest_shred.merkle_root().unwrap()
    );
    assert_eq!(relabeled_shred.signature(), honest_shred.signature());
    assert_ne!(
        relabeled_shred.first_coding_index(),
        honest_shred.first_coding_index()
    );
    assert_ne!(relabeled_shred.payload(), honest_shred.payload());

    let (original_shred, conflicting_shred) = if relabeled_first {
        (relabeled_shred, honest_shred)
    } else {
        (honest_shred, relabeled_shred)
    };
    let mut write_batch = blockstore.get_write_batch();
    let mut shred_insertion_tracker = ShredInsertionTracker::new(1, &mut write_batch);
    let is_trusted = false;
    blockstore
        .check_insert_coding_shred(
            original_shred.clone(),
            &mut shred_insertion_tracker,
            is_trusted,
            ShredSource::Turbine,
            None,
            &mut pinnable_slice,
        )
        .unwrap();
    assert!(matches!(
        blockstore.check_insert_coding_shred(
            conflicting_shred.clone(),
            &mut shred_insertion_tracker,
            is_trusted,
            ShredSource::Turbine,
            None,
            &mut pinnable_slice,
        ),
        Err(InsertCodingShredError::InvalidShred)
    ));

    assert_eq!(
        shred_insertion_tracker.duplicate_shreds,
        vec![PossibleDuplicateShred::PayloadConflict(
            conflicting_shred.clone(),
            original_shred.payload().clone(),
        )]
    );
    let duplicate_proof = blockstore.get_duplicate_slot(slot).unwrap();
    assert_eq!(duplicate_proof.shred1, *original_shred.payload());
    assert_eq!(duplicate_proof.shred2, *conflicting_shred.payload());
    assert!(
        !blockstore.is_dead(slot),
        "the caller of check_insert_coding_shred marks the slot dead"
    );
}

#[test]
fn test_should_insert_coding_shred() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();
    let max_root = 0;

    let slot = 1;
    let (_data_shreds, code_shreds) =
        setup_erasure_shreds_with_index_and_chained_merkle_and_last_in_slot(
            slot,
            0,
            10,
            0,
            Hash::default(),
            true,
        );
    let coding_shred = code_shreds[0].clone();

    assert!(
        Blockstore::should_insert_coding_shred(&coding_shred, max_root),
        "Insertion of a good coding shred should be allowed"
    );

    blockstore
        .insert_shreds(vec![coding_shred.clone()], false)
        .expect("Insertion should succeed");

    assert!(
        Blockstore::should_insert_coding_shred(&coding_shred, max_root),
        "Inserting the same shred again should be allowed since this doesn't check for duplicate \
         index"
    );

    assert!(
        Blockstore::should_insert_coding_shred(&code_shreds[1], max_root),
        "Inserting next shred should be allowed"
    );

    assert!(
        !Blockstore::should_insert_coding_shred(&coding_shred, coding_shred.slot()),
        "Trying to insert shred into slot <= last root should not be allowed"
    );
}

/// Inserts a full slot, then a second, longer version of the same slot. The second version
/// must use more FEC sets, producing a block that is flagged as a duplicate.
#[test]
fn test_insert_multiple_is_last() {
    agave_logger::setup();
    let (shreds, _) = make_slot_entries(0, 0, 18);
    let num_shreds = shreds.len() as u64;
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    blockstore.insert_shreds(shreds, false).unwrap();
    let slot_meta = blockstore.meta(0).unwrap().unwrap();

    assert_eq!(slot_meta.consumed, num_shreds);
    assert_eq!(slot_meta.received, num_shreds);
    assert_eq!(slot_meta.last_index, Some(num_shreds - 1));
    assert!(slot_meta.is_full());

    let (shreds, _) = make_slot_entries(0, 0, 700);
    assert!(shreds.len() > num_shreds as usize);
    blockstore.insert_shreds(shreds, false).unwrap();
    let slot_meta = blockstore.meta(0).unwrap().unwrap();

    assert_eq!(slot_meta.consumed, num_shreds);
    assert_eq!(slot_meta.received, num_shreds);
    assert_eq!(slot_meta.last_index, Some(num_shreds - 1));
    assert!(slot_meta.is_full());

    assert!(blockstore.has_duplicate_shreds_in_slot(0));
}

#[test]
fn test_mark_slot_dead_if_not_full() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();
    let location = BlockLocation::Original;

    // Leave an empty slot
    let empty_slot = 0;

    // Insert a partial slot
    let partial_slot = 5;
    let (mut shreds, _) = make_slot_entries(partial_slot, partial_slot - 1, 100);
    assert!(shreds.len() > 1);
    shreds.pop();
    blockstore.insert_shreds(shreds, false).unwrap();
    assert!(!blockstore.meta(partial_slot).unwrap().unwrap().is_full());

    // Insert a full slot
    let full_slot = 10;
    let (shreds, _) = make_slot_entries(full_slot, full_slot - 1, 100);
    blockstore.insert_shreds(shreds, false).unwrap();
    assert!(blockstore.meta(full_slot).unwrap().unwrap().is_full());

    let alternate_slot = 15;
    let alternate_location = BlockLocation::Alternate {
        block_id: Hash::new_unique(),
    };

    let mut write_batch = blockstore.get_write_batch();
    let mut shred_insertion_tracker = ShredInsertionTracker::new(1, &mut write_batch);

    blockstore.mark_slot_dead_if_not_full(empty_slot, location, &mut shred_insertion_tracker);
    blockstore.mark_slot_dead_if_not_full(partial_slot, location, &mut shred_insertion_tracker);
    blockstore.mark_slot_dead_if_not_full(full_slot, location, &mut shred_insertion_tracker);
    blockstore.mark_slot_dead_if_not_full(
        alternate_slot,
        alternate_location,
        &mut shred_insertion_tracker,
    );
    // Commit the write batch so state changes can be read back
    blockstore
        .write_batch(shred_insertion_tracker.write_batch)
        .unwrap();
    assert!(blockstore.is_dead(empty_slot));
    assert!(blockstore.is_dead(partial_slot));
    assert!(!blockstore.is_dead(full_slot));
    assert!(!blockstore.is_dead(alternate_slot));
}

#[test]
fn test_slot_data_iterator() {
    // Construct the shreds
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();
    let shreds_per_slot = 10;
    let slots = vec![2, 4, 8, 12];
    let all_shreds = make_chaining_slot_entries(&slots, shreds_per_slot, 0);
    let slot_8_shreds = all_shreds[2].0.clone();
    for (slot_shreds, _) in all_shreds {
        blockstore.insert_shreds(slot_shreds, false).unwrap();
    }

    // Slot doesn't exist, iterator should be empty
    let shred_iter = blockstore.slot_data_iterator(5, 0).unwrap();
    let result: Vec<_> = shred_iter.collect();
    assert_eq!(result, vec![]);

    // Test that the iterator for slot 8 contains what was inserted earlier
    let shred_iter = blockstore.slot_data_iterator(8, 0).unwrap();
    let result: Vec<Shred> = shred_iter
        .filter_map(|(_, bytes)| Shred::new_from_serialized_shred(bytes.to_vec()).ok())
        .collect();
    assert_eq!(result.len(), slot_8_shreds.len());
    assert_eq!(result, slot_8_shreds);
}

#[test]
fn test_set_roots() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();
    let chained_slots = vec![0, 2, 4, 7, 12, 15];
    assert_eq!(blockstore.max_root(), 0);

    blockstore.set_roots(chained_slots.iter()).unwrap();

    assert_eq!(blockstore.max_root(), 15);

    for i in chained_slots {
        assert!(blockstore.is_root(i));
    }
}

#[test]
fn test_is_skipped() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();
    let roots = [2, 4, 7, 12, 15];
    blockstore.set_roots(roots.iter()).unwrap();

    for i in 0..20 {
        if i < 2 || roots.contains(&i) || i > 15 {
            assert!(!blockstore.is_skipped(i));
        } else {
            assert!(blockstore.is_skipped(i));
        }
    }
}

#[test]
fn test_iter_bounds() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    // slot 5 does not exist, iter should be ok and should be a noop
    assert_eq!(blockstore.slot_meta_iterator(5).unwrap().next(), None);
}

#[test]
fn test_get_completed_data_ranges() {
    let completed_data_end_indexes = [2, 4, 9, 11].iter().copied().collect();

    // Consumed is 1, which means we're missing shred with index 1, should return empty
    let start_index = 0;
    let consumed = 1;
    assert_eq!(
        Blockstore::get_completed_data_ranges(start_index, &completed_data_end_indexes, consumed),
        vec![]
    );

    let start_index = 0;
    let consumed = 3;
    assert_eq!(
        Blockstore::get_completed_data_ranges(start_index, &completed_data_end_indexes, consumed),
        vec![0..3]
    );

    // Test all possible ranges:
    //
    // `consumed == completed_data_end_indexes[j] + 1`, means we have all the shreds up to index
    // `completed_data_end_indexes[j] + 1`. Thus the completed data blocks is everything in the
    // range:
    // [start_index, completed_data_end_indexes[j]] ==
    // [completed_data_end_indexes[i], completed_data_end_indexes[j]],
    let completed_data_end_indexes: Vec<_> = completed_data_end_indexes.iter().collect();
    for i in 0..completed_data_end_indexes.len() {
        for j in i..completed_data_end_indexes.len() {
            let start_index = completed_data_end_indexes[i];
            let consumed = completed_data_end_indexes[j] + 1;
            // When start_index == completed_data_end_indexes[i], then that means
            // the shred with index == start_index is a single-shred data block,
            // so the start index is the end index for that data block.
            let expected = std::iter::once(start_index..start_index + 1)
                .chain(
                    completed_data_end_indexes[i..=j]
                        .windows(2)
                        .map(|end_indexes| end_indexes[0] + 1..end_indexes[1] + 1),
                )
                .collect::<Vec<_>>();

            let completed_data_end_indexes = completed_data_end_indexes.iter().copied().collect();
            assert_eq!(
                Blockstore::get_completed_data_ranges(
                    start_index,
                    &completed_data_end_indexes,
                    consumed
                ),
                expected
            );
        }
    }
}

#[test]
fn test_ranges_after_consumed() {
    let completed_data_end_indexes = [2, 4, 9, 11].iter().copied().collect();

    // start_index > consumed: out-of-order shred delivery during fast leader handover
    assert_eq!(
        Blockstore::get_completed_data_ranges(32, &completed_data_end_indexes, 3),
        vec![]
    );

    // start_index == consumed
    assert_eq!(
        Blockstore::get_completed_data_ranges(5, &completed_data_end_indexes, 5),
        vec![]
    );
}

#[test]
fn test_get_slot_entries_with_shred_count_corruption() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();
    let num_ticks = 8;
    let entries = create_ticks(num_ticks, 0, Hash::default());
    let slot = 1;
    let shreds = entries_to_test_shreds(&entries, slot, 0, false, 0);
    let next_shred_index = shreds.len();
    blockstore
        .insert_shreds(shreds, false)
        .expect("Expected successful write of shreds");
    assert_eq!(
        blockstore.get_slot_entries(slot, 0).unwrap().len() as u64,
        num_ticks
    );

    // Insert an empty shred that won't deshred into entries

    let shredder = Shredder::new(slot, slot.saturating_sub(1), 0, 0).unwrap();
    let keypair = Keypair::new();

    let mut shreds = shredder
        .make_shreds_from_data_slice(
            &keypair,
            &[1, 1, 1],
            true,
            Hash::default(),
            next_shred_index as u32,
            next_shred_index as u32,
            &mut ProcessShredsStats::default(),
        )
        .unwrap();
    shreds.truncate(DATA_SHREDS_PER_FEC_BLOCK);

    // With the corruption, nothing should be returned, even though an
    // earlier data block was valid
    blockstore
        .insert_shreds(shreds, false)
        .expect("Expected successful write of shreds");
    assert!(blockstore.get_slot_entries(slot, 0).is_err());
}

#[test]
fn test_no_insert_but_modify_slot_meta() {
    // This tests correctness of the SlotMeta in various cases in which a shred
    // that gets filtered out by checks
    let (shreds0, _) = make_slot_entries(0, 0, 200);
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    // Insert the first 5 shreds, we don't have a "is_last" shred yet
    blockstore
        .insert_shreds(shreds0[0..5].to_vec(), false)
        .unwrap();

    // Insert a repetitive shred for slot 's', should get ignored, but also
    // insert shreds that chains to 's', should see the update in the SlotMeta
    // for 's'.
    let (mut shreds2, _) = make_slot_entries(2, 0, 200);
    let (mut shreds3, _) = make_slot_entries(3, 0, 200);
    shreds2.push(shreds0[1].clone());
    shreds3.insert(0, shreds0[1].clone());
    blockstore.insert_shreds(shreds2, false).unwrap();
    let slot_meta = blockstore.meta(0).unwrap().unwrap();
    assert_eq!(slot_meta.next_slots.as_slice(), &[2]);
    blockstore.insert_shreds(shreds3, false).unwrap();
    let slot_meta = blockstore.meta(0).unwrap().unwrap();
    assert_eq!(slot_meta.next_slots.as_slice(), &[2, 3]);
}

#[test]
fn test_trusted_insert_shreds() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    // Make shred for slot 1
    let (shreds1, _) = make_slot_entries(1, 0, 1);
    let max_root = 100;

    blockstore.set_roots(std::iter::once(&max_root)).unwrap();

    // Insert will fail, slot < root
    blockstore
        .insert_shreds(shreds1[..].to_vec(), false)
        .unwrap();
    assert!(blockstore.get_data_shred(1, 0).unwrap().is_none());

    // Insert through trusted path will succeed
    blockstore
        .insert_shreds(shreds1[..].to_vec(), true)
        .unwrap();
    assert!(blockstore.get_data_shred(1, 0).unwrap().is_some());
}

#[test]
fn test_get_first_available_block() {
    let mint_total = 1_000_000_000_000;
    let GenesisConfigInfo { genesis_config, .. } = create_genesis_config(mint_total);
    let (ledger_path, _blockhash) = create_new_tmp_ledger_auto_delete!(&genesis_config);
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();
    assert_eq!(blockstore.get_first_available_block().unwrap(), 0);
    assert_eq!(blockstore.lowest_slot_with_genesis(), 0);
    assert_eq!(blockstore.lowest_slot(), 0);
    for slot in 1..4 {
        let entries = make_slot_entries_with_transactions(100);
        let shreds = entries_to_test_shreds(
            &entries,
            slot,
            slot - 1, // parent_slot
            true,     // is_full_slot
            0,        // version
        );
        blockstore.insert_shreds(shreds, false).unwrap();
        blockstore.set_roots([slot].iter()).unwrap();
    }
    assert_eq!(blockstore.get_first_available_block().unwrap(), 0);
    assert_eq!(blockstore.lowest_slot_with_genesis(), 0);
    assert_eq!(blockstore.lowest_slot(), 1);

    blockstore
        .purge_slots(0, 1, PurgeType::CompactionFilter)
        .unwrap();
    assert_eq!(blockstore.get_first_available_block().unwrap(), 3);
    assert_eq!(blockstore.lowest_slot_with_genesis(), 2);
    assert_eq!(blockstore.lowest_slot(), 2);
}

#[test]
fn test_get_rooted_block() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    let entries = make_slot_entries_with_transactions(100);
    let blockhash = entries.last().unwrap().hash;

    // Insert a partially full slot
    let slot = 5;
    let shreds = entries_to_test_shreds(
        &entries,
        slot,
        slot - 1, // parent_slot
        false,    // is_full_slot
        0,        // version
    );
    blockstore.insert_shreds(shreds, false).unwrap();
    // Root the partially full slot and its parent
    blockstore.set_roots([slot - 1, slot].iter()).unwrap();
    // An empty slot will return an error even if the slot is rooted
    assert_matches!(
        blockstore.get_rooted_block(slot - 1, true),
        Err(BlockstoreError::SlotUnavailable)
    );
    // A partially full slot will return an error even if the slot is rooted
    assert_matches!(
        blockstore.get_rooted_block(slot, true),
        Err(BlockstoreError::SlotUnavailable)
    );

    // Insert a full slot
    let slot = 10;
    let shreds = entries_to_test_shreds(
        &entries,
        slot,
        slot - 1, // parent_slot
        true,     // is_full_slot
        0,        // version
    );
    blockstore.insert_shreds(shreds, false).unwrap();
    // Root both the full slot and its empty parent slot
    blockstore.set_roots([slot - 1, slot].iter()).unwrap();
    // A full slot will return an error if the previous blockhash is
    // required and the parent slot is empty
    assert_matches!(
        blockstore.get_rooted_block(slot, true),
        Err(BlockstoreError::ParentEntriesUnavailable)
    );

    // Insert a full slot with a partially full parent
    let slot = 15;
    let shreds = entries_to_test_shreds(
        &entries,
        slot - 1,
        slot - 2, // parent_slot
        false,    // is_full_slot
        0,        // version
    );
    blockstore.insert_shreds(shreds, false).unwrap();
    let shreds = entries_to_test_shreds(
        &entries,
        slot,
        slot - 1, // parent_slot
        true,     // is_full_slot
        0,        // version
    );
    blockstore.insert_shreds(shreds, false).unwrap();
    // Root both the full slot and its partially full parent slot
    blockstore.set_roots([slot - 1, slot].iter()).unwrap();
    // A full root will return an error if the previous blockhash is
    // required and the parent slot is partially full
    assert_matches!(
        blockstore.get_rooted_block(slot, true),
        Err(BlockstoreError::ParentEntriesUnavailable)
    );

    // Insert several successive full slots and populate the metadata
    let slot = 20;
    let shreds = entries_to_test_shreds(
        &entries,
        slot,
        slot - 1, // parent_slot
        true,     // is_full_slot
        0,        // version
    );
    blockstore.insert_shreds(shreds, false).unwrap();
    let shreds = entries_to_test_shreds(
        &entries,
        slot + 1,
        slot, // parent_slot
        true, // is_full_slot
        0,    // version
    );
    blockstore.insert_shreds(shreds, false).unwrap();
    let unrooted_shreds = entries_to_test_shreds(
        &entries,
        slot + 2,
        slot + 1, // parent_slot
        true,     // is_full_slot
        0,        // version
    );
    blockstore.insert_shreds(unrooted_shreds, false).unwrap();
    blockstore.set_roots([slot, slot + 1].iter()).unwrap();
    let expected_transactions: Vec<VersionedTransactionWithStatusMeta> = entries
        .iter()
        .filter(|entry| !entry.is_tick())
        .cloned()
        .flat_map(|entry| entry.transactions)
        .map(|transaction| {
            let mut pre_balances: Vec<u64> = vec![];
            let mut post_balances: Vec<u64> = vec![];
            for i in 0..transaction.message.static_account_keys().len() {
                pre_balances.push(i as u64 * 10);
                post_balances.push(i as u64 * 11);
            }
            let compute_units_consumed = Some(12345);
            let cost_units = Some(6789);
            let loaded_accounts_data_size = Some(4096);
            let signature = transaction.signatures[0];
            let status = TransactionStatusMeta {
                status: Ok(()),
                fee: 42,
                pre_balances: pre_balances.clone(),
                post_balances: post_balances.clone(),
                inner_instructions: Some(vec![]),
                log_messages: Some(vec![]),
                pre_token_balances: Some(vec![]),
                post_token_balances: Some(vec![]),
                rewards: Some(vec![]),
                loaded_addresses: LoadedAddresses::default(),
                return_data: Some(TransactionReturnData::default()),
                compute_units_consumed,
                cost_units,
                loaded_accounts_data_size,
            }
            .into();
            blockstore
                .transaction_status_cf
                .put_protobuf((signature, slot), &status)
                .unwrap();
            let status = TransactionStatusMeta {
                status: Ok(()),
                fee: 42,
                pre_balances: pre_balances.clone(),
                post_balances: post_balances.clone(),
                inner_instructions: Some(vec![]),
                log_messages: Some(vec![]),
                pre_token_balances: Some(vec![]),
                post_token_balances: Some(vec![]),
                rewards: Some(vec![]),
                loaded_addresses: LoadedAddresses::default(),
                return_data: Some(TransactionReturnData::default()),
                compute_units_consumed,
                cost_units,
                loaded_accounts_data_size,
            }
            .into();
            blockstore
                .transaction_status_cf
                .put_protobuf((signature, slot + 1), &status)
                .unwrap();
            let status = TransactionStatusMeta {
                status: Ok(()),
                fee: 42,
                pre_balances: pre_balances.clone(),
                post_balances: post_balances.clone(),
                inner_instructions: Some(vec![]),
                log_messages: Some(vec![]),
                pre_token_balances: Some(vec![]),
                post_token_balances: Some(vec![]),
                rewards: Some(vec![]),
                loaded_addresses: LoadedAddresses::default(),
                return_data: Some(TransactionReturnData::default()),
                compute_units_consumed,
                cost_units,
                loaded_accounts_data_size,
            }
            .into();
            blockstore
                .transaction_status_cf
                .put_protobuf((signature, slot + 2), &status)
                .unwrap();
            VersionedTransactionWithStatusMeta {
                transaction,
                meta: TransactionStatusMeta {
                    status: Ok(()),
                    fee: 42,
                    pre_balances,
                    post_balances,
                    inner_instructions: Some(vec![]),
                    log_messages: Some(vec![]),
                    pre_token_balances: Some(vec![]),
                    post_token_balances: Some(vec![]),
                    rewards: Some(vec![]),
                    loaded_addresses: LoadedAddresses::default(),
                    return_data: Some(TransactionReturnData::default()),
                    compute_units_consumed,
                    cost_units,
                    loaded_accounts_data_size,
                },
            }
        })
        .collect();

    // Test for a slot where the parent is empty and previous blockhash is
    // not required
    let confirmed_block = blockstore.get_rooted_block(slot, false).unwrap();
    assert_eq!(confirmed_block.transactions.len(), 100);

    let expected_block = VersionedConfirmedBlock {
        transactions: expected_transactions.clone(),
        parent_slot: slot - 1,
        blockhash: blockhash.to_string(),
        previous_blockhash: Hash::default().to_string(),
        rewards: vec![],
        num_partitions: None,
        block_time: None,
        block_height: None,
    };
    assert_eq!(confirmed_block, expected_block);

    let confirmed_block = blockstore.get_rooted_block(slot + 1, true).unwrap();
    assert_eq!(confirmed_block.transactions.len(), 100);

    let mut expected_block = VersionedConfirmedBlock {
        transactions: expected_transactions.clone(),
        parent_slot: slot,
        blockhash: blockhash.to_string(),
        previous_blockhash: blockhash.to_string(),
        rewards: vec![],
        num_partitions: None,
        block_time: None,
        block_height: None,
    };
    assert_eq!(confirmed_block, expected_block);

    let not_root = blockstore.get_rooted_block(slot + 2, true).unwrap_err();
    assert_matches!(not_root, BlockstoreError::SlotNotRooted);

    let complete_block = blockstore.get_complete_block(slot + 2, true).unwrap();
    assert_eq!(complete_block.transactions.len(), 100);

    let mut expected_complete_block = VersionedConfirmedBlock {
        transactions: expected_transactions,
        parent_slot: slot + 1,
        blockhash: blockhash.to_string(),
        previous_blockhash: blockhash.to_string(),
        rewards: vec![],
        num_partitions: None,
        block_time: None,
        block_height: None,
    };
    assert_eq!(complete_block, expected_complete_block);

    // Test block_time & block_height return, if available
    let timestamp = 1_576_183_541;
    blockstore.blocktime_cf.put(slot + 1, &timestamp).unwrap();
    expected_block.block_time = Some(timestamp);
    let block_height = slot - 2;
    blockstore
        .block_height_cf
        .put(slot + 1, &block_height)
        .unwrap();
    expected_block.block_height = Some(block_height);

    let confirmed_block = blockstore.get_rooted_block(slot + 1, true).unwrap();
    assert_eq!(confirmed_block, expected_block);

    let timestamp = 1_576_183_542;
    blockstore.blocktime_cf.put(slot + 2, &timestamp).unwrap();
    expected_complete_block.block_time = Some(timestamp);
    let block_height = slot - 1;
    blockstore
        .block_height_cf
        .put(slot + 2, &block_height)
        .unwrap();
    expected_complete_block.block_height = Some(block_height);

    let complete_block = blockstore.get_complete_block(slot + 2, true).unwrap();
    assert_eq!(complete_block, expected_complete_block);
}

#[test]
fn test_get_complete_block_with_block_markers() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    let parent_slot = 20;
    let slot = parent_slot + 1;

    let parent_entries = create_ticks(4, 0, Hash::new_unique());
    let parent_block_id = BlockId::from(parent_entries.last().unwrap().hash);
    blockstore
        .insert_shreds(
            entries_to_test_shreds(&parent_entries, parent_slot, parent_slot - 1, true, 0),
            false,
        )
        .unwrap();

    let block_header_shreds = data_shreds(create_block_header_shreds(
        slot,
        parent_slot,
        parent_block_id,
    ));
    let entry_start_index = block_header_shreds.last().unwrap().index() + 1;

    let entries = create_ticks(4, 0, parent_block_id.to_hash());
    let entry_shreds = Shredder::new(slot, parent_slot, 0, 0)
        .unwrap()
        .make_merkle_shreds_from_entries(
            &Keypair::new(),
            &entries,
            false,
            Hash::new_unique(),
            entry_start_index,
            entry_start_index,
            &mut ProcessShredsStats::default(),
        )
        .into_iter()
        .filter(Shred::is_data)
        .collect_vec();
    let entry_end_index = entry_shreds.last().unwrap().index() + 1;

    let block_footer_shreds = data_shreds(create_block_footer_shreds(
        slot,
        parent_slot,
        entry_end_index,
    ));
    let slot_end_index = block_footer_shreds.last().unwrap().index() + 1;

    let shreds: Vec<_> = block_header_shreds
        .iter()
        .chain(entry_shreds.iter())
        .chain(block_footer_shreds.iter())
        .cloned()
        .collect();
    blockstore.insert_shreds(shreds, true).unwrap();
    blockstore.set_roots([parent_slot, slot].iter()).unwrap();

    let (slot_entries, num_shreds, is_full) = blockstore
        .get_slot_entry_views_with_shred_info(slot, 0, false)
        .unwrap();
    assert_eq!(
        entry_views_to_verification_data(&slot_entries),
        entries_to_verification_data(&entries)
    );
    assert_eq!(num_shreds, u64::from(slot_end_index));
    assert!(is_full);

    assert!(
        blockstore
            .get_entries_in_data_block(slot, 0..entry_start_index, None)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        blockstore
            .get_entries_in_data_block(slot, entry_start_index..entry_end_index, None)
            .unwrap(),
        entries
    );
    assert!(
        blockstore
            .get_entries_in_data_block(slot, entry_end_index..slot_end_index, None)
            .unwrap()
            .is_empty()
    );

    let complete_block = blockstore.get_complete_block(slot, true).unwrap();
    assert_eq!(complete_block.parent_slot, parent_slot);
    assert_eq!(
        complete_block.previous_blockhash,
        parent_block_id.to_string()
    );
    assert_eq!(
        complete_block.blockhash,
        entries.last().unwrap().hash.to_string()
    );
    assert!(complete_block.transactions.is_empty());

    let VersionedConfirmedBlockWithComponents { block, components } = blockstore
        .get_rooted_block_with_components(slot, true)
        .unwrap();
    assert_eq!(block, complete_block);
    let [
        ConfirmedBlockComponent::BlockMarker(header),
        ConfirmedBlockComponent::EntryBatch(entry_summaries),
        ConfirmedBlockComponent::BlockMarker(footer),
    ] = components.as_slice()
    else {
        panic!("unexpected confirmed block components");
    };
    let VersionedBlockMarker::V1(header) = header;
    assert!(header.as_block_header().is_some());
    assert_eq!(entry_summaries.len(), entries.len());
    for (summary, entry) in entry_summaries.iter().zip(&entries) {
        assert_eq!(summary.num_hashes, entry.num_hashes);
        assert_eq!(summary.hash, entry.hash);
        assert_eq!(summary.num_transactions, 0);
        assert_eq!(summary.starting_transaction_index, 0);
    }
    let VersionedBlockMarker::V1(footer) = footer;
    assert!(footer.as_block_footer().is_some());

    *blockstore.lowest_cleanup_slot.write().unwrap() = slot;
    assert!(matches!(
        blockstore.get_rooted_block_with_components(slot, true),
        Err(BlockstoreError::SlotCleanedUp)
    ));
}

#[test]
fn test_persist_transaction_status() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    let transaction_status_cf = &blockstore.transaction_status_cf;

    let pre_balances_vec = vec![1, 2, 3];
    let post_balances_vec = vec![3, 2, 1];
    let inner_instructions_vec = vec![InnerInstructions {
        index: 0,
        instructions: vec![InnerInstruction {
            instruction: CompiledInstruction::new(1, &(), vec![0]),
            stack_height: Some(2),
        }],
    }];
    let log_messages_vec = vec![String::from("Test message\n")];
    let pre_token_balances_vec = vec![];
    let post_token_balances_vec = vec![];
    let rewards_vec = vec![];
    let test_loaded_addresses = LoadedAddresses {
        writable: vec![Pubkey::new_unique()],
        readonly: vec![Pubkey::new_unique()],
    };
    let test_return_data = TransactionReturnData {
        program_id: Pubkey::new_unique(),
        data: vec![1, 2, 3],
    };
    let compute_units_consumed_1 = Some(3812649u64);
    let cost_units_1 = Some(1234);
    let loaded_accounts_data_size_1 = Some(1024);
    let compute_units_consumed_2 = Some(42u64);
    let cost_units_2 = Some(5678);
    let loaded_accounts_data_size_2 = Some(2048);

    // result not found
    assert!(
        transaction_status_cf
            .get_protobuf((Signature::default(), 0))
            .unwrap()
            .is_none()
    );

    // insert value
    let status = TransactionStatusMeta {
        status: solana_transaction_error::TransactionResult::<()>::Err(
            TransactionError::AccountNotFound,
        ),
        fee: 5u64,
        pre_balances: pre_balances_vec.clone(),
        post_balances: post_balances_vec.clone(),
        inner_instructions: Some(inner_instructions_vec.clone()),
        log_messages: Some(log_messages_vec.clone()),
        pre_token_balances: Some(pre_token_balances_vec.clone()),
        post_token_balances: Some(post_token_balances_vec.clone()),
        rewards: Some(rewards_vec.clone()),
        loaded_addresses: test_loaded_addresses.clone(),
        return_data: Some(test_return_data.clone()),
        compute_units_consumed: compute_units_consumed_1,
        cost_units: cost_units_1,
        loaded_accounts_data_size: loaded_accounts_data_size_1,
    }
    .into();
    assert!(
        transaction_status_cf
            .put_protobuf((Signature::default(), 0), &status)
            .is_ok()
    );

    // result found
    let TransactionStatusMeta {
        status,
        fee,
        pre_balances,
        post_balances,
        inner_instructions,
        log_messages,
        pre_token_balances,
        post_token_balances,
        rewards,
        loaded_addresses,
        return_data,
        compute_units_consumed,
        cost_units,
        loaded_accounts_data_size,
    } = transaction_status_cf
        .get_protobuf((Signature::default(), 0))
        .unwrap()
        .unwrap()
        .try_into()
        .unwrap();
    assert_eq!(status, Err(TransactionError::AccountNotFound));
    assert_eq!(fee, 5u64);
    assert_eq!(pre_balances, pre_balances_vec);
    assert_eq!(post_balances, post_balances_vec);
    assert_eq!(inner_instructions.unwrap(), inner_instructions_vec);
    assert_eq!(log_messages.unwrap(), log_messages_vec);
    assert_eq!(pre_token_balances.unwrap(), pre_token_balances_vec);
    assert_eq!(post_token_balances.unwrap(), post_token_balances_vec);
    assert_eq!(rewards.unwrap(), rewards_vec);
    assert_eq!(loaded_addresses, test_loaded_addresses);
    assert_eq!(return_data.unwrap(), test_return_data);
    assert_eq!(compute_units_consumed, compute_units_consumed_1);
    assert_eq!(cost_units, cost_units_1);
    assert_eq!(loaded_accounts_data_size, loaded_accounts_data_size_1);

    // insert value
    let status = TransactionStatusMeta {
        status: solana_transaction_error::TransactionResult::<()>::Ok(()),
        fee: 9u64,
        pre_balances: pre_balances_vec.clone(),
        post_balances: post_balances_vec.clone(),
        inner_instructions: Some(inner_instructions_vec.clone()),
        log_messages: Some(log_messages_vec.clone()),
        pre_token_balances: Some(pre_token_balances_vec.clone()),
        post_token_balances: Some(post_token_balances_vec.clone()),
        rewards: Some(rewards_vec.clone()),
        loaded_addresses: test_loaded_addresses.clone(),
        return_data: Some(test_return_data.clone()),
        compute_units_consumed: compute_units_consumed_2,
        cost_units: cost_units_2,
        loaded_accounts_data_size: loaded_accounts_data_size_2,
    }
    .into();
    assert!(
        transaction_status_cf
            .put_protobuf((Signature::from([2u8; 64]), 9), &status)
            .is_ok()
    );

    // result found
    let TransactionStatusMeta {
        status,
        fee,
        pre_balances,
        post_balances,
        inner_instructions,
        log_messages,
        pre_token_balances,
        post_token_balances,
        rewards,
        loaded_addresses,
        return_data,
        compute_units_consumed,
        cost_units,
        loaded_accounts_data_size,
    } = transaction_status_cf
        .get_protobuf((Signature::from([2u8; 64]), 9))
        .unwrap()
        .unwrap()
        .try_into()
        .unwrap();

    // deserialize
    assert_eq!(status, Ok(()));
    assert_eq!(fee, 9u64);
    assert_eq!(pre_balances, pre_balances_vec);
    assert_eq!(post_balances, post_balances_vec);
    assert_eq!(inner_instructions.unwrap(), inner_instructions_vec);
    assert_eq!(log_messages.unwrap(), log_messages_vec);
    assert_eq!(pre_token_balances.unwrap(), pre_token_balances_vec);
    assert_eq!(post_token_balances.unwrap(), post_token_balances_vec);
    assert_eq!(rewards.unwrap(), rewards_vec);
    assert_eq!(loaded_addresses, test_loaded_addresses);
    assert_eq!(return_data.unwrap(), test_return_data);
    assert_eq!(compute_units_consumed, compute_units_consumed_2);
    assert_eq!(cost_units, cost_units_2);
    assert_eq!(loaded_accounts_data_size, loaded_accounts_data_size_2);
}

#[test]
fn test_get_transaction_status() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();
    let transaction_status_cf = &blockstore.transaction_status_cf;

    let pre_balances_vec = vec![1, 2, 3];
    let post_balances_vec = vec![3, 2, 1];
    let status = TransactionStatusMeta {
        status: solana_transaction_error::TransactionResult::<()>::Ok(()),
        fee: 42u64,
        pre_balances: pre_balances_vec,
        post_balances: post_balances_vec,
        inner_instructions: Some(vec![]),
        log_messages: Some(vec![]),
        pre_token_balances: Some(vec![]),
        post_token_balances: Some(vec![]),
        rewards: Some(vec![]),
        loaded_addresses: LoadedAddresses::default(),
        return_data: Some(TransactionReturnData::default()),
        compute_units_consumed: Some(42u64),
        cost_units: Some(1234),
        loaded_accounts_data_size: Some(4096),
    }
    .into();

    let signature1 = Signature::from([1u8; 64]);
    let signature2 = Signature::from([2u8; 64]);
    let signature3 = Signature::from([3u8; 64]);
    let signature4 = Signature::from([4u8; 64]);
    let signature5 = Signature::from([5u8; 64]);
    let signature6 = Signature::from([6u8; 64]);
    let signature7 = Signature::from([7u8; 64]);

    // Insert slots with fork
    //   0 (root)
    //  / \
    // 1  |
    //    2 (root)
    //    |
    //    3
    let meta0 = SlotMeta::new(0, Some(0));
    blockstore.meta_cf.put(0, &meta0).unwrap();
    let meta1 = SlotMeta::new(1, Some(0));
    blockstore.meta_cf.put(1, &meta1).unwrap();
    let meta2 = SlotMeta::new(2, Some(0));
    blockstore.meta_cf.put(2, &meta2).unwrap();
    let meta3 = SlotMeta::new(3, Some(2));
    blockstore.meta_cf.put(3, &meta3).unwrap();

    blockstore.set_roots([0, 2].iter()).unwrap();

    // Initialize statuses:
    //   signature2 in skipped slot and root,
    //   signature4 in skipped slot,
    //   signature5 in skipped slot and non-root,
    //   signature6 in skipped slot,
    //   signature5 extra entries
    transaction_status_cf
        .put_protobuf((signature2, 1), &status)
        .unwrap();

    transaction_status_cf
        .put_protobuf((signature2, 2), &status)
        .unwrap();

    transaction_status_cf
        .put_protobuf((signature4, 1), &status)
        .unwrap();

    transaction_status_cf
        .put_protobuf((signature5, 1), &status)
        .unwrap();

    transaction_status_cf
        .put_protobuf((signature5, 3), &status)
        .unwrap();

    transaction_status_cf
        .put_protobuf((signature6, 1), &status)
        .unwrap();

    transaction_status_cf
        .put_protobuf((signature5, 5), &status)
        .unwrap();

    transaction_status_cf
        .put_protobuf((signature6, 3), &status)
        .unwrap();

    // Signature exists, root found
    if let (Some((slot, _status)), counter) = blockstore
        .get_transaction_status_with_counter(signature2, &[].into())
        .unwrap()
    {
        assert_eq!(slot, 2);
        assert_eq!(counter, 2);
    }

    // Signature exists, root found although not required
    if let (Some((slot, _status)), counter) = blockstore
        .get_transaction_status_with_counter(signature2, &[3].into())
        .unwrap()
    {
        assert_eq!(slot, 2);
        assert_eq!(counter, 2);
    }

    // Signature exists in skipped slot, no root found
    let (status, counter) = blockstore
        .get_transaction_status_with_counter(signature4, &[].into())
        .unwrap();
    assert_eq!(status, None);
    assert_eq!(counter, 2);

    // Signature exists in skipped slot, no non-root found
    let (status, counter) = blockstore
        .get_transaction_status_with_counter(signature4, &[3].into())
        .unwrap();
    assert_eq!(status, None);
    assert_eq!(counter, 2);

    // Signature exists, no root found
    let (status, counter) = blockstore
        .get_transaction_status_with_counter(signature5, &[].into())
        .unwrap();
    assert_eq!(status, None);
    assert_eq!(counter, 4);

    // Signature exists, root not required
    if let (Some((slot, _status)), counter) = blockstore
        .get_transaction_status_with_counter(signature5, &[3].into())
        .unwrap()
    {
        assert_eq!(slot, 3);
        assert_eq!(counter, 2);
    }

    // Signature does not exist, smaller than existing entries
    let (status, counter) = blockstore
        .get_transaction_status_with_counter(signature1, &[].into())
        .unwrap();
    assert_eq!(status, None);
    assert_eq!(counter, 1);

    let (status, counter) = blockstore
        .get_transaction_status_with_counter(signature1, &[3].into())
        .unwrap();
    assert_eq!(status, None);
    assert_eq!(counter, 1);

    // Signature does not exist, between existing entries
    let (status, counter) = blockstore
        .get_transaction_status_with_counter(signature3, &[].into())
        .unwrap();
    assert_eq!(status, None);
    assert_eq!(counter, 1);

    let (status, counter) = blockstore
        .get_transaction_status_with_counter(signature3, &[3].into())
        .unwrap();
    assert_eq!(status, None);
    assert_eq!(counter, 1);

    // Signature does not exist, larger than existing entries
    let (status, counter) = blockstore
        .get_transaction_status_with_counter(signature7, &[].into())
        .unwrap();
    assert_eq!(status, None);
    assert_eq!(counter, 0);

    let (status, counter) = blockstore
        .get_transaction_status_with_counter(signature7, &[3].into())
        .unwrap();
    assert_eq!(status, None);
    assert_eq!(counter, 0);
}

#[test]
fn test_get_transaction_status_with_old_data() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();
    let transaction_status_cf = &blockstore.transaction_status_cf;

    let pre_balances_vec = vec![1, 2, 3];
    let post_balances_vec = vec![3, 2, 1];
    let status = TransactionStatusMeta {
        status: solana_transaction_error::TransactionResult::<()>::Ok(()),
        fee: 42u64,
        pre_balances: pre_balances_vec,
        post_balances: post_balances_vec,
        inner_instructions: Some(vec![]),
        log_messages: Some(vec![]),
        pre_token_balances: Some(vec![]),
        post_token_balances: Some(vec![]),
        rewards: Some(vec![]),
        loaded_addresses: LoadedAddresses::default(),
        return_data: Some(TransactionReturnData::default()),
        compute_units_consumed: Some(42u64),
        cost_units: Some(1234),
        loaded_accounts_data_size: Some(4096),
    }
    .into();

    let signature1 = Signature::from([1u8; 64]);
    let signature2 = Signature::from([2u8; 64]);
    let signature3 = Signature::from([3u8; 64]);
    let signature4 = Signature::from([4u8; 64]);
    let signature5 = Signature::from([5u8; 64]);
    let signature6 = Signature::from([6u8; 64]);

    // Insert slots with fork
    //   0 (root)
    //  / \
    // 1  |
    //    2 (root)
    //  / |
    // 3  |
    //    4 (root)
    //    |
    //    5
    let meta0 = SlotMeta::new(0, Some(0));
    blockstore.meta_cf.put(0, &meta0).unwrap();
    let meta1 = SlotMeta::new(1, Some(0));
    blockstore.meta_cf.put(1, &meta1).unwrap();
    let meta2 = SlotMeta::new(2, Some(0));
    blockstore.meta_cf.put(2, &meta2).unwrap();
    let meta3 = SlotMeta::new(3, Some(2));
    blockstore.meta_cf.put(3, &meta3).unwrap();
    let meta4 = SlotMeta::new(4, Some(2));
    blockstore.meta_cf.put(4, &meta4).unwrap();
    let meta5 = SlotMeta::new(5, Some(4));
    blockstore.meta_cf.put(5, &meta5).unwrap();

    blockstore.set_roots([0, 2, 4].iter()).unwrap();

    // Initialize statuses:
    //   signature1 in skipped slot (1) and root (2)
    //   signature2 in skipped slot (3) and root (4)
    //   signature3 in root (4)
    //   signature4 in non-root (5)
    //   signature5 extra entries
    transaction_status_cf
        .put_protobuf((signature1, 1), &status)
        .unwrap();

    transaction_status_cf
        .put_protobuf((signature1, 2), &status)
        .unwrap();

    transaction_status_cf
        .put_protobuf((signature2, 3), &status)
        .unwrap();

    transaction_status_cf
        .put_protobuf((signature2, 4), &status)
        .unwrap();

    transaction_status_cf
        .put_protobuf((signature3, 4), &status)
        .unwrap();

    transaction_status_cf
        .put_protobuf((signature4, 5), &status)
        .unwrap();

    transaction_status_cf
        .put_protobuf((signature5, 5), &status)
        .unwrap();

    // Signature exists
    let (status, counter) = blockstore
        .get_transaction_status_with_counter(signature1, &[].into())
        .unwrap();
    let (slot, _status) = status.unwrap();
    assert_eq!(slot, 2);
    assert_eq!(counter, 2);

    // Signature exists
    let (status, counter) = blockstore
        .get_transaction_status_with_counter(signature2, &[].into())
        .unwrap();
    let (slot, _status) = status.unwrap();
    assert_eq!(slot, 4);
    assert_eq!(counter, 2);

    // Signature exists
    let (status, counter) = blockstore
        .get_transaction_status_with_counter(signature3, &[].into())
        .unwrap();
    let (slot, _status) = status.unwrap();
    assert_eq!(slot, 4);
    assert_eq!(counter, 1);

    // Signature does not exist (in a rooted block)
    let (status, counter) = blockstore
        .get_transaction_status_with_counter(signature5, &[].into())
        .unwrap();
    assert_eq!(status, None);
    assert_eq!(counter, 1);

    // Signature does not exist
    let (status, counter) = blockstore
        .get_transaction_status_with_counter(signature6, &[].into())
        .unwrap();
    assert_eq!(status, None);
    assert_eq!(counter, 0);
}

fn do_test_lowest_cleanup_slot_and_special_cfs(simulate_blockstore_cleanup_service: bool) {
    agave_logger::setup();

    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();
    let transaction_status_cf = &blockstore.transaction_status_cf;

    let pre_balances_vec = vec![1, 2, 3];
    let post_balances_vec = vec![3, 2, 1];
    let status = TransactionStatusMeta {
        status: solana_transaction_error::TransactionResult::<()>::Ok(()),
        fee: 42u64,
        pre_balances: pre_balances_vec,
        post_balances: post_balances_vec,
        inner_instructions: Some(vec![]),
        log_messages: Some(vec![]),
        pre_token_balances: Some(vec![]),
        post_token_balances: Some(vec![]),
        rewards: Some(vec![]),
        loaded_addresses: LoadedAddresses::default(),
        return_data: Some(TransactionReturnData::default()),
        compute_units_consumed: Some(42u64),
        cost_units: Some(1234),
        loaded_accounts_data_size: Some(4096),
    }
    .into();

    let signature1 = Signature::from([2u8; 64]);
    let signature2 = Signature::from([3u8; 64]);

    // Insert rooted slots 0..=3 with no fork
    let meta0 = SlotMeta::new(0, Some(0));
    blockstore.meta_cf.put(0, &meta0).unwrap();
    let meta1 = SlotMeta::new(1, Some(0));
    blockstore.meta_cf.put(1, &meta1).unwrap();
    let meta2 = SlotMeta::new(2, Some(1));
    blockstore.meta_cf.put(2, &meta2).unwrap();
    let meta3 = SlotMeta::new(3, Some(2));
    blockstore.meta_cf.put(3, &meta3).unwrap();

    blockstore.set_roots([0, 1, 2, 3].iter()).unwrap();

    let lowest_cleanup_slot = 1;
    let lowest_available_slot = lowest_cleanup_slot + 1;

    transaction_status_cf
        .put_protobuf((signature1, lowest_cleanup_slot), &status)
        .unwrap();

    transaction_status_cf
        .put_protobuf((signature2, lowest_available_slot), &status)
        .unwrap();

    let address0 = solana_pubkey::new_rand();
    let address1 = solana_pubkey::new_rand();
    blockstore
        .write_transaction_status(
            lowest_cleanup_slot,
            signature1,
            vec![(&address0, true)].into_iter(),
            TransactionStatusMeta::default(),
            0,
        )
        .unwrap();
    blockstore
        .write_transaction_status(
            lowest_available_slot,
            signature2,
            vec![(&address1, true)].into_iter(),
            TransactionStatusMeta::default(),
            0,
        )
        .unwrap();

    let check_for_missing = || {
        (
            blockstore
                .get_transaction_status_with_counter(signature1, &[].into())
                .unwrap()
                .0
                .is_none(),
            blockstore
                .find_address_signatures_for_slot(address0, lowest_cleanup_slot)
                .unwrap()
                .is_empty(),
        )
    };

    let assert_existing_always = || {
        let are_existing_always = (
            blockstore
                .get_transaction_status_with_counter(signature2, &[].into())
                .unwrap()
                .0
                .is_some(),
            !blockstore
                .find_address_signatures_for_slot(address1, lowest_available_slot)
                .unwrap()
                .is_empty(),
        );
        assert_eq!(are_existing_always, (true, true));
    };

    let are_missing = check_for_missing();
    // should never be missing before the conditional compaction & simulation...
    assert_eq!(are_missing, (false, false));
    assert_existing_always();

    if simulate_blockstore_cleanup_service {
        *blockstore.lowest_cleanup_slot.write().unwrap() = lowest_cleanup_slot;
        blockstore
            .purge_slots(0, lowest_cleanup_slot, PurgeType::CompactionFilter)
            .unwrap();
    }

    let are_missing = check_for_missing();
    if simulate_blockstore_cleanup_service {
        // ... when either simulation (or both) is effective, we should observe to be missing
        // consistently
        assert_eq!(are_missing, (true, true));
    } else {
        // ... otherwise, we should observe to be existing...
        assert_eq!(are_missing, (false, false));
    }
    assert_existing_always();
}

#[test]
fn test_lowest_cleanup_slot_and_special_cfs_with_blockstore_cleanup_service_simulation() {
    do_test_lowest_cleanup_slot_and_special_cfs(true);
}

#[test]
fn test_lowest_cleanup_slot_and_special_cfs_without_blockstore_cleanup_service_simulation() {
    do_test_lowest_cleanup_slot_and_special_cfs(false);
}

#[test]
fn test_get_rooted_transaction() {
    let slot = 2;
    let entries = make_slot_entries_with_transactions(5);
    let shreds = entries_to_test_shreds(
        &entries,
        slot,
        slot - 1, // parent_slot
        true,     // is_full_slot
        0,        // version
    );
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();
    blockstore.insert_shreds(shreds, false).unwrap();
    blockstore.set_roots([slot - 1, slot].iter()).unwrap();

    let expected_transactions: Vec<VersionedTransactionWithStatusMeta> = entries
        .iter()
        .filter(|entry| !entry.is_tick())
        .cloned()
        .flat_map(|entry| entry.transactions)
        .map(|transaction| {
            let mut pre_balances: Vec<u64> = vec![];
            let mut post_balances: Vec<u64> = vec![];
            for i in 0..transaction.message.static_account_keys().len() {
                pre_balances.push(i as u64 * 10);
                post_balances.push(i as u64 * 11);
            }
            let inner_instructions = Some(vec![InnerInstructions {
                index: 0,
                instructions: vec![InnerInstruction {
                    instruction: CompiledInstruction::new(1, &(), vec![0]),
                    stack_height: Some(2),
                }],
            }]);
            let log_messages = Some(vec![String::from("Test message\n")]);
            let pre_token_balances = Some(vec![]);
            let post_token_balances = Some(vec![]);
            let rewards = Some(vec![]);
            let signature = transaction.signatures[0];
            let return_data = Some(TransactionReturnData {
                program_id: Pubkey::new_unique(),
                data: vec![1, 2, 3],
            });
            let status = TransactionStatusMeta {
                status: Ok(()),
                fee: 42,
                pre_balances: pre_balances.clone(),
                post_balances: post_balances.clone(),
                inner_instructions: inner_instructions.clone(),
                log_messages: log_messages.clone(),
                pre_token_balances: pre_token_balances.clone(),
                post_token_balances: post_token_balances.clone(),
                rewards: rewards.clone(),
                loaded_addresses: LoadedAddresses::default(),
                return_data: return_data.clone(),
                compute_units_consumed: Some(42),
                cost_units: Some(1234),
                loaded_accounts_data_size: Some(4096),
            }
            .into();
            blockstore
                .transaction_status_cf
                .put_protobuf((signature, slot), &status)
                .unwrap();
            VersionedTransactionWithStatusMeta {
                transaction,
                meta: TransactionStatusMeta {
                    status: Ok(()),
                    fee: 42,
                    pre_balances,
                    post_balances,
                    inner_instructions,
                    log_messages,
                    pre_token_balances,
                    post_token_balances,
                    rewards,
                    loaded_addresses: LoadedAddresses::default(),
                    return_data,
                    compute_units_consumed: Some(42),
                    cost_units: Some(1234),
                    loaded_accounts_data_size: Some(4096),
                },
            }
        })
        .collect();

    for (index, tx_with_meta) in expected_transactions.clone().into_iter().enumerate() {
        let signature = tx_with_meta.transaction.signatures[0];
        assert_eq!(
            blockstore.get_rooted_transaction(signature).unwrap(),
            Some(ConfirmedTransactionWithStatusMeta {
                slot,
                tx_with_meta: TransactionWithStatusMeta::Complete(tx_with_meta.clone()),
                block_time: None,
                index: index as u32,
            })
        );
        assert_eq!(
            blockstore
                .get_complete_transaction(signature, slot + 1)
                .unwrap(),
            Some(ConfirmedTransactionWithStatusMeta {
                slot,
                tx_with_meta: TransactionWithStatusMeta::Complete(tx_with_meta),
                block_time: None,
                index: index as u32,
            })
        );
    }

    blockstore
        .purge_slots(0, slot, PurgeType::CompactionFilter)
        .unwrap();
    *blockstore.lowest_cleanup_slot.write().unwrap() = slot;
    for VersionedTransactionWithStatusMeta { transaction, .. } in expected_transactions {
        let signature = transaction.signatures[0];
        assert_eq!(blockstore.get_rooted_transaction(signature).unwrap(), None);
        assert_eq!(
            blockstore
                .get_complete_transaction(signature, slot + 1)
                .unwrap(),
            None,
        );
    }
}

#[test]
fn test_get_complete_transaction() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    let slot = 2;
    let entries = make_slot_entries_with_transactions(5);
    let shreds = entries_to_test_shreds(
        &entries,
        slot,
        slot - 1, // parent_slot
        true,     // is_full_slot
        0,        // version
    );
    blockstore.insert_shreds(shreds, false).unwrap();

    let expected_transactions: Vec<VersionedTransactionWithStatusMeta> = entries
        .iter()
        .filter(|entry| !entry.is_tick())
        .cloned()
        .flat_map(|entry| entry.transactions)
        .map(|transaction| {
            let mut pre_balances: Vec<u64> = vec![];
            let mut post_balances: Vec<u64> = vec![];
            for i in 0..transaction.message.static_account_keys().len() {
                pre_balances.push(i as u64 * 10);
                post_balances.push(i as u64 * 11);
            }
            let inner_instructions = Some(vec![InnerInstructions {
                index: 0,
                instructions: vec![InnerInstruction {
                    instruction: CompiledInstruction::new(1, &(), vec![0]),
                    stack_height: Some(2),
                }],
            }]);
            let log_messages = Some(vec![String::from("Test message\n")]);
            let pre_token_balances = Some(vec![]);
            let post_token_balances = Some(vec![]);
            let rewards = Some(vec![]);
            let return_data = Some(TransactionReturnData {
                program_id: Pubkey::new_unique(),
                data: vec![1, 2, 3],
            });
            let signature = transaction.signatures[0];
            let status = TransactionStatusMeta {
                status: Ok(()),
                fee: 42,
                pre_balances: pre_balances.clone(),
                post_balances: post_balances.clone(),
                inner_instructions: inner_instructions.clone(),
                log_messages: log_messages.clone(),
                pre_token_balances: pre_token_balances.clone(),
                post_token_balances: post_token_balances.clone(),
                rewards: rewards.clone(),
                loaded_addresses: LoadedAddresses::default(),
                return_data: return_data.clone(),
                compute_units_consumed: Some(42u64),
                cost_units: Some(1234),
                loaded_accounts_data_size: Some(4096),
            }
            .into();
            blockstore
                .transaction_status_cf
                .put_protobuf((signature, slot), &status)
                .unwrap();
            VersionedTransactionWithStatusMeta {
                transaction,
                meta: TransactionStatusMeta {
                    status: Ok(()),
                    fee: 42,
                    pre_balances,
                    post_balances,
                    inner_instructions,
                    log_messages,
                    pre_token_balances,
                    post_token_balances,
                    rewards,
                    loaded_addresses: LoadedAddresses::default(),
                    return_data,
                    compute_units_consumed: Some(42u64),
                    cost_units: Some(1234),
                    loaded_accounts_data_size: Some(4096),
                },
            }
        })
        .collect();

    for (index, tx_with_meta) in expected_transactions.clone().into_iter().enumerate() {
        let signature = tx_with_meta.transaction.signatures[0];
        assert_eq!(
            blockstore
                .get_complete_transaction(signature, slot)
                .unwrap(),
            Some(ConfirmedTransactionWithStatusMeta {
                slot,
                tx_with_meta: TransactionWithStatusMeta::Complete(tx_with_meta),
                block_time: None,
                index: index as u32,
            })
        );
        assert_eq!(blockstore.get_rooted_transaction(signature).unwrap(), None);
    }

    blockstore
        .purge_slots(0, slot, PurgeType::CompactionFilter)
        .unwrap();
    *blockstore.lowest_cleanup_slot.write().unwrap() = slot;
    for VersionedTransactionWithStatusMeta { transaction, .. } in expected_transactions {
        let signature = transaction.signatures[0];
        assert_eq!(
            blockstore
                .get_complete_transaction(signature, slot)
                .unwrap(),
            None,
        );
        assert_eq!(blockstore.get_rooted_transaction(signature).unwrap(), None);
    }
}

#[test]
fn test_empty_transaction_status() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    blockstore.set_roots(std::iter::once(&0)).unwrap();
    assert_eq!(
        blockstore
            .get_rooted_transaction(Signature::default())
            .unwrap(),
        None
    );
}

#[test]
fn test_find_address_signatures_for_slot() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    let address0 = solana_pubkey::new_rand();
    let address1 = solana_pubkey::new_rand();

    let slot1 = 1;
    for x in 1..5 {
        let signature = Signature::from([x; 64]);
        blockstore
            .write_transaction_status(
                slot1,
                signature,
                vec![(&address0, true), (&address1, false)].into_iter(),
                TransactionStatusMeta::default(),
                x as usize,
            )
            .unwrap();
    }
    let slot2 = 2;
    for x in 5..7 {
        let signature = Signature::from([x; 64]);
        blockstore
            .write_transaction_status(
                slot2,
                signature,
                vec![(&address0, true), (&address1, false)].into_iter(),
                TransactionStatusMeta::default(),
                x as usize,
            )
            .unwrap();
    }
    for x in 7..9 {
        let signature = Signature::from([x; 64]);
        blockstore
            .write_transaction_status(
                slot2,
                signature,
                vec![(&address0, true), (&address1, false)].into_iter(),
                TransactionStatusMeta::default(),
                x as usize,
            )
            .unwrap();
    }
    let slot3 = 3;
    for x in 9..13 {
        let signature = Signature::from([x; 64]);
        blockstore
            .write_transaction_status(
                slot3,
                signature,
                vec![(&address0, true), (&address1, false)].into_iter(),
                TransactionStatusMeta::default(),
                x as usize,
            )
            .unwrap();
    }
    blockstore.set_roots(std::iter::once(&slot1)).unwrap();

    let slot1_signatures = blockstore
        .find_address_signatures_for_slot(address0, 1)
        .unwrap();
    for (i, (slot, signature, index)) in slot1_signatures.iter().enumerate() {
        assert_eq!(*slot, slot1);
        assert_eq!(*signature, Signature::from([i as u8 + 1; 64]));
        assert_eq!(*index, (i + 1) as u32);
    }

    let slot2_signatures = blockstore
        .find_address_signatures_for_slot(address0, 2)
        .unwrap();
    for (i, (slot, signature, index)) in slot2_signatures.iter().enumerate() {
        assert_eq!(*slot, slot2);
        assert_eq!(*signature, Signature::from([i as u8 + 5; 64]));
        assert_eq!(*index, (i + 5) as u32);
    }

    let slot3_signatures = blockstore
        .find_address_signatures_for_slot(address0, 3)
        .unwrap();
    for (i, (slot, signature, index)) in slot3_signatures.iter().enumerate() {
        assert_eq!(*slot, slot3);
        assert_eq!(*signature, Signature::from([i as u8 + 9; 64]));
        assert_eq!(*index, (i + 9) as u32);
    }
}

#[test]
fn test_get_confirmed_signatures_for_address2() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    let (shreds, _) = make_slot_entries(1, 0, 4);
    blockstore.insert_shreds(shreds, false).unwrap();

    fn make_slot_entries_with_transaction_addresses(addresses: &[Pubkey]) -> Vec<Entry> {
        let mut entries: Vec<Entry> = Vec::new();
        for address in addresses {
            let transaction = Transaction::new_with_compiled_instructions(
                &[&Keypair::new()],
                &[*address],
                Hash::default(),
                vec![solana_pubkey::new_rand()],
                vec![CompiledInstruction::new(1, &(), vec![0])],
            );
            entries.push(next_entry_mut(&mut Hash::default(), 0, vec![transaction]));
            let mut tick = create_ticks(1, 0, hash(&wincode::serialize(address).unwrap()));
            entries.append(&mut tick);
        }
        entries
    }

    let address0 = solana_pubkey::new_rand();
    let address1 = solana_pubkey::new_rand();

    for slot in 2..=8 {
        let entries =
            make_slot_entries_with_transaction_addresses(&[address0, address1, address0, address1]);
        let shreds = entries_to_test_shreds(
            &entries,
            slot,
            slot - 1, // parent_slot
            true,     // is_full_slot
            0,        // version
        );
        blockstore.insert_shreds(shreds, false).unwrap();

        let mut counter = 0;
        for entry in entries.into_iter() {
            for transaction in entry.transactions {
                assert_eq!(transaction.signatures.len(), 1);
                blockstore
                    .write_transaction_status(
                        slot,
                        transaction.signatures[0],
                        transaction
                            .message
                            .static_account_keys()
                            .iter()
                            .map(|key| (key, true)),
                        TransactionStatusMeta::default(),
                        counter,
                    )
                    .unwrap();
                counter += 1;
            }
        }
    }

    // Add 2 slots that both descend from slot 8
    for slot in 9..=10 {
        let entries =
            make_slot_entries_with_transaction_addresses(&[address0, address1, address0, address1]);
        let shreds = entries_to_test_shreds(&entries, slot, 8, true, 0);
        blockstore.insert_shreds(shreds, false).unwrap();

        let mut counter = 0;
        for entry in entries.into_iter() {
            for transaction in entry.transactions {
                assert_eq!(transaction.signatures.len(), 1);
                blockstore
                    .write_transaction_status(
                        slot,
                        transaction.signatures[0],
                        transaction
                            .message
                            .static_account_keys()
                            .iter()
                            .map(|key| (key, true)),
                        TransactionStatusMeta::default(),
                        counter,
                    )
                    .unwrap();
                counter += 1;
            }
        }
    }

    // Leave one slot unrooted to test only returns confirmed signatures
    blockstore.set_roots([1, 2, 4, 5, 6, 7, 8].iter()).unwrap();
    let highest_super_majority_root = 8;

    // Fetch all rooted signatures for address 0 at once...
    let sig_infos = blockstore
        .get_confirmed_signatures_for_address2(
            address0,
            highest_super_majority_root,
            None,
            None,
            usize::MAX,
        )
        .unwrap();
    assert!(sig_infos.found_before);
    let all0 = sig_infos.infos;
    assert_eq!(all0.len(), 12);

    // Fetch all rooted signatures for address 1 at once...
    let all1 = blockstore
        .get_confirmed_signatures_for_address2(
            address1,
            highest_super_majority_root,
            None,
            None,
            usize::MAX,
        )
        .unwrap()
        .infos;
    assert_eq!(all1.len(), 12);

    // Fetch all signatures for address 0 individually
    for i in 0..all0.len() {
        let sig_infos = blockstore
            .get_confirmed_signatures_for_address2(
                address0,
                highest_super_majority_root,
                if i == 0 {
                    None
                } else {
                    Some(all0[i - 1].signature)
                },
                None,
                1,
            )
            .unwrap();
        assert!(sig_infos.found_before);
        let results = sig_infos.infos;
        assert_eq!(results.len(), 1);
        assert_eq!(results[0], all0[i], "Unexpected result for {i}");
    }
    // Fetch all signatures for address 0 individually using `until`
    for i in 0..all0.len() {
        let results = blockstore
            .get_confirmed_signatures_for_address2(
                address0,
                highest_super_majority_root,
                if i == 0 {
                    None
                } else {
                    Some(all0[i - 1].signature)
                },
                if i == all0.len() - 1 || i == all0.len() {
                    None
                } else {
                    Some(all0[i + 1].signature)
                },
                10,
            )
            .unwrap()
            .infos;
        assert_eq!(results.len(), 1);
        assert_eq!(results[0], all0[i], "Unexpected result for {i}");
    }

    let sig_infos = blockstore
        .get_confirmed_signatures_for_address2(
            address0,
            highest_super_majority_root,
            Some(all0[all0.len() - 1].signature),
            None,
            1,
        )
        .unwrap();
    assert!(sig_infos.found_before);
    assert!(sig_infos.infos.is_empty());

    assert!(
        blockstore
            .get_confirmed_signatures_for_address2(
                address0,
                highest_super_majority_root,
                None,
                Some(all0[0].signature),
                2,
            )
            .unwrap()
            .infos
            .is_empty()
    );

    // Fetch all signatures for address 0, three at a time
    assert!(all0.len().is_multiple_of(3));
    for i in (0..all0.len()).step_by(3) {
        let results = blockstore
            .get_confirmed_signatures_for_address2(
                address0,
                highest_super_majority_root,
                if i == 0 {
                    None
                } else {
                    Some(all0[i - 1].signature)
                },
                None,
                3,
            )
            .unwrap()
            .infos;
        assert_eq!(results.len(), 3);
        assert_eq!(results[0], all0[i]);
        assert_eq!(results[1], all0[i + 1]);
        assert_eq!(results[2], all0[i + 2]);
    }

    // Ensure that the signatures within a slot are reverse ordered by occurrence in block
    for i in (0..all1.len()).step_by(2) {
        let results = blockstore
            .get_confirmed_signatures_for_address2(
                address1,
                highest_super_majority_root,
                if i == 0 {
                    None
                } else {
                    Some(all1[i - 1].signature)
                },
                None,
                2,
            )
            .unwrap()
            .infos;
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].slot, results[1].slot);
        assert_eq!(results[0], all1[i]);
        assert_eq!(results[1], all1[i + 1]);
    }

    // A search for address 0 with `before` and/or `until` signatures from address1 should also work
    let sig_infos = blockstore
        .get_confirmed_signatures_for_address2(
            address0,
            highest_super_majority_root,
            Some(all1[0].signature),
            None,
            usize::MAX,
        )
        .unwrap();
    assert!(sig_infos.found_before);
    let results = sig_infos.infos;
    // The exact number of results returned is variable, based on the sort order of the
    // random signatures that are generated
    assert!(!results.is_empty());

    let results2 = blockstore
        .get_confirmed_signatures_for_address2(
            address0,
            highest_super_majority_root,
            Some(all1[0].signature),
            Some(all1[4].signature),
            usize::MAX,
        )
        .unwrap()
        .infos;
    assert!(results2.len() < results.len());

    // Duplicate all tests using confirmed signatures
    let highest_confirmed_slot = 10;

    // Fetch all signatures for address 0 at once...
    let all0 = blockstore
        .get_confirmed_signatures_for_address2(
            address0,
            highest_confirmed_slot,
            None,
            None,
            usize::MAX,
        )
        .unwrap()
        .infos;
    assert_eq!(all0.len(), 14);

    // Fetch all signatures for address 1 at once...
    let all1 = blockstore
        .get_confirmed_signatures_for_address2(
            address1,
            highest_confirmed_slot,
            None,
            None,
            usize::MAX,
        )
        .unwrap()
        .infos;
    assert_eq!(all1.len(), 14);

    // Fetch all signatures for address 0 individually
    for i in 0..all0.len() {
        let results = blockstore
            .get_confirmed_signatures_for_address2(
                address0,
                highest_confirmed_slot,
                if i == 0 {
                    None
                } else {
                    Some(all0[i - 1].signature)
                },
                None,
                1,
            )
            .unwrap()
            .infos;
        assert_eq!(results.len(), 1);
        assert_eq!(results[0], all0[i], "Unexpected result for {i}");
    }
    // Fetch all signatures for address 0 individually using `until`
    for i in 0..all0.len() {
        let results = blockstore
            .get_confirmed_signatures_for_address2(
                address0,
                highest_confirmed_slot,
                if i == 0 {
                    None
                } else {
                    Some(all0[i - 1].signature)
                },
                if i == all0.len() - 1 || i == all0.len() {
                    None
                } else {
                    Some(all0[i + 1].signature)
                },
                10,
            )
            .unwrap()
            .infos;
        assert_eq!(results.len(), 1);
        assert_eq!(results[0], all0[i], "Unexpected result for {i}");
    }

    assert!(
        blockstore
            .get_confirmed_signatures_for_address2(
                address0,
                highest_confirmed_slot,
                Some(all0[all0.len() - 1].signature),
                None,
                1,
            )
            .unwrap()
            .infos
            .is_empty()
    );

    assert!(
        blockstore
            .get_confirmed_signatures_for_address2(
                address0,
                highest_confirmed_slot,
                None,
                Some(all0[0].signature),
                2,
            )
            .unwrap()
            .infos
            .is_empty()
    );

    // Fetch all signatures for address 0, three at a time
    assert!(all0.len() % 3 == 2);
    for i in (0..all0.len()).step_by(3) {
        let results = blockstore
            .get_confirmed_signatures_for_address2(
                address0,
                highest_confirmed_slot,
                if i == 0 {
                    None
                } else {
                    Some(all0[i - 1].signature)
                },
                None,
                3,
            )
            .unwrap()
            .infos;
        if i < 12 {
            assert_eq!(results.len(), 3);
            assert_eq!(results[2], all0[i + 2]);
        } else {
            assert_eq!(results.len(), 2);
        }
        assert_eq!(results[0], all0[i]);
        assert_eq!(results[1], all0[i + 1]);
    }

    // Ensure that the signatures within a slot are reverse ordered by occurrence in block
    for i in (0..all1.len()).step_by(2) {
        let results = blockstore
            .get_confirmed_signatures_for_address2(
                address1,
                highest_confirmed_slot,
                if i == 0 {
                    None
                } else {
                    Some(all1[i - 1].signature)
                },
                None,
                2,
            )
            .unwrap()
            .infos;
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].slot, results[1].slot);
        assert_eq!(results[0], all1[i]);
        assert_eq!(results[1], all1[i + 1]);
    }

    // A search for address 0 with `before` and/or `until` signatures from address1 should also work
    let results = blockstore
        .get_confirmed_signatures_for_address2(
            address0,
            highest_confirmed_slot,
            Some(all1[0].signature),
            None,
            usize::MAX,
        )
        .unwrap()
        .infos;
    // The exact number of results returned is variable, based on the sort order of the
    // random signatures that are generated
    assert!(!results.is_empty());

    let results2 = blockstore
        .get_confirmed_signatures_for_address2(
            address0,
            highest_confirmed_slot,
            Some(all1[0].signature),
            Some(all1[4].signature),
            usize::MAX,
        )
        .unwrap()
        .infos;
    assert!(results2.len() < results.len());

    // Remove signature
    blockstore
        .address_signatures_cf
        .delete((address0, 2, 0, all0[0].signature))
        .unwrap();
    let sig_infos = blockstore
        .get_confirmed_signatures_for_address2(
            address0,
            highest_super_majority_root,
            Some(all0[0].signature),
            None,
            usize::MAX,
        )
        .unwrap();
    assert!(!sig_infos.found_before);
    assert!(sig_infos.infos.is_empty());

    // An `until` cursor above the query's highest slot excludes all results.
    let until = blockstore
        .find_address_signatures_for_slot(address0, 9)
        .unwrap()
        .first()
        .unwrap()
        .1;
    blockstore.set_roots([9].iter()).unwrap();
    let sig_infos = blockstore
        .get_confirmed_signatures_for_address2(
            address0,
            highest_super_majority_root,
            None,
            Some(until),
            usize::MAX,
        )
        .unwrap();
    assert!(sig_infos.found_until);
    assert!(sig_infos.infos.is_empty());
}

#[test]
fn test_map_transactions_to_statuses() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    let transaction_status_cf = &blockstore.transaction_status_cf;

    let slot = 0;
    let mut transactions: Vec<VersionedTransaction> = vec![];
    for x in 0..4 {
        let transaction = Transaction::new_with_compiled_instructions(
            &[&Keypair::new()],
            &[solana_pubkey::new_rand()],
            Hash::default(),
            vec![solana_pubkey::new_rand()],
            vec![CompiledInstruction::new(1, &(), vec![0])],
        );
        let status = TransactionStatusMeta {
            status: solana_transaction_error::TransactionResult::<()>::Err(
                TransactionError::AccountNotFound,
            ),
            fee: x,
            pre_balances: vec![],
            post_balances: vec![],
            inner_instructions: Some(vec![]),
            log_messages: Some(vec![]),
            pre_token_balances: Some(vec![]),
            post_token_balances: Some(vec![]),
            rewards: Some(vec![]),
            loaded_addresses: LoadedAddresses::default(),
            return_data: Some(TransactionReturnData::default()),
            compute_units_consumed: None,
            cost_units: None,
            loaded_accounts_data_size: None,
        }
        .into();
        transaction_status_cf
            .put_protobuf((transaction.signatures[0], slot), &status)
            .unwrap();
        transactions.push(transaction.into());
    }

    let map_result =
        blockstore.map_transactions_to_statuses(slot, transactions.clone().into_iter());
    assert!(map_result.is_ok());
    let map = map_result.unwrap();
    assert_eq!(map.len(), 4);
    for (x, m) in map.iter().enumerate() {
        assert_eq!(m.meta.fee, x as u64);
    }

    // Push transaction that will not have matching status, as a test case
    transactions.push(
        Transaction::new_with_compiled_instructions(
            &[&Keypair::new()],
            &[solana_pubkey::new_rand()],
            Hash::default(),
            vec![solana_pubkey::new_rand()],
            vec![CompiledInstruction::new(1, &(), vec![0])],
        )
        .into(),
    );

    let map_result =
        blockstore.map_transactions_to_statuses(slot, transactions.clone().into_iter());
    assert_matches!(map_result, Err(BlockstoreError::MissingTransactionMetadata));
}

#[test]
fn test_write_perf_samples() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    let num_entries: usize = 10;
    let mut perf_samples: Vec<(Slot, PerfSample)> = vec![];
    for x in 1..num_entries + 1 {
        let slot = x as u64 * 50;
        let sample = PerfSample {
            num_transactions: 1000 + x as u64,
            num_slots: 50,
            sample_period_secs: 20,
            num_non_vote_transactions: 300 + x as u64,
        };

        blockstore.write_perf_sample(slot, &sample).unwrap();
        perf_samples.push((slot, sample));
    }

    for x in 0..num_entries {
        let mut expected_samples = perf_samples[num_entries - 1 - x..].to_vec();
        expected_samples.sort_by_key(|b| cmp::Reverse(b.0));
        assert_eq!(
            blockstore.get_recent_perf_samples(x + 1).unwrap(),
            expected_samples
        );
    }
}

#[test]
fn test_lowest_slot() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    assert_eq!(blockstore.lowest_slot(), 0);

    for slot in 0..10 {
        let (shreds, _) = make_slot_entries(slot, 0, 1);
        blockstore.insert_shreds(shreds, false).unwrap();
    }
    assert_eq!(blockstore.lowest_slot(), 1);
    blockstore.purge_slots(0, 5, PurgeType::Exact).unwrap();
    assert_eq!(blockstore.lowest_slot(), 6);
}

#[test]
fn test_highest_slot() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    assert_eq!(blockstore.highest_slot().unwrap(), None);

    for slot in 0..10 {
        let (shreds, _) = make_slot_entries(slot, 0, 1);
        blockstore.insert_shreds(shreds, false).unwrap();
        assert_eq!(blockstore.highest_slot().unwrap(), Some(slot));
    }
    blockstore.purge_slots(5, 10, PurgeType::Exact).unwrap();
    assert_eq!(blockstore.highest_slot().unwrap(), Some(4));

    blockstore.purge_slots(0, 4, PurgeType::Exact).unwrap();
    assert_eq!(blockstore.highest_slot().unwrap(), None);
}

// Incoming and recovered copies of a shred must not produce a duplicate proof.
// Test arrival before insertion and in the same transaction as recovered shreds.
// The combined transaction must also schedule recovery for other incoming FEC sets.
#[test_case(false; "separate_insertion")]
#[test_case(true; "combined_insertion")]
fn test_async_recovery(combined_insertion: bool) {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();
    let mut pinnable_slice = blockstore.new_pinnable_slice();
    let mut write_batch = blockstore.get_write_batch();

    let slot = 1;
    let (data_shreds, coding_shreds) = setup_erasure_shreds(slot, 0, 100);
    let genesis_config = create_genesis_config(2).genesis_config;
    let root_bank = Arc::new(Bank::new_for_tests(&genesis_config));

    let (retransmit_sender, retransmit_receiver) = new_test_retransmit_sender();
    let mut recovery_context = ShredRecoveryContext::new(root_bank, 0);
    let coding_shreds = coding_shreds.into_iter().map(|shred| {
        (
            shred,
            /*is_repaired:*/ false,
            BlockLocation::Original,
            /*precomputed_merkle_root:*/ None,
        )
    });
    let (_, recovery_tasks) = blockstore
        .insert_shreds_with_recovered(
            coding_shreds,
            &mut [],
            &new_dummy_retransmit_sender(),
            None, // stricter_shred_validation_from
            &mut pinnable_slice,
            &mut write_batch,
            &|_| {},
            &mut BlockstoreInsertionMetrics::default(),
        )
        .unwrap();
    let mut recovered_batches = Vec::with_capacity(recovery_tasks.len());
    for task in recovery_tasks {
        let mut batch = RecoveredShredBatch::new(task.erasure_set());
        assert!(blockstore.recover_shreds_from_task(task, &mut recovery_context, &mut batch));
        recovered_batches.push(batch);
    }
    let num_recovered = recovered_batches
        .iter()
        .map(|batch| batch.data_shreds.len())
        .sum::<usize>();
    assert_eq!(num_recovered, data_shreds.len());
    // A turbine shred can arrive before recovered shreds, including in the same transaction.
    // Both cases must handle duplicates correctly.
    let concurrently_inserted_shred = recovered_batches[0].data_shreds[0].clone();
    let mut metrics = BlockstoreInsertionMetrics::default();
    let possible_duplicates = RefCell::new(Vec::new());
    let handle_duplicate = |duplicate| possible_duplicates.borrow_mut().push(duplicate);
    if combined_insertion {
        // Also make a different FEC set recoverable in the shared transaction.
        let (_, coding) = setup_erasure_shreds(2, 1, 1);
        let next_erasure_set = coding[0].erasure_set();
        let mut incoming = coding;
        incoming.push(concurrently_inserted_shred.clone());
        let (completed, tasks) = blockstore
            .insert_shreds_with_recovered(
                incoming
                    .into_iter()
                    .map(|shred| (shred, false, BlockLocation::Original, None)),
                &mut recovered_batches,
                &retransmit_sender,
                None, // stricter_shred_validation_from
                &mut pinnable_slice,
                &mut write_batch,
                &handle_duplicate,
                &mut metrics,
            )
            .unwrap();
        assert!(!completed.is_empty());
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].erasure_set(), next_erasure_set);
    } else {
        blockstore
            .insert_shreds([concurrently_inserted_shred.clone()], false)
            .unwrap();
        let (_, tasks) = blockstore
            .insert_shreds_with_recovered(
                std::iter::empty(),
                &mut recovered_batches,
                &retransmit_sender,
                None, // stricter_shred_validation_from
                &mut pinnable_slice,
                &mut write_batch,
                &handle_duplicate,
                &mut metrics,
            )
            .unwrap();
        assert!(tasks.is_empty());
    }
    assert_eq!(metrics.num_recovered_exists, 1);
    assert!(possible_duplicates.into_inner().is_empty());
    assert!(!blockstore.has_duplicate_shreds_in_slot(slot));
    drop(retransmit_sender);
    assert_eq!(
        retransmit_receiver
            .try_iter()
            .map(|batch| {
                assert!(batch.len() <= RETRANSMIT_SHRED_BATCH_SIZE);
                batch.len()
            })
            .sum::<usize>(),
        num_recovered
    );
    for shred in &data_shreds {
        assert_eq!(
            blockstore
                .get_data_shred(shred.slot(), u64::from(shred.index()))
                .unwrap()
                .unwrap(),
            shred.payload().as_ref(),
        );
    }

    verify_index_integrity(&blockstore, slot);
}

// Newly inserted shreds must travel in memory; older shreds must travel by ID.
// The two groups must contain each input once, avoiding duplicate inputs and needless blockstore reads.
#[test]
fn test_prepare_recovery_task_partitions_new_and_stored_shreds() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();
    let mut pinnable_slice = blockstore.new_pinnable_slice();
    let mut write_batch = blockstore.get_write_batch();
    let (_, mut coding_shreds) = setup_erasure_shreds(1, 0, 1);
    let just_inserted_shred = coding_shreds.pop().unwrap();
    let just_inserted_shred_id = just_inserted_shred.id();
    let stored_shred_ids = coding_shreds.iter().map(Shred::id).collect::<Vec<_>>();

    blockstore.insert_shreds(coding_shreds, false).unwrap();
    let (_, mut recovery_tasks) = blockstore
        .insert_shreds_with_recovered(
            [(
                just_inserted_shred,
                /*is_repaired:*/ false,
                BlockLocation::Original,
                None,
            )],
            &mut [],
            &new_dummy_retransmit_sender(),
            None, // stricter_shred_validation_from
            &mut pinnable_slice,
            &mut write_batch,
            &|_| {},
            &mut BlockstoreInsertionMetrics::default(),
        )
        .unwrap();

    assert_eq!(recovery_tasks.len(), 1);
    let task = recovery_tasks.pop().unwrap();
    assert_eq!(task.just_inserted_shreds.len(), 1);
    assert_eq!(task.just_inserted_shreds[0].id(), just_inserted_shred_id);
    assert!(!task.stored_shred_ids.contains(&just_inserted_shred_id));
    assert_eq!(task.stored_shred_ids.len(), stored_shred_ids.len());
    assert!(
        stored_shred_ids
            .iter()
            .all(|shred_id| task.stored_shred_ids.contains(shred_id))
    );
}

// Discard recovery results for a replaced block without losing results for other slots.
// Incoming shreds in the same transaction must still be stored and schedule new recovery work.
#[test_case(false; "separate_insertion")]
#[test_case(true; "combined_insertion")]
fn test_stale_recovery_does_not_discard_current_batch(combined_insertion: bool) {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();
    let mut pinnable_slice = blockstore.new_pinnable_slice();
    let mut write_batch = blockstore.get_write_batch();
    let stale_slot = 1;
    let valid_slot = 2;
    let (stale_data, stale_coding) = setup_erasure_shreds(stale_slot, 0, 1);
    let (current_data, current_coding) = setup_erasure_shreds(stale_slot, 0, 1);
    let (valid_data, valid_coding) = setup_erasure_shreds(valid_slot, 0, 1);
    assert_ne!(
        stale_data[0].merkle_root().unwrap(),
        current_data[0].merkle_root().unwrap()
    );
    let genesis_config = create_genesis_config(2).genesis_config;
    let root_bank = Arc::new(Bank::new_for_tests(&genesis_config));
    let (retransmit_sender, retransmit_receiver) = new_test_retransmit_sender();
    let mut recovery_context = ShredRecoveryContext::new(root_bank, 0);
    blockstore
        .insert_shreds([stale_data[0].clone(), valid_data[0].clone()], false)
        .unwrap();
    let mut coding_shreds = stale_coding;
    coding_shreds.extend(valid_coding);
    let (_, recovery_tasks) = blockstore
        .insert_shreds_with_recovered(
            coding_shreds.into_iter().map(|shred| {
                (
                    shred,
                    /*is_repaired:*/ false,
                    BlockLocation::Original,
                    None,
                )
            }),
            &mut [],
            &new_dummy_retransmit_sender(),
            None, // stricter_shred_validation_from
            &mut pinnable_slice,
            &mut write_batch,
            &|_| {},
            &mut BlockstoreInsertionMetrics::default(),
        )
        .unwrap();

    assert_eq!(recovery_tasks.len(), 2);
    let mut recovered_batches = recovery_tasks
        .into_iter()
        .map(|task| {
            let mut batch = RecoveredShredBatch::new(task.erasure_set());
            assert!(blockstore.recover_shreds_from_task(task, &mut recovery_context, &mut batch,));
            batch
        })
        .collect::<Vec<_>>();
    let stale_erasure_set = stale_data[0].erasure_set();
    let valid_erasure_set = valid_data[0].erasure_set();
    let num_stale = recovered_batches
        .iter()
        .find(|batch| batch.erasure_set == stale_erasure_set)
        .unwrap()
        .data_shreds
        .len();
    let num_valid = recovered_batches
        .iter()
        .find(|batch| batch.erasure_set == valid_erasure_set)
        .unwrap()
        .data_shreds
        .len();

    // Replace the block after reconstruction but before recovered insertion.
    blockstore.clear_unconfirmed_slot(stale_slot);
    blockstore.insert_shreds(current_coding, false).unwrap();

    let mut metrics = BlockstoreInsertionMetrics::default();
    if combined_insertion {
        let incoming = current_data[0].clone();
        let (_, tasks) = blockstore
            .insert_shreds_with_recovered(
                [(incoming.clone(), false, BlockLocation::Original, None)],
                &mut recovered_batches,
                &retransmit_sender,
                None, // stricter_shred_validation_from
                &mut pinnable_slice,
                &mut write_batch,
                &|_| {},
                &mut metrics,
            )
            .unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].erasure_set(), incoming.erasure_set());
        assert_eq!(
            blockstore
                .get_data_shred(incoming.slot(), u64::from(incoming.index()))
                .unwrap()
                .unwrap(),
            incoming.payload().as_ref()
        );
    } else {
        let (_, tasks) = blockstore
            .insert_shreds_with_recovered(
                std::iter::empty(),
                &mut recovered_batches,
                &retransmit_sender,
                None, // stricter_shred_validation_from
                &mut pinnable_slice,
                &mut write_batch,
                &|_| {},
                &mut metrics,
            )
            .unwrap();
        assert!(tasks.is_empty());
    }
    assert_eq!(metrics.num_recovered, num_stale + num_valid);
    assert_eq!(metrics.num_recovered_stale, num_stale);
    assert_eq!(metrics.num_recovered_inserted, num_valid);
    drop(retransmit_sender);
    assert_eq!(
        retransmit_receiver
            .try_iter()
            .map(|batch| {
                assert!(batch.len() <= RETRANSMIT_SHRED_BATCH_SIZE);
                batch.len()
            })
            .sum::<usize>(),
        num_valid
    );
    for shred in stale_data.into_iter().skip(usize::from(combined_insertion)) {
        assert!(
            blockstore
                .get_data_shred(shred.slot(), u64::from(shred.index()))
                .unwrap()
                .is_none()
        );
    }
    for shred in valid_data {
        assert!(
            blockstore
                .get_data_shred(shred.slot(), u64::from(shred.index()))
                .unwrap()
                .is_some()
        );
    }
}

// Block-id repair in an Alternate location must not schedule recovery against the Original block.
// Its erasure metadata can exist even when this transaction has no Original index entry.
#[test]
fn test_skip_alt_recovery() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();
    let mut pinnable_slice = blockstore.new_pinnable_slice();
    let mut write_batch = blockstore.get_write_batch();

    let slot = 1;
    let (data_shreds, coding_shreds) = setup_erasure_shreds(slot, 0, 100);
    let data_shred = data_shreds[0].clone();
    let data_shred_index = u64::from(data_shred.index());

    // Insert a coding shred to create erasure metadata in the Original location.
    // Then insert a block-id repair shred for the same FEC set in an Alternate location.
    // This loads the erasure metadata without changing the Original index in this batch.
    blockstore
        .do_insert_shreds(
            std::iter::once((
                coding_shreds[0].clone(),
                /*is_repaired:*/ false,
                BlockLocation::Original,
                /*precomputed_merkle_root:*/ None,
            )),
            false, // is_trusted
            ShredRecoveryMode::Disabled,
            &mut pinnable_slice,
            &mut write_batch,
            &mut BlockstoreInsertionMetrics::default(),
        )
        .unwrap();

    let alternate_location = BlockLocation::Alternate {
        block_id: Hash::new_unique(),
    };
    let mut metrics = BlockstoreInsertionMetrics::default();

    let (_, recovery_tasks) = blockstore
        .insert_shreds_with_recovered(
            std::iter::once((
                data_shred,
                /*is_repaired:*/ true,
                alternate_location,
                /*precomputed_merkle_root:*/ None,
            )),
            &mut [],
            &new_dummy_retransmit_sender(),
            None, // stricter_shred_validation_from
            &mut pinnable_slice,
            &mut write_batch,
            &|_| {},
            &mut metrics,
        )
        .unwrap();

    assert!(recovery_tasks.is_empty());
    assert!(
        blockstore
            .get_index_from_location(slot, alternate_location)
            .unwrap()
            .unwrap()
            .data()
            .contains(data_shred_index)
    );
    assert!(
        blockstore
            .get_data_shred(slot, data_shred_index)
            .unwrap()
            .is_none()
    );
}

// Exercise the public insertion path without automatically running its worker.
fn insert_async_for_test(
    blockstore: &Blockstore,
    shreds: Vec<Shred>,
    recovered: &mut [RecoveredShredBatch],
) -> (
    Vec<CompletedDataSetInfo>,
    Vec<ShredRecoveryTask>,
    BlockstoreInsertionMetrics,
) {
    let mut metrics = BlockstoreInsertionMetrics::default();
    let (completed, tasks) = blockstore
        .insert_shreds_with_recovered(
            shreds
                .into_iter()
                .map(|shred| (shred, false, BlockLocation::Original, None)),
            recovered,
            &new_dummy_retransmit_sender(),
            Some(0),
            &mut blockstore.new_pinnable_slice(),
            &mut blockstore.get_write_batch(),
            &|_| {},
            &mut metrics,
        )
        .unwrap();
    (completed, tasks, metrics)
}

// Storing all data shreds must not allow replay before insertion applies a validation result.
// A failed check must mark the slot dead. Worker completion alone must not change replay eligibility.
// Test both new tasks and reloaded tasks so a reload cannot bypass required validation.
// Once a verdict is committed, the dead flag blocks a failed set, as with synchronous validation.
#[test_case(false, false; "valid")]
#[test_case(true, false; "invalid_parity")]
#[test_case(false, true; "retried_valid")]
#[test_case(true, true; "retried_invalid_parity")]
fn test_async_validation_gates_replay(invalid: bool, retry: bool) {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();
    let slot = 100;
    let (data, code) = setup_erasure_shreds(slot, 0, 1);
    assert_eq!(data.len(), DATA_SHREDS_PER_FEC_BLOCK);
    let mut shreds: Vec<_> = data.into_iter().chain(code).collect();
    if invalid {
        sign_with_invalid_parity_for_tests(
            &Keypair::new(),
            &mut shreds,
            0..CODING_SHREDS_PER_FEC_BLOCK,
        );
    }
    shreds.truncate(DATA_SHREDS_PER_FEC_BLOCK);
    let (completed, tasks, _) = insert_async_for_test(&blockstore, shreds, &mut []);
    assert!(!completed.is_empty());
    assert!(blockstore.meta(slot).unwrap().unwrap().is_full());
    assert!(
        !blockstore
            .meta(slot)
            .unwrap()
            .unwrap()
            .is_full_and_checked()
    );
    assert_eq!(
        blockstore
            .get_index(slot)
            .unwrap()
            .unwrap()
            .data()
            .num_shreds(),
        DATA_SHREDS_PER_FEC_BLOCK
    );
    assert!(!blockstore.is_dead(slot));
    assert_eq!(tasks.len(), 1);
    let mut context = ShredRecoveryContext::new(
        Arc::new(Bank::new_for_tests(
            &create_genesis_config(2).genesis_config,
        )),
        0,
    );
    let task = tasks.into_iter().next().unwrap();
    let erasure_set = task.erasure_set();
    assert!(
        blockstore
            .get_slot_component_views_with_shred_info(slot, 0, false)
            .unwrap()
            .0
            .is_empty()
    );
    let task = if retry {
        blockstore
            .prepare_shred_validation_retry(erasure_set)
            .unwrap()
            .unwrap()
    } else {
        task
    };
    let mut result = RecoveredShredBatch::new(task.erasure_set());
    assert!(blockstore.recover_shreds_from_task(task, &mut context, &mut result));
    // Only insertion can make entries available to replay or mark the slot dead.
    // Worker completion alone must not do either.
    assert!(blockstore.meta(slot).unwrap().unwrap().is_full());
    assert!(
        !blockstore
            .meta(slot)
            .unwrap()
            .unwrap()
            .is_full_and_checked()
    );
    assert!(!blockstore.is_dead(slot));
    let mut results = [result];
    let (completed, tasks, metrics) = insert_async_for_test(&blockstore, vec![], &mut results);
    assert!(results[0].has_validation_verdict());
    // Both verdicts finish validation. Failure blocks replay through the dead flag, not the bitmap.
    assert!(
        blockstore
            .meta(slot)
            .unwrap()
            .unwrap()
            .is_full_and_checked()
    );
    assert!(
        blockstore
            .prepare_shred_validation_retry(erasure_set)
            .unwrap()
            .is_none(),
    );
    assert!(
        blockstore
            .pending_shred_validation(Some(0))
            .unwrap()
            .is_empty()
    );
    assert!(completed.is_empty());
    if invalid {
        assert_matches!(
            blockstore.get_slot_component_views_with_shred_info(slot, 0, false),
            Err(BlockstoreError::DeadSlot)
        );
    } else {
        let (components, ranges, full) = blockstore
            .get_slot_component_views_with_shred_info(slot, 0, false)
            .unwrap();
        assert!(!components.is_empty());
        assert_eq!(ranges, vec![0..DATA_SHREDS_PER_FEC_BLOCK as u32]);
        assert!(full);
    }
    assert!(tasks.is_empty());
    assert!(blockstore.meta(slot).unwrap().unwrap().is_full());
    assert_eq!(blockstore.is_dead(slot), invalid);
    assert_eq!(metrics.num_fec_set_checks_failed, usize::from(invalid));
    assert_eq!(metrics.num_fec_set_checks_passed, usize::from(!invalid));
    verify_index_integrity(&blockstore, slot);
    if invalid {
        // Preserve synchronous validation's revival behavior: clearing the dead flag allows replay without
        // repeating the FEC check. Keeping a failed verdict across revival is a separate change.
        blockstore.remove_dead_slot(slot).unwrap();
        let (components, ranges, full) = blockstore
            .get_slot_component_views_with_shred_info(slot, 0, false)
            .unwrap();
        assert!(!components.is_empty());
        assert_eq!(ranges, vec![0..DATA_SHREDS_PER_FEC_BLOCK as u32]);
        assert!(full);
    }
}

// Rejecting a conflicting shred must not kill a complete, valid slot while validation is pending.
// Cover completeness in the current batch and in stored metadata.
#[test_case(true; "conflict_in_completion_batch")]
#[test_case(false; "conflict_before_verdict")]
fn test_async_validation_complete_slot_rejects_conflict(same_batch: bool) {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();
    let slot = 100;
    let (mut data, _, leader) =
        setup_erasure_shreds_with_index_and_chained_merkle_and_last_in_slot_and_keypair(
            slot,
            0,
            1,
            0,
            Hash::new_unique(),
            true,
        );
    let (_, mut conflicting_code) = setup_erasure_shreds(slot, 0, 1);
    let mut conflict = conflicting_code.pop().unwrap();
    // Both versions are signed by the same leader, so signature filtering cannot reject the conflict.
    conflict.sign(&leader);
    assert!(data[0].verify(&leader.pubkey()));
    assert!(conflict.verify(&leader.pubkey()));
    assert_ne!(
        data[0].merkle_root().unwrap(),
        conflict.merkle_root().unwrap()
    );
    if same_batch {
        data.push(conflict.clone());
    }
    let (_, tasks, metrics) = insert_async_for_test(&blockstore, data, &mut []);
    assert_eq!(metrics.num_coding_shreds_invalid, usize::from(same_batch));
    assert!(blockstore.meta(slot).unwrap().unwrap().is_full());
    assert!(!blockstore.is_dead(slot));
    assert_eq!(tasks.len(), 1);
    let mut context = ShredRecoveryContext::new(
        Arc::new(Bank::new_for_tests(
            &create_genesis_config(2).genesis_config,
        )),
        0,
    );
    let task = tasks.into_iter().next().unwrap();
    let mut result = RecoveredShredBatch::new(task.erasure_set());
    assert!(blockstore.recover_shreds_from_task(task, &mut context, &mut result));
    assert!(matches!(
        result.fec_set_check,
        Some(FecSetCheckResult::Passed)
    ));
    if !same_batch {
        let (_, _, metrics) = insert_async_for_test(&blockstore, vec![conflict], &mut []);
        assert_eq!(metrics.num_coding_shreds_invalid, 1);
        assert!(!blockstore.is_dead(slot));
    }
    insert_async_for_test(&blockstore, vec![], &mut [result]);
    let (components, _, full) = blockstore
        .get_slot_component_views_with_shred_info(slot, 0, false)
        .unwrap();
    assert!(!components.is_empty());
    assert!(full);
    assert!(!blockstore.is_dead(slot));
}

// Replay can mark a slot dead because its parent is wrong, then revive it without replacing shreds.
// Validation must finish for shreds received while dead, including after a restart loses the task.
// A successful verdict must not revive the slot itself; replay or repair must clear the dead flag.
#[test_case(false; "queued_task")]
#[test_case(true; "restart_while_dead")]
fn test_async_validation_survives_dead_slot(restart: bool) {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();
    let slot = 100;
    let (mut data, _) = setup_erasure_shreds(slot, 0, 1);
    let erasure_set = data[0].erasure_set();
    let remaining = data.split_off(1);
    let (_, tasks, _) = insert_async_for_test(&blockstore, data, &mut []);
    assert!(tasks.is_empty());
    blockstore.set_dead_slot(slot).unwrap();
    let (_, tasks, _) = insert_async_for_test(&blockstore, remaining, &mut []);
    assert_eq!(tasks.len(), 1);
    assert!(tasks[0].requires_validation());
    assert!(blockstore.meta(slot).unwrap().unwrap().is_full());
    assert!(
        !blockstore
            .meta(slot)
            .unwrap()
            .unwrap()
            .is_full_and_checked()
    );
    let (blockstore, task) = if restart {
        drop(tasks);
        drop(blockstore);
        let blockstore = Blockstore::open(ledger_path.path()).unwrap();
        assert!(blockstore.is_dead(slot));
        assert_eq!(
            blockstore.pending_shred_validation(Some(0)).unwrap(),
            std::collections::BTreeSet::from([erasure_set]),
        );
        let task = blockstore
            .prepare_shred_validation_retry(erasure_set)
            .unwrap()
            .unwrap();
        (blockstore, task)
    } else {
        (blockstore, tasks.into_iter().next().unwrap())
    };
    let mut context = ShredRecoveryContext::new(
        Arc::new(Bank::new_for_tests(
            &create_genesis_config(2).genesis_config,
        )),
        0,
    );
    let mut result = RecoveredShredBatch::new(erasure_set);
    assert!(blockstore.recover_shreds_from_task(task, &mut context, &mut result));
    let (_, _, metrics) = insert_async_for_test(&blockstore, vec![], &mut [result]);
    assert_eq!(metrics.num_fec_set_checks_passed, 1);
    assert!(
        blockstore
            .meta(slot)
            .unwrap()
            .unwrap()
            .is_full_and_checked()
    );
    assert_matches!(
        blockstore.get_slot_component_views_with_shred_info(slot, 0, false),
        Err(BlockstoreError::DeadSlot)
    );
    // Revival must expose the validated data without another shred arrival or validation retry.
    blockstore.remove_dead_slot(slot).unwrap();
    let (components, _, full) = blockstore
        .get_slot_component_views_with_shred_info(slot, 0, false)
        .unwrap();
    assert!(!components.is_empty());
    assert!(full);
}

// A crash after worker completion must leave replay blocked until a new task validates the stored data.
// After insertion commits the result, another restart must preserve replay eligibility.
#[test]
fn test_async_validation_resumes_after_restart() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let slot = 100;
    let (data, _) = setup_erasure_shreds(slot, 0, 1);
    let mut context = ShredRecoveryContext::new(
        Arc::new(Bank::new_for_tests(
            &create_genesis_config(2).genesis_config,
        )),
        0,
    );
    {
        let blockstore = Blockstore::open(ledger_path.path()).unwrap();
        let (_, tasks, _) = insert_async_for_test(&blockstore, data, &mut []);
        assert_eq!(tasks.len(), 1);
        for task in tasks {
            let mut result = RecoveredShredBatch::new(task.erasure_set());
            assert!(blockstore.recover_shreds_from_task(task, &mut context, &mut result));
            // Simulate a crash after validation but before insertion commits the result.
            drop(result);
        }
        assert!(blockstore.meta(slot).unwrap().unwrap().is_full());
        assert!(
            !blockstore
                .meta(slot)
                .unwrap()
                .unwrap()
                .is_full_and_checked()
        );
        assert_eq!(
            blockstore
                .get_index(slot)
                .unwrap()
                .unwrap()
                .data()
                .num_shreds(),
            DATA_SHREDS_PER_FEC_BLOCK
        );
    }
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();
    assert!(
        blockstore
            .get_slot_component_views_with_shred_info(slot, 0, false)
            .unwrap()
            .0
            .is_empty()
    );
    let pending = blockstore.pending_shred_validation(Some(0)).unwrap();
    assert_eq!(pending.len(), 1);
    let task = blockstore
        .prepare_shred_validation_retry(*pending.first().unwrap())
        .unwrap()
        .unwrap();
    let mut result = RecoveredShredBatch::new(task.erasure_set());
    assert!(blockstore.recover_shreds_from_task(task, &mut context, &mut result));
    insert_async_for_test(&blockstore, vec![], &mut [result]);
    assert!(blockstore.meta(slot).unwrap().unwrap().is_full());
    assert!(!blockstore.is_dead(slot));
    verify_index_integrity(&blockstore, slot);
    drop(blockstore);
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();
    assert!(
        blockstore
            .pending_shred_validation(Some(0))
            .unwrap()
            .is_empty()
    );
    assert!(
        blockstore
            .get_slot_component_views_with_shred_info(slot, 0, false)
            .unwrap()
            .2
    );
}

// An old success must not validate a replacement block; an old failure must not mark it dead.
// A later block replacement must also clear validation bits from the previous block.
#[test_case(false; "stale_success")]
#[test_case(true; "stale_failure")]
fn test_async_validation_stale_verdict_cannot_affect_replacement(invalid: bool) {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();
    let slot = 100;
    let (data, code) = setup_erasure_shreds(slot, 0, 1);
    let mut shreds: Vec<_> = data.into_iter().chain(code).collect();
    if invalid {
        sign_with_invalid_parity_for_tests(
            &Keypair::new(),
            &mut shreds,
            0..CODING_SHREDS_PER_FEC_BLOCK,
        );
    }
    shreds.truncate(DATA_SHREDS_PER_FEC_BLOCK);
    let (_, tasks, _) = insert_async_for_test(&blockstore, shreds, &mut []);
    let mut context = ShredRecoveryContext::new(
        Arc::new(Bank::new_for_tests(
            &create_genesis_config(2).genesis_config,
        )),
        0,
    );
    let task = tasks.into_iter().next().unwrap();
    let mut stale = RecoveredShredBatch::new(task.erasure_set());
    assert!(blockstore.recover_shreds_from_task(task, &mut context, &mut stale));
    blockstore.clear_unconfirmed_slot(slot);
    let (data, _) = setup_erasure_shreds(slot, 0, 1);
    let (_, tasks, _) = insert_async_for_test(&blockstore, data, &mut []);
    let mut stale_results = [stale];
    let (_, _, metrics) = insert_async_for_test(&blockstore, vec![], &mut stale_results);
    assert!(!stale_results[0].has_validation_verdict());
    assert_eq!(metrics.num_fec_set_checks_failed, 0);
    assert_eq!(metrics.num_fec_set_checks_passed, 0);
    assert!(!blockstore.is_dead(slot));
    assert!(blockstore.meta(slot).unwrap().unwrap().is_full());
    assert!(
        !blockstore
            .meta(slot)
            .unwrap()
            .unwrap()
            .is_full_and_checked()
    );
    let task = tasks.into_iter().next().unwrap();
    let mut current = RecoveredShredBatch::new(task.erasure_set());
    assert!(blockstore.recover_shreds_from_task(task, &mut context, &mut current));
    insert_async_for_test(&blockstore, vec![], &mut [current]);
    assert!(blockstore.meta(slot).unwrap().unwrap().is_full());
    assert!(!blockstore.is_dead(slot));
    assert!(
        blockstore
            .meta(slot)
            .unwrap()
            .unwrap()
            .is_full_and_checked()
    );
    blockstore.clear_unconfirmed_slot(slot);
    let (data, _) = setup_erasure_shreds(slot, 0, 1);
    insert_async_for_test(&blockstore, data, &mut []);
    assert!(
        !blockstore
            .meta(slot)
            .unwrap()
            .unwrap()
            .is_full_and_checked()
    );
    assert!(
        blockstore
            .get_slot_component_views_with_shred_info(slot, 0, false)
            .unwrap()
            .0
            .is_empty()
    );
}

// Reordered validation results must not let replay skip an earlier FEC set that still needs validation.
// Check replay from both the slot start and the UpdateParent marker, and preserve the new parent.
// Vary whether marker shreds arrive before or after the rest of their FEC sets.
#[test_matrix([false, true], [[4, 2, 3, 0, 1], [1, 3, 4, 2, 0]])]
fn test_async_validation_shuffled_update_parent(marker_last: bool, result_order: [usize; 5]) {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();
    let slot = 104;
    let original_parent = 103;
    let updated_parent = 100;
    let updated_parent_id = BlockId::new_unique();
    let fec_size = DATA_SHREDS_PER_FEC_BLOCK as u32;
    let fec_sets = [
        create_block_header_shreds(slot, original_parent, BlockId::new_unique()),
        create_entry_batch_shreds(
            slot,
            original_parent,
            make_slot_entries_with_transactions(1),
            fec_size,
            false,
        ),
        create_update_parent_shreds_with_shred_parent(
            slot,
            original_parent,
            updated_parent,
            updated_parent_id,
            2 * fec_size,
            false,
        ),
        create_entry_batch_shreds(
            slot,
            original_parent,
            make_slot_entries_with_transactions(2),
            3 * fec_size,
            false,
        ),
        create_block_footer_shreds(slot, original_parent, 4 * fec_size),
    ]
    .map(data_shreds);
    assert!(
        fec_sets
            .iter()
            .all(|shreds| shreds.len() == DATA_SHREDS_PER_FEC_BLOCK)
    );

    // Mix shreds from different FEC sets. Send either the marker or the last shred last.
    let mut incoming = Vec::new();
    for offset in 0..DATA_SHREDS_PER_FEC_BLOCK {
        let offset = if marker_last {
            (offset + 1) % DATA_SHREDS_PER_FEC_BLOCK
        } else {
            offset
        };
        for fec in [4, 2, 0, 3, 1] {
            incoming.push(fec_sets[fec][offset].clone());
        }
    }
    let (completed, tasks, _) = insert_async_for_test(&blockstore, incoming, &mut []);
    assert!(!completed.is_empty());
    assert_eq!(tasks.len(), fec_sets.len());
    assert_eq!(
        blockstore
            .get_index(slot)
            .unwrap()
            .unwrap()
            .data()
            .num_shreds(),
        5 * DATA_SHREDS_PER_FEC_BLOCK
    );
    let mut context = ShredRecoveryContext::new(
        Arc::new(Bank::new_for_tests(
            &create_genesis_config(2).genesis_config,
        )),
        0,
    );
    let mut results = BTreeMap::new();
    for task in tasks {
        let fec = (task.erasure_set().fec_set_index() / fec_size) as usize;
        let mut result = RecoveredShredBatch::new(task.erasure_set());
        assert!(blockstore.recover_shreds_from_task(task, &mut context, &mut result));
        results.insert(fec, result);
    }
    assert!(
        blockstore
            .get_slot_components_with_shred_info(slot, 0, false)
            .unwrap()
            .0
            .is_empty()
    );
    assert!(blockstore.meta(slot).unwrap().unwrap().is_full());
    assert!(
        !blockstore
            .meta(slot)
            .unwrap()
            .unwrap()
            .is_full_and_checked()
    );

    let mut validated = [false; 5];
    for fec in result_order {
        let (_, tasks, metrics) =
            insert_async_for_test(&blockstore, vec![], &mut [results.remove(&fec).unwrap()]);
        assert!(tasks.is_empty());
        assert_eq!(metrics.num_fec_set_checks_passed, 1);
        assert_eq!(metrics.num_fec_set_checks_failed, 0);
        validated[fec] = true;
        let prefix = validated.iter().take_while(|&&valid| valid).count();
        // Start replay at the UpdateParent marker after validating the later FEC sets.
        // Replay must still wait for validation of the earlier FEC sets.
        for start in [0, 2] {
            let (components, ranges, full) = blockstore
                .get_slot_components_with_shred_info(slot, (start * fec_size) as u64, false)
                .unwrap();
            let expected: Vec<_> = (start..prefix as u32)
                .map(|fec| fec * fec_size..(fec + 1) * fec_size)
                .collect();
            assert_eq!(ranges, expected);
            assert_eq!(components.len(), expected.len());
            assert_eq!(full, prefix == fec_sets.len());
        }
        assert_eq!(
            blockstore
                .meta(slot)
                .unwrap()
                .unwrap()
                .is_full_and_checked(),
            prefix == fec_sets.len()
        );
        assert!(!blockstore.is_dead(slot));
    }
    let parent = blockstore
        .get_parent_info(slot, BlockLocation::Original)
        .unwrap()
        .unwrap();
    assert_eq!(parent.parent_slot, updated_parent);
    assert_eq!(parent.parent_block_id, updated_parent_id.to_hash());
    assert_eq!(parent.replay_fec_set_index, 2 * fec_size);
    verify_next_slots(&blockstore, original_parent, &[]);
    verify_next_slots(&blockstore, updated_parent, &[slot]);
    verify_index_integrity(&blockstore, slot);
}

// A newer root bank must not bypass validation for a queued slot that is still above the root.
// Refresh the worker context before processing both valid data and data with invalid parity.
#[test_case(false; "valid")]
#[test_case(true; "invalid_parity")]
fn test_async_validation_root_advances_while_queued(invalid: bool) {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();
    let slot = 100;
    let new_root = 98;
    let (data, code) = setup_erasure_shreds(slot, slot - 1, 1);
    let mut shreds: Vec<_> = data.into_iter().chain(code).collect();
    if invalid {
        sign_with_invalid_parity_for_tests(
            &Keypair::new(),
            &mut shreds,
            0..CODING_SHREDS_PER_FEC_BLOCK,
        );
    }
    shreds.truncate(DATA_SHREDS_PER_FEC_BLOCK);
    let probe = shreds[0].clone();
    let root = Arc::new(Bank::new_for_tests(
        &create_genesis_config(2).genesis_config,
    ));
    let mut context = ShredRecoveryContext::new(root.clone(), 0);
    assert!(!context.should_discard_shred(&probe));
    assert!(context.is_stricter_shred_validation_active(slot));
    let (completed, tasks, _) = insert_async_for_test(&blockstore, shreds, &mut []);
    assert!(!completed.is_empty());
    assert_eq!(tasks.len(), 1);

    let mut advanced_root = Bank::new_from_parent(root, SlotLeader::default(), new_root);
    // Exercise the real refresh path without waiting for its periodic timer.
    advanced_root.ns_per_slot = 0;
    context.maybe_update(Arc::new(advanced_root));
    blockstore.set_roots(std::iter::once(&new_root)).unwrap();
    assert!(!context.should_discard_shred(&probe));
    assert!(context.is_stricter_shred_validation_active(slot));

    let task = tasks.into_iter().next().unwrap();
    assert!(
        blockstore
            .prepare_shred_validation_retry(task.erasure_set())
            .unwrap()
            .is_some()
    );
    let mut result = RecoveredShredBatch::new(task.erasure_set());
    assert!(blockstore.recover_shreds_from_task(task, &mut context, &mut result));
    assert!(blockstore.meta(slot).unwrap().unwrap().is_full());
    assert!(
        !blockstore
            .meta(slot)
            .unwrap()
            .unwrap()
            .is_full_and_checked()
    );
    assert!(!blockstore.is_dead(slot));
    let (completed, tasks, metrics) = insert_async_for_test(&blockstore, vec![], &mut [result]);
    assert!(tasks.is_empty());
    assert!(completed.is_empty());
    assert!(blockstore.meta(slot).unwrap().unwrap().is_full());
    assert_eq!(blockstore.is_dead(slot), invalid);
    assert_eq!(metrics.num_fec_set_checks_passed, usize::from(!invalid));
    assert_eq!(metrics.num_fec_set_checks_failed, usize::from(invalid));
    verify_index_integrity(&blockstore, slot);
}

// One completed data range can span several FEC sets. Replay must wait for all their checks.
// A write that only changes validation must also notify replay, even when no new shreds arrive.
#[test]
fn test_async_validation_gates_multi_fec_data_range_and_signals_replay() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();
    let slot = 100;
    let shreds = data_shreds(create_entry_batch_shreds(
        slot,
        0,
        make_slot_entries_with_transactions(500),
        0,
        true,
    ));
    let num_fec = shreds.len() / DATA_SHREDS_PER_FEC_BLOCK;
    assert!(num_fec > 1);
    assert_eq!(
        shreds.iter().filter(|shred| shred.data_complete()).count(),
        1
    );
    let (_, tasks, _) = insert_async_for_test(&blockstore, shreds, &mut []);
    assert_eq!(tasks.len(), num_fec);
    let (signal_sender, signal_receiver) = crossbeam_channel::bounded(100);
    blockstore.set_shred_progress_signal(signal_sender);
    let mut context = ShredRecoveryContext::new(
        Arc::new(Bank::new_for_tests(
            &create_genesis_config(2).genesis_config,
        )),
        0,
    );
    let last = tasks.len() - 1;
    for (i, task) in tasks.into_iter().enumerate() {
        assert!(
            blockstore
                .get_slot_component_views_with_shred_info(slot, 0, false)
                .unwrap()
                .0
                .is_empty()
        );
        let mut batch = RecoveredShredBatch::new(task.erasure_set());
        assert!(blockstore.recover_shreds_from_task(task, &mut context, &mut batch));
        insert_async_for_test(&blockstore, vec![], &mut [batch]);
        assert!(
            signal_receiver.try_recv().is_ok(),
            "validation-only commit must wake replay"
        );
        let (components, ranges, full) = blockstore
            .get_slot_component_views_with_shred_info(slot, 0, false)
            .unwrap();
        assert_eq!(components.len(), usize::from(i == last));
        assert_eq!(ranges.len(), usize::from(i == last));
        assert_eq!(full, i == last);
    }
}

// A clear bitmap bit before feature activation must not become a required check after restart.
// Coding-only FEC sets expose this case because no data insertion sets their exemption bit.
// Startup must also skip rooted slots and do no validation discovery when the feature is inactive.
#[test]
fn test_pending_validation_respects_activation_after_restart() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let first_validation_slot = 100;
    let fec_set_index = DATA_SHREDS_PER_FEC_BLOCK as u32;
    {
        let blockstore = Blockstore::open(ledger_path.path()).unwrap();
        for slot in [99, 100, 101] {
            let (mut data, _) = setup_erasure_shreds(slot, 0, 1);
            let (_, code) = setup_erasure_shreds_with_index_and_chained_merkle(
                slot,
                0,
                1,
                fec_set_index,
                data[0].merkle_root().unwrap(),
            );
            // One data shred creates SlotMeta but is not enough to recover the first FEC set.
            // The second set has enough coding shreds for recovery, but no data shreds.
            // Before activation, data insertion sets the bit without validation.
            // No data arrived here, so the bit stays clear.
            data.truncate(1);
            data.extend(code);
            let (_, tasks) = blockstore
                .insert_shreds_with_recovered(
                    data.into_iter()
                        .map(|shred| (shred, false, BlockLocation::Original, None)),
                    &mut [],
                    &new_dummy_retransmit_sender(),
                    Some(first_validation_slot),
                    &mut blockstore.new_pinnable_slice(),
                    &mut blockstore.get_write_batch(),
                    &|_| panic!("unexpected duplicate proof"),
                    &mut BlockstoreInsertionMetrics::default(),
                )
                .unwrap();
            assert_eq!(tasks.len(), 1);
            assert_eq!(
                tasks[0].erasure_set(),
                ErasureSetId::new(slot, fec_set_index)
            );
            assert_eq!(
                tasks[0].requires_validation(),
                slot >= first_validation_slot
            );
            assert!(
                !blockstore
                    .meta(slot)
                    .unwrap()
                    .unwrap()
                    .fec_validation
                    .contains(fec_set_index)
            );
            // Drop the tasks to simulate a restart before their results reach blockstore.
        }
    }
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();
    assert!(
        blockstore
            .pending_shred_validation(None)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        blockstore
            .pending_shred_validation(Some(first_validation_slot))
            .unwrap(),
        std::collections::BTreeSet::from([
            ErasureSetId::new(100, fec_set_index),
            ErasureSetId::new(101, fec_set_index),
        ])
    );
    blockstore.set_roots(std::iter::once(&100)).unwrap();
    assert_eq!(
        blockstore
            .pending_shred_validation(Some(first_validation_slot))
            .unwrap(),
        std::collections::BTreeSet::from([ErasureSetId::new(101, fec_set_index)])
    );
}

// Restart must find and recover a slot with only coding shreds and no data shreds.
// This requires persisted slot metadata even before recovered data supplies the parent.
#[test]
fn test_async_validation_coding_only_restart() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let slot = 100;
    {
        let blockstore = Blockstore::open(ledger_path.path()).unwrap();
        let (_, code) = setup_erasure_shreds(slot, 0, 1);
        let (_, tasks, _) = insert_async_for_test(&blockstore, code, &mut []);
        assert_eq!(tasks.len(), 1);
        assert_eq!(
            blockstore
                .get_index(slot)
                .unwrap()
                .unwrap()
                .data()
                .num_shreds(),
            0
        );
    }
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();
    let pending = blockstore.pending_shred_validation(Some(0)).unwrap();
    assert_eq!(pending.len(), 1);
    let task = blockstore
        .prepare_shred_validation_retry(*pending.first().unwrap())
        .unwrap()
        .unwrap();
    let mut batch = RecoveredShredBatch::new(task.erasure_set());
    let mut context = ShredRecoveryContext::new(
        Arc::new(Bank::new_for_tests(
            &create_genesis_config(2).genesis_config,
        )),
        0,
    );
    assert!(blockstore.recover_shreds_from_task(task, &mut context, &mut batch));
    insert_async_for_test(&blockstore, vec![], &mut [batch]);
    assert!(
        blockstore
            .get_slot_component_views_with_shred_info(slot, 0, false)
            .unwrap()
            .2
    );
}

// New coding shreds must clear the old record's default validation bit before recovery runs.
// The earlier data range must stay replayable while the new FEC set waits for validation.
#[test]
fn test_async_validation_extends_legacy_slot_from_coding_shreds() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();
    let slot = 100;
    let first = data_shreds(create_entry_batch_shreds(
        slot,
        0,
        make_slot_entries_with_transactions(1),
        0,
        false,
    ));
    assert_eq!(first.len(), DATA_SHREDS_PER_FEC_BLOCK);
    blockstore.insert_shreds(first, false).unwrap();
    // Store the old SlotMeta layout without the validation bitmap.
    let meta = blockstore.meta(slot).unwrap().unwrap();
    let mut bytes = wincode::serialize(&meta).unwrap();
    bytes.truncate(bytes.len() - wincode::serialize(&meta.fec_validation).unwrap().len());
    blockstore.meta_cf.put_bytes(slot, &bytes).unwrap();
    assert!(
        blockstore
            .meta(slot)
            .unwrap()
            .unwrap()
            .fec_validation
            .contains(DATA_SHREDS_PER_FEC_BLOCK as u32)
    );
    let second = create_entry_batch_shreds(
        slot,
        0,
        make_slot_entries_with_transactions(1),
        DATA_SHREDS_PER_FEC_BLOCK as u32,
        true,
    );
    let incoming = second.into_iter().filter(Shred::is_code).collect();
    let (_, tasks, _) = insert_async_for_test(&blockstore, incoming, &mut []);
    assert_eq!(tasks.len(), 1);
    // Missing data alone blocks replay here. Check the bit too, so a lost task remains discoverable.
    assert!(
        !blockstore
            .meta(slot)
            .unwrap()
            .unwrap()
            .fec_validation
            .contains(DATA_SHREDS_PER_FEC_BLOCK as u32)
    );
    let (components, ranges, full) = blockstore
        .get_slot_component_views_with_shred_info(slot, 0, false)
        .unwrap();
    assert_eq!(components.len(), 1);
    assert_eq!(ranges, vec![0..DATA_SHREDS_PER_FEC_BLOCK as u32]);
    assert!(!full);
    let mut context = ShredRecoveryContext::new(
        Arc::new(Bank::new_for_tests(
            &create_genesis_config(2).genesis_config,
        )),
        0,
    );
    let task = tasks.into_iter().next().unwrap();
    let mut result = RecoveredShredBatch::new(task.erasure_set());
    assert!(blockstore.recover_shreds_from_task(task, &mut context, &mut result));
    insert_async_for_test(&blockstore, vec![], &mut [result]);
    assert!(
        blockstore
            .get_slot_component_views_with_shred_info(slot, 0, false)
            .unwrap()
            .2
    );
}

// Completing an old FEC set must clear its default validation bit in the same write as the new shreds.
// The cleared bit must survive restart so missing tasks cannot expose unchecked data to replay.
// Test both a set with some stored data and a set with no earlier shreds.
#[test_case(false; "previously_absent_fec_set")]
#[test_case(true; "previously_incomplete_fec_set")]
fn test_legacy_fec_requires_validation_after_completion(incomplete: bool) {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let mut blockstore = Blockstore::open(ledger_path.path()).unwrap();
    let slot = 100;
    let width = DATA_SHREDS_PER_FEC_BLOCK as u32;
    let mut stored = data_shreds(create_entry_batch_shreds(
        slot,
        0,
        make_slot_entries_with_transactions(1),
        0,
        false,
    ));
    let mut incoming = data_shreds(create_entry_batch_shreds(
        slot,
        0,
        make_slot_entries_with_transactions(1),
        width,
        true,
    ));
    assert_eq!(stored.len(), width as usize);
    assert_eq!(incoming.len(), width as usize);
    if incomplete {
        stored.extend(incoming.drain(..width as usize - 1));
    }
    blockstore.insert_shreds(stored, false).unwrap();
    let meta = blockstore.meta(slot).unwrap().unwrap();
    let mut bytes = wincode::serialize(&meta).unwrap();
    bytes.truncate(bytes.len() - wincode::serialize(&meta.fec_validation).unwrap().len());
    blockstore.meta_cf.put_bytes(slot, &bytes).unwrap();
    assert!(
        blockstore
            .meta(slot)
            .unwrap()
            .unwrap()
            .fec_validation
            .contains(width)
    );

    let (_, tasks, _) = insert_async_for_test(&blockstore, incoming, &mut []);
    assert_eq!(tasks.len(), 1);
    let meta = blockstore.meta(slot).unwrap().unwrap();
    assert!(meta.is_full());
    assert!(meta.fec_validation.contains(0));
    assert!(!meta.fec_validation.contains(width));
    assert!(meta.fec_validation.contains(2 * width));
    let (_, ranges, full) = blockstore
        .get_slot_component_views_with_shred_info(slot, 0, false)
        .unwrap();
    assert_eq!(ranges, vec![0..width]);
    assert!(!full);

    let mut context = ShredRecoveryContext::new(
        Arc::new(Bank::new_for_tests(
            &create_genesis_config(2).genesis_config,
        )),
        0,
    );
    // Lose the task, then reopen the ledger. The cleared bit must survive the restart.
    drop(tasks);
    drop(blockstore);
    blockstore = Blockstore::open(ledger_path.path()).unwrap();
    let erasure_set = ErasureSetId::new(slot, width);
    assert_eq!(
        blockstore.pending_shred_validation(Some(0)).unwrap(),
        std::collections::BTreeSet::from([erasure_set])
    );
    let (_, ranges, full) = blockstore
        .get_slot_component_views_with_shred_info(slot, u64::from(width), false)
        .unwrap();
    assert!(ranges.is_empty());
    assert!(!full);
    assert_eq!(
        blockstore
            .get_index(slot)
            .unwrap()
            .unwrap()
            .data()
            .num_shreds(),
        2 * width as usize
    );
    let retry = blockstore
        .prepare_shred_validation_retry(erasure_set)
        .unwrap()
        .unwrap();
    let mut result = RecoveredShredBatch::new(erasure_set);
    assert!(blockstore.recover_shreds_from_task(retry, &mut context, &mut result));
    insert_async_for_test(&blockstore, vec![], &mut [result]);
    let (_, ranges, full) = blockstore
        .get_slot_component_views_with_shred_info(slot, 0, false)
        .unwrap();
    assert_eq!(ranges, vec![0..width, width..2 * width]);
    assert!(full);
    assert!(
        blockstore
            .pending_shred_validation(Some(0))
            .unwrap()
            .is_empty()
    );
    assert!(!blockstore.is_dead(slot));
}

/// Blockstore which runs shred recovery on insert and returns the metrics of
/// each inserted batch.
struct RecoveryTestBlockstore {
    blockstore: Blockstore,
    shred_recovery_context: ShredRecoveryContext,
}

impl RecoveryTestBlockstore {
    fn new(ledger_path: &Path) -> Self {
        let genesis_config = create_genesis_config(2).genesis_config;
        let root_bank = Arc::new(Bank::new_for_tests(&genesis_config));
        let shred_version = 0;
        Self {
            blockstore: Blockstore::open(ledger_path).unwrap(),
            shred_recovery_context: ShredRecoveryContext::new(root_bank, shred_version),
        }
    }

    fn insert(
        &mut self,
        shreds: Vec<Shred>,
        location: BlockLocation,
    ) -> BlockstoreInsertionMetrics {
        let is_repaired = false;
        let mut metrics = BlockstoreInsertionMetrics::default();
        let precomputed_merkle_root = None; // gets computed on demand
        let shreds = shreds
            .into_iter()
            .map(|shred| (shred, is_repaired, location, precomputed_merkle_root));
        let sender = new_dummy_retransmit_sender();
        let mut pinnable = self.blockstore.new_pinnable_slice();
        let mut write_batch = self.blockstore.get_write_batch();
        let (_, tasks) = self
            .blockstore
            .insert_shreds_with_recovered(
                shreds,
                &mut [],
                &sender,
                self.shred_recovery_context.stricter_shred_validation_from(),
                &mut pinnable,
                &mut write_batch,
                &|_| {},
                &mut metrics,
            )
            .unwrap();
        let mut recovered: Vec<_> = tasks
            .into_iter()
            .filter_map(|task| {
                let mut batch = RecoveredShredBatch::new(task.erasure_set());
                self.blockstore
                    .recover_shreds_from_task(task, &mut self.shred_recovery_context, &mut batch)
                    .then_some(batch)
            })
            .collect();
        self.blockstore
            .insert_shreds_with_recovered(
                std::iter::empty(),
                &mut recovered,
                &sender,
                self.shred_recovery_context.stricter_shred_validation_from(),
                &mut pinnable,
                &mut write_batch,
                &|_| {},
                &mut metrics,
            )
            .unwrap();
        metrics
    }
}

impl Deref for RecoveryTestBlockstore {
    type Target = Blockstore;

    fn deref(&self) -> &Blockstore {
        &self.blockstore
    }
}

/// An erasure set is checked for SIMD-0504 conformance in the batch which brings it to the
/// rebuild threshold, whether it holds data shreds only, a mix of data and coding
/// shreds, or arrives complete in a single batch.
#[test]
fn test_fec_set_check_on_rebuild_threshold() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let mut blockstore = RecoveryTestBlockstore::new(ledger_path.path());
    let original = BlockLocation::Original;
    let num_entries = 100;

    let slot = 1;
    let parent_slot = 0;
    let (data_shreds, coding_shreds) = setup_erasure_shreds(slot, parent_slot, num_entries);
    let fec_set = |shreds: &[Shred], fec_set_index| -> Vec<Shred> {
        shreds
            .iter()
            .filter(|shred| shred.fec_set_index() == fec_set_index)
            .cloned()
            .collect()
    };

    // Data shreds only: checked once all data shreds are received, no data shreds to recover. The
    // recovered coding shreds are retransmitted.
    let mut data = fec_set(&data_shreds, 0);
    let code = fec_set(&coding_shreds, 0);
    let last_data_shred = data.pop().unwrap();
    let metrics = blockstore.insert(data, original);
    assert_eq!(metrics.num_fec_set_checks_passed, 0);
    let metrics = blockstore.insert(vec![last_data_shred.clone()], original);
    assert_eq!(metrics.num_fec_set_checks_passed, 1);
    assert_eq!(metrics.num_recovered_data_shreds, 0);
    assert_eq!(
        metrics.num_recovered_coding_shreds,
        CODING_SHREDS_PER_FEC_BLOCK
    );
    assert_eq!(metrics.num_recovered_retransmit_batches, 1);
    // Shreds which already exist and shreds inserted into the Alternate
    // columns do not count as inserted, so they do not trigger another check.
    let metrics = blockstore.insert(vec![last_data_shred], original);
    assert_eq!(metrics.num_fec_set_checks_passed, 0);
    let alternate = BlockLocation::Alternate {
        block_id: Hash::new_unique(),
    };
    let metrics = blockstore.insert(fec_set(&data_shreds, 0), alternate);
    assert_eq!(metrics.num_inserted, DATA_SHREDS_PER_FEC_BLOCK as u64);
    assert_eq!(metrics.num_fec_set_checks_passed, 0);
    // Shreds received after the threshold do not trigger another check.
    let metrics = blockstore.insert(code, original);
    assert_eq!(metrics.num_fec_set_checks_passed, 0);
    assert_eq!(metrics.num_fec_set_checks_failed, 0);
    assert_eq!(metrics.num_fec_set_checks_rebuild_failed, 0);

    verify_index_integrity(&blockstore, slot);

    // Mixed data and coding shreds: checked and recovered from the same rebuilt erasure batch.
    let slot = 2;
    let parent_slot = 1;
    let (data_shreds, coding_shreds) = setup_erasure_shreds(slot, parent_slot, num_entries);
    let data = fec_set(&data_shreds, 0);
    let mut code = fec_set(&coding_shreds, 0);
    code.truncate(DATA_SHREDS_PER_FEC_BLOCK - 1);
    let metrics = blockstore.insert(code, original);
    assert_eq!(metrics.num_fec_set_checks_passed, 0);
    let metrics = blockstore.insert(vec![data[0].clone()], original);
    assert_eq!(metrics.num_fec_set_checks_passed, 1);
    assert_eq!(
        metrics.num_recovered_data_shreds,
        DATA_SHREDS_PER_FEC_BLOCK - 1
    );
    assert_eq!(
        metrics.num_recovered_inserted,
        DATA_SHREDS_PER_FEC_BLOCK - 1
    );
    for shred in &data {
        assert_eq!(
            blockstore
                .get_data_shred(slot, u64::from(shred.index()))
                .unwrap()
                .unwrap(),
            shred.payload().as_ref(),
        );
    }
    verify_index_integrity(&blockstore, slot);

    // All shreds of the erasure set received in a single batch: nothing to recover.
    let slot = 3;
    let parent_slot = 2;
    let (data_shreds, coding_shreds) = setup_erasure_shreds(slot, parent_slot, num_entries);
    let shreds = [fec_set(&data_shreds, 0), fec_set(&coding_shreds, 0)].concat();
    let metrics = blockstore.insert(shreds, original);
    assert_eq!(metrics.num_fec_set_checks_passed, 1);
    assert_eq!(metrics.num_recovered_data_shreds, 0);
    assert_eq!(metrics.num_recovered_coding_shreds, 0);
    verify_index_integrity(&blockstore, slot);
}

/// Adversarial counterpart of `test_fec_set_check_on_rebuild_threshold`: leader-signed
/// erasure sets whose coding shreds do not match the data shreds are caught in the batch
/// which brings them to the rebuild threshold, and mark the slot dead once SIMD-0504 is
/// effective for the slot. The test genesis activates all features at slot 0, which are
/// effective from epoch 1 on.
#[test_case(1, false; "before activation")]
#[test_case(100, true; "after activation")]
fn test_fec_set_check_on_rebuild_threshold_adversarial(first_slot: Slot, gate_active: bool) {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let mut blockstore = RecoveryTestBlockstore::new(ledger_path.path());
    let original = BlockLocation::Original;

    let make_fec_set = |slot: Slot, invalid_coding_positions: Range<usize>| -> Vec<Shred> {
        let (data_shreds, coding_shreds) = setup_erasure_shreds(slot, 0, 100);
        let mut batch: Vec<_> = data_shreds
            .into_iter()
            .chain(coding_shreds)
            .filter(|shred| shred.fec_set_index() == 0)
            .collect();
        sign_with_invalid_parity_for_tests(&Keypair::new(), &mut batch, invalid_coding_positions);
        batch
    };

    // Data shreds only: the coding shreds re-encoded from the data shreds do not match
    // the signed Merkle root, so the erasure batch fails to rebuild once all data
    // shreds are received.
    let slot = first_slot;
    assert_eq!(
        blockstore
            .shred_recovery_context
            .is_stricter_shred_validation_active(slot),
        gate_active
    );
    let mut batch = make_fec_set(slot, 0..CODING_SHREDS_PER_FEC_BLOCK);
    let code = batch.split_off(DATA_SHREDS_PER_FEC_BLOCK);
    let mut data = batch;
    let last_data_shred = data.pop().unwrap();
    let metrics = blockstore.insert(data, original);
    assert_eq!(metrics.num_fec_set_checks_rebuild_failed, 0);
    assert_eq!(metrics.num_fec_set_checks_failed, 0);
    assert!(
        !blockstore.is_dead(slot),
        "the erasure set below the rebuild threshold should not be checked"
    );
    let metrics = blockstore.insert(vec![last_data_shred], original);
    assert_eq!(metrics.num_fec_set_checks_rebuild_failed, 1);
    assert_eq!(metrics.num_fec_set_checks_failed, 1);
    assert_eq!(metrics.num_fec_set_checks_passed, 0);
    assert_eq!(blockstore.is_dead(slot), gate_active);
    // Shreds received after the threshold do not trigger another check.
    let metrics = blockstore.insert(code, original);
    assert_eq!(metrics.num_fec_set_checks_rebuild_failed, 0);
    assert_eq!(metrics.num_fec_set_checks_failed, 0);

    // Mixed data and coding shreds: the data shreds recovered from the invalid parity do
    // not match the signed Merkle root, so the erasure batch fails to rebuild.
    let slot = first_slot + 1;
    assert_eq!(
        blockstore
            .shred_recovery_context
            .is_stricter_shred_validation_active(slot),
        gate_active
    );
    let mut batch = make_fec_set(slot, 0..CODING_SHREDS_PER_FEC_BLOCK);
    let mut code = batch.split_off(DATA_SHREDS_PER_FEC_BLOCK);
    let data = batch;
    code.truncate(DATA_SHREDS_PER_FEC_BLOCK - 1);
    let metrics = blockstore.insert(code, original);
    assert_eq!(metrics.num_fec_set_checks_rebuild_failed, 0);
    assert_eq!(metrics.num_fec_set_checks_failed, 0);
    assert!(
        !blockstore.is_dead(slot),
        "the erasure set below the rebuild threshold should not be checked"
    );
    let metrics = blockstore.insert(vec![data[0].clone()], original);
    assert_eq!(metrics.num_fec_set_checks_rebuild_failed, 1);
    assert_eq!(metrics.num_fec_set_checks_failed, 1);
    assert_eq!(metrics.num_fec_set_checks_passed, 0);
    assert_eq!(metrics.num_recovered_data_shreds, 0);
    assert_eq!(blockstore.is_dead(slot), gate_active);

    // All shreds of the erasure set received in a single batch: every received shred
    // matches the signed Merkle root, but the last coding shred does not match the
    // data shreds, so the erasure batch rebuilds and fails the check.
    let slot = first_slot + 2;
    assert_eq!(
        blockstore
            .shred_recovery_context
            .is_stricter_shred_validation_active(slot),
        gate_active
    );
    let last_coding_position = CODING_SHREDS_PER_FEC_BLOCK - 1;
    let batch = make_fec_set(slot, last_coding_position..CODING_SHREDS_PER_FEC_BLOCK);
    let metrics = blockstore.insert(batch, original);
    assert_eq!(metrics.num_fec_set_checks_rebuild_failed, 0);
    assert_eq!(metrics.num_fec_set_checks_failed, 1);
    assert_eq!(metrics.num_fec_set_checks_passed, 0);
    assert_eq!(blockstore.is_dead(slot), gate_active);
}

/// Coding shred indices which do not start at fec_set_index violate SIMD-0504.
/// Depending on which shreds are present when the erasure set first can be
/// rebuilt, the erasure batch either fails to rebuild or fails the check.
#[test]
fn test_fec_set_check_failure_metrics() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let mut blockstore = RecoveryTestBlockstore::new(ledger_path.path());
    let original = BlockLocation::Original;
    let make_shreds = |slot: Slot| {
        let next_shred_index = 0;
        let next_code_index = 7;
        let is_last_in_slot = true;
        let reference_tick = 0;
        let shred_version = 0;
        let chained_merkle_root = Hash::new_from_array(rand::rng().random());
        let (data_shreds, coding_shreds) =
            Shredder::new(slot, slot - 1, reference_tick, shred_version)
                .unwrap()
                .entries_to_merkle_shreds_for_tests(
                    &Keypair::new(),
                    &make_slot_entries_with_transactions(100),
                    is_last_in_slot,
                    chained_merkle_root,
                    next_shred_index,
                    next_code_index,
                    &mut ProcessShredsStats::default(),
                );
        let fec_set = |shreds: Vec<Shred>| -> Vec<Shred> {
            shreds
                .into_iter()
                .filter(|shred| shred.fec_set_index() == 0)
                .collect()
        };
        (fec_set(data_shreds), fec_set(coding_shreds))
    };

    // Coding shreds re-encoded from the data shreds do not match the signed
    // Merkle root.
    let (data, _) = make_shreds(1);
    let metrics = blockstore.insert(data, original);
    assert_eq!(metrics.num_fec_set_checks_rebuild_failed, 1);
    assert_eq!(metrics.num_fec_set_checks_failed, 1);
    assert_eq!(metrics.num_fec_set_checks_passed, 0);

    // A received coding shred carries over the offset to the reconstructed
    // ones, so the erasure batch rebuilds but fails the check.
    let (mut data, code) = make_shreds(2);
    data.pop();
    data.push(code[0].clone());
    let metrics = blockstore.insert(data, original);
    assert_eq!(metrics.num_fec_set_checks_rebuild_failed, 0);
    assert_eq!(metrics.num_fec_set_checks_failed, 1);
    assert_eq!(metrics.num_fec_set_checks_passed, 0);
}

/// A properly signed erasure set with one coding shred which does not match the
/// data shreds. When that coding shred is received beyond the shreds used for
/// reconstruction, the missing data shred is still recovered as before SIMD-0504.
/// The parity violation is only reported in metrics before SIMD-0504 is effective for
/// the slot, and marks the slot dead after. The test genesis activates all features at
/// slot 0, which are effective from epoch 1 on.
#[test_case(1, false; "before activation")]
#[test_case(100, true; "after activation")]
fn test_fec_set_check_invalid_parity_does_not_block_recovery(slot: Slot, gate_active: bool) {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let mut blockstore = RecoveryTestBlockstore::new(ledger_path.path());
    assert_eq!(
        blockstore
            .shred_recovery_context
            .is_stricter_shred_validation_active(slot),
        gate_active
    );
    let original = BlockLocation::Original;
    let (data_shreds, coding_shreds) = setup_erasure_shreds(slot, 0, 100);
    let mut batch: Vec<_> = data_shreds
        .into_iter()
        .chain(coding_shreds)
        .filter(|shred| shred.fec_set_index() == 0)
        .collect();
    let last_coding_position = CODING_SHREDS_PER_FEC_BLOCK - 1;
    sign_with_invalid_parity_for_tests(
        &Keypair::new(),
        &mut batch,
        last_coding_position..CODING_SHREDS_PER_FEC_BLOCK,
    );
    let code = batch.split_off(DATA_SHREDS_PER_FEC_BLOCK);
    let mut data = batch;
    let last_data_shred = data.pop().unwrap();

    // Reconstruction uses the first DATA_SHREDS_PER_FEC_BLOCK received shreds,
    // i.e. all but the last data shred and the first coding shred, and leaves
    // the poisoned last coding shred as received, which matches the signed
    // Merkle root.
    let shreds = [
        data,
        vec![code[0].clone(), code[last_coding_position].clone()],
    ]
    .concat();
    let metrics = blockstore.insert(shreds, original);
    assert_eq!(metrics.num_recovered_data_shreds, 1);
    assert_eq!(metrics.num_fec_set_checks_rebuild_failed, 0);
    assert_eq!(metrics.num_fec_set_checks_failed, 1);
    assert_eq!(metrics.num_fec_set_checks_passed, 0);
    assert_eq!(
        blockstore
            .get_data_shred(slot, u64::from(last_data_shred.index()))
            .unwrap()
            .as_deref(),
        Some(last_data_shred.payload().as_ref()),
        "the missing data shred should be recovered despite the parity violation"
    );
    assert_eq!(blockstore.is_dead(slot), gate_active);
}

/// A leader-signed erasure batch in which one data or coding shred has the resigned bit
/// flipped. Each shred passes the per-shred checks and is inserted, but the flipped shred's
/// erasure shard has a different size, so the batch fails the FEC set checks. Before SIMD-0504
/// is effective for the slot, failed FEC set checks are only counted, so the slot is
/// not marked dead and remains replayable. After, the slot is marked dead. The test
/// genesis activates all features at slot 0, which are effective from epoch 1 on.
#[test_case(1, false, false; "data shred before activation")]
#[test_case(100, true, false; "data shred after activation")]
#[test_case(1, false, true; "coding shred before activation")]
#[test_case(100, true, true; "coding shred after activation")]
fn test_fec_set_rebuild_failure_mixed_resigned(slot: Slot, gate_active: bool, flip_coding: bool) {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let mut blockstore = RecoveryTestBlockstore::new(ledger_path.path());
    assert_eq!(
        blockstore
            .shred_recovery_context
            .is_stricter_shred_validation_active(slot),
        gate_active
    );
    let (data_shreds, coding_shreds) = setup_erasure_shreds(slot, 0, 1);
    let mut batch: Vec<_> = data_shreds
        .into_iter()
        .chain(coding_shreds)
        .filter(|shred| shred.fec_set_index() == 0)
        .collect();
    assert_eq!(batch.len(), 2 * DATA_SHREDS_PER_FEC_BLOCK);
    // An empty data shred which is not batch-complete, so flipping its variant
    // does not violate padding or size rules.
    let flipped = DATA_SHREDS_PER_FEC_BLOCK - 2;
    assert!(
        batch[flipped].data().unwrap().is_empty(),
        "a single entry should leave the tail of the erasure batch empty"
    );
    // A flipped coding shred is received with the whole batch, which then rebuilds
    // and fails the FEC set checks on the shred variant instead.
    let (flipped, num_shreds) = if flip_coding {
        (DATA_SHREDS_PER_FEC_BLOCK, batch.len())
    } else {
        (flipped, DATA_SHREDS_PER_FEC_BLOCK)
    };
    sign_with_flipped_resigned_for_tests(&Keypair::new(), &mut batch, flipped);
    batch.truncate(num_shreds);

    let metrics = blockstore.insert(batch, BlockLocation::Original);
    assert_eq!(metrics.num_inserted, num_shreds as u64);
    assert_eq!(
        metrics.num_fec_set_checks_rebuild_failed,
        usize::from(!flip_coding)
    );
    assert_eq!(metrics.num_fec_set_checks_failed, 1);
    assert_eq!(metrics.num_fec_set_checks_passed, 0);
    assert_eq!(blockstore.is_dead(slot), gate_active);
    if gate_active {
        return;
    }
    assert!(
        blockstore.meta(slot).unwrap().unwrap().is_full(),
        "the slot should be full and thus replayable"
    );
    assert_eq!(
        blockstore.get_slot_entries(slot, 0).unwrap().len(),
        2,
        "the transaction entry and the tick of the slot should be readable for replay"
    );
}

/// An erasure set failing to rebuild when it crosses the threshold marks the slot dead
/// once SIMD-0504 is effective for the slot, and is only counted before that. The test
/// genesis activates all features at slot 0, which are effective from epoch 1 on.
#[test_case(1, false; "before activation")]
#[test_case(100, true; "after activation")]
fn test_fec_set_check_failure_marks_slot_dead(slot: Slot, gate_active: bool) {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let mut blockstore = RecoveryTestBlockstore::new(ledger_path.path());
    assert_eq!(
        blockstore
            .shred_recovery_context
            .is_stricter_shred_validation_active(slot),
        gate_active
    );
    let original = BlockLocation::Original;
    let (data_shreds, coding_shreds) = setup_erasure_shreds(slot, 0, 100);
    let mut batch: Vec<_> = data_shreds
        .into_iter()
        .chain(coding_shreds)
        .filter(|shred| shred.fec_set_index() == 0)
        .collect();
    sign_with_invalid_parity_for_tests(&Keypair::new(), &mut batch, 0..CODING_SHREDS_PER_FEC_BLOCK);
    let code = batch.split_off(DATA_SHREDS_PER_FEC_BLOCK);
    let mut data = batch;
    data.pop();

    let metrics = blockstore.insert([data, vec![code[0].clone()]].concat(), original);
    assert_eq!(metrics.num_fec_set_checks_rebuild_failed, 1);
    assert_eq!(blockstore.is_dead(slot), gate_active);
}

/// A properly signed erasure set whose coding shreds do not match the data shreds fails
/// to rebuild when it crosses the threshold. Its data shreds are still inserted once all
/// of them are received, and the set is not checked for SIMD-0504 again.
#[test]
fn test_fec_set_rebuild_failure_invalid_parity() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let mut blockstore = RecoveryTestBlockstore::new(ledger_path.path());
    let original = BlockLocation::Original;
    let slot = 1;
    let (data_shreds, coding_shreds) = setup_erasure_shreds(slot, 0, 100);
    let mut batch: Vec<_> = data_shreds
        .into_iter()
        .chain(coding_shreds)
        .filter(|shred| shred.fec_set_index() == 0)
        .collect();
    sign_with_invalid_parity_for_tests(&Keypair::new(), &mut batch, 0..CODING_SHREDS_PER_FEC_BLOCK);
    let code = batch.split_off(DATA_SHREDS_PER_FEC_BLOCK);
    let mut data = batch;
    let last_data_shred = data.pop().unwrap();
    let last_data_shred_index = u64::from(last_data_shred.index());

    // The data shred recovered from the invalid parity does not match the
    // signed Merkle root.
    let metrics = blockstore.insert([data.clone(), vec![code[0].clone()]].concat(), original);
    assert_eq!(metrics.num_fec_set_checks_rebuild_failed, 1);
    assert_eq!(metrics.num_fec_set_checks_failed, 1);
    assert_eq!(metrics.num_fec_set_checks_passed, 0);
    assert_eq!(metrics.num_recovered_data_shreds, 0);
    assert_eq!(metrics.num_recovered_coding_shreds, 0);
    assert!(
        blockstore
            .get_data_shred(slot, last_data_shred_index)
            .unwrap()
            .is_none(),
        "the missing data shred should not be recovered"
    );

    // Nothing is missing anymore, so nothing is recovered, and the set
    // already crossed the threshold, so it is not checked again.
    let metrics = blockstore.insert(vec![last_data_shred.clone()], original);
    assert_eq!(metrics.num_inserted, 1);
    assert_eq!(metrics.num_fec_set_checks_rebuild_failed, 0);
    assert_eq!(metrics.num_fec_set_checks_failed, 0);
    assert_eq!(metrics.num_fec_set_checks_passed, 0);
    assert_eq!(metrics.num_recovered_data_shreds, 0);
    assert_eq!(metrics.num_recovered_coding_shreds, 0);
    for shred in data.iter().chain([&last_data_shred]) {
        assert_eq!(
            blockstore
                .get_data_shred(slot, u64::from(shred.index()))
                .unwrap()
                .as_deref(),
            Some(shred.payload().as_ref()),
            "every data shred of the erasure set should be stored"
        );
    }
    verify_index_integrity(&blockstore, slot);
}

/// The erasure set has `num_data` data and `num_coding` coding shreds in the
/// index, the last `num_inserted` of which arrived in the current batch.
/// Without `has_erasure_meta` the set is treated as data-only, as when no coding
/// shred of it was ever inserted.
/// Expects `run_fec_checks` only in the batch which brings the set to the
/// rebuild threshold. Expects `recover_missing_data_shreds` when data shreds
/// are missing and the set can be rebuilt; once SIMD-0504 is active for the
/// slot (`stricter_shred_validation_active`) recovery is restricted to the
/// crossing batch, since a later failed rebuild would be pure waste (issue
/// #16444), whereas without the feature it keeps being attempted every batch.
#[test_case(31, 0, 31, false, true, false, false; "too few shreds")]
#[test_case(32, 0, 1, false, false, false, true; "data only, crossing the threshold")]
#[test_case(32, 0, 32, false, false, false, true; "data only, in a single batch")]
#[test_case(31, 1, 1, false, true, true, true; "crossing the threshold")]
#[test_case(0, 32, 32, false, true, true, true; "coding only, in a single batch")]
#[test_case(31, 2, 1, false, true, true, false; "already over the threshold, feature off")]
#[test_case(31, 2, 1, true, true, false, false; "already over the threshold, feature on")]
#[test_case(32, 32, 64, false, true, false, true; "all shreds in a single batch")]
#[test_case(32, 32, 32, false, true, false, false; "all shreds, already over the threshold")]
fn test_fec_set_actions(
    num_data: usize,
    num_coding: usize,
    num_inserted: usize,
    stricter_shred_validation_active: bool,
    has_erasure_meta: bool,
    recover_missing_data_shreds: bool,
    run_fec_checks: bool,
) {
    let slot = 1;
    let fec_set_index = 32;
    let (_, coding_shreds) = setup_erasure_shreds_with_index(slot, 0, 100, fec_set_index);
    let erasure_meta = ErasureMeta::from_coding_shred(&coding_shreds[0]).unwrap();
    let erasure_set = ErasureSetId::new(slot, fec_set_index);
    let mut index = Index::new(slot);
    for i in erasure_set.data_shred_indices().take(num_data) {
        index.data_mut().insert(u64::from(i));
    }
    for i in erasure_meta.coding_shreds_indices().take(num_coding) {
        index.coding_mut().insert(i);
    }
    let erasure_meta = has_erasure_meta.then_some(&erasure_meta);
    let FecSetActions {
        recover_missing_data_shreds: actual_recover,
        run_fec_checks: actual_check,
    } = fec_set_actions(
        &index,
        erasure_set,
        erasure_meta,
        num_inserted,
        stricter_shred_validation_active,
    );
    assert_eq!(
        (actual_recover, actual_check),
        (recover_missing_data_shreds, run_fec_checks)
    );
}

#[test]
fn test_recovery_discards_unexpected_data_complete_shreds() {
    const DATA_SHRED_FLAGS_OFFSET: usize = 85;

    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    let genesis_config = create_genesis_config(2).genesis_config;
    let root_bank = Arc::new(Bank::new_for_tests(&genesis_config));
    let slot = root_bank.get_slots_in_epoch(root_bank.epoch());
    let (data_shreds, coding_shreds, leader_keypair) =
        setup_erasure_shreds_with_index_and_chained_merkle_and_last_in_slot_and_keypair(
            slot,
            0,
            100,
            0,
            Hash::new_from_array(rand::rng().random()),
            false, // is_last_in_slot
        );
    assert!(data_shreds.len() >= DATA_SHREDS_PER_FEC_BLOCK);
    assert!(coding_shreds.len() >= DATA_SHREDS_PER_FEC_BLOCK);

    let mut first_fec_set: Vec<_> = data_shreds[..DATA_SHREDS_PER_FEC_BLOCK]
        .iter()
        .cloned()
        .chain(coding_shreds[..DATA_SHREDS_PER_FEC_BLOCK].iter().cloned())
        .collect();
    let chained_merkle_root = first_fec_set[0].chained_merkle_root().unwrap();

    for shred in first_fec_set.iter_mut().take(DATA_SHREDS_PER_FEC_BLOCK) {
        let mut payload = shred.payload().clone();
        payload.as_mut()[DATA_SHRED_FLAGS_OFFSET] |= ShredFlags::DATA_COMPLETE_SHRED.bits();
        *shred = Shred::new_from_serialized_shred(payload).unwrap();
    }
    finish_erasure_batch_for_tests(&leader_keypair, &mut first_fec_set, chained_merkle_root)
        .unwrap();

    let (mut data_shreds, mut coding_shreds): (Vec<_>, Vec<_>) =
        first_fec_set.into_iter().partition(Shred::is_data);
    data_shreds.sort_unstable_by_key(Shred::index);
    coding_shreds.sort_unstable_by_key(Shred::index);

    let valid_data_shred = data_shreds.pop().unwrap();
    let shreds: Vec<_> = std::iter::once(valid_data_shred.clone())
        .chain(
            coding_shreds
                .into_iter()
                .take(DATA_SHREDS_PER_FEC_BLOCK - 1),
        )
        .collect();
    let mut wrapper = RecoveryTestBlockstore {
        blockstore,
        shred_recovery_context: ShredRecoveryContext::new(root_bank, 0),
    };
    let metrics = wrapper.insert(shreds, BlockLocation::Original);
    let blockstore = &wrapper.blockstore;

    assert_eq!(metrics.num_recovered_data_shreds, 0);
    // The invalid data shreds are discarded, but the missing coding shred is
    // still recovered and submitted for retransmit.
    assert_eq!(metrics.num_recovered_coding_shreds, 1);
    assert_eq!(metrics.num_recovered_retransmit_batches, 1);
    assert_eq!(metrics.num_recovered_inserted, 0);
    assert_eq!(metrics.num_recovered_failed_invalid, 0);
    assert_eq!(metrics.num_fec_set_checks_rebuild_failed, 0);
    assert_eq!(
        metrics.num_fec_set_checks_failed, 1,
        "discarding the recovered shreds should also fail the FEC set checks"
    );
    assert_eq!(metrics.num_fec_set_checks_passed, 0);

    let index = blockstore.get_index(slot).unwrap().unwrap();
    assert_eq!(index.data().num_shreds(), 1);
    assert!(index.data().contains(u64::from(valid_data_shred.index())));
    assert_eq!(
        blockstore
            .get_data_shred(slot, u64::from(valid_data_shred.index()))
            .unwrap()
            .unwrap(),
        valid_data_shred.payload().as_ref(),
    );
    for shred in data_shreds {
        assert!(
            blockstore
                .get_data_shred(slot, u64::from(shred.index()))
                .unwrap()
                .is_none()
        );
    }
    verify_index_integrity(blockstore, slot);
}

#[test]
fn test_index_integrity() {
    let slot = 1;
    let num_entries = 100;
    let (data_shreds, coding_shreds) = setup_erasure_shreds(slot, 0, num_entries);
    assert!(data_shreds.len() > 3);
    assert!(coding_shreds.len() > 3);

    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    // Test inserting all the shreds
    let all_shreds: Vec<_> = data_shreds
        .iter()
        .cloned()
        .chain(coding_shreds.iter().cloned())
        .collect();
    blockstore.insert_shreds(all_shreds, false).unwrap();
    verify_index_integrity(&blockstore, slot);
    blockstore.purge_slots(0, slot, PurgeType::Exact).unwrap();

    // Test inserting just the codes, enough for recovery
    blockstore
        .insert_shreds(coding_shreds.clone(), false)
        .unwrap();
    verify_index_integrity(&blockstore, slot);
    blockstore.purge_slots(0, slot, PurgeType::Exact).unwrap();

    // Test inserting some codes, but not enough for recovery
    blockstore
        .insert_shreds(coding_shreds[..coding_shreds.len() - 1].to_vec(), false)
        .unwrap();
    verify_index_integrity(&blockstore, slot);
    blockstore.purge_slots(0, slot, PurgeType::Exact).unwrap();

    // Test inserting just the codes, and some data, enough for recovery
    let shreds: Vec<_> = data_shreds[..data_shreds.len() - 1]
        .iter()
        .cloned()
        .chain(coding_shreds[..coding_shreds.len() - 1].iter().cloned())
        .collect();
    blockstore.insert_shreds(shreds, false).unwrap();
    verify_index_integrity(&blockstore, slot);
    blockstore.purge_slots(0, slot, PurgeType::Exact).unwrap();

    // Test inserting some codes, and some data, but enough for recovery
    let shreds: Vec<_> = data_shreds[..data_shreds.len() / 2 - 1]
        .iter()
        .cloned()
        .chain(coding_shreds[..coding_shreds.len() / 2 - 1].iter().cloned())
        .collect();
    blockstore.insert_shreds(shreds, false).unwrap();
    verify_index_integrity(&blockstore, slot);
    blockstore.purge_slots(0, slot, PurgeType::Exact).unwrap();

    // Test inserting all shreds in 2 rounds, make sure nothing is lost
    let shreds1: Vec<_> = data_shreds[..data_shreds.len() / 2 - 1]
        .iter()
        .cloned()
        .chain(coding_shreds[..coding_shreds.len() / 2 - 1].iter().cloned())
        .collect();
    let shreds2: Vec<_> = data_shreds[data_shreds.len() / 2 - 1..]
        .iter()
        .cloned()
        .chain(coding_shreds[coding_shreds.len() / 2 - 1..].iter().cloned())
        .collect();
    blockstore.insert_shreds(shreds1, false).unwrap();
    blockstore.insert_shreds(shreds2, false).unwrap();
    verify_index_integrity(&blockstore, slot);
    blockstore.purge_slots(0, slot, PurgeType::Exact).unwrap();

    // Test not all, but enough data and coding shreds in 2 rounds to trigger recovery,
    // make sure nothing is lost
    let shreds1: Vec<_> = data_shreds[..data_shreds.len() / 2 - 1]
        .iter()
        .cloned()
        .chain(coding_shreds[..coding_shreds.len() / 2 - 1].iter().cloned())
        .collect();
    let shreds2: Vec<_> = data_shreds[data_shreds.len() / 2 - 1..data_shreds.len() / 2]
        .iter()
        .cloned()
        .chain(
            coding_shreds[coding_shreds.len() / 2 - 1..coding_shreds.len() / 2]
                .iter()
                .cloned(),
        )
        .collect();
    blockstore.insert_shreds(shreds1, false).unwrap();
    blockstore.insert_shreds(shreds2, false).unwrap();
    verify_index_integrity(&blockstore, slot);
    blockstore.purge_slots(0, slot, PurgeType::Exact).unwrap();

    // Test insert shreds in 2 rounds, but not enough to trigger
    // recovery, make sure nothing is lost
    let shreds1: Vec<_> = data_shreds[..data_shreds.len() / 2 - 2]
        .iter()
        .cloned()
        .chain(coding_shreds[..coding_shreds.len() / 2 - 2].iter().cloned())
        .collect();
    let shreds2: Vec<_> = data_shreds[data_shreds.len() / 2 - 2..data_shreds.len() / 2 - 1]
        .iter()
        .cloned()
        .chain(
            coding_shreds[coding_shreds.len() / 2 - 2..coding_shreds.len() / 2 - 1]
                .iter()
                .cloned(),
        )
        .collect();
    blockstore.insert_shreds(shreds1, false).unwrap();
    blockstore.insert_shreds(shreds2, false).unwrap();
    verify_index_integrity(&blockstore, slot);
    blockstore.purge_slots(0, slot, PurgeType::Exact).unwrap();
}

fn setup_erasure_shreds(slot: u64, parent_slot: u64, num_entries: u64) -> (Vec<Shred>, Vec<Shred>) {
    setup_erasure_shreds_with_index(slot, parent_slot, num_entries, 0)
}

fn setup_erasure_shreds_with_index(
    slot: u64,
    parent_slot: u64,
    num_entries: u64,
    fec_set_index: u32,
) -> (Vec<Shred>, Vec<Shred>) {
    setup_erasure_shreds_with_index_and_chained_merkle(
        slot,
        parent_slot,
        num_entries,
        fec_set_index,
        Hash::new_from_array(rand::rng().random()),
    )
}

fn setup_erasure_shreds_with_index_and_chained_merkle(
    slot: u64,
    parent_slot: u64,
    num_entries: u64,
    fec_set_index: u32,
    chained_merkle_root: Hash,
) -> (Vec<Shred>, Vec<Shred>) {
    setup_erasure_shreds_with_index_and_chained_merkle_and_last_in_slot(
        slot,
        parent_slot,
        num_entries,
        fec_set_index,
        chained_merkle_root,
        true,
    )
}

fn setup_erasure_shreds_with_index_and_chained_merkle_and_last_in_slot(
    slot: u64,
    parent_slot: u64,
    num_entries: u64,
    fec_set_index: u32,
    chained_merkle_root: Hash,
    is_last_in_slot: bool,
) -> (Vec<Shred>, Vec<Shred>) {
    let (data_shreds, coding_shreds, _) =
        setup_erasure_shreds_with_index_and_chained_merkle_and_last_in_slot_and_keypair(
            slot,
            parent_slot,
            num_entries,
            fec_set_index,
            chained_merkle_root,
            is_last_in_slot,
        );

    (data_shreds, coding_shreds)
}

fn setup_erasure_shreds_with_index_and_chained_merkle_and_last_in_slot_and_keypair(
    slot: u64,
    parent_slot: u64,
    num_entries: u64,
    fec_set_index: u32,
    chained_merkle_root: Hash,
    is_last_in_slot: bool,
) -> (Vec<Shred>, Vec<Shred>, Arc<Keypair>) {
    let entries = make_slot_entries_with_transactions(num_entries);
    let leader_keypair = Arc::new(Keypair::new());
    let shredder = Shredder::new(slot, parent_slot, 0, 0).unwrap();
    let (data_shreds, coding_shreds) = shredder.entries_to_merkle_shreds_for_tests(
        &leader_keypair,
        &entries,
        is_last_in_slot,
        chained_merkle_root,
        fec_set_index, // next_shred_index
        fec_set_index, // next_code_index
        &mut ProcessShredsStats::default(),
    );

    (data_shreds, coding_shreds, leader_keypair)
}

fn verify_index_integrity(blockstore: &Blockstore, slot: u64) {
    let shred_index = blockstore.get_index(slot).unwrap().unwrap();

    let data_iter = blockstore.slot_data_iterator(slot, 0).unwrap();
    let mut num_data = 0;
    for ((slot, index), _) in data_iter {
        num_data += 1;
        // Test that iterator and individual shred lookup yield same set
        assert!(blockstore.get_data_shred(slot, index).unwrap().is_some());
        // Test that the data index has current shred accounted for
        assert!(shred_index.data().contains(index));
    }

    // Test the data index doesn't have anything extra
    let num_data_in_index = shred_index.data().num_shreds();
    assert_eq!(num_data_in_index, num_data);

    let coding_iter = blockstore.slot_coding_iterator(slot, 0).unwrap();
    let mut num_coding = 0;
    for ((slot, index), _) in coding_iter {
        num_coding += 1;
        // Test that the iterator and individual shred lookup yield same set
        assert!(blockstore.get_coding_shred(slot, index).unwrap().is_some());
        // Test that the coding index has current shred accounted for
        assert!(shred_index.coding().contains(index));
    }

    // Test the data index doesn't have anything extra
    let num_coding_in_index = shred_index.coding().num_shreds();
    assert_eq!(num_coding_in_index, num_coding);
}

#[test]
fn test_duplicate_slot() {
    let slot = 0;
    let entries1 = make_slot_entries_with_transactions(1);
    let entries2 = make_slot_entries_with_transactions(1);
    let leader_keypair = Arc::new(Keypair::new());
    let shredder = Shredder::new(slot, 0, 0, 0).unwrap();
    let merkle_root = Hash::new_from_array(rand::rng().random());
    let (shreds, _) = shredder.entries_to_merkle_shreds_for_tests(
        &leader_keypair,
        &entries1,
        true, // is_last_in_slot
        merkle_root,
        0, // next_shred_index
        0, // next_code_index,
        &mut ProcessShredsStats::default(),
    );
    let (duplicate_shreds, _) = shredder.entries_to_merkle_shreds_for_tests(
        &leader_keypair,
        &entries2,
        true, // is_last_in_slot
        merkle_root,
        0, // next_shred_index
        0, // next_code_index
        &mut ProcessShredsStats::default(),
    );
    let shred = shreds[0].clone();
    let duplicate_shred = duplicate_shreds[0].clone();

    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    blockstore
        .insert_shreds(vec![shred.clone()], false)
        .unwrap();

    // No duplicate shreds exist yet
    assert!(!blockstore.has_duplicate_shreds_in_slot(slot));

    // Store a duplicate shred
    blockstore
        .store_duplicate_slot(
            slot,
            shred.payload().clone(),
            duplicate_shred.payload().clone(),
        )
        .unwrap();

    // Slot is now marked as duplicate
    assert!(blockstore.has_duplicate_shreds_in_slot(slot));

    // Check ability to fetch the duplicates
    let duplicate_proof = blockstore.get_duplicate_slot(slot).unwrap();
    assert_eq!(duplicate_proof.shred1, *shred.payload());
    assert_eq!(duplicate_proof.shred2, *duplicate_shred.payload());
}

#[test]
fn test_clear_unconfirmed_slot() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    let unconfirmed_slot = 9;
    let unconfirmed_child_slot = 10;
    let slots = vec![2, unconfirmed_slot, unconfirmed_child_slot];

    // Insert into slot 9, mark it as dead
    let shreds: Vec<_> = make_chaining_slot_entries(&slots, 1, 0)
        .into_iter()
        .flat_map(|x| x.0)
        .collect();
    blockstore.insert_shreds(shreds, false).unwrap();
    // There are 32 data shreds in slot 9.
    for index in 0..32 {
        assert_matches!(
            blockstore.get_data_shred(unconfirmed_slot, index as u64),
            Ok(Some(_))
        );
    }
    blockstore.set_dead_slot(unconfirmed_slot).unwrap();

    // Purge the slot
    blockstore.clear_unconfirmed_slot(unconfirmed_slot);
    assert!(!blockstore.is_dead(unconfirmed_slot));
    assert_eq!(
        blockstore
            .meta(unconfirmed_slot)
            .unwrap()
            .unwrap()
            .next_slots
            .as_slice(),
        &[unconfirmed_child_slot]
    );
    assert!(
        blockstore
            .get_data_shred(unconfirmed_slot, 0)
            .unwrap()
            .is_none()
    );
}

#[test]
fn test_clear_unconfirmed_slot_and_insert_again() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    let confirmed_slot = 7;
    let unconfirmed_slot = 8;
    let slots = vec![confirmed_slot, unconfirmed_slot];

    let shreds: Vec<_> = make_chaining_slot_entries(&slots, 1, 0)
        .into_iter()
        .flat_map(|x| x.0)
        .collect();
    assert_eq!(shreds.len(), 2 * 32);

    // Save off unconfirmed_slot for later, just one shred at shreds[32]
    let unconfirmed_slot_shreds = vec![shreds[32].clone()];
    assert_eq!(unconfirmed_slot_shreds[0].slot(), unconfirmed_slot);

    // Insert into slot 9
    blockstore.insert_shreds(shreds, false).unwrap();

    // Purge the slot
    blockstore.clear_unconfirmed_slot(unconfirmed_slot);
    assert!(!blockstore.is_dead(unconfirmed_slot));
    assert!(
        blockstore
            .get_data_shred(unconfirmed_slot, 0)
            .unwrap()
            .is_none()
    );

    // Re-add unconfirmed_slot and confirm that confirmed_slot only has
    // unconfirmed_slot in next_slots once
    blockstore
        .insert_shreds(unconfirmed_slot_shreds, false)
        .unwrap();
    assert_eq!(
        blockstore
            .meta(confirmed_slot)
            .unwrap()
            .unwrap()
            .next_slots
            .as_slice(),
        &[unconfirmed_slot]
    );
}

#[test]
fn test_update_completed_data_indexes() {
    let mut completed_data_indexes = CompletedDataIndexes::default();
    let mut shred_index = ShredIndex::default();

    for i in 0..10 {
        shred_index.insert(i as u64);
        let received = u64::from(i) + 1;
        assert!(
            update_completed_data_indexes(
                true,
                i,
                received,
                &shred_index,
                &mut completed_data_indexes
            )
            .eq(std::iter::once(i..i + 1))
        );
        assert!(completed_data_indexes.iter().eq(0..=i));
    }
}

#[test]
fn test_update_completed_data_indexes_out_of_order() {
    let mut completed_data_indexes = CompletedDataIndexes::default();
    let mut shred_index = ShredIndex::default();

    // Shred 4 is received first, so `received` stays at 5 throughout.
    let received = 5;

    shred_index.insert(4);
    assert!(
        update_completed_data_indexes(
            false,
            4,
            received,
            &shred_index,
            &mut completed_data_indexes
        )
        .eq([])
    );
    assert!(completed_data_indexes.is_empty());

    shred_index.insert(2);
    assert!(
        update_completed_data_indexes(
            false,
            2,
            received,
            &shred_index,
            &mut completed_data_indexes
        )
        .eq([])
    );
    assert!(completed_data_indexes.is_empty());

    shred_index.insert(3);
    assert!(
        update_completed_data_indexes(true, 3, received, &shred_index, &mut completed_data_indexes)
            .eq([])
    );
    assert!(completed_data_indexes.clone().iter().eq([3]));

    // Inserting data complete shred 1 now confirms the range of shreds [2, 3]
    // is part of the same data set
    shred_index.insert(1);
    assert!(
        update_completed_data_indexes(true, 1, received, &shred_index, &mut completed_data_indexes)
            .eq(std::iter::once(2..4))
    );
    assert!(completed_data_indexes.clone().iter().eq([1, 3]));

    // Inserting data complete shred 0 now confirms the range of shreds [0]
    // is part of the same data set
    shred_index.insert(0);
    assert!(
        update_completed_data_indexes(true, 0, received, &shred_index, &mut completed_data_indexes)
            .eq([0..1, 1..2])
    );
    assert!(completed_data_indexes.clone().iter().eq([0, 1, 3]));
}

// Differential regression test for the `received` bounded scan in
// `update_completed_data_indexes`.
//
// The bounded scan is correct only if no completed data index exists at or
// above `received`. Check both returned ranges and mutated state against the
// original unbounded implementation across randomized insertion orders, and
// check that `received` values past the bit vector capacity — including the
// u32 saturation of `u64::MAX` — degrade to the unbounded scan.
#[test]
fn test_update_completed_data_indexes_differential() {
    // The original implementation, with an unbounded forward scan.
    fn reference(
        is_last_in_data: bool,
        new_shred_index: u32,
        received_data_shreds: &ShredIndex,
        completed_data_indexes: &mut CompletedDataIndexes,
    ) -> Vec<Range<u32>> {
        if is_last_in_data {
            completed_data_indexes.insert(new_shred_index);
        }
        [
            completed_data_indexes
                .range(..new_shred_index)
                .next_back()
                .map(|index| index + 1)
                .or(Some(0u32)),
            is_last_in_data.then_some(new_shred_index + 1),
            completed_data_indexes
                .range(new_shred_index + 1..)
                .next()
                .map(|index| index + 1),
        ]
        .into_iter()
        .flatten()
        .tuple_windows()
        .filter(|&(start, end)| {
            let bounds = u64::from(start)..u64::from(end);
            received_data_shreds.range(bounds.clone()).eq(bounds)
        })
        .map(|(start, end)| start..end)
        .collect()
    }

    const WINDOW: u32 = 512;
    let max_index = u32::try_from(MAX_DATA_SHREDS_PER_SLOT).unwrap();
    for seed in 0..200u64 {
        let mut rng = ChaChaRng::seed_from_u64(seed);
        // Draw distinct shred indexes from a window of the index space; pin
        // some windows to the tail to exercise clamping at capacity.
        let window_start = if seed & 3 == 0 {
            max_index - WINDOW
        } else {
            rng.random_range(0..max_index - WINDOW)
        };
        let mut indexes: Vec<u32> = (window_start..window_start + WINDOW).collect();
        indexes.shuffle(&mut rng);
        indexes.truncate(rng.random_range(1..=256));
        // Cover the in-order arrival, reverse order, and
        // random permutations.
        match seed % 5 {
            0 => indexes.sort_unstable(),
            1 => indexes.sort_unstable_by(|a, b| b.cmp(a)),
            _ => (),
        }

        let mut shred_index = ShredIndex::default();
        let mut received = 0u64;
        let mut completed_data_indexes = CompletedDataIndexes::default();
        let mut completed_data_indexes_ref = CompletedDataIndexes::default();
        let mut completed_data_indexes_sat = CompletedDataIndexes::default();

        for &index in &indexes {
            let is_last_in_data = rng.random_bool(0.25);
            shred_index.insert(u64::from(index));
            received = received.max(u64::from(index) + 1);

            let ranges: Vec<_> = update_completed_data_indexes(
                is_last_in_data,
                index,
                received,
                &shred_index,
                &mut completed_data_indexes,
            )
            .collect();
            let expected = reference(
                is_last_in_data,
                index,
                &shred_index,
                &mut completed_data_indexes_ref,
            );
            assert_eq!(ranges, expected, "seed {seed}, index {index}");
            assert_eq!(
                completed_data_indexes, completed_data_indexes_ref,
                "seed {seed}, index {index}"
            );

            // A `received` that saturates the u32 conversion must behave
            // exactly like the unbounded scan.
            let saturated: Vec<_> = update_completed_data_indexes(
                is_last_in_data,
                index,
                u64::MAX,
                &shred_index,
                &mut completed_data_indexes_sat,
            )
            .collect();
            assert_eq!(saturated, expected, "seed {seed}, index {index}");
            assert_eq!(
                completed_data_indexes_sat, completed_data_indexes_ref,
                "seed {seed}, index {index}"
            );
        }
    }
}

fn make_large_tx_entry(num_txs: usize) -> Entry {
    let txs: Vec<_> = (0..num_txs)
        .map(|_| {
            let keypair0 = Keypair::new();
            let to = solana_pubkey::new_rand();
            solana_system_transaction::transfer(&keypair0, &to, 1, Hash::default())
        })
        .collect();

    Entry::new(&Hash::default(), 1, txs)
}

#[test]
/// Intentionally makes the ErasureMeta mismatch via the code index
/// by producing valid shreds with overlapping fec_set_index ranges
/// so that we fail the config check and mark the slot duplicate
fn erasure_multiple_config() {
    agave_logger::setup();
    let slot = 1;
    let num_txs = 20;
    // primary slot content
    let entries = [make_large_tx_entry(num_txs)];
    // "conflicting" slot content
    let entries2 = [make_large_tx_entry(num_txs)];

    let version = version_from_hash(&entries[0].hash);
    let shredder = Shredder::new(slot, 0, 0, version).unwrap();
    let merkle_root = Hash::new_from_array(rand::rng().random());
    let kp = Keypair::new();
    // produce normal shreds
    let (data1, coding1) = shredder.entries_to_merkle_shreds_for_tests(
        &kp,
        &entries,
        true, // complete slot
        merkle_root,
        0, // next_shred_index
        0, // next_code_index
        &mut ProcessShredsStats::default(),
    );
    // produce shreds with conflicting FEC set index based off different data.
    // it should not matter what data we use here though. Using the same merkle
    // root as above as if we are building off the same previous block.
    let (_data2, coding2) = shredder.entries_to_merkle_shreds_for_tests(
        &kp,
        &entries2,
        true, // complete slot
        merkle_root,
        0, // next_shred_index
        1, // next_code_index (overlaps with FEC set in data1 + coding1)
        &mut ProcessShredsStats::default(),
    );

    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    for shred in &data1 {
        info!("shred {:?}", shred.id());
    }
    for shred in &coding1 {
        info!("coding1 {:?}", shred.id());
    }
    for shred in &coding2 {
        info!("coding2 {:?}", shred.id());
    }
    // insert all but 2 data shreds from first set (so it is not yet recoverable)
    blockstore
        .insert_shreds(data1[..data1.len() - 2].to_vec(), false)
        .unwrap();
    // insert two coding shreds from conflicting FEC sets
    blockstore
        .insert_shreds(vec![coding1[0].clone(), coding2[1].clone()], false)
        .unwrap();
    assert!(blockstore.has_duplicate_shreds_in_slot(slot));
}

#[test]
fn test_insert_data_shreds_same_slot_last_index() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    // Create enough entries to ensure there are at least two shreds created
    let num_unique_entries = max_ticks_per_n_shreds(1, None) + 1;
    let (mut original_shreds, original_entries) = make_slot_entries(0, 0, num_unique_entries);
    let mut duplicate_shreds = original_shreds.clone();
    // Mutate signature so that payloads are not the same as the originals.
    for shred in &mut duplicate_shreds {
        shred.sign(&Keypair::new());
    }
    // Discard first shred, so that the slot is not full
    assert!(original_shreds.len() > 1);
    let last_index = original_shreds.last().unwrap().index() as u64;
    original_shreds.remove(0);

    // Insert the same shreds, including the last shred specifically, multiple
    // times
    for _ in 0..10 {
        blockstore
            .insert_shreds(original_shreds.clone(), false)
            .unwrap();
        let meta = blockstore.meta(0).unwrap().unwrap();
        assert!(!blockstore.is_dead(0));
        assert_eq!(blockstore.get_slot_entries(0, 0).unwrap(), vec![]);
        assert_eq!(meta.consumed, 0);
        assert_eq!(meta.received, last_index + 1);
        assert_eq!(meta.parent_slot, Some(0));
        assert_eq!(meta.last_index, Some(last_index));
        assert!(!blockstore.is_full(0));
    }

    let num_shreds = duplicate_shreds.len() as u64;
    blockstore.insert_shreds(duplicate_shreds, false).unwrap();

    assert_eq!(blockstore.get_slot_entries(0, 0).unwrap(), original_entries);

    let meta = blockstore.meta(0).unwrap().unwrap();
    assert_eq!(meta.consumed, num_shreds);
    assert_eq!(meta.received, num_shreds);
    assert_eq!(meta.parent_slot, Some(0));
    assert_eq!(meta.last_index, Some(num_shreds - 1));
    assert!(blockstore.is_full(0));
    assert!(!blockstore.is_dead(0));
}

/// Prepare two FEC sets of shreds for the same slot index
/// with reasonable shred indices, but in such a way that
/// both FEC sets include a shred with LAST_IN_SLOT flag set.
#[allow(clippy::type_complexity)]
fn setup_duplicate_last_in_slot(
    slot: Slot,
) -> ((Vec<Shred>, Vec<Shred>), (Vec<Shred>, Vec<Shred>)) {
    let entries = make_slot_entries_with_transactions(1);
    let leader_keypair = Arc::new(Keypair::new());
    let shredder = Shredder::new(slot, 0, 0, 0).unwrap();
    let (shreds1, code1) = shredder.entries_to_merkle_shreds_for_tests(
        &leader_keypair,
        &entries,
        true,               // is_last_in_slot
        Hash::new_unique(), // chained_merkle_root
        0,                  // next_shred_index
        0,                  // next_code_index,
        &mut ProcessShredsStats::default(),
    );
    let last_data1 = shreds1.last().unwrap();
    let last_code1 = code1.last().unwrap();

    let (shreds2, code2) = shredder.entries_to_merkle_shreds_for_tests(
        &leader_keypair,
        &entries,
        true, // is_last_in_slot
        last_data1.chained_merkle_root().unwrap(),
        last_data1.index() + 1, // next_shred_index
        last_code1.index() + 1, // next_code_index,
        &mut ProcessShredsStats::default(),
    );
    ((shreds1, code1), (shreds2, code2))
}

#[test]
fn test_duplicate_last_index() {
    let slot = 1;
    let ((shreds1, _code1), (shreds2, _code2)) = setup_duplicate_last_in_slot(slot);

    let last_data1 = shreds1.last().unwrap();
    let last_data2 = shreds2.last().unwrap();
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    blockstore
        .insert_shreds(vec![last_data1.clone(), last_data2.clone()], false)
        .unwrap();

    assert!(blockstore.get_duplicate_slot(slot).is_some());
}

#[test]
fn test_duplicate_last_index_mark_dead() {
    let num_shreds = 10;
    let smaller_last_shred_index = 31;
    let larger_last_shred_index = 8;

    let setup_test_shreds = |slot: Slot| -> Vec<Shred> {
        let ((mut shreds1, _code1), (mut shreds2, _code2)) = setup_duplicate_last_in_slot(slot);
        shreds1.append(&mut shreds2);
        shreds1
    };

    let get_expected_slot_meta_and_index_meta =
        |blockstore: &Blockstore, shreds: Vec<Shred>| -> (SlotMeta, Index) {
            let slot = shreds[0].slot();
            blockstore.insert_shreds(shreds.clone(), false).unwrap();
            let meta = blockstore.meta(slot).unwrap().unwrap();
            assert_eq!(meta.consumed, shreds.len() as u64);
            let shreds_index = blockstore.get_index(slot).unwrap().unwrap();
            for i in 0..shreds.len() as u64 {
                assert!(shreds_index.data().contains(i));
            }

            // Cleanup the slot
            blockstore
                .purge_slots(slot, slot, PurgeType::Exact)
                .expect("Purge database operations failed");
            assert!(blockstore.meta(slot).unwrap().is_none());

            (meta, shreds_index)
        };

    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    let mut slot = 0;
    let shreds = setup_test_shreds(slot);

    // Case 1: Insert in the same batch. Since we're inserting the shreds in order,
    // any shreds > smaller_last_shred_index will not be inserted.
    let (expected_slot_meta, expected_index) = get_expected_slot_meta_and_index_meta(
        &blockstore,
        shreds[..=smaller_last_shred_index].to_vec(),
    );
    blockstore.insert_shreds(shreds.clone(), false).unwrap();
    assert!(blockstore.get_duplicate_slot(slot).is_some());
    // Block is already full not marked dead
    assert!(!blockstore.is_dead(slot));
    for i in 0..num_shreds {
        if i <= smaller_last_shred_index as u64 {
            assert_eq!(
                blockstore.get_data_shred(slot, i).unwrap().unwrap(),
                shreds[i as usize].payload().as_ref(),
            );
        } else {
            assert!(blockstore.get_data_shred(slot, i).unwrap().is_none());
        }
    }
    let mut meta = blockstore.meta(slot).unwrap().unwrap();
    meta.first_shred_timestamp = expected_slot_meta.first_shred_timestamp;
    assert_eq!(meta, expected_slot_meta);
    assert_eq!(blockstore.get_index(slot).unwrap().unwrap(), expected_index);

    // Case 3: Insert shreds in reverse so that consumed will not be updated. Now on insert, the
    // the slot should be marked as dead
    slot += 1;
    let mut shreds = setup_test_shreds(slot);
    shreds.reverse();
    blockstore.insert_shreds(shreds.clone(), false).unwrap();
    assert!(blockstore.is_dead(slot));
    // All the shreds other than the two last index shreds because those two
    // are marked as last, but less than the first received index == 10.
    // The others will be inserted even after the slot is marked dead on attempted
    // insert of the first last_index shred since dead slots can still be
    // inserted into.
    for i in 0..num_shreds {
        let shred_to_check = &shreds[i as usize];
        let shred_index = shred_to_check.index() as u64;
        if shred_index != smaller_last_shred_index as u64
            && shred_index != larger_last_shred_index as u64
        {
            assert_eq!(
                blockstore
                    .get_data_shred(slot, shred_index)
                    .unwrap()
                    .unwrap(),
                shred_to_check.payload().as_ref(),
            );
        } else {
            assert!(
                blockstore
                    .get_data_shred(slot, shred_index)
                    .unwrap()
                    .is_none()
            );
        }
    }

    // Case 4: Same as Case 3, but this time insert the shreds one at a time to test that the clearing
    // of data shreds works even after they've been committed
    slot += 1;
    let mut shreds = setup_test_shreds(slot);
    shreds.reverse();
    for shred in shreds.clone() {
        blockstore.insert_shreds(vec![shred], false).unwrap();
    }
    assert!(blockstore.is_dead(slot));
    // All the shreds will be inserted since dead slots can still be inserted into.
    for i in 0..num_shreds {
        let shred_to_check = &shreds[i as usize];
        let shred_index = shred_to_check.index() as u64;
        if shred_index != smaller_last_shred_index as u64
            && shred_index != larger_last_shred_index as u64
        {
            assert_eq!(
                blockstore
                    .get_data_shred(slot, shred_index)
                    .unwrap()
                    .unwrap(),
                shred_to_check.payload().as_ref(),
            );
        } else {
            assert!(
                blockstore
                    .get_data_shred(slot, shred_index)
                    .unwrap()
                    .is_none()
            );
        }
    }
}

#[test]
fn test_get_slot_entries_dead_slot_race() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    {
        let blockstore = Arc::new(Blockstore::open(ledger_path.path()).unwrap());
        let (slot_sender, slot_receiver) = bounded(1024);
        let (shred_sender, shred_receiver) = bounded::<Vec<Shred>>(1024);
        let (signal_sender, signal_receiver) = bounded(1024);

        std::thread::scope(|scope| {
            scope.spawn(|| {
                while let Ok(slot) = slot_receiver.recv() {
                    match blockstore.get_slot_entry_views_with_shred_info(slot, 0, false) {
                        Ok((_entries, _num_shreds, is_full)) => {
                            if is_full {
                                signal_sender
                                    .send(Err(IoError::other(
                                        "got full slot entries for dead slot",
                                    )))
                                    .unwrap();
                            }
                        }
                        Err(err) => {
                            assert_matches!(err, BlockstoreError::DeadSlot);
                        }
                    }
                    signal_sender.send(Ok(())).unwrap();
                }
            });

            scope.spawn(|| {
                while let Ok(shreds) = shred_receiver.recv() {
                    let slot = shreds[0].slot();
                    // Grab this lock to block `get_slot_entries` before it fetches completed datasets
                    // and then mark the slot as dead, but full, by inserting carefully crafted shreds.

                    #[allow(clippy::readonly_write_lock)]
                    // Possible clippy bug, the lock is unused so clippy shouldn't care
                    // about read vs. write lock
                    let _lowest_cleanup_slot = blockstore.lowest_cleanup_slot.write().unwrap();
                    blockstore.insert_shreds(shreds, false).unwrap();
                    assert!(blockstore.get_duplicate_slot(slot).is_some());
                    assert!(blockstore.is_dead(slot));
                    signal_sender.send(Ok(())).unwrap();
                }
            });

            for slot in 0..100 {
                let ((mut shreds1, _), (mut shreds2, _)) = setup_duplicate_last_in_slot(slot);
                // compose shreds in reverse order of FEC sets to
                // make sure slot is marked dead
                shreds2.append(&mut shreds1);
                // Start a task on each thread to trigger a race condition
                slot_sender.send(slot).unwrap();
                shred_sender.send(shreds2).unwrap();

                // Check that each thread processed their task before continuing
                for _ in 1..=2 {
                    let res = signal_receiver.recv().unwrap();
                    assert!(res.is_ok(), "race condition: {res:?}");
                }
            }

            drop(slot_sender);
            drop(shred_sender);
        });
    }
}

#[test]
fn test_write_transaction_memos() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore =
        Blockstore::open(ledger_path.path()).expect("Expected to be able to open database ledger");
    let signature: Signature = Signature::new_unique();

    blockstore
        .write_transaction_memos(&signature, 4, "test_write_transaction_memos".to_string())
        .unwrap();

    let memo = blockstore
        .read_transaction_memos(signature, 4)
        .expect("Expected to find memo");
    assert_eq!(memo, Some("test_write_transaction_memos".to_string()));
}

#[test]
fn test_add_transaction_memos_to_batch() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore =
        Blockstore::open(ledger_path.path()).expect("Expected to be able to open database ledger");
    let signatures: Vec<Signature> = (0..2).map(|_| Signature::new_unique()).collect();
    let mut memos_batch = blockstore.get_write_batch();

    blockstore
        .add_transaction_memos_to_batch(
            &signatures[0],
            4,
            "test_write_transaction_memos1".to_string(),
            &mut memos_batch,
        )
        .unwrap();

    blockstore
        .add_transaction_memos_to_batch(
            &signatures[1],
            5,
            "test_write_transaction_memos2".to_string(),
            &mut memos_batch,
        )
        .unwrap();

    blockstore.write_batch(memos_batch).unwrap();

    let memo1 = blockstore
        .read_transaction_memos(signatures[0], 4)
        .expect("Expected to find memo");
    assert_eq!(memo1, Some("test_write_transaction_memos1".to_string()));

    let memo2 = blockstore
        .read_transaction_memos(signatures[1], 5)
        .expect("Expected to find memo");
    assert_eq!(memo2, Some("test_write_transaction_memos2".to_string()));
}

#[test]
fn test_write_transaction_status() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore =
        Blockstore::open(ledger_path.path()).expect("Expected to be able to open database ledger");
    let signatures: Vec<Signature> = (0..2).map(|_| Signature::new_unique()).collect();
    let keys_with_writable: Vec<(Pubkey, bool)> =
        vec![(Pubkey::new_unique(), true), (Pubkey::new_unique(), false)];
    let slot = 5;

    blockstore
        .write_transaction_status(
            slot,
            signatures[0],
            keys_with_writable
                .iter()
                .map(|&(ref pubkey, writable)| (pubkey, writable)),
            TransactionStatusMeta {
                fee: 4200,
                ..TransactionStatusMeta::default()
            },
            0,
        )
        .unwrap();

    let tx_status = blockstore
        .read_transaction_status((signatures[0], slot))
        .unwrap()
        .unwrap();
    assert_eq!(tx_status.fee, 4200);
}

#[test]
fn test_add_transaction_status_to_batch() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore =
        Blockstore::open(ledger_path.path()).expect("Expected to be able to open database ledger");
    let signatures: Vec<Signature> = (0..2).map(|_| Signature::new_unique()).collect();
    let keys_with_writable: Vec<Vec<(Pubkey, bool)>> = (0..2)
        .map(|_| vec![(Pubkey::new_unique(), true), (Pubkey::new_unique(), false)])
        .collect();
    let slot = 5;
    let mut status_batch = blockstore.get_write_batch();

    for (tx_idx, signature) in signatures.iter().enumerate() {
        blockstore
            .add_transaction_status_to_batch(
                slot,
                *signature,
                keys_with_writable[tx_idx].iter().map(|(k, v)| (k, *v)),
                TransactionStatusMeta {
                    fee: 5700 + tx_idx as u64,
                    status: if tx_idx % 2 == 0 {
                        Ok(())
                    } else {
                        Err(TransactionError::InsufficientFundsForFee)
                    },
                    ..TransactionStatusMeta::default()
                },
                tx_idx,
                &mut status_batch,
            )
            .unwrap();
    }

    blockstore.write_batch(status_batch).unwrap();

    let tx_status1 = blockstore
        .read_transaction_status((signatures[0], slot))
        .unwrap()
        .unwrap();
    assert_eq!(tx_status1.fee, 5700);
    assert_eq!(tx_status1.status, Ok(()));

    let tx_status2 = blockstore
        .read_transaction_status((signatures[1], slot))
        .unwrap()
        .unwrap();
    assert_eq!(tx_status2.fee, 5701);
    assert_eq!(
        tx_status2.status,
        Err(TransactionError::InsufficientFundsForFee)
    );
}

#[test_case(false ; "original_location")]
#[test_case(true ; "alternate_location")]
fn test_get_double_merkle_root(use_alternate_location: bool) {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();
    let mut pinnable_slice = blockstore.new_pinnable_slice();
    let mut write_batch = blockstore.get_write_batch();

    let parent_slot = 990;
    let parent_block_id = Hash::default();
    let slot = 1000;
    let num_entries = 250;

    // Create a set of shreds for a complete block
    let (data_shreds, _) = setup_erasure_shreds(slot, parent_slot, num_entries);

    // Collect FEC set merkle roots for verification
    let mut fec_set_roots = [Hash::default(); 3];
    for shred in data_shreds.iter() {
        if shred.index() % (DATA_SHREDS_PER_FEC_BLOCK as u32) == 0 {
            fec_set_roots[(shred.index() as usize) / DATA_SHREDS_PER_FEC_BLOCK] =
                shred.merkle_root().unwrap();
        }
    }

    let fec_set_count = u32::try_from(fec_set_roots.len()).unwrap();
    let parent_info_hash = hashv(&[
        &parent_slot.to_le_bytes(),
        parent_block_id.as_ref(),
        &fec_set_count.to_le_bytes(),
    ]);
    let merkle_tree_leaves: Vec<_> = fec_set_roots
        .iter()
        .copied()
        .chain(std::iter::once(parent_info_hash))
        .map(Ok)
        .collect();
    let merkle_tree = MerkleTree::try_new(merkle_tree_leaves.into_iter()).unwrap();
    let expected_double_merkle_root = *merkle_tree.root();

    let block_location = if use_alternate_location {
        BlockLocation::Alternate {
            block_id: expected_double_merkle_root,
        }
    } else {
        BlockLocation::Original
    };

    // Insert shreds into blockstore at the specified location
    let shreds = data_shreds
        .into_iter()
        .map(|shred| (shred, use_alternate_location, block_location, None));
    let insert_results = blockstore
        .do_insert_shreds(
            shreds,
            false,
            ShredRecoveryMode::Disabled,
            &mut pinnable_slice,
            &mut write_batch,
            &mut BlockstoreInsertionMetrics::default(),
        )
        .unwrap();
    assert!(insert_results.duplicate_shreds.is_empty());

    let slot_meta = blockstore
        .meta_from_location(slot, block_location)
        .unwrap()
        .unwrap();
    assert!(slot_meta.is_full());

    // Test getting the double merkle root
    let double_merkle_root = blockstore
        .get_double_merkle_root(slot, block_location)
        .unwrap()
        .unwrap();

    let double_merkle_meta = blockstore
        .double_merkle_meta_cf
        .get((slot, block_location))
        .unwrap()
        .unwrap();

    // Verify the double merkle root matches our pre-computed value
    assert_eq!(double_merkle_root, expected_double_merkle_root);
    assert_eq!(double_merkle_meta.double_merkle_root, double_merkle_root);
    assert_eq!(double_merkle_meta.fec_set_count, 3); // With 250 entries, we should have 3 FEC sets
    // Proofs are empty
    assert_eq!(double_merkle_meta.proofs.len(), 0);

    // Generate the proofs
    let (double_merkle_meta, _slot_meta) = blockstore
        .get_parent_repair_metadata(slot, expected_double_merkle_root)
        .unwrap()
        .unwrap();
    assert_eq!(
        blockstore
            .get_block_location(slot, expected_double_merkle_root)
            .unwrap(),
        Some(block_location)
    );
    let proof_size = get_proof_size(double_merkle_meta.fec_set_count as usize + 1) as usize;
    assert_eq!(
        double_merkle_meta.proofs.len(),
        4 * proof_size * SIZE_OF_MERKLE_PROOF_ENTRY
    ); // 3 FEC sets + 1 parent info
    let cached_double_merkle_meta = blockstore
        .double_merkle_meta_cf
        .get((slot, block_location))
        .unwrap()
        .unwrap();
    assert_eq!(cached_double_merkle_meta.proofs, double_merkle_meta.proofs);

    // Verify the proofs
    // FEC sets
    for (fec_set, root) in fec_set_roots.iter().enumerate() {
        verify_merkle_proof(
            hash_as_merkle_proof_entry(root),
            fec_set,
            double_merkle_meta
                .get_fec_set_proof(fec_set as u32)
                .unwrap(),
            double_merkle_meta.double_merkle_root,
        )
        .unwrap();
    }

    // Parent info - final proof
    verify_merkle_proof(
        hash_as_merkle_proof_entry(&parent_info_hash),
        double_merkle_meta.fec_set_count as usize,
        double_merkle_meta.get_parent_info_proof().unwrap(),
        double_merkle_meta.double_merkle_root,
    )
    .unwrap();

    // Slot not full should return None
    let incomplete_slot = 1001;
    let (partial_shreds, _) = setup_erasure_shreds_with_index_and_chained_merkle_and_last_in_slot(
        incomplete_slot,
        slot, // parent is 1000
        5,
        0,
        Hash::new_from_array(rand::random()),
        false, // not last in slot
    );

    let shreds = partial_shreds
        .into_iter()
        .take(3)
        .map(|shred| (shred, use_alternate_location, block_location, None));
    let insert_results = blockstore
        .do_insert_shreds(
            shreds,
            false,
            ShredRecoveryMode::Disabled,
            &mut pinnable_slice,
            &mut write_batch,
            &mut BlockstoreInsertionMetrics::default(),
        )
        .unwrap();
    assert!(insert_results.duplicate_shreds.is_empty());

    assert!(
        blockstore
            .get_double_merkle_root(incomplete_slot, block_location)
            .unwrap()
            .is_none()
    );
}

fn insert_test_block_at_location(
    blockstore: &Blockstore,
    slot: Slot,
    parent_slot: Slot,
    location: BlockLocation,
) -> (Vec<Shred>, Hash) {
    let mut pinnable_slice = blockstore.new_pinnable_slice();
    let mut write_batch = blockstore.get_write_batch();
    let (data_shreds, _) = setup_erasure_shreds(slot, parent_slot, 200);
    let is_repaired = location != BlockLocation::Original;
    let shreds = data_shreds
        .iter()
        .map(|shred| (shred.clone(), is_repaired, location, None));
    let insert_results = blockstore
        .do_insert_shreds(
            shreds,
            false,
            ShredRecoveryMode::Disabled,
            &mut pinnable_slice,
            &mut write_batch,
            &mut BlockstoreInsertionMetrics::default(),
        )
        .unwrap();
    assert!(insert_results.duplicate_shreds.is_empty());

    let block_id = blockstore
        .get_double_merkle_root(slot, location)
        .unwrap()
        .unwrap();
    (data_shreds, block_id)
}

#[test]
fn test_block_id_reads_remain_consistent_after_switch() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();
    let slot = 1000;
    let parent_slot = 990;

    let (original_shreds, original_block_id) =
        insert_test_block_at_location(&blockstore, slot, parent_slot, BlockLocation::Original);
    let temporary_alternate_location = BlockLocation::Alternate {
        block_id: Hash::new_unique(),
    };
    let (alternate_shreds, alternate_block_id) =
        insert_test_block_at_location(&blockstore, slot, parent_slot, temporary_alternate_location);

    assert_ne!(original_block_id, alternate_block_id);
    blockstore
        .store_duplicate_slot(
            slot,
            original_shreds[0].payload().clone(),
            alternate_shreds[0].payload().clone(),
        )
        .unwrap();
    assert!(blockstore.has_duplicate_shreds_in_slot(slot));

    let slot_meta_topology_generation = blockstore.slot_meta_topology_generation();
    blockstore
        .switch_block_from_alternate(slot, temporary_alternate_location)
        .unwrap();
    assert_ne!(
        slot_meta_topology_generation,
        blockstore.slot_meta_topology_generation()
    );

    let duplicate_proof = blockstore.get_duplicate_slot(slot).unwrap();
    assert_eq!(duplicate_proof.shred1, *original_shreds[0].payload());
    assert_eq!(duplicate_proof.shred2, *alternate_shreds[0].payload());
    assert_eq!(
        blockstore
            .get_double_merkle_root(slot, BlockLocation::Original)
            .unwrap(),
        Some(alternate_block_id)
    );

    let (slot_meta, location) = blockstore
        .get_slot_meta_for_block_id(slot, alternate_block_id)
        .unwrap()
        .unwrap();
    assert_eq!(location, BlockLocation::Original);
    assert!(slot_meta.is_full());

    let backup_location = BlockLocation::Alternate {
        block_id: original_block_id,
    };
    let (slot_meta, location) = blockstore
        .get_slot_meta_for_block_id(slot, original_block_id)
        .unwrap()
        .unwrap();
    assert_eq!(location, backup_location);
    assert!(slot_meta.is_full());

    assert_eq!(
        blockstore
            .get_data_shred_for_block_id(slot, 0, alternate_block_id)
            .unwrap()
            .unwrap(),
        alternate_shreds[0].payload().as_ref()
    );
    assert_eq!(
        blockstore
            .get_data_shred_for_block_id(slot, 0, original_block_id)
            .unwrap()
            .unwrap(),
        original_shreds[0].payload().as_ref()
    );

    let (double_merkle_meta, slot_meta) = blockstore
        .get_parent_repair_metadata(slot, original_block_id)
        .unwrap()
        .unwrap();
    assert_eq!(double_merkle_meta.double_merkle_root, original_block_id);
    assert!(!double_merkle_meta.proofs.is_empty());
    assert!(slot_meta.is_full());

    let (double_merkle_meta, merkle_root_meta) = blockstore
        .get_fec_set_root_repair_metadata(slot, alternate_block_id, 0)
        .unwrap()
        .unwrap();
    assert_eq!(double_merkle_meta.double_merkle_root, alternate_block_id);
    assert_eq!(
        merkle_root_meta.merkle_root().unwrap(),
        alternate_shreds[0].merkle_root().unwrap()
    );
    assert!(!double_merkle_meta.proofs.is_empty());
    assert_eq!(
        blockstore
            .get_double_merkle_root(slot, BlockLocation::Original)
            .unwrap(),
        Some(alternate_block_id)
    );
}

#[test]
fn test_get_data_shreds_for_slot() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();
    let mut pinnable_slice = blockstore.new_pinnable_slice();
    let mut write_batch = blockstore.get_write_batch();
    let parent_slot = 990;
    let slot = 1000;
    let num_entries = 200;
    let locations = [
        BlockLocation::Original,
        BlockLocation::Alternate {
            block_id: Hash::new_from_array([1u8; HASH_BYTES]),
        },
        BlockLocation::Alternate {
            block_id: Hash::new_from_array([2u8; HASH_BYTES]),
        },
        BlockLocation::Alternate {
            block_id: Hash::new_from_array([3u8; HASH_BYTES]),
        },
    ];

    // Setup and insert shreds from 4 blocks into the columns for `slot`
    let data_shreds: [Vec<Shred>; 4] = std::array::from_fn(|i| {
        let (data_shreds, _coding_shreds) = setup_erasure_shreds(slot, parent_slot, num_entries);
        let location = locations[i];
        let is_repaired = location != BlockLocation::Original;
        let shreds = data_shreds
            .iter()
            .map(|shred| (shred.clone(), is_repaired, location, None));
        let insert_results = blockstore
            .do_insert_shreds(
                shreds,
                false,
                ShredRecoveryMode::Disabled,
                &mut pinnable_slice,
                &mut write_batch,
                &mut BlockstoreInsertionMetrics::default(),
            )
            .unwrap();
        assert!(insert_results.duplicate_shreds.is_empty());
        data_shreds
    });

    // Verify that each block is able to be fetched
    for (i, location) in locations.iter().enumerate() {
        let shreds = &data_shreds[i];
        let len = shreds.len();
        let start_indices = [0, len / 2, len - 1];
        for start_index in start_indices {
            let expected_shreds = &shreds[start_index..];
            let fetched_shreds = blockstore
                .get_data_shreds_for_slot_from_location(slot, start_index as u64, *location)
                .unwrap();
            assert_eq!(fetched_shreds.len(), expected_shreds.len());
            for (fetched, expected) in fetched_shreds.iter().zip(expected_shreds.iter()) {
                assert_eq!(fetched.index(), expected.index());
                assert_eq!(fetched.payload(), expected.payload());
            }
        }
    }
}

#[test_matrix([true, false], [
    (990, 980, false, false), // update parent before block header -> not dead
    (980, 990, false, true),  // update parent after block header -> dead
    (990, 990, true, true),   // update parent == block header, same id -> dead
    (990, 990, false, false), // update parent == block header, different id -> not dead
])]
fn test_invalid_parent_info_marks_dead(block_header_first: bool, case: (u64, u64, bool, bool)) {
    let (bh_parent_slot, up_parent_slot, same_block_id, expect_dead) = case;
    let slot = 1000;
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    let bh_block_id = BlockId::new_unique();
    let up_block_id = if same_block_id {
        bh_block_id
    } else {
        BlockId::new_unique()
    };

    let block_header_shreds = create_block_header_shreds(slot, bh_parent_slot, bh_block_id);
    let update_parent_shreds = create_update_parent_shreds_with_shred_parent(
        slot,
        bh_parent_slot,
        up_parent_slot,
        up_block_id,
        32,
        false,
    );
    let block_footer_shreds = create_block_footer_shreds(slot, bh_parent_slot, 64);

    let shreds: Vec<Shred> = if block_header_first {
        // Block header shreds first, then update parent, then footer
        let mut s = block_header_shreds;
        s.extend(update_parent_shreds);
        s.extend(block_footer_shreds);
        s
    } else {
        // Update parent shreds first, then block header, then footer
        let mut s = update_parent_shreds;
        s.extend(block_header_shreds);
        s.extend(block_footer_shreds);
        s
    }
    .into_iter()
    .filter(|s| s.is_data())
    .collect();

    blockstore.insert_shreds(shreds, true).unwrap();

    assert_eq!(
        blockstore.is_dead(slot),
        expect_dead,
        "block_header_first={block_header_first}, bh_parent={bh_parent_slot}, \
         up_parent={up_parent_slot}, same_block_id={same_block_id}"
    );
    assert_eq!(
        !blockstore.is_full(slot),
        expect_dead,
        "block_header_first={block_header_first}, bh_parent={bh_parent_slot}, \
         up_parent={up_parent_slot}, same_block_id={same_block_id}"
    );
}

#[test]
fn test_invalid_block_header_parent_info_marks_dead() {
    let slot = 1000;
    let shred_parent_slot = slot - 1;

    for block_header_parent_slot in [slot - 2, slot, slot + 1] {
        let ledger_path = get_tmp_ledger_path_auto_delete!();
        let blockstore = Blockstore::open(ledger_path.path()).unwrap();

        let shreds = create_block_header_shreds_with_shred_parent(
            slot,
            shred_parent_slot,
            block_header_parent_slot,
            BlockId::new_unique(),
        );
        blockstore.insert_shreds(shreds, false).unwrap();

        assert!(
            blockstore.is_dead(slot),
            "block_header_parent_slot={block_header_parent_slot}"
        );
        assert_ne!(
            blockstore
                .meta(slot)
                .unwrap()
                .and_then(|meta| meta.parent_slot),
            Some(block_header_parent_slot),
            "invalid BlockHeader must not overwrite SlotMeta parent_slot"
        );
    }
}

#[test]
fn test_invalid_update_parent_parent_info_marks_dead() {
    let slot = 1000;
    let shred_parent_slot = slot - 5;

    for update_parent_slot in [shred_parent_slot + 1, slot, slot + 1] {
        let ledger_path = get_tmp_ledger_path_auto_delete!();
        let blockstore = Blockstore::open(ledger_path.path()).unwrap();

        let mut shreds = create_update_parent_shreds_with_shred_parent(
            slot,
            shred_parent_slot,
            update_parent_slot,
            BlockId::new_unique(),
            32,
            false,
        );
        shreds.extend(create_block_footer_shreds(slot, shred_parent_slot, 0));

        blockstore.insert_shreds(shreds, false).unwrap();

        assert!(
            blockstore.is_dead(slot),
            "update_parent_slot={update_parent_slot}"
        );
        assert_ne!(
            blockstore
                .meta(slot)
                .unwrap()
                .and_then(|meta| meta.parent_slot),
            Some(update_parent_slot),
            "invalid UpdateParent must not overwrite SlotMeta parent_slot"
        );
    }
}

#[test]
fn test_update_parent_non_first_leader_window_marks_dead() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    let slot = 10;
    let shred_parent_slot = 5;
    let update_parent_slot = 3;
    let mut shreds = create_block_header_shreds(slot, shred_parent_slot, BlockId::new_unique());
    shreds.extend(create_update_parent_shreds_with_shred_parent(
        slot,
        shred_parent_slot,
        update_parent_slot,
        BlockId::new_unique(),
        32,
        true,
    ));

    blockstore.insert_shreds(shreds, true).unwrap();

    let meta = blockstore.meta(slot).unwrap().unwrap();
    assert!(blockstore.is_dead(slot));
    assert_eq!(meta.parent_slot, Some(shred_parent_slot));
    assert!(!meta.has_update_parent());
}

#[test]
fn test_block_header_followed_by_update_parent() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    let slot = 12;
    let parent_5_id = BlockId::new_unique();
    blockstore
        .insert_shreds(create_block_header_shreds(slot, 5, parent_5_id), true)
        .unwrap();

    assert_eq!(blockstore.meta(slot).unwrap().unwrap().parent_slot, Some(5));
    verify_next_slots(&blockstore, 5, &[slot]);

    let parent_3_id = BlockId::new_unique();
    blockstore
        .insert_shreds(
            create_update_parent_shreds_with_shred_parent(slot, 5, 3, parent_3_id, 32, true),
            true,
        )
        .unwrap();

    assert_eq!(blockstore.meta(slot).unwrap().unwrap().parent_slot, Some(3));

    let parent_info = blockstore
        .get_parent_info(slot, BlockLocation::Original)
        .unwrap()
        .unwrap();
    assert_eq!(parent_info.parent_block.slot, 3);
    assert_eq!(parent_info.parent_block.block_id, parent_3_id);
    assert!(parent_info.has_update_parent());

    verify_next_slots(&blockstore, 5, &[]);
    verify_next_slots(&blockstore, 3, &[slot]);
}

#[test]
fn test_post_update_orig_after() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    let slot = 92;
    let original_parent = 85;
    let update_parent = 80;
    blockstore
        .insert_shreds(
            data_shreds(create_block_header_shreds(
                slot,
                original_parent,
                BlockId::new_unique(),
            )),
            false,
        )
        .unwrap();

    let update_parent_block_id = BlockId::new_unique();
    blockstore
        .insert_shreds(
            data_shreds(create_update_parent_shreds_with_shred_parent(
                slot,
                original_parent,
                update_parent,
                update_parent_block_id,
                32,
                false,
            )),
            false,
        )
        .unwrap();

    let meta = blockstore.meta(slot).unwrap().unwrap();
    assert_eq!(meta.parent_slot, Some(update_parent));
    assert_eq!(meta.parent_block_id, update_parent_block_id.to_hash());
    assert_eq!(meta.replay_fec_set_index, 32);
    assert!(!blockstore.is_dead(slot));

    blockstore
        .insert_shreds(
            data_shreds(create_block_footer_shreds(slot, original_parent, 64)),
            false,
        )
        .unwrap();

    let meta = blockstore.meta(slot).unwrap().unwrap();
    assert_eq!(meta.parent_slot, Some(update_parent));
    assert_eq!(meta.replay_fec_set_index, 32);
    assert!(blockstore.get_data_shred(slot, 64).unwrap().is_some());
    assert!(!blockstore.is_dead(slot));
}

fn transaction_signatures(entries: &[Entry]) -> Vec<Signature> {
    entries
        .iter()
        .flat_map(|entry| entry.transactions.iter())
        .map(|transaction| transaction.signatures[0])
        .collect()
}

pub(crate) fn write_transaction_statuses_for_entries(
    blockstore: &Blockstore,
    slot: Slot,
    entries: &[Entry],
) -> Vec<Signature> {
    entries
        .iter()
        .flat_map(|entry| entry.transactions.iter())
        .enumerate()
        .map(|(transaction_index, transaction)| {
            let signature = transaction.signatures[0];
            let account_count = transaction.message.static_account_keys().len();
            let status = TransactionStatusMeta {
                status: Ok(()),
                fee: 42,
                pre_balances: vec![0; account_count],
                post_balances: vec![1; account_count],
                inner_instructions: Some(vec![]),
                log_messages: Some(vec![]),
                pre_token_balances: Some(vec![]),
                post_token_balances: Some(vec![]),
                rewards: Some(vec![]),
                loaded_addresses: LoadedAddresses::default(),
                return_data: Some(TransactionReturnData::default()),
                compute_units_consumed: Some(12345),
                cost_units: Some(6789),
                loaded_accounts_data_size: Some(4096),
            };
            blockstore
                .write_transaction_status(
                    slot,
                    signature,
                    transaction
                        .message
                        .static_account_keys()
                        .iter()
                        .map(|key| (key, true)),
                    status,
                    transaction_index,
                )
                .unwrap();
            signature
        })
        .collect()
}

pub(crate) struct UpdateParentSlotFixture {
    previous_blockhash: String,
    post_update_blockhash: String,
    pub(crate) pre_update_address: Pubkey,
    pub(crate) post_update_address: Pubkey,
    pub(crate) pre_update_signatures: Vec<Signature>,
    pub(crate) post_update_signatures: Vec<Signature>,
    post_update_starting_transaction_indexes: Vec<usize>,
    post_update_num_entries: usize,
    update_parent_fec_set_index: u32,
}

fn expected_starting_transaction_indexes(entries: &[Entry]) -> Vec<usize> {
    let mut starting_transaction_index = 0;
    entries
        .iter()
        .map(|entry| {
            let current_index = starting_transaction_index;
            starting_transaction_index += entry.transactions.len();
            current_index
        })
        .collect()
}

pub(crate) fn insert_complete_update_parent_slot(
    blockstore: &Blockstore,
    slot: Slot,
    original_parent: Slot,
    update_parent: Slot,
) -> UpdateParentSlotFixture {
    let (parent_shreds, parent_entries) = make_slot_entries(update_parent, update_parent - 1, 5);
    blockstore.insert_shreds(parent_shreds, true).unwrap();
    let previous_blockhash = parent_entries.last().unwrap().hash.to_string();

    let pre_update_entries = make_slot_entries_with_transactions(1);
    let post_update_entries = make_slot_entries_with_transactions(2);
    let pre_update_address = pre_update_entries[0].transactions[0]
        .message
        .static_account_keys()[0];
    let post_update_address = post_update_entries[0].transactions[0]
        .message
        .static_account_keys()[0];
    let pre_update_signatures =
        write_transaction_statuses_for_entries(blockstore, slot, &pre_update_entries);
    let post_update_signatures =
        write_transaction_statuses_for_entries(blockstore, slot, &post_update_entries);
    let post_update_blockhash = post_update_entries.last().unwrap().hash.to_string();
    let post_update_starting_transaction_indexes =
        expected_starting_transaction_indexes(&post_update_entries);
    let post_update_num_entries = post_update_entries.len();

    let fec_set_size = u32::try_from(DATA_SHREDS_PER_FEC_BLOCK).unwrap();
    let update_parent_fec_set_index = fec_set_size * 2;
    let post_update_fec_set_index = fec_set_size * 3;
    let footer_fec_set_index = fec_set_size * 4;
    let mut shreds = create_block_header_shreds(slot, original_parent, BlockId::new_unique());
    shreds.extend(create_entry_batch_shreds(
        slot,
        original_parent,
        pre_update_entries,
        fec_set_size,
        false,
    ));
    shreds.extend(create_update_parent_shreds_with_shred_parent(
        slot,
        original_parent,
        update_parent,
        BlockId::new_unique(),
        update_parent_fec_set_index,
        false,
    ));
    shreds.extend(create_entry_batch_shreds(
        slot,
        original_parent,
        post_update_entries,
        post_update_fec_set_index,
        false,
    ));
    shreds.extend(create_block_footer_shreds(
        slot,
        original_parent,
        footer_fec_set_index,
    ));
    blockstore.insert_shreds(shreds, true).unwrap();

    UpdateParentSlotFixture {
        previous_blockhash,
        post_update_blockhash,
        pre_update_address,
        post_update_address,
        pre_update_signatures,
        post_update_signatures,
        post_update_starting_transaction_indexes,
        post_update_num_entries,
        update_parent_fec_set_index,
    }
}

#[test_case(vec![1, 1, 1], false; "invalid shred data")]
#[test_case(0u64.to_le_bytes().to_vec(), true; "block aborted")]
fn test_purge_exact_recovers_malformed_update_parent_slot(
    malformed_component: Vec<u8>,
    expect_block_aborted: bool,
) {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    let slot = 104;
    let original_parent = 103;
    let update_parent = 100;
    let pre_update_entries = make_slot_entries_with_transactions(1);
    let pre_update_address = pre_update_entries[0].transactions[0]
        .message
        .static_account_keys()[0];
    let pre_update_signature =
        write_transaction_statuses_for_entries(&blockstore, slot, &pre_update_entries)[0];
    blockstore
        .write_transaction_memos(&pre_update_signature, slot, "memo".to_string())
        .unwrap();
    let post_update_entries = make_slot_entries_with_transactions(1);
    let post_update_address = post_update_entries[0].transactions[0]
        .message
        .static_account_keys()[0];
    let post_update_signature =
        write_transaction_statuses_for_entries(&blockstore, slot, &post_update_entries)[0];
    blockstore
        .write_transaction_memos(&post_update_signature, slot, "memo".to_string())
        .unwrap();

    let fec_set_size = u32::try_from(DATA_SHREDS_PER_FEC_BLOCK).unwrap();
    let malformed_fec_set_index = fec_set_size * 2;
    let update_parent_fec_set_index = fec_set_size * 3;
    let post_update_fec_set_index = fec_set_size * 4;
    let mut shreds = create_block_header_shreds(slot, original_parent, BlockId::new_unique());
    shreds.extend(create_entry_batch_shreds(
        slot,
        original_parent,
        pre_update_entries,
        fec_set_size,
        false,
    ));
    shreds.extend(
        Shredder::new(slot, original_parent, 0, 0)
            .unwrap()
            .make_shreds_from_data_slice(
                &Keypair::new(),
                &malformed_component,
                false,
                Hash::new_unique(),
                malformed_fec_set_index,
                malformed_fec_set_index,
                &mut ProcessShredsStats::default(),
            )
            .unwrap(),
    );
    shreds.extend(create_update_parent_shreds_with_shred_parent(
        slot,
        original_parent,
        update_parent,
        BlockId::new_unique(),
        update_parent_fec_set_index,
        false,
    ));
    shreds.extend(create_entry_batch_shreds(
        slot,
        original_parent,
        post_update_entries,
        post_update_fec_set_index,
        true,
    ));
    blockstore.insert_shreds(shreds, true).unwrap();

    assert_matches!(
        (
            expect_block_aborted,
            blockstore.get_slot_component_views_with_shred_info(slot, 0, true)
        ),
        (true, Err(BlockstoreError::BlockAborted(_)))
            | (false, Err(BlockstoreError::InvalidShredData(_)))
    );

    blockstore
        .purge_slots(slot, slot, PurgeType::Exact)
        .unwrap();

    for (signature, address) in [
        (pre_update_signature, pre_update_address),
        (post_update_signature, post_update_address),
    ] {
        assert!(
            blockstore
                .read_transaction_status((signature, slot))
                .unwrap()
                .is_none()
        );
        assert!(
            blockstore
                .read_transaction_memos(signature, slot)
                .unwrap()
                .is_none()
        );
        assert!(
            blockstore
                .address_signatures_cf
                .get((address, slot, 0, signature))
                .unwrap()
                .is_none()
        );
    }
}

#[test]
fn test_purge_transaction_history_before_missing_shred_and_update_parent() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    let slot = 104;
    let original_parent = 103;
    let update_parent = 100;
    let pre_update_entries = make_slot_entries_with_transactions(1);
    let pre_update_address = pre_update_entries[0].transactions[0]
        .message
        .static_account_keys()[0];
    let pre_update_signature =
        write_transaction_statuses_for_entries(&blockstore, slot, &pre_update_entries)[0];
    blockstore
        .write_transaction_memos(&pre_update_signature, slot, "memo".to_string())
        .unwrap();

    let fec_set_size = u32::try_from(DATA_SHREDS_PER_FEC_BLOCK).unwrap();
    let incomplete_fec_set_index = fec_set_size * 2;
    let update_parent_fec_set_index = fec_set_size * 3;
    let mut shreds = create_block_header_shreds(slot, original_parent, BlockId::new_unique());
    shreds.extend(create_entry_batch_shreds(
        slot,
        original_parent,
        pre_update_entries,
        fec_set_size,
        false,
    ));
    shreds.extend(create_entry_batch_shreds(
        slot,
        original_parent,
        make_slot_entries_with_transactions(1),
        incomplete_fec_set_index,
        false,
    ));
    shreds.extend(create_update_parent_shreds_with_shred_parent(
        slot,
        original_parent,
        update_parent,
        BlockId::new_unique(),
        update_parent_fec_set_index,
        false,
    ));
    let mut shreds = data_shreds(shreds);
    let missing_shred_position = shreds
        .iter()
        .position(|shred| shred.index() == incomplete_fec_set_index)
        .unwrap();
    shreds.remove(missing_shred_position);
    blockstore.insert_shreds(shreds, true).unwrap();

    let slot_meta = blockstore.meta(slot).unwrap().unwrap();
    assert_eq!(slot_meta.consumed, u64::from(incomplete_fec_set_index));
    assert_eq!(slot_meta.replay_fec_set_index, update_parent_fec_set_index);

    let stats = blockstore
        .purge_transaction_history_for_replay_slot_exact(slot)
        .unwrap();
    assert_eq!(stats.transactions_processed, 1);
    assert!(
        blockstore
            .read_transaction_status((pre_update_signature, slot))
            .unwrap()
            .is_none()
    );
    assert!(
        blockstore
            .read_transaction_memos(pre_update_signature, slot)
            .unwrap()
            .is_none()
    );
    assert!(
        blockstore
            .address_signatures_cf
            .get((pre_update_address, slot, 0, pre_update_signature))
            .unwrap()
            .is_none()
    );
}

#[test_case(vec![1, 1, 1]; "invalid shred data")]
#[test_case(0u64.to_le_bytes().to_vec(); "block aborted")]
fn test_purge_transaction_history_before_malformed_component_and_update_parent(
    malformed_component: Vec<u8>,
) {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    let slot = 104;
    let original_parent = 103;
    let update_parent = 100;
    let pre_update_entries = make_slot_entries_with_transactions(1);
    let pre_update_address = pre_update_entries[0].transactions[0]
        .message
        .static_account_keys()[0];
    let pre_update_signature =
        write_transaction_statuses_for_entries(&blockstore, slot, &pre_update_entries)[0];
    blockstore
        .write_transaction_memos(&pre_update_signature, slot, "memo".to_string())
        .unwrap();

    let fec_set_size = u32::try_from(DATA_SHREDS_PER_FEC_BLOCK).unwrap();
    let malformed_fec_set_index = fec_set_size * 2;
    let update_parent_fec_set_index = fec_set_size * 3;
    let mut shreds = create_block_header_shreds(slot, original_parent, BlockId::new_unique());
    shreds.extend(create_entry_batch_shreds(
        slot,
        original_parent,
        pre_update_entries,
        fec_set_size,
        false,
    ));
    shreds.extend(
        Shredder::new(slot, original_parent, 0, 0)
            .unwrap()
            .make_shreds_from_data_slice(
                &Keypair::new(),
                &malformed_component,
                false,
                Hash::new_unique(),
                malformed_fec_set_index,
                malformed_fec_set_index,
                &mut ProcessShredsStats::default(),
            )
            .unwrap(),
    );
    shreds.extend(create_update_parent_shreds_with_shred_parent(
        slot,
        original_parent,
        update_parent,
        BlockId::new_unique(),
        update_parent_fec_set_index,
        false,
    ));
    blockstore.insert_shreds(shreds, true).unwrap();

    assert!(blockstore.meta(slot).unwrap().unwrap().has_update_parent());
    assert!(
        blockstore
            .read_transaction_status((pre_update_signature, slot))
            .unwrap()
            .is_some()
    );
    let stats = blockstore
        .purge_transaction_history_for_replay_slot_exact(slot)
        .unwrap();
    assert_eq!(stats.transactions_processed, 1);
    assert!(
        blockstore
            .read_transaction_status((pre_update_signature, slot))
            .unwrap()
            .is_none()
    );
    assert!(
        blockstore
            .read_transaction_memos(pre_update_signature, slot)
            .unwrap()
            .is_none()
    );
    assert!(
        blockstore
            .address_signatures_cf
            .get((pre_update_address, slot, 0, pre_update_signature))
            .unwrap()
            .is_none()
    );
}

#[test_case(vec![1, 1, 1]; "invalid shred data")]
#[test_case(0u64.to_le_bytes().to_vec(); "block aborted")]
fn test_purge_switch_bank_transaction_history_before_malformed_component(
    malformed_component: Vec<u8>,
) {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    let slot = 104;
    let parent_slot = 103;
    let entries = make_slot_entries_with_transactions(1);
    let address = entries[0].transactions[0].message.static_account_keys()[0];
    let signature = write_transaction_statuses_for_entries(&blockstore, slot, &entries)[0];
    blockstore
        .write_transaction_memos(&signature, slot, "memo".to_string())
        .unwrap();

    let fec_set_size = u32::try_from(DATA_SHREDS_PER_FEC_BLOCK).unwrap();
    let malformed_fec_set_index = fec_set_size * 2;
    let mut shreds = create_block_header_shreds(slot, parent_slot, BlockId::new_unique());
    shreds.extend(create_entry_batch_shreds(
        slot,
        parent_slot,
        entries,
        fec_set_size,
        false,
    ));
    shreds.extend(
        Shredder::new(slot, parent_slot, 0, 0)
            .unwrap()
            .make_shreds_from_data_slice(
                &Keypair::new(),
                &malformed_component,
                true,
                Hash::new_unique(),
                malformed_fec_set_index,
                malformed_fec_set_index,
                &mut ProcessShredsStats::default(),
            )
            .unwrap(),
    );
    blockstore.insert_shreds(shreds, true).unwrap();

    let stats = blockstore
        .purge_transaction_history_for_slot_exact(slot)
        .unwrap();
    assert_eq!(stats.transactions_processed, 1);
    assert!(
        blockstore
            .read_transaction_status((signature, slot))
            .unwrap()
            .is_none()
    );
    assert!(
        blockstore
            .read_transaction_memos(signature, slot)
            .unwrap()
            .is_none()
    );
    assert!(
        blockstore
            .address_signatures_cf
            .get((address, slot, 0, signature))
            .unwrap()
            .is_none()
    );
}

#[test]
fn test_complete_block_skips_pre_update_parent_entries() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    let slot = 100;
    let original_parent = 99;
    let update_parent = 96;
    let fixture =
        insert_complete_update_parent_slot(&blockstore, slot, original_parent, update_parent);

    let meta = blockstore.meta(slot).unwrap().unwrap();
    assert!(meta.is_full());
    assert_eq!(meta.parent_slot, Some(update_parent));
    assert_eq!(
        meta.replay_fec_set_index,
        fixture.update_parent_fec_set_index
    );

    let (raw_components, _, _) = blockstore
        .get_slot_components_with_shred_info(slot, 0, false)
        .unwrap();
    assert_eq!(raw_components.len(), 5);
    assert!(matches!(
        &raw_components[1],
        BlockComponent::EntryBatch(entries) if transaction_signatures(entries) == fixture.pre_update_signatures
    ));

    let complete_block = blockstore.get_complete_block(slot, true).unwrap();
    assert_eq!(complete_block.parent_slot, update_parent);
    assert_eq!(
        complete_block.previous_blockhash,
        fixture.previous_blockhash
    );
    assert_eq!(complete_block.blockhash, fixture.post_update_blockhash);
    assert_eq!(
        complete_block
            .transactions
            .iter()
            .map(|tx| tx.transaction.signatures[0])
            .collect::<Vec<_>>(),
        fixture.post_update_signatures
    );
}

#[test]
fn test_get_transaction_uses_post_update_parent_indexes() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    let slot = 104;
    let original_parent = 103;
    let update_parent = 100;
    let fixture =
        insert_complete_update_parent_slot(&blockstore, slot, original_parent, update_parent);

    for (expected_index, signature) in fixture.post_update_signatures.iter().copied().enumerate() {
        let transaction = blockstore
            .get_complete_transaction(signature, slot)
            .unwrap()
            .unwrap();
        assert_eq!(transaction.index, expected_index as u32);
    }

    blockstore.set_roots([slot].iter()).unwrap();
    for (expected_index, signature) in fixture.post_update_signatures.iter().copied().enumerate() {
        let transaction = blockstore
            .get_rooted_transaction(signature)
            .unwrap()
            .unwrap();
        assert_eq!(transaction.index, expected_index as u32);
    }
}

#[test]
fn test_find_transaction_in_slot_requires_slot_meta() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    assert_matches!(
        blockstore.find_transaction_in_slot(1, Signature::new_unique()),
        Err(BlockstoreError::SlotUnavailable)
    );
}

#[test]
fn test_complete_block_with_components_skips_pre_update_parent_components() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    let slot = 104;
    let original_parent = 103;
    let update_parent = 100;
    let fixture =
        insert_complete_update_parent_slot(&blockstore, slot, original_parent, update_parent);

    let block_with_components = blockstore
        .get_complete_block_with_components(
            slot, /*require_previous_blockhash:*/ true, /*populate_components:*/ true,
            /*allow_dead_slots:*/ false,
        )
        .unwrap();
    assert_eq!(block_with_components.block.parent_slot, update_parent);
    assert_eq!(
        block_with_components.block.previous_blockhash,
        fixture.previous_blockhash
    );
    assert_eq!(
        block_with_components.block.blockhash,
        fixture.post_update_blockhash
    );
    assert_eq!(
        block_with_components
            .block
            .transactions
            .iter()
            .map(|tx| tx.transaction.signatures[0])
            .collect::<Vec<_>>(),
        fixture.post_update_signatures
    );

    assert_eq!(block_with_components.components.len(), 3);
    assert!(matches!(
        &block_with_components.components[0],
        ConfirmedBlockComponent::BlockMarker(marker) if marker.is_update_parent()
    ));
    assert!(matches!(
        &block_with_components.components[1],
        ConfirmedBlockComponent::EntryBatch(entries)
            if entries.len() == fixture.post_update_num_entries
                && entries.iter().map(|entry| entry.starting_transaction_index).collect::<Vec<_>>()
                    == fixture.post_update_starting_transaction_indexes
    ));
    assert!(matches!(
        &block_with_components.components[2],
        ConfirmedBlockComponent::BlockMarker(marker) if marker.is_footer()
    ));

    let raw_components = blockstore
        .get_slot_components_with_shred_info(slot, 0, false)
        .unwrap()
        .0;
    assert!(matches!(
        &raw_components[1],
        BlockComponent::EntryBatch(entries) if transaction_signatures(entries) == fixture.pre_update_signatures
    ));
}

#[test_matrix([true, false])]
fn test_update_parent_shred_parent(update_parent_first: bool) {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    let slot = 92;
    let original_parent = 85;
    let update_parent = 80;
    let bad_shred_parent = 84;
    let update_parent_shreds = data_shreds(create_update_parent_shreds_with_shred_parent(
        slot,
        original_parent,
        update_parent,
        BlockId::new_unique(),
        32,
        false,
    ));
    let bad_parent_shreds = data_shreds(create_block_footer_shreds_with_last(
        slot,
        bad_shred_parent,
        64,
        false,
    ));

    if update_parent_first {
        blockstore
            .insert_shreds(update_parent_shreds, false)
            .unwrap();
        blockstore
            .insert_shreds(
                data_shreds(create_block_footer_shreds_with_last(
                    slot,
                    original_parent,
                    0,
                    false,
                )),
                false,
            )
            .unwrap();
        assert!(blockstore.meta(slot).unwrap().unwrap().has_update_parent());

        blockstore.insert_shreds(bad_parent_shreds, false).unwrap();
    } else {
        blockstore.insert_shreds(bad_parent_shreds, false).unwrap();
        assert_eq!(
            blockstore.meta(slot).unwrap().unwrap().parent_slot,
            Some(bad_shred_parent)
        );

        blockstore
            .insert_shreds(update_parent_shreds, false)
            .unwrap();
    }

    assert!(blockstore.is_dead(slot));
}

#[test]
fn test_marker_boundary_ooo() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    let slot = 96;
    let original_parent = 88;
    let update_parent = 80;
    blockstore
        .insert_shreds(
            data_shreds(create_block_header_shreds(
                slot,
                original_parent,
                BlockId::new_unique(),
            )),
            false,
        )
        .unwrap();

    let mut post_update_shreds = vec![];
    for shred_index in [64, 96, 128] {
        post_update_shreds.extend(data_shreds(create_block_footer_shreds_with_last(
            slot,
            original_parent,
            shred_index,
            false,
        )));
    }
    blockstore.insert_shreds(post_update_shreds, false).unwrap();

    let meta = blockstore.meta(slot).unwrap().unwrap();
    assert_eq!(meta.parent_slot, Some(original_parent));
    assert_eq!(meta.replay_fec_set_index, 0);

    let update_parent_block_id = BlockId::new_unique();
    blockstore
        .insert_shreds(
            data_shreds(create_update_parent_shreds_with_shred_parent(
                slot,
                original_parent,
                update_parent,
                update_parent_block_id,
                32,
                false,
            )),
            false,
        )
        .unwrap();

    let meta = blockstore.meta(slot).unwrap().unwrap();
    assert_eq!(meta.parent_slot, Some(update_parent));
    assert_eq!(meta.parent_block_id, update_parent_block_id.to_hash());
    assert_eq!(meta.replay_fec_set_index, 32);
    for shred_index in [64, 96, 128] {
        assert!(
            blockstore
                .get_data_shred(slot, shred_index)
                .unwrap()
                .is_some()
        );
    }
    assert!(!blockstore.is_dead(slot));
}

#[test]
fn test_multiple_children_reparenting() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    let parent_id = BlockId::new_unique();
    for slot in [44, 40, 48] {
        blockstore
            .insert_shreds(create_block_header_shreds(slot, 35, parent_id), true)
            .unwrap();
    }
    verify_next_slots(&blockstore, 35, &[40, 44, 48]);
    let mut slot_meta_topology_generation = blockstore.slot_meta_topology_generation();

    blockstore
        .insert_shreds(
            create_update_parent_shreds_with_shred_parent(
                44,
                35,
                32,
                BlockId::new_unique(),
                32,
                true,
            ),
            true,
        )
        .unwrap();
    assert_ne!(
        slot_meta_topology_generation,
        blockstore.slot_meta_topology_generation()
    );
    slot_meta_topology_generation = blockstore.slot_meta_topology_generation();
    verify_next_slots(&blockstore, 35, &[40, 48]);
    verify_next_slots(&blockstore, 32, &[44]);

    blockstore
        .insert_shreds(
            create_update_parent_shreds_with_shred_parent(
                40,
                35,
                33,
                BlockId::new_unique(),
                32,
                true,
            ),
            true,
        )
        .unwrap();
    assert_ne!(
        slot_meta_topology_generation,
        blockstore.slot_meta_topology_generation()
    );
    verify_next_slots(&blockstore, 35, &[48]);
    verify_next_slots(&blockstore, 33, &[40]);
}

#[test]
fn test_interleaved_shred_arrival() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    blockstore
        .insert_shreds(
            create_block_header_shreds(52, 48, BlockId::new_unique()),
            true,
        )
        .unwrap();
    assert_eq!(blockstore.meta(52).unwrap().unwrap().parent_slot, Some(48));

    // Split update parent shreds across two batches
    let mut update_shreds =
        create_update_parent_shreds_with_shred_parent(52, 48, 45, BlockId::new_unique(), 32, true);
    let mid = update_shreds.len() / 2;
    let first_half: Vec<_> = update_shreds.drain(..mid).collect();

    blockstore.insert_shreds(first_half, true).unwrap();
    blockstore.insert_shreds(update_shreds, true).unwrap();

    assert_eq!(blockstore.meta(52).unwrap().unwrap().parent_slot, Some(45));
    verify_next_slots(&blockstore, 48, &[]);
    verify_next_slots(&blockstore, 45, &[52]);
}

#[test]
fn test_same_batch_block_header_then_update_parent() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    // Insert both BlockHeader and UpdateParent in the same batch,
    // with BlockHeader shreds first (lower indices)
    let mut shreds = create_block_header_shreds(60, 55, BlockId::new_unique());
    shreds.extend(create_update_parent_shreds_with_shred_parent(
        60,
        55,
        52,
        BlockId::new_unique(),
        32,
        true,
    ));

    blockstore.insert_shreds(shreds, true).unwrap();

    // UpdateParent should take precedence
    assert_eq!(blockstore.meta(60).unwrap().unwrap().parent_slot, Some(52));
    verify_next_slots(&blockstore, 55, &[]);
    verify_next_slots(&blockstore, 52, &[60]);
}

#[test]
fn test_same_batch_update_parent_then_block_header() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    // Insert both UpdateParent and BlockHeader in the same batch,
    // with UpdateParent shreds first (but BlockHeader is at index 0)
    let mut shreds =
        create_update_parent_shreds_with_shred_parent(72, 68, 65, BlockId::new_unique(), 32, true);
    shreds.extend(create_block_header_shreds(72, 68, BlockId::new_unique()));

    blockstore.insert_shreds(shreds, true).unwrap();

    // UpdateParent should take precedence regardless of insertion order
    assert_eq!(blockstore.meta(72).unwrap().unwrap().parent_slot, Some(65));
    verify_next_slots(&blockstore, 68, &[]);
    verify_next_slots(&blockstore, 65, &[72]);
}

#[test]
fn test_multiple_update_parents_out_of_order_marks_dead() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    let slot = 80;
    blockstore
        .insert_shreds(
            data_shreds(create_block_header_shreds(slot, 75, BlockId::new_unique())),
            true,
        )
        .unwrap();

    let first_update_parent_slot = 70;
    let mut first_update_parent_shreds =
        data_shreds(create_update_parent_shreds_with_shred_parent(
            slot,
            75,
            first_update_parent_slot,
            BlockId::new_unique(),
            32,
            false,
        ));
    let first_update_parent_marker = first_update_parent_shreds.remove(0);
    assert_eq!(first_update_parent_marker.index(), 32);

    // Insert the tail of the earlier FEC set so the later UpdateParent can
    // be parsed before this UpdateParent marker arrives.
    blockstore
        .insert_shreds(first_update_parent_shreds, true)
        .unwrap();

    let second_update_parent_slot = 65;
    blockstore
        .insert_shreds(
            data_shreds(create_update_parent_shreds_with_shred_parent(
                slot,
                75,
                second_update_parent_slot,
                BlockId::new_unique(),
                64,
                false,
            )),
            true,
        )
        .unwrap();

    let parent_info = blockstore
        .get_parent_info(slot, BlockLocation::Original)
        .unwrap()
        .unwrap();
    assert_eq!(parent_info.parent_block.slot, second_update_parent_slot);
    assert_eq!(parent_info.replay_fec_set_index, 64);
    assert!(!blockstore.is_dead(slot));

    blockstore
        .insert_shreds(vec![first_update_parent_marker], true)
        .unwrap();
    assert!(blockstore.is_dead(slot));
}

#[test]
fn test_update_parent_propagates_connectivity() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    // Slot 0 is connected when full
    let (shreds, _) = make_slot_entries(0, 0, 5);
    blockstore.insert_shreds(shreds, true).unwrap();
    assert!(blockstore.meta(0).unwrap().unwrap().is_connected());

    // Slot 8 with BlockHeader pointing to disconnected parent
    blockstore
        .insert_shreds(
            create_block_header_shreds(8, 5, BlockId::new_unique()),
            true,
        )
        .unwrap();
    assert!(!blockstore.meta(8).unwrap().unwrap().is_connected());

    // UpdateParent switches to connected parent, slot becomes connected
    blockstore
        .insert_shreds(
            create_update_parent_shreds_with_shred_parent(8, 5, 0, BlockId::new_unique(), 32, true),
            true,
        )
        .unwrap();

    let meta = blockstore.meta(8).unwrap().unwrap();
    assert_eq!(meta.parent_slot, Some(0));
    // Slot 8 is incomplete (not full), so only parent_connected, not connected
    assert!(meta.is_parent_connected());
}

#[test]
fn test_update_parent_propagates_connectivity_to_descendants() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    // Slot 0 is connected when full
    let (shreds, _) = make_slot_entries(0, 0, 5);
    blockstore.insert_shreds(shreds, true).unwrap();

    // Slot 100 starts incomplete with BlockHeader pointing to disconnected parent
    blockstore
        .insert_shreds(
            create_block_header_shreds(100, 50, BlockId::new_unique()),
            true,
        )
        .unwrap();
    // Slots 200 and 300 are full, chained to 100
    for (slot, parent) in [(200, 100), (300, 200)] {
        let (shreds, _) = make_slot_entries(slot, parent, 5);
        blockstore.insert_shreds(shreds, true).unwrap();
    }
    for slot in [100, 200, 300] {
        assert!(!blockstore.meta(slot).unwrap().unwrap().is_connected());
    }

    // Reparent 100 to connected slot 0; connectivity propagates to 200 and 300
    blockstore
        .insert_shreds(
            create_update_parent_shreds_with_shred_parent(
                100,
                50,
                0,
                BlockId::new_unique(),
                32,
                true,
            ),
            true,
        )
        .unwrap();

    // Slot 100 is incomplete, so only parent_connected
    assert!(blockstore.meta(100).unwrap().unwrap().is_parent_connected());
    // Slots 200 and 300 are full, so they become connected
    for slot in [200, 300] {
        assert!(blockstore.meta(slot).unwrap().unwrap().is_connected());
    }
}

#[test]
fn test_update_parent_clears_connectivity() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    // Slot 0 and 5 are connected (full slots chained together)
    let (shreds, _) = make_slot_entries(0, 0, 5);
    blockstore.insert_shreds(shreds, true).unwrap();
    let (shreds, _) = make_slot_entries(5, 0, 5);
    blockstore.insert_shreds(shreds, true).unwrap();
    assert!(blockstore.meta(5).unwrap().unwrap().is_connected());

    // Slot 8 with BlockHeader pointing to connected parent 5
    blockstore
        .insert_shreds(
            create_block_header_shreds(8, 5, BlockId::new_unique()),
            true,
        )
        .unwrap();
    let meta = blockstore.meta(8).unwrap().unwrap();
    assert!(meta.is_parent_connected());

    // Slot 20 chains to slot 8
    let (shreds, _) = make_slot_entries(20, 8, 5);
    blockstore.insert_shreds(shreds, true).unwrap();

    // UpdateParent switches slot 8 to disconnected parent 3 (lower, doesn't exist)
    blockstore
        .insert_shreds(
            create_update_parent_shreds_with_shred_parent(8, 5, 3, BlockId::new_unique(), 32, true),
            true,
        )
        .unwrap();

    // Slot 8 should have parent_connected cleared
    let meta = blockstore.meta(8).unwrap().unwrap();
    assert_eq!(meta.parent_slot, Some(3));
    assert!(!meta.is_parent_connected());
    // Slot 20 should also have parent_connected cleared
    assert!(!blockstore.meta(20).unwrap().unwrap().is_parent_connected());
}

#[test]
fn test_connectivity_does_not_propagate_through_incomplete_slot() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();

    // Slot 0 is the connected root
    let (shreds, _) = make_slot_entries(0, 0, 5);
    blockstore.insert_shreds(shreds, true).unwrap();
    assert!(blockstore.meta(0).unwrap().unwrap().is_connected());

    // Slot 48 incomplete, pointing to disconnected parent 40
    blockstore
        .insert_shreds(
            create_block_header_shreds(48, 40, BlockId::new_unique()),
            true,
        )
        .unwrap();

    // Full children chain from incomplete slot 48
    let (shreds, _) = make_slot_entries(60, 48, 5);
    blockstore.insert_shreds(shreds, true).unwrap();
    let (shreds, _) = make_slot_entries(70, 60, 5);
    blockstore.insert_shreds(shreds, true).unwrap();

    for slot in [48, 60, 70] {
        assert!(!blockstore.meta(slot).unwrap().unwrap().is_connected());
    }

    // Reparent slot 48 to connected slot 0, keeping it incomplete
    blockstore
        .insert_shreds(
            create_update_parent_shreds_with_shred_parent(
                48,
                40,
                0,
                BlockId::new_unique(),
                32,
                false,
            ),
            true,
        )
        .unwrap();

    // Slot 48 incomplete: parent_connected but not connected
    let meta_48 = blockstore.meta(48).unwrap().unwrap();
    assert!(meta_48.is_parent_connected());
    assert!(!meta_48.is_connected());

    // Children stay disconnected since parent 48 is incomplete
    assert!(!blockstore.meta(60).unwrap().unwrap().is_connected());
    assert!(!blockstore.meta(70).unwrap().unwrap().is_connected());
}

fn insert_first_shred_test_batch(
    blockstore: &Blockstore,
    shreds: Vec<(Shred, bool, BlockLocation)>,
) {
    let is_trusted = false;
    let shred_recovery_context = None;
    blockstore
        .do_insert_shreds(
            shreds
                .into_iter()
                .map(|(shred, repair, location)| (shred, repair, location, None)),
            is_trusted,
            shred_recovery_context,
            &mut blockstore.new_pinnable_slice(),
            &mut blockstore.get_write_batch(),
            &mut BlockstoreInsertionMetrics::default(),
        )
        .unwrap();
}

fn open_with_first_shred_receiver(ledger_path: &Path) -> (Blockstore, FirstShredReceiver) {
    let blockstore = Blockstore::open(ledger_path).unwrap();
    let (sender, receiver) = bounded(MAX_FIRST_SHRED_SIGNALS);
    blockstore.set_first_shred_sender(sender);
    (blockstore, receiver)
}

#[test_matrix([false, true], [false, true])]
fn test_first_shred_signal(coding_first: bool, repaired_first: bool) {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let (blockstore, receiver) = open_with_first_shred_receiver(ledger_path.path());
    let slot = 4;
    let (data, coding) = setup_erasure_shreds(slot, slot - 1, 10);
    let first = if coding_first { &coding[0] } else { &data[0] };
    // The duplicate within the batch is rejected and does not add a notification.
    let batch = vec![(first.clone(), repaired_first, BlockLocation::Original); 2];
    insert_first_shred_test_batch(&blockstore, batch);
    assert_eq!(receiver.try_iter().collect::<Vec<_>>(), vec![slot]);

    // Further shreds in an already populated location do not notify.
    let batch = data
        .iter()
        .chain(&coding)
        .map(|shred| (shred.clone(), false, BlockLocation::Original))
        .collect();
    insert_first_shred_test_batch(&blockstore, batch);
    assert!(
        receiver.is_empty(),
        "an already populated block location must not emit another first-shred notification"
    );
}

#[test_matrix([false, true], [false, true])]
fn test_first_shred_signal_across_locations(alternate_first: bool, same_batch: bool) {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let (blockstore, receiver) = open_with_first_shred_receiver(ledger_path.path());
    let slot = 4;
    let (data, _) = setup_erasure_shreds(slot, slot - 1, 10);
    let alternate = BlockLocation::Alternate {
        block_id: Hash::new_unique(),
    };
    let mut batch = vec![
        (data[0].clone(), false, BlockLocation::Original),
        (data[0].clone(), true, alternate),
    ];
    if alternate_first {
        batch.reverse();
    }
    let second = (!same_batch).then(|| batch.pop().unwrap());
    // Locations populated in the same batch are reported once.
    insert_first_shred_test_batch(&blockstore, batch);
    assert_eq!(receiver.try_iter().collect::<Vec<_>>(), vec![slot]);
    if let Some(second) = second {
        // A different location populated in a later batch reports the slot again.
        insert_first_shred_test_batch(&blockstore, vec![second]);
        assert_eq!(receiver.try_iter().collect::<Vec<_>>(), vec![slot]);
    }
    let another_alternate = BlockLocation::Alternate {
        block_id: Hash::new_unique(),
    };
    insert_first_shred_test_batch(
        &blockstore,
        vec![(data[0].clone(), true, another_alternate)],
    );
    assert_eq!(receiver.try_iter().collect::<Vec<_>>(), vec![slot]);
}

#[test]
fn test_first_shred_signal_rejected_shreds() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let (blockstore, receiver) = open_with_first_shred_receiver(ledger_path.path());
    let slot = 4;
    let (data, coding) = setup_erasure_shreds(slot, slot - 1, 10);
    blockstore.set_roots([slot + 1].iter()).unwrap();
    let batch = [&data[0], &coding[0]]
        .into_iter()
        .map(|shred| (shred.clone(), false, BlockLocation::Original))
        .collect();
    insert_first_shred_test_batch(&blockstore, batch);
    assert!(blockstore.get_index(slot).unwrap().is_none());
    assert!(
        receiver.is_empty(),
        "rejected shreds must not emit a first-shred notification"
    );
}

#[test]
fn test_first_shred_signal_full_channel() {
    let ledger_path = get_tmp_ledger_path_auto_delete!();
    let blockstore = Blockstore::open(ledger_path.path()).unwrap();
    let (sender, receiver) = bounded(1);
    blockstore.set_first_shred_sender(sender);
    let batch = (4..7)
        .map(|slot| {
            let (data, _) = setup_erasure_shreds(slot, slot - 1, 10);
            (data[0].clone(), false, BlockLocation::Original)
        })
        .collect();
    // A full channel does not block insertion; notifications that do not fit are dropped.
    insert_first_shred_test_batch(&blockstore, batch);
    for slot in 4..7 {
        assert!(blockstore.get_index(slot).unwrap().is_some());
    }
    assert_eq!(receiver.try_iter().collect::<Vec<_>>(), vec![4]);
}
