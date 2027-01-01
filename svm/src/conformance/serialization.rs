//! Program-input parameter serialization, shared by the conformance harnesses.

use {
    solana_instruction_error::InstructionError,
    solana_message::SanitizedMessage,
    solana_program_runtime::{
        invoke_context::InvokeContext,
        serialization::{SerializationResult, serialize_parameters},
        solana_sbpf::{program::SBPFVersion, vm::Config},
    },
    solana_svm_feature_set::SVMFeatureSet,
};

/// Push the message's single top-level instruction onto `invoke_context`, then
/// serialize that instruction's program input parameters into VM memory.
pub fn push_and_serialize_parameters<'ix_data>(
    invoke_context: &mut InvokeContext<'_, 'ix_data>,
    sanitized_message: &'ix_data SanitizedMessage,
    feature_set: &SVMFeatureSet,
    config: &Config,
    sbpf_version: SBPFVersion,
) -> Result<SerializationResult, InstructionError> {
    invoke_context
        .prepare_top_level_instructions(sanitized_message)
        .expect("failed to prepare top-level instructions");
    invoke_context
        .push()
        .expect("failed to push instruction context");

    let abi = invoke_context.abi();
    let instruction_context = invoke_context
        .transaction_context
        .get_current_instruction_context()
        .unwrap();
    serialize_parameters(
        &instruction_context,
        abi,
        feature_set.direct_account_pointers_in_program_input,
        config,
        sbpf_version,
    )
}
