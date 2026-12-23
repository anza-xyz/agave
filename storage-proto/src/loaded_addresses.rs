use {prost::Message, solana_message::v0::LoadedAddresses, solana_pubkey::Pubkey};

#[derive(Clone, PartialEq, Message)]
struct LoadedAddressesOnly {
    #[prost(bytes = "vec", repeated, tag = "12")]
    writable: Vec<Vec<u8>>,

    #[prost(bytes = "vec", repeated, tag = "13")]
    readonly: Vec<Vec<u8>>,
}

#[derive(Debug, thiserror::Error)]
pub enum LoadedAddressesDecodeError {
    #[error("invalid metadata protobuf: {0}")]
    Protobuf(#[from] prost::DecodeError),

    #[error("invalid {field} address length: expected 32 bytes, got {length}")]
    InvalidAddressLength { field: &'static str, length: usize },
}

/// Decodes loaded addresses from protobuf-encoded `TransactionStatusMeta`.
///
/// Preserves the order and duplicates within each address list.
/// Missing address fields represent empty lists.
///
/// Unrelated fields are skipped according to their encoded wire type;
/// their schema and nested contents are not validated.
pub fn decode_loaded_addresses(
    bytes: &[u8],
) -> Result<LoadedAddresses, LoadedAddressesDecodeError> {
    let decoded = LoadedAddressesOnly::decode(bytes)?;

    Ok(LoadedAddresses {
        writable: decode_addresses(decoded.writable, "writable")?,
        readonly: decode_addresses(decoded.readonly, "readonly")?,
    })
}

fn decode_addresses(
    addresses: Vec<Vec<u8>>,
    field: &'static str,
) -> Result<Vec<Pubkey>, LoadedAddressesDecodeError> {
    addresses
        .into_iter()
        .map(Pubkey::try_from)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|bytes| LoadedAddressesDecodeError::InvalidAddressLength {
            field,
            length: bytes.len(),
        })
}

#[cfg(test)]
mod tests {
    use {
        super::*, crate::convert::generated, solana_transaction_error::TransactionError,
        solana_transaction_status::TransactionStatusMeta,
    };

    #[test]
    fn test_decode_loaded_addresses_matches_full_decoder() {
        let writable = Pubkey::new_from_array([1; 32]);
        let readonly = Pubkey::new_from_array([2; 32]);
        let expected = LoadedAddresses {
            writable: vec![writable, readonly, writable],
            readonly: vec![readonly, writable],
        };

        for status in [Ok(()), Err(TransactionError::AccountNotFound)] {
            let metadata: generated::TransactionStatusMeta = TransactionStatusMeta {
                status,
                loaded_addresses: expected.clone(),
                log_messages: Some(vec!["x".repeat(8192)]),
                ..TransactionStatusMeta::default()
            }
            .into();
            let encoded = metadata.encode_to_vec();

            let full = generated::TransactionStatusMeta::decode(encoded.as_slice()).unwrap();
            let full = TransactionStatusMeta::try_from(full).unwrap();
            let partial = decode_loaded_addresses(&encoded).unwrap();

            assert_eq!(partial, expected);
            assert_eq!(partial, full.loaded_addresses);
        }
    }

    #[test]
    fn test_decode_loaded_addresses_without_address_fields() {
        assert_eq!(
            decode_loaded_addresses(&[]).unwrap(),
            LoadedAddresses::default(),
        );
    }

    #[test]
    fn test_decode_loaded_addresses_handles_reordered_fields() {
        // Readonly field first, then a log, then writable.
        let mut encoded = vec![0x6a, 0x20];
        encoded.extend_from_slice(&[2; 32]);
        encoded.extend_from_slice(&[0x32, 0x01, b'x']);
        encoded.extend_from_slice(&[0x62, 0x20]);
        encoded.extend_from_slice(&[1; 32]);

        // Unknown field 20, varint value 7.
        encoded.extend_from_slice(&[0xa0, 0x01, 0x07]);

        let full = generated::TransactionStatusMeta::decode(encoded.as_slice()).unwrap();
        let full = TransactionStatusMeta::try_from(full).unwrap();
        let partial = decode_loaded_addresses(&encoded).unwrap();

        assert_eq!(partial, full.loaded_addresses);
        assert_eq!(partial.writable, vec![Pubkey::new_from_array([1; 32])]);
        assert_eq!(partial.readonly, vec![Pubkey::new_from_array([2; 32])]);
    }

    #[test]
    fn test_decode_loaded_addresses_rejects_invalid_lengths() {
        for field in ["writable", "readonly"] {
            for length in [0usize, 31, 33] {
                let mut metadata = generated::TransactionStatusMeta::default();
                let addresses = vec![vec![0; length]];

                if field == "writable" {
                    metadata.loaded_writable_addresses = addresses;
                } else {
                    metadata.loaded_readonly_addresses = addresses;
                }

                let encoded = metadata.encode_to_vec();
                assert!(TransactionStatusMeta::try_from(metadata).is_err());

                assert!(matches!(
                    decode_loaded_addresses(&encoded),
                    Err(LoadedAddressesDecodeError::InvalidAddressLength {
                        field: actual_field,
                        length: actual_length,
                    }) if actual_field == field && actual_length == length
                ));
            }
        }
    }

    #[test]
    fn test_decode_loaded_addresses_rejects_malformed_protobuf() {
        let cases: &[&[u8]] = &[
            &[0x60, 0x00],       // Writable address with varint wire type.
            &[0x68, 0x00],       // Readonly address with varint wire type.
            &[0x62, 0x20, 0x00], // Truncated writable address.
            &[0x6a, 0x20, 0x00], // Truncated readonly address.
            &[0x32, 0x02, b'x'], // Truncated unrelated field.
        ];

        for encoded in cases {
            assert!(matches!(
                decode_loaded_addresses(encoded),
                Err(LoadedAddressesDecodeError::Protobuf(_)),
            ));
        }
    }

    #[test]
    fn test_decode_loaded_addresses_skips_unrelated_contents() {
        let cases: &[&[u8]] = &[
            &[0x32, 0x01, 0xff], // Invalid log UTF-8.
            &[0x0a, 0x00],       // Error message without serialized error bytes.
        ];

        for encoded in cases {
            let mut encoded = encoded.to_vec();
            encoded.extend_from_slice(&[0x62, 0x20]);
            encoded.extend_from_slice(&[3; 32]);

            assert_eq!(
                decode_loaded_addresses(&encoded).unwrap(),
                LoadedAddresses {
                    writable: vec![Pubkey::new_from_array([3; 32])],
                    readonly: vec![],
                },
            );
        }
    }
}
