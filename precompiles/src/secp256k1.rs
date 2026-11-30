use {
    agave_feature_set::FeatureSet,
    k256::{
        FieldBytes, Scalar,
        ecdsa::{RecoveryId, Signature, VerifyingKey},
        elliptic_curve::PrimeField,
    },
    solana_precompile_error::PrecompileError,
    solana_secp256k1_program::{
        HASHED_PUBKEY_SERIALIZED_SIZE, SIGNATURE_OFFSETS_SERIALIZED_SIZE,
        SIGNATURE_SERIALIZED_SIZE, SecpSignatureOffsets, eth_address_from_pubkey,
    },
};

/// Verifies the signatures specified in the secp256k1 instruction data.
///
/// This is the same as the verification routine executed by the runtime's secp256k1 native program,
/// and is primarily of use to the runtime.
///
/// `data` is the secp256k1 program's instruction data. `instruction_datas` is
/// the full slice of instruction datas for all instructions in the transaction,
/// including the secp256k1 program's instruction data.
///
/// `feature_set` is the set of active Solana features. It is used to enable or
/// disable a few minor additional checks that were activated on chain
/// subsequent to the addition of the secp256k1 native program. For many
/// purposes passing `FeatureSet::all_enabled()` is reasonable.
pub fn verify(
    data: &[u8],
    instruction_datas: &[&[u8]],
    _feature_set: &FeatureSet,
) -> Result<(), PrecompileError> {
    if data.is_empty() {
        return Err(PrecompileError::InvalidInstructionDataSize);
    }
    let count = data[0] as usize;
    if count == 0 && data.len() > 1 {
        // count is zero but the instruction data indicates that is probably not
        // correct, fail the instruction to catch probable invalid secp256k1
        // instruction construction.
        return Err(PrecompileError::InvalidInstructionDataSize);
    }
    let expected_data_size = count
        .saturating_mul(SIGNATURE_OFFSETS_SERIALIZED_SIZE)
        .saturating_add(1);
    if data.len() < expected_data_size {
        return Err(PrecompileError::InvalidInstructionDataSize);
    }
    for i in 0..count {
        let start = i
            .saturating_mul(SIGNATURE_OFFSETS_SERIALIZED_SIZE)
            .saturating_add(1);
        let end = start.saturating_add(SIGNATURE_OFFSETS_SERIALIZED_SIZE);

        let offsets: SecpSignatureOffsets = wincode::deserialize(&data[start..end])
            .map_err(|_| PrecompileError::InvalidSignature)?;

        // Parse out signature
        let signature_index = offsets.signature_instruction_index as usize;
        if signature_index >= instruction_datas.len() {
            return Err(PrecompileError::InvalidInstructionDataSize);
        }
        let signature_instruction = instruction_datas[signature_index];
        let sig_start = offsets.signature_offset as usize;
        let sig_end = sig_start.saturating_add(SIGNATURE_SERIALIZED_SIZE);
        if sig_end >= signature_instruction.len() {
            return Err(PrecompileError::InvalidSignature);
        }

        let parsed_signature = ParsedSignature::parse(
            &signature_instruction[sig_start..sig_end],
            signature_instruction[sig_end],
        )?;

        // Parse out pubkey
        let eth_address_slice = get_data_slice(
            instruction_datas,
            offsets.eth_address_instruction_index,
            offsets.eth_address_offset,
            HASHED_PUBKEY_SERIALIZED_SIZE,
        )?;

        // Parse out message
        let message_slice = get_data_slice(
            instruction_datas,
            offsets.message_instruction_index,
            offsets.message_data_offset,
            offsets.message_data_size as usize,
        )?;

        let message_hash: [u8; 32] = solana_keccak_hasher::hash(message_slice).to_bytes();
        let pubkey = parsed_signature.recover(&message_hash)?;
        let eth_address = eth_address_from_pubkey(&pubkey);

        if eth_address_slice != eth_address {
            return Err(PrecompileError::InvalidSignature);
        }
    }
    Ok(())
}

/// A signature and recovery id that passed the parse-time checks.
///
/// Parsing is kept separate from recovery so that malformed signatures and
/// recovery ids are reported before the eth address and message offsets are
/// checked, exactly as the `libsecp256k1` backend this replaced always did.
struct ParsedSignature {
    signature: [u8; SIGNATURE_SERIALIZED_SIZE],
    recovery_id: RecoveryId,
}

