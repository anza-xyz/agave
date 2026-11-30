//! Instruction conformance harness.

use {
    prost::Message,
    protosol::protos::{InstrContext as ProtoInstrContext, InstrEffects as ProtoInstrEffects},
    solana_svm::conformance::{
        callback::ConformanceCallback,
        feature_set::feature_set_from_proto,
        instr::{
            context::InstrContext, effects::apply_firedancer_transformations,
            harness::execute_instr_with_callback,
        },
    },
    std::ffi::c_int,
};

pub fn execute_instr_proto(input: ProtoInstrContext) -> ProtoInstrEffects {
    let callback = ConformanceCallback {
        feature_set: input
            .features
            .as_ref()
            .map(feature_set_from_proto)
            .unwrap_or_default(),
        ..ConformanceCallback::default()
    };
    let instr_context = InstrContext::from(input);
    let effects = execute_instr_with_callback(&instr_context, &callback);
    apply_firedancer_transformations(&instr_context, &effects)
}

/// # Safety
///
/// `in_ptr` must point to `in_sz` initialized bytes. `out_ptr` must point
/// to a writable buffer of at least `*out_psz` bytes. On return, `*out_psz`
/// is updated to the number of bytes written.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sol_compat_instr_execute_v1(
    out_ptr: *mut u8,
    out_psz: *mut u64,
    in_ptr: *mut u8,
    in_sz: u64,
) -> c_int {
    let in_slice = unsafe { std::slice::from_raw_parts(in_ptr, in_sz as usize) };
    let Ok(instr_context) = ProtoInstrContext::decode(in_slice) else {
        return 0;
    };
    let instr_effects = execute_instr_proto(instr_context);
    let out_slice = unsafe { std::slice::from_raw_parts_mut(out_ptr, (*out_psz) as usize) };
    let out_vec = instr_effects.encode_to_vec();
    if out_vec.len() > out_slice.len() {
        return 0;
    }
    out_slice[..out_vec.len()].copy_from_slice(&out_vec);
    unsafe {
        *out_psz = out_vec.len() as u64;
    }
    1
}

#[cfg(test)]
mod tests {
    use {
        super::*, protosol::protos::acct_state::DataRepr, solana_account::Account,
        solana_pubkey::Pubkey, solana_svm::conformance::programs::keyed_account_for_system_program,
        solana_system_program::system_processor::DEFAULT_COMPUTE_UNITS as SYSTEM_TRANSFER_CUS,
    };

    const FROM_BASE_LAMPORTS: u64 = 5_000;
    const TO_BASE_LAMPORTS: u64 = 1_000;

    fn system_account_with_lamports(lamports: u64) -> Account {
        Account {
            lamports,
            data: vec![],
            owner: solana_sdk_ids::system_program::id(),
            executable: false,
            rent_epoch: u64::MAX,
        }
    }

    fn proto_account(pubkey: Pubkey, account: Account) -> protosol::protos::AcctState {
        protosol::protos::AcctState {
            address: pubkey.to_bytes().to_vec(),
            owner: account.owner.to_bytes().to_vec(),
            lamports: account.lamports,
            data_repr: Some(DataRepr::Data(account.data)),
            executable: account.executable,
        }
    }

    fn proto_sysvar_account<T: wincode::Serialize<Src = T>>(
        pubkey: Pubkey,
        sysvar: &T,
    ) -> protosol::protos::AcctState {
        protosol::protos::AcctState {
            address: pubkey.to_bytes().to_vec(),
            owner: solana_sdk_ids::sysvar::id().to_bytes().to_vec(),
            lamports: 1,
            data_repr: Some(DataRepr::Data(wincode::serialize(sysvar).unwrap())),
            executable: false,
        }
    }

    #[test]
    #[should_panic(expected = "invariant violation: duplicate account load")]
    fn test_duplicate_accounts_panic_with_invariant_violation() {
        let from = Pubkey::new_unique();
        let to = Pubkey::new_unique();
        let duplicate = Pubkey::new_unique();
        let instruction = solana_system_interface::instruction::transfer(&from, &to, 1);

        execute_instr_proto(ProtoInstrContext {
            program_id: solana_sdk_ids::system_program::id().to_bytes().to_vec(),
            accounts: vec![
                proto_account(from, system_account_with_lamports(FROM_BASE_LAMPORTS)),
                proto_account(to, system_account_with_lamports(TO_BASE_LAMPORTS)),
                proto_account(duplicate, system_account_with_lamports(1)),
                proto_account(duplicate, system_account_with_lamports(1)),
                proto_account(
                    keyed_account_for_system_program().0,
                    keyed_account_for_system_program().1,
                ),
                proto_sysvar_account(
                    solana_sdk_ids::sysvar::clock::id(),
                    &solana_clock::Clock::default(),
                ),
            ],
            instr_accounts: vec![
                protosol::protos::InstrAcct {
                    index: 0,
                    is_signer: true,
                    is_writable: true,
                },
                protosol::protos::InstrAcct {
                    index: 1,
                    is_signer: false,
                    is_writable: true,
                },
            ],
            data: instruction.data,
            cu_avail: SYSTEM_TRANSFER_CUS,
            features: None,
        });
    }
}
