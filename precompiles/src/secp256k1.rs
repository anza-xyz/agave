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

    // Known answers from the `libsecp256k1` backend the precompile used before
    // switching to `k256`.
    #[test]
    fn test_known_answers() {
        const SECRET_KEY: [u8; 32] = [
            0x4e, 0xfd, 0x59, 0x77, 0xa0, 0x6a, 0xcd, 0x6c, 0x2d, 0x96, 0x14, 0xdd, 0x4d, 0x9d,
            0xc2, 0x93, 0x10, 0xde, 0x89, 0x68, 0x0d, 0xc4, 0xd7, 0x79, 0x03, 0x08, 0xb9, 0x3d,
            0x50, 0x98, 0x84, 0x77,
        ];
        const ETH_ADDRESS: [u8; HASHED_PUBKEY_SERIALIZED_SIZE] = [
            0xf4, 0x85, 0xc5, 0x3d, 0x35, 0x1d, 0xb2, 0x1f, 0x90, 0x33, 0xc8, 0xc1, 0x51, 0xf5,
            0x6b, 0x1f, 0x39, 0xaa, 0xf8, 0x31,
        ];
        // The signature of `b"hello"` with `SECRET_KEY`.
        const SIGNATURE: [u8; SIGNATURE_SERIALIZED_SIZE] = [
            0x78, 0x01, 0x48, 0x37, 0xf4, 0xdd, 0x62, 0x42, 0xd0, 0x3f, 0x8e, 0x87, 0x90, 0x42,
            0x6b, 0xf9, 0x24, 0x71, 0xb5, 0x3b, 0x8f, 0x78, 0xd2, 0xc0, 0xf4, 0xb1, 0xf9, 0xfa,
            0x59, 0x57, 0x96, 0x3b, 0x15, 0x28, 0x57, 0xd4, 0x9c, 0xc1, 0x2e, 0x9c, 0xfd, 0x92,
            0xd2, 0xe4, 0x01, 0x71, 0x87, 0xca, 0x5c, 0x6c, 0x5b, 0x14, 0x37, 0xf6, 0x16, 0xb7,
            0xe5, 0xeb, 0x21, 0x4a, 0x0c, 0x7d, 0xd5, 0xab,
        ];
        const RECOVERY_ID: u8 = 0;
        // `SIGNATURE` with `s` negated, which recovers the same public key
        // with the flipped recovery id.
        const HIGH_S_SIGNATURE: [u8; SIGNATURE_SERIALIZED_SIZE] = [
            0x78, 0x01, 0x48, 0x37, 0xf4, 0xdd, 0x62, 0x42, 0xd0, 0x3f, 0x8e, 0x87, 0x90, 0x42,
            0x6b, 0xf9, 0x24, 0x71, 0xb5, 0x3b, 0x8f, 0x78, 0xd2, 0xc0, 0xf4, 0xb1, 0xf9, 0xfa,
            0x59, 0x57, 0x96, 0x3b, 0xea, 0xd7, 0xa8, 0x2b, 0x63, 0x3e, 0xd1, 0x63, 0x02, 0x6d,
            0x2d, 0x1b, 0xfe, 0x8e, 0x78, 0x34, 0x5e, 0x42, 0x81, 0xd2, 0x77, 0x52, 0x89, 0x83,
            0xd9, 0xe7, 0x3d, 0x42, 0xc3, 0xb8, 0x6b, 0x96,
        ];
        // A signature of `X_REDUCED_MESSAGE` whose `r` is small enough that
        // `r + n` is below the field modulus, so all four recovery ids recover
        // a public key.
        const X_REDUCED_MESSAGE: &[u8] = b"secp256k1 precompile x-reduced";
        const X_REDUCED_SIGNATURE: [u8; SIGNATURE_SERIALIZED_SIZE] = [
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x84, 0xd6, 0x02, 0xf5, 0x8a, 0x82, 0x5a, 0x63, 0xee, 0xe5, 0x3c, 0xf3,
            0x9a, 0xda, 0x1f, 0x1e, 0xf9, 0xbe, 0xdb, 0x68, 0xd9, 0x2d, 0xf0, 0xc4, 0x86, 0x8d,
            0xa2, 0xb7, 0x2c, 0xaf, 0xe7, 0xbb, 0x98, 0xd1, 0x08, 0x36, 0x89, 0x31, 0x7e, 0x8c,
            0x7f, 0x43, 0x65, 0x9a, 0xf3, 0x1e, 0xd1, 0x49,
        ];
        // The eth addresses recovered with recovery ids 0 through 3.
        const X_REDUCED_ETH_ADDRESSES: [[u8; HASHED_PUBKEY_SERIALIZED_SIZE]; 4] = [
            [
                0xea, 0x40, 0xd8, 0x51, 0x7e, 0x1f, 0x4a, 0x06, 0xff, 0xde, 0x70, 0xdd, 0xae, 0x37,
                0x32, 0xee, 0x47, 0x12, 0x29, 0x30,
            ],
            [
                0x73, 0x16, 0x36, 0x8f, 0xe6, 0xd6, 0x05, 0xa4, 0xdf, 0x84, 0xa5, 0xfc, 0xe3, 0x10,
                0xd8, 0x26, 0xda, 0x94, 0xa8, 0x90,
            ],
            [
                0x0e, 0x63, 0xef, 0xde, 0xaa, 0x50, 0x15, 0xb0, 0x2f, 0x43, 0x11, 0x9e, 0x6f, 0xb6,
                0x38, 0x7d, 0xe1, 0xd8, 0x09, 0x2c,
            ],
            [
                0xd6, 0x87, 0xb2, 0xe1, 0x4b, 0x71, 0x16, 0xc1, 0x4f, 0x70, 0x46, 0x52, 0x38, 0xaf,
                0x6c, 0x09, 0xb5, 0xea, 0x4a, 0xdd,
            ],
        ];

        let message = b"hello";
        let instruction =
            |message: &[u8],
             signature: &[u8; SIGNATURE_SERIALIZED_SIZE],
             recovery_id: u8,
             eth_address: &[u8; HASHED_PUBKEY_SERIALIZED_SIZE]| {
                new_secp256k1_instruction_with_signature(
                    message,
                    signature,
                    recovery_id,
                    eth_address,
                )
                .data
            };

        // Key derivation and signing match too.
        let signing_key = SigningKey::from_slice(&SECRET_KEY).unwrap();
        assert_eq!(eth_address_from_signing_key(&signing_key), ETH_ADDRESS);
        assert_eq!(
            sign_recoverable(&signing_key, message),
            (SIGNATURE, RECOVERY_ID)
        );

        assert_verify_result(
            &instruction(message, &SIGNATURE, RECOVERY_ID, &ETH_ADDRESS),
            Ok(()),
        );
        assert_verify_result(
            &instruction(message, &HIGH_S_SIGNATURE, RECOVERY_ID ^ 1, &ETH_ADDRESS),
            Ok(()),
        );
        assert_verify_result(
            &instruction(message, &SIGNATURE, RECOVERY_ID ^ 1, &ETH_ADDRESS),
            Err(PrecompileError::InvalidSignature),
        );

        for (recovery_id, eth_address) in X_REDUCED_ETH_ADDRESSES.iter().enumerate() {
            let recovery_id = recovery_id as u8;
            assert_verify_result(
                &instruction(
                    X_REDUCED_MESSAGE,
                    &X_REDUCED_SIGNATURE,
                    recovery_id,
                    eth_address,
                ),
                Ok(()),
            );
            // Each recovery id recovers a different key.
            assert_verify_result(
                &instruction(
                    X_REDUCED_MESSAGE,
                    &X_REDUCED_SIGNATURE,
                    recovery_id ^ 1,
                    eth_address,
                ),
                Err(PrecompileError::InvalidSignature),
            );
        }

        for recovery_id in [4, 5, u8::MAX] {
            assert_verify_result(
                &instruction(message, &SIGNATURE, recovery_id, &ETH_ADDRESS),
                Err(PrecompileError::InvalidRecoveryId),
            );
        }

        // `r` or `s` at or above the curve order is rejected before the
        // recovery id is checked, and a zero one only after it.
        for half in [0..32, 32..64] {
            for (value, is_zero) in [
                ([0u8; 32], true),
                (SECP256K1_ORDER, false),
                ([0xff; 32], false),
            ] {
                let mut signature = SIGNATURE;
                signature[half.clone()].copy_from_slice(&value);
                for recovery_id in [0, 1, 2, 3, 4, u8::MAX] {
                    let expected = if is_zero && recovery_id >= 4 {
                        PrecompileError::InvalidRecoveryId
                    } else {
                        PrecompileError::InvalidSignature
                    };
                    assert_verify_result(
                        &instruction(message, &signature, recovery_id, &ETH_ADDRESS),
                        Err(expected),
                    );
                }
            }
        }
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