impl ParsedSignature {
    fn parse(signature: &[u8], recovery_id: u8) -> Result<Self, PrecompileError> {
        let signature: [u8; SIGNATURE_SERIALIZED_SIZE] = signature
            .try_into()
            .map_err(|_| PrecompileError::InvalidSignature)?;
        // `libsecp256k1` rejected `r` or `s` at or above the curve order when
        // parsing, but only rejected a zero `r` or `s` during recovery. Mirror
        // that split so errors are reported at the same step.
        for scalar in [&signature[..32], &signature[32..]] {
            let repr = FieldBytes::from(<[u8; 32]>::try_from(scalar).unwrap());
            if bool::from(Scalar::from_repr(repr).is_none()) {
                return Err(PrecompileError::InvalidSignature);
            }
        }
        let recovery_id =
            RecoveryId::try_from(recovery_id).map_err(|_| PrecompileError::InvalidRecoveryId)?;
        Ok(Self {
            signature,
            recovery_id,
        })
    }

    /// Recovers the public key, accepting high-S (malleable) signatures just
    /// like `libsecp256k1` did.
    fn recover(&self, message_hash: &[u8; 32]) -> Result<[u8; 64], PrecompileError> {
        // Rejects a zero `r` or `s`, like `libsecp256k1::recover`.
        let signature = Signature::try_from(self.signature.as_slice())
            .map_err(|_| PrecompileError::InvalidSignature)?;
        // Recovery only: this neither verifies the signature against the
        // recovered key nor requires a low-S signature.
        let pubkey = VerifyingKey::recover_from_prehash(message_hash, &signature, self.recovery_id)
            .map_err(|_| PrecompileError::InvalidSignature)?;
        let encoded = pubkey.to_sec1_point(false);
        Ok(encoded.as_bytes()[1..65].try_into().unwrap())
    }
}

fn get_data_slice<'a>(
    instruction_datas: &'a [&[u8]],
    instruction_index: u8,
    offset_start: u16,
    size: usize,
) -> Result<&'a [u8], PrecompileError> {
    let signature_index = instruction_index as usize;
    if signature_index >= instruction_datas.len() {
        return Err(PrecompileError::InvalidDataOffsets);
    }
    let signature_instruction = &instruction_datas[signature_index];
    let start = offset_start as usize;
    let end = start.saturating_add(size);
    if end > signature_instruction.len() {
        return Err(PrecompileError::InvalidSignature);
    }

    Ok(&instruction_datas[signature_index][start..end])
}

#[cfg(test)]
pub mod tests {
    use {
        super::*,
        crate::test_verify_with_alignment,
        k256::ecdsa::SigningKey,
        rand::Rng,
        solana_secp256k1_program::{
            DATA_START, new_secp256k1_instruction_with_signature, sign_message,
        },
    };

    const SECP256K1_ORDER: [u8; SIGNATURE_SERIALIZED_SIZE / 2] = [
        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        0xfe, 0xba, 0xae, 0xdc, 0xe6, 0xaf, 0x48, 0xa0, 0x3b, 0xbf, 0xd2, 0x5e, 0x8c, 0xd0, 0x36,
        0x41, 0x41,
    ];

    /// A random secp256k1 signing key.
    fn new_signing_key() -> SigningKey {
        let secret_bytes: [u8; 32] = rand::random();
        SigningKey::from_slice(&secret_bytes).unwrap()
    }

    fn eth_address_from_signing_key(
        signing_key: &SigningKey,
    ) -> [u8; HASHED_PUBKEY_SERIALIZED_SIZE] {
        let pubkey = signing_key.verifying_key().to_sec1_point(false);
        eth_address_from_pubkey(&pubkey.as_bytes()[1..].try_into().unwrap())
    }

    /// Signs the keccak hash of `message`, returning the serialized signature
    /// and its recovery id.
    fn sign_recoverable(
        signing_key: &SigningKey,
        message: &[u8],
    ) -> ([u8; SIGNATURE_SERIALIZED_SIZE], u8) {
        sign_message(&signing_key.to_bytes().into(), message).unwrap()
    }

    /// Returns the signature with `s` negated (`n - s`), which recovers the
    /// same public key with the flipped recovery id.
    fn negate_s(signature: &[u8; SIGNATURE_SERIALIZED_SIZE]) -> [u8; SIGNATURE_SERIALIZED_SIZE] {
        let signature = Signature::from_slice(signature).unwrap();
        Signature::from_scalars(signature.r(), Scalar::from(signature.s()).negate())
            .unwrap()
            .to_bytes()
            .into()
    }

