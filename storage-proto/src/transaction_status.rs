use {crate::convert::generated, prost::Message, solana_transaction_error::TransactionResult};

#[derive(Clone, PartialEq, Message)]
struct TransactionStatusOnly {
    #[prost(message, optional, tag = "1")]
    err: Option<generated::TransactionError>,
}

#[derive(Debug, thiserror::Error)]
pub enum StatusDecodeError {
    #[error("invalid metadata protobuf: {0}")]
    Protobuf(#[from] prost::DecodeError),

    #[error("invalid transaction error encoding: {0}")]
    TransactionErrorEncoding(#[from] wincode::ReadError),
}

/// Decodes the transaction status from protobuf-encoded `TransactionStatusMeta`.
///
/// Fields other than `err` are skipped without validating their contents.
/// This includes log UTF-8 and loaded-address lengths.
///
/// An absent `err` field represents transaction success. A present `err`
/// field must contain a decodable transaction error.
///
/// The outer result reports decoding failures. The inner result reports
/// whether the transaction succeeded or failed.
pub fn decode_transaction_status(bytes: &[u8]) -> Result<TransactionResult<()>, StatusDecodeError> {
    let decoded = TransactionStatusOnly::decode(bytes)?;

    let status = match decoded.err {
        None => Ok(()),
        Some(error) => Err(wincode::deserialize(&error.err)?),
    };

    Ok(status)
}

#[cfg(test)]
mod tests {
    use {
        super::*, solana_instruction_error::InstructionError,
        solana_transaction_error::TransactionError,
        solana_transaction_status::TransactionStatusMeta,
    };

    fn encode_metadata(status: TransactionResult<()>) -> Vec<u8> {
        let metadata: generated::TransactionStatusMeta = TransactionStatusMeta {
            status,
            log_messages: Some(vec!["example log".to_owned()]),
            ..TransactionStatusMeta::default()
        }
        .into();

        metadata.encode_to_vec()
    }

    #[test]
    fn test_decode_transaction_status_matches_full_decoder() {
        let statuses = [
            Ok(()),
            Err(TransactionError::AccountNotFound),
            Err(TransactionError::InstructionError(
                2,
                InstructionError::Custom(42),
            )),
        ];

        for expected in statuses {
            let encoded = encode_metadata(expected.clone());

            let full = generated::TransactionStatusMeta::decode(encoded.as_slice())
                .expect("fixture should decode");

            let full = TransactionStatusMeta::try_from(full).expect("fixture should convert");

            let partial = decode_transaction_status(&encoded).expect("status should decode");

            assert_eq!(full.status, expected);
            assert_eq!(partial, full.status);
        }
    }

    #[test]
    fn test_decode_transaction_status_after_log_field() {
        let expected = Err(TransactionError::AccountNotFound);

        let mut encoded = vec![0x32, 0x01, b'x'];
        encoded.extend_from_slice(&encode_metadata(expected.clone()));

        assert_eq!(
            decode_transaction_status(&encoded).expect("status should decode"),
            expected,
        );
    }

    #[test]
    fn test_decode_transaction_status_rejects_truncated_field() {
        let encoded = [0x32, 0x02, b'x'];

        assert!(matches!(
            decode_transaction_status(&encoded),
            Err(StatusDecodeError::Protobuf(_)),
        ));
    }

    #[test]
    fn test_decode_transaction_status_rejects_wrong_error_wire_type() {
        let encoded = [0x08, 0x00];

        assert!(matches!(
            decode_transaction_status(&encoded),
            Err(StatusDecodeError::Protobuf(_)),
        ));
    }

    #[test]
    fn test_decode_transaction_status_rejects_empty_error_encoding() {
        let encoded = [0x0a, 0x00];

        assert!(matches!(
            decode_transaction_status(&encoded),
            Err(StatusDecodeError::TransactionErrorEncoding(_)),
        ));
    }

    #[test]
    fn test_decode_transaction_status_skips_invalid_log_contents() {
        let encoded = &[0x32, 0x01, 0xff][..];

        assert!(generated::TransactionStatusMeta::decode(encoded).is_err());

        assert_eq!(
            decode_transaction_status(encoded).expect("status should decode"),
            Ok(()),
        );
    }

    #[test]
    fn test_decode_transaction_status_skips_invalid_address_contents() {
        let encoded = &[0x62, 0x01, 0x00][..];

        let full = generated::TransactionStatusMeta::decode(encoded)
            .expect("protobuf framing should be valid");

        assert!(TransactionStatusMeta::try_from(full).is_err());

        assert_eq!(
            decode_transaction_status(encoded).expect("status should decode"),
            Ok(()),
        );
    }

    #[test]
    fn test_decode_transaction_status_skips_unrelated_schema_validation() {
        let cases: &[&[u8]] = &[
            &[0x30, 0x00],       // Log field with the wrong wire type.
            &[0x2a, 0x01, 0x00], // Inner-instructions message with an invalid tag.
        ];

        for encoded in cases {
            assert!(generated::TransactionStatusMeta::decode(*encoded).is_err());
            assert_eq!(decode_transaction_status(encoded).unwrap(), Ok(()));
        }
    }

    #[test]
    fn test_decode_transaction_status_rejects_truncation_after_error() {
        let mut encoded = encode_metadata(Err(TransactionError::AccountNotFound));
        encoded.extend_from_slice(&[0x32, 0x02, b'x']);

        assert!(matches!(
            decode_transaction_status(&encoded),
            Err(StatusDecodeError::Protobuf(_)),
        ));
    }

    #[test]
    fn test_decode_transaction_status_merges_duplicate_error_messages() {
        let cases = [
            (
                encode_metadata(Err(TransactionError::AccountInUse)),
                Err(TransactionError::AccountInUse),
            ),
            (vec![0x0a, 0x00], Err(TransactionError::AccountNotFound)),
        ];

        for (suffix, expected) in cases {
            let mut encoded = encode_metadata(Err(TransactionError::AccountNotFound));
            encoded.extend_from_slice(&suffix);

            let full = generated::TransactionStatusMeta::decode(encoded.as_slice()).unwrap();
            let full = TransactionStatusMeta::try_from(full).unwrap();
            let partial = decode_transaction_status(&encoded).unwrap();

            assert_eq!(full.status, expected);
            assert_eq!(partial, full.status);
        }
    }
}
