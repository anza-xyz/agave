use {
    criterion::{Criterion, criterion_group, criterion_main},
    solana_hash::Hash,
    solana_ledger::{
        blockstore::Blockstore, blockstore_processor::fill_blockstore_slot_with_ticks,
    },
    solana_signature::Signature,
    solana_transaction_error::TransactionError,
    solana_transaction_status::TransactionStatusMeta,
    std::hint::black_box,
};

fn bench_transaction_status_lookup(criterion: &mut Criterion) {
    // Declare the directory first so the blockstore closes before cleanup.
    let ledger_dir = tempfile::tempdir().expect("create temporary ledger");
    let blockstore = Blockstore::open(ledger_dir.path()).expect("open blockstore");
    let slot = 1;

    let genesis_hash = fill_blockstore_slot_with_ticks(&blockstore, 5, 0, 0, Hash::default());
    fill_blockstore_slot_with_ticks(&blockstore, 5, slot, 0, genesis_hash);
    blockstore.set_roots([0, slot].iter()).unwrap();

    let cases = [
        ("no_logs", 0usize, 0usize),
        ("one_1k_log", 1, 1024),
        ("one_8k_log", 1, 8192),
        ("many_8k_logs", 64, 128),
    ];
    let statuses = [
        ("success", Ok(())),
        ("failure", Err(TransactionError::AccountNotFound)),
    ];

    // Populate all fixtures before starting any measurements.
    let mut fixtures = Vec::new();
    for (status_name, status) in statuses {
        for (name, log_count, log_length) in cases {
            let signature = Signature::new_unique();
            blockstore
                .write_transaction_status(
                    slot,
                    signature,
                    std::iter::empty(),
                    TransactionStatusMeta {
                        status: status.clone(),
                        log_messages: Some(vec!["x".repeat(log_length); log_count]),
                        ..TransactionStatusMeta::default()
                    },
                    fixtures.len(),
                )
                .unwrap();

            fixtures.push((format!("{status_name}/{name}"), signature, status.clone()));
        }
    }

    let mut group = criterion.benchmark_group("transaction_status_lookup");

    for (name, signature, expected_status) in fixtures {
        let full = blockstore
            .get_rooted_transaction_status(signature)
            .unwrap()
            .map(|(slot, metadata)| (slot, metadata.status));
        let partial = blockstore.get_rooted_transaction_result(signature).unwrap();

        assert_eq!(full, Some((slot, expected_status)));
        assert_eq!(partial, full);

        group.bench_function(format!("{name}/full"), |bencher| {
            bencher.iter(|| {
                let result = blockstore
                    .get_rooted_transaction_status(black_box(signature))
                    .expect("lookup should succeed")
                    .map(|(slot, metadata)| (slot, metadata.status));
                let _ = black_box(result);
            });
        });

        group.bench_function(format!("{name}/status_only"), |bencher| {
            bencher.iter(|| {
                let result = blockstore
                    .get_rooted_transaction_result(black_box(signature))
                    .expect("lookup should succeed");
                let _ = black_box(result);
            });
        });
    }

    group.finish();
}

criterion_group!(benches, bench_transaction_status_lookup);
criterion_main!(benches);