    fn test_case(
        num_signatures: u8,
        offsets: &SecpSignatureOffsets,
    ) -> Result<(), PrecompileError> {
        let mut instruction_data = vec![0u8; DATA_START];
        instruction_data[0] = num_signatures;
        wincode::serialize_into(&mut instruction_data[1..], offsets).unwrap();
        let feature_set = FeatureSet::all_enabled();
        test_verify_with_alignment(verify, &instruction_data, &[&[0u8; 100]], &feature_set)
    }

    #[test]
    fn test_invalid_offsets() {
        agave_logger::setup();

        let mut instruction_data = vec![0u8; DATA_START];
        let offsets = SecpSignatureOffsets::default();
        instruction_data[0] = 1;
        wincode::serialize_into(&mut instruction_data[1..], &offsets).unwrap();
        instruction_data.truncate(instruction_data.len() - 1);
        let feature_set = FeatureSet::all_enabled();

        assert_eq!(
            test_verify_with_alignment(verify, &instruction_data, &[&[0u8; 100]], &feature_set),
            Err(PrecompileError::InvalidInstructionDataSize)
        );

        let offsets = SecpSignatureOffsets {
            signature_instruction_index: 1,
            ..SecpSignatureOffsets::default()
        };
        assert_eq!(
            test_case(1, &offsets),
            Err(PrecompileError::InvalidInstructionDataSize)
        );

        let offsets = SecpSignatureOffsets {
            message_instruction_index: 1,
            ..SecpSignatureOffsets::default()
        };
        assert_eq!(
            test_case(1, &offsets),
            Err(PrecompileError::InvalidDataOffsets)
        );

        let offsets = SecpSignatureOffsets {
            eth_address_instruction_index: 1,
            ..SecpSignatureOffsets::default()
        };
        assert_eq!(
            test_case(1, &offsets),
            Err(PrecompileError::InvalidDataOffsets)
        );
    }

    #[test]
    fn test_message_data_offsets() {
        let offsets = SecpSignatureOffsets {
            message_data_offset: 99,
            message_data_size: 1,
            ..SecpSignatureOffsets::default()
        };
        assert_eq!(
            test_case(1, &offsets),
            Err(PrecompileError::InvalidSignature)
        );

        let offsets = SecpSignatureOffsets {
            message_data_offset: 100,
            message_data_size: 1,
            ..SecpSignatureOffsets::default()
        };
        assert_eq!(
            test_case(1, &offsets),
            Err(PrecompileError::InvalidSignature)
        );

        let offsets = SecpSignatureOffsets {
            message_data_offset: 100,
            message_data_size: 1000,
            ..SecpSignatureOffsets::default()
        };
        assert_eq!(
            test_case(1, &offsets),
            Err(PrecompileError::InvalidSignature)
        );

        let offsets = SecpSignatureOffsets {
            message_data_offset: u16::MAX,
            message_data_size: u16::MAX,
            ..SecpSignatureOffsets::default()
        };
        assert_eq!(
            test_case(1, &offsets),
            Err(PrecompileError::InvalidSignature)
        );
    }

    #[test]
    fn test_eth_offset() {
        let offsets = SecpSignatureOffsets {
            eth_address_offset: u16::MAX,
            ..SecpSignatureOffsets::default()
        };
        assert_eq!(
            test_case(1, &offsets),
            Err(PrecompileError::InvalidSignature)
        );

        let offsets = SecpSignatureOffsets {
            eth_address_offset: 100 - HASHED_PUBKEY_SERIALIZED_SIZE as u16 + 1,
            ..SecpSignatureOffsets::default()
        };
        assert_eq!(
            test_case(1, &offsets),
            Err(PrecompileError::InvalidSignature)
        );
    }

    #[test]
    fn test_signature_offset() {
        let offsets = SecpSignatureOffsets {
            signature_offset: u16::MAX,
            ..SecpSignatureOffsets::default()
        };
        assert_eq!(
            test_case(1, &offsets),
            Err(PrecompileError::InvalidSignature)
        );

        let offsets = SecpSignatureOffsets {
            signature_offset: 100 - SIGNATURE_SERIALIZED_SIZE as u16 + 1,
            ..SecpSignatureOffsets::default()
        };
        assert_eq!(
            test_case(1, &offsets),
            Err(PrecompileError::InvalidSignature)
        );
    }

