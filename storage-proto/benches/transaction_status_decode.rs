use {
    criterion::{Criterion, criterion_group, criterion_main},
    prost::Message,
    solana_message::v0::LoadedAddresses,
    solana_pubkey::Pubkey,
    solana_storage_proto::{
        convert::generated, loaded_addresses::decode_loaded_addresses,
        transaction_status::decode_transaction_status,
    },
    solana_transaction_error::TransactionError,
    solana_transaction_status::TransactionStatusMeta,
    std::hint::black_box,
};

fn decode_status_for_bench(bytes: &[u8]) -> Result<(), TransactionError> {
    decode_transaction_status(bytes).expect("benchmark fixture should contain a decodable status")
}

fn bench_decode_transaction_status_meta(criterion: &mut Criterion) {
    let mut group = criterion.benchmark_group("transaction_status_decode");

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

    for (status_name, expected_status) in statuses {
        for (name, log_count, log_length) in cases {
            let metadata = TransactionStatusMeta {
                status: expected_status.clone(),
                log_messages: Some(vec!["x".repeat(log_length); log_count]),
                ..TransactionStatusMeta::default()
            };

            let protobuf_metadata: generated::TransactionStatusMeta = metadata.into();
            let encoded = protobuf_metadata.encode_to_vec();

            // Validate both decoders before entering the timed loops.
            let decoded = generated::TransactionStatusMeta::decode(encoded.as_slice())
                .expect("fixture should decode");
            let decoded = TransactionStatusMeta::try_from(decoded).expect("fixture should convert");

            assert_eq!(decoded.status, expected_status);
            assert_eq!(decoded.log_messages.as_ref().unwrap().len(), log_count);
            assert_eq!(decode_status_for_bench(&encoded), expected_status);

            group.bench_function(format!("{status_name}/{name}/full"), |bencher| {
                bencher.iter(|| {
                    let decoded =
                        generated::TransactionStatusMeta::decode(black_box(encoded.as_slice()))
                            .expect("fixture should decode");

                    let metadata =
                        TransactionStatusMeta::try_from(decoded).expect("fixture should convert");

                    black_box(metadata);
                });
            });

            group.bench_function(format!("{status_name}/{name}/status_only"), |bencher| {
                bencher.iter(|| {
                    let status = decode_status_for_bench(black_box(encoded.as_slice()));
                    let _ = black_box(status);
                });
            });
        }
    }

    group.finish();
}

fn bench_decode_loaded_addresses(criterion: &mut Criterion) {
    let mut group = criterion.benchmark_group("loaded_addresses_decode");

    // Addresses per list, log count, bytes per log.
    let cases = [
        ("no_addresses_no_logs", 0u8, 0usize, 0usize),
        ("eight_addresses_no_logs", 4, 0, 0),
        ("eight_addresses_one_8k_log", 4, 1, 8192),
        ("eight_addresses_64_logs_8k_total", 4, 64, 128),
        ("sixty_four_addresses_no_logs", 32, 0, 0),
    ];

    for (name, addresses_per_list, log_count, log_length) in cases {
        let expected = LoadedAddresses {
            writable: (0..addresses_per_list)
                .map(|index| Pubkey::new_from_array([index; 32]))
                .collect(),
            readonly: (0..addresses_per_list)
                .map(|index| {
                    let mut bytes = [index; 32];
                    bytes[0] = 255;
                    Pubkey::new_from_array(bytes)
                })
                .collect(),
        };

        let metadata: generated::TransactionStatusMeta = TransactionStatusMeta {
            loaded_addresses: expected.clone(),
            log_messages: Some(vec!["x".repeat(log_length); log_count]),
            ..TransactionStatusMeta::default()
        }
        .into();
        let encoded = metadata.encode_to_vec();

        // Verify both paths outside the timed loops.
        let full = generated::TransactionStatusMeta::decode(encoded.as_slice())
            .expect("fixture should decode");
        let full = TransactionStatusMeta::try_from(full).expect("fixture should convert");
        assert_eq!(full.loaded_addresses, expected);
        assert_eq!(
            decode_loaded_addresses(&encoded).expect("addresses should decode"),
            expected,
        );

        group.bench_function(format!("{name}/full"), |bencher| {
            bencher.iter(|| {
                let decoded =
                    generated::TransactionStatusMeta::decode(black_box(encoded.as_slice()))
                        .expect("fixture should decode");
                let metadata =
                    TransactionStatusMeta::try_from(decoded).expect("fixture should convert");

                black_box(metadata.loaded_addresses);
            });
        });

        group.bench_function(format!("{name}/addresses_only"), |bencher| {
            bencher.iter(|| {
                let addresses = decode_loaded_addresses(black_box(encoded.as_slice()))
                    .expect("addresses should decode");

                black_box(addresses);
            });
        });
    }

    group.finish();
}

criterion_group!(
    benches,
    bench_decode_transaction_status_meta,
    bench_decode_loaded_addresses,
);
criterion_main!(benches);
