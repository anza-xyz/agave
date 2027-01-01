// Criterion measurements are not meaningful when test bodies run inside a
// Shuttle scheduler. Under the `shuttle-test` feature this bench compiles to
// an empty binary, mirroring `bpf_loader_upgradeable.rs`. The serialization
// code path is exercised by the lib tests in
// `programs/bpf_loader/src/lib.rs` and by upstream serialization tests in
// `solana-program-runtime`.
#[cfg(feature = "shuttle-test")]
fn main() {}

#[cfg(not(feature = "shuttle-test"))]
mod bench {
    use {
        criterion::{Criterion, criterion_group},
        solana_account::{Account, AccountSharedData},
        solana_program_runtime::{abi::ABI, serialization::serialize_parameters},
        solana_pubkey::Pubkey,
        solana_rent::Rent,
        solana_sdk_ids::{bpf_loader, bpf_loader_deprecated},
        solana_transaction_context::{
            instruction_accounts::InstructionAccount, transaction::TransactionContext,
        },
    };

    fn program_account(owner: Pubkey) -> (Pubkey, AccountSharedData) {
        (
            solana_pubkey::new_rand(),
            AccountSharedData::from(Account {
                owner,
                executable: true,
                ..Account::default()
            }),
        )
    }

    fn create_inputs(
        owner: Pubkey,
        num_instruction_accounts: usize,
    ) -> TransactionContext<'static> {
        let transaction_accounts = vec![
            program_account(owner),
            (
                solana_pubkey::new_rand(),
                AccountSharedData::from(Account {
                    lamports: 1,
                    data: vec![1u8; 100000],
                    owner,
                    executable: false,
                    rent_epoch: 100,
                }),
            ),
            (
                solana_pubkey::new_rand(),
                AccountSharedData::from(Account {
                    lamports: 2,
                    data: vec![11u8; 100000],
                    owner,
                    executable: true,
                    rent_epoch: 200,
                }),
            ),
            (
                solana_pubkey::new_rand(),
                AccountSharedData::from(Account {
                    lamports: 3,
                    data: vec![],
                    owner,
                    executable: false,
                    rent_epoch: 3100,
                }),
            ),
            (
                solana_pubkey::new_rand(),
                AccountSharedData::from(Account {
                    lamports: 4,
                    data: vec![1u8; 100000],
                    owner,
                    executable: false,
                    rent_epoch: 100,
                }),
            ),
            (
                solana_pubkey::new_rand(),
                AccountSharedData::from(Account {
                    lamports: 5,
                    data: vec![11u8; 10000],
                    owner,
                    executable: true,
                    rent_epoch: 200,
                }),
            ),
            (
                solana_pubkey::new_rand(),
                AccountSharedData::from(Account {
                    lamports: 6,
                    data: vec![],
                    owner,
                    executable: false,
                    rent_epoch: 3100,
                }),
            ),
        ];
        let mut instruction_accounts: Vec<InstructionAccount> = Vec::new();
        for (instruction_account_index, index_in_transaction) in [1, 1, 2, 3, 4, 4, 5, 6]
            .into_iter()
            .cycle()
            .take(num_instruction_accounts)
            .enumerate()
        {
            instruction_accounts.push(InstructionAccount::new(
                index_in_transaction,
                false,
                instruction_account_index >= 4,
            ));
        }

        create_transaction_context(transaction_accounts, instruction_accounts)
    }

    fn create_transaction_context(
        transaction_accounts: Vec<(Pubkey, AccountSharedData)>,
        instruction_accounts: Vec<InstructionAccount>,
    ) -> TransactionContext<'static> {
        let mut transaction_context =
            TransactionContext::new(transaction_accounts, Rent::default(), 1, 1, 1);
        let instruction_data = vec![1u8, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];
        transaction_context
            .configure_top_level_instruction_for_tests(0, instruction_accounts, instruction_data)
            .unwrap();
        transaction_context.push(true).unwrap();
        transaction_context
    }

    fn bench_serialize(c: &mut Criterion) {
        for (name, owner, abi, direct_pointers) in [
            (
                "serialize_unaligned",
                bpf_loader_deprecated::id(),
                ABI::V0,
                false,
            ),
            ("serialize_aligned", bpf_loader::id(), ABI::V1, true),
        ] {
            // Mixed sizes and duplicates, up to the maximum number of instruction accounts.
            for (count, suffix) in [(7, ""), (255, "_max_accounts")] {
                let context = create_inputs(owner, count);
                let instruction = context.get_current_instruction_context().unwrap();
                c.bench_function(&format!("{name}{suffix}"), |b| {
                    b.iter(|| serialize_parameters(&instruction, abi, direct_pointers).unwrap());
                });
            }

            // Vary the number of regions independently of duplicate account handling.
            for (count, data_len) in [(0u16, 0), (1, 0), (8, 0), (8, 1024), (32, 0), (32, 10240)] {
                let accounts = std::iter::once(program_account(owner))
                    .chain((1..=count).map(|i| {
                        (
                            solana_pubkey::new_rand(),
                            AccountSharedData::from(Account {
                                lamports: u64::from(i),
                                data: vec![1; data_len],
                                owner,
                                ..Account::default()
                            }),
                        )
                    }))
                    .collect();
                let instruction_accounts = (1..=count)
                    .map(|i| InstructionAccount::new(i, false, i.is_multiple_of(2)))
                    .collect();
                let context = create_transaction_context(accounts, instruction_accounts);
                let instruction = context.get_current_instruction_context().unwrap();
                c.bench_function(&format!("{name}_unique/{count}x{data_len}B"), |b| {
                    b.iter(|| serialize_parameters(&instruction, abi, direct_pointers).unwrap());
                });
                if abi == ABI::V1 && (count, data_len) == (8, 1024) {
                    c.bench_function("serialize_aligned_without_pointers/8x1024B", |b| {
                        b.iter(|| serialize_parameters(&instruction, abi, false).unwrap());
                    });
                }
            }
        }
    }

    criterion_group!(benches, bench_serialize);
}

#[cfg(not(feature = "shuttle-test"))]
criterion::criterion_main!(bench::benches);