    #[test]
    fn test_count_is_zero_but_sig_data_exists() {
        agave_logger::setup();

        let mut instruction_data = vec![0u8; DATA_START];
        let offsets = SecpSignatureOffsets::default();
        instruction_data[0] = 0;
        wincode::serialize_into(&mut instruction_data[1..], &offsets).unwrap();
        let feature_set = FeatureSet::all_enabled();

        assert_eq!(
            test_verify_with_alignment(verify, &instruction_data, &[&[0u8; 100]], &feature_set),
            Err(PrecompileError::InvalidInstructionDataSize)
        );
    }

    #[test]
    fn test_secp256k1() {
        agave_logger::setup();
        let offsets = SecpSignatureOffsets::default();
        assert_eq!(
            wincode::serialized_size(&offsets).unwrap() as usize,
            SIGNATURE_OFFSETS_SERIALIZED_SIZE
        );

        let signing_key = new_signing_key();
        let message_arr = b"hello";
        let eth_address = eth_address_from_signing_key(&signing_key);
        let (signature, recovery_id) = sign_recoverable(&signing_key, message_arr);
        let mut instruction = new_secp256k1_instruction_with_signature(
            message_arr,
            &signature,
            recovery_id,
            &eth_address,
        );
        let feature_set = FeatureSet::all_enabled();
        assert!(
            test_verify_with_alignment(
                verify,
                &instruction.data,
                &[&instruction.data],
                &feature_set
            )
            .is_ok()
        );

        let index = rand::rng().random_range(0..instruction.data.len());
        instruction.data[index] = instruction.data[index].wrapping_add(12);
        assert!(
            test_verify_with_alignment(
                verify,
                &instruction.data,
                &[&instruction.data],
                &feature_set
            )
            .is_err()
        );
    }

    // Signatures are malleable.
    #[test]
    fn test_malleability() {
        agave_logger::setup();

        let signing_key = new_signing_key();
        let eth_address = eth_address_from_signing_key(&signing_key);

        let message = b"hello";
        let (signature, recovery_id) = sign_recoverable(&signing_key, message);

        // Flip the S value in the signature to make a different but valid signature.
        let alt_signature = negate_s(&signature);
        let alt_recovery_id = recovery_id ^ 1;

        let mut data: Vec<u8> = vec![];
        let mut both_offsets = vec![];

        // Verify both signatures of the same message.
        let sigs = [(signature, recovery_id), (alt_signature, alt_recovery_id)];
        for (signature, recovery_id) in sigs.iter() {
            let signature_offset = data.len();
            data.extend(signature);
            data.push(*recovery_id);
            let eth_address_offset = data.len();
            data.extend(eth_address);
            let message_data_offset = data.len();
            data.extend(message);

            let data_start = 1 + SIGNATURE_OFFSETS_SERIALIZED_SIZE * 2;

            let offsets = SecpSignatureOffsets {
                signature_offset: (signature_offset + data_start) as u16,
                signature_instruction_index: 0,
                eth_address_offset: (eth_address_offset + data_start) as u16,
                eth_address_instruction_index: 0,
                message_data_offset: (message_data_offset + data_start) as u16,
                message_data_size: message.len() as u16,
                message_instruction_index: 0,
            };

            both_offsets.push(offsets);
        }

        let mut instruction_data: Vec<u8> = vec![2];

        for offsets in both_offsets {
            let offsets = wincode::serialize(&offsets).unwrap();
            instruction_data.extend(offsets);
        }

        instruction_data.extend(data);

        test_verify_with_alignment(
            verify,
            &instruction_data,
            &[&instruction_data],
            &FeatureSet::all_enabled(),
        )
        .unwrap();
    }

