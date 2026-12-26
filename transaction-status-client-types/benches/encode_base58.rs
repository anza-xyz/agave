use {
    criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main},
    solana_transaction_status_client_types::base58,
    std::hint::black_box,
};

/// Compares `base58::encode` with `bs58::encode` on instruction data sizes
/// ranging from a pubkey to the largest payload of a v1 transaction.
fn bench_encode_base58(c: &mut Criterion) {
    let mut group = c.benchmark_group("encode_base58");
    for len in [32, 256, 1024, 4096] {
        let data: Vec<u8> = (1..=len).map(|i| i as u8).collect();
        group.throughput(Throughput::Bytes(len as u64));
        group.bench_with_input(BenchmarkId::new("base58", len), &data, |b, data| {
            b.iter(|| base58::encode(black_box(data)))
        });
        group.bench_with_input(BenchmarkId::new("bs58", len), &data, |b, data| {
            b.iter(|| bs58::encode(black_box(data)).into_string())
        });
    }
    group.finish();
}

criterion_group!(benches, bench_encode_base58);
criterion_main!(benches);