    #[test]
    fn test_high_s_malleability_and_invalid_signatures() {
        agave_logger::setup();

        let signing_key = new_signing_key();
        let eth_address = eth_address_from_signing_key(&signing_key);

        let message = b"hello";
        let (signature, recovery_id) = sign_recoverable(&signing_key, message);

        let alt_signature = negate_s(&signature);
        let alt_recovery_id = recovery_id ^ 1;

        let valid_instruction = new_secp256k1_instruction_with_signature(
            message,
            &alt_signature,
            alt_recovery_id,
            &eth_address,
        )
        .data;
        assert_verify_result(&valid_instruction, Ok(()));

        let mut zero_r_signature = signature;
        zero_r_signature[..32].fill(0);
        let zero_r_instruction = new_secp256k1_instruction_with_signature(
            message,
            &zero_r_signature,
            recovery_id,
            &eth_address,
        )
        .data;
        assert_verify_result(&zero_r_instruction, Err(PrecompileError::InvalidSignature));

        let mut zero_s_signature = signature;
        zero_s_signature[32..].fill(0);
        let zero_s_instruction = new_secp256k1_instruction_with_signature(
            message,
            &zero_s_signature,
            recovery_id,
            &eth_address,
        )
        .data;
        assert_verify_result(&zero_s_instruction, Err(PrecompileError::InvalidSignature));

        let mut overflow_r_signature = signature;
        overflow_r_signature[..32].copy_from_slice(&SECP256K1_ORDER);
        let overflow_r_instruction = new_secp256k1_instruction_with_signature(
            message,
            &overflow_r_signature,
            recovery_id,
            &eth_address,
        )
        .data;
        assert_verify_result(
            &overflow_r_instruction,
            Err(PrecompileError::InvalidSignature),
        );

        let mut overflow_s_signature = signature;
        overflow_s_signature[32..].copy_from_slice(&SECP256K1_ORDER);
        let overflow_s_instruction = new_secp256k1_instruction_with_signature(
            message,
            &overflow_s_signature,
            recovery_id,
            &eth_address,
        )
        .data;
        assert_verify_result(
            &overflow_s_instruction,
            Err(PrecompileError::InvalidSignature),
        );

        let x_reduced_even_instruction =
            new_secp256k1_instruction_with_signature(message, &signature, 2, &eth_address).data;
        assert_verify_result(
            &x_reduced_even_instruction,
            Err(PrecompileError::InvalidSignature),
        );

        let x_reduced_odd_instruction =
            new_secp256k1_instruction_with_signature(message, &signature, 3, &eth_address).data;
        assert_verify_result(
            &x_reduced_odd_instruction,
            Err(PrecompileError::InvalidSignature),
        );
    }

    #[test]
    fn test_signature_parse_errors_take_priority_over_offset_errors() {
        let signing_key = new_signing_key();
        let eth_address = eth_address_from_signing_key(&signing_key);

        let message = b"hello";
        let (signature, recovery_id) = sign_recoverable(&signing_key, message);

        // Point the eth address at a non-existent instruction so the offset
        // check fails whenever it is reached.
        let with_bad_eth_address_offset = |mut instruction_data: Vec<u8>| {
            let offsets_end = 1usize
                .checked_add(SIGNATURE_OFFSETS_SERIALIZED_SIZE)
                .unwrap();
            let mut offsets: SecpSignatureOffsets =
                wincode::deserialize(&instruction_data[1..offsets_end]).unwrap();
            offsets.eth_address_instruction_index = 1;
            wincode::serialize_into(&mut instruction_data[1..], &offsets).unwrap();
            instruction_data
        };

        // A well-formed signature reaches the offset check.
        let valid_instruction = with_bad_eth_address_offset(
            new_secp256k1_instruction_with_signature(
                message,
                &signature,
                recovery_id,
                &eth_address,
            )
            .data,
        );
        assert_verify_result(&valid_instruction, Err(PrecompileError::InvalidDataOffsets));

        // An out-of-range recovery id is rejected before the offset check.
        let invalid_recovery_id_instruction = with_bad_eth_address_offset(
            new_secp256k1_instruction_with_signature(message, &signature, 4, &eth_address).data,
        );
        assert_verify_result(
            &invalid_recovery_id_instruction,
            Err(PrecompileError::InvalidRecoveryId),
        );

        // A scalar at or above the curve order is rejected before the offset check.
        let mut overflow_s_signature = signature;
        overflow_s_signature[32..].copy_from_slice(&SECP256K1_ORDER);
        let overflow_s_instruction = with_bad_eth_address_offset(
            new_secp256k1_instruction_with_signature(
                message,
                &overflow_s_signature,
                recovery_id,
                &eth_address,
            )
            .data,
        );
        assert_verify_result(
            &overflow_s_instruction,
            Err(PrecompileError::InvalidSignature),
        );

        // A zero scalar is only rejected during recovery, after the offset check.
        let mut zero_s_signature = signature;
        zero_s_signature[32..].fill(0);
        let zero_s_instruction = with_bad_eth_address_offset(
            new_secp256k1_instruction_with_signature(
                message,
                &zero_s_signature,
                recovery_id,
                &eth_address,
            )
            .data,
        );
        assert_verify_result(
            &zero_s_instruction,
            Err(PrecompileError::InvalidDataOffsets),
        );
    }

    fn assert_verify_result(instruction_data: &[u8], expected: Result<(), PrecompileError>) {
        assert_eq!(
            test_verify_with_alignment(
                verify,
                instruction_data,
                &[instruction_data],
                &FeatureSet::all_enabled(),
            ),
            expected
        );
    }
}
