#![cfg(feature = "agave-unstable-api")]
#![allow(clippy::arithmetic_side_effects)]

pub use {
    crate::extract_memos::extract_and_fmt_memos,
    solana_reward_info::RewardType,
    solana_transaction_status_client_types::{
        ConfirmedTransactionStatusWithSignature, EncodeError, EncodedConfirmedBlock,
        EncodedConfirmedTransactionWithStatusMeta, EncodedTransaction,
        EncodedTransactionWithStatusMeta, InnerInstruction, InnerInstructions, Reward, Rewards,
        TransactionBinaryEncoding, TransactionConfirmationStatus, TransactionDetails,
        TransactionStatus, TransactionStatusMeta, TransactionTokenBalance, UiAccountsList,
        UiAddressTableLookup, UiCompiledInstruction, UiConfirmedBlock, UiInnerInstructions,
        UiInstruction, UiInstructionData, UiInstructionDataTag, UiLoadedAddresses, UiMessage,
        UiParsedInstruction, UiParsedMessage, UiPartiallyDecodedInstruction, UiRawMessage,
        UiReturnDataEncoding, UiTransaction, UiTransactionEncoding, UiTransactionReturnData,
        UiTransactionStatusMeta, UiTransactionTokenBalance, option_serializer,
    },
};
use {
    crate::{
        option_serializer::OptionSerializer,
        parse_accounts::{
            parse_legacy_message_accounts, parse_v0_message_accounts, parse_v1_message_accounts,
        },
        parse_instruction::parse,
    },
    agave_reserved_account_keys::ReservedAccountKeys,
    base64::{Engine, prelude::BASE64_STANDARD},
    serde::{Deserialize, Serialize},
    solana_clock::{Slot, UnixTimestamp},
    solana_entry::block_component::VersionedBlockMarker,
    solana_hash::Hash,
    solana_instruction::TRANSACTION_LEVEL_STACK_HEIGHT,
    solana_message::{
        AccountKeys, Message, VersionedMessage,
        compiled_instruction::CompiledInstruction,
        v0::{self, LoadedAddresses, LoadedMessage},
    },
    solana_pubkey::Pubkey,
    solana_signature::Signature,
    solana_transaction::{
        Transaction,
        versioned::{TransactionVersion, VersionedTransaction},
    },
    solana_transaction_error::TransactionError,
    solana_transaction_status_client_types::UiTransactionConfig,
    std::collections::HashSet,
    thiserror::Error,
};

pub mod extract_memos;
pub mod parse_accounts;
pub mod parse_address_lookup_table;
pub mod parse_associated_token;
pub mod parse_bpf_loader;
pub mod parse_instruction;
pub mod parse_stake;
pub mod parse_system;
pub mod parse_token;
pub mod parse_vote;
pub mod token_balances;

fn serialize_versioned_transaction(transaction: &VersionedTransaction) -> Vec<u8> {
    wincode::serialize(transaction).expect("serialize versioned transaction")
}

pub struct BlockEncodingOptions {
    pub transaction_details: TransactionDetails,
    pub show_rewards: bool,
    pub max_supported_transaction_version: Option<u8>,
}

/// Encoding for a transaction and the raw instructions in its JSON representation.
#[derive(Clone, Copy)]
pub struct TransactionEncoding {
    transaction: UiTransactionEncoding,
    instruction_data: TransactionBinaryEncoding,
}

impl TransactionEncoding {
    pub fn new(
        transaction: UiTransactionEncoding,
        instruction_data: TransactionBinaryEncoding,
    ) -> Self {
        // Binary transaction responses can still contain JSON inner instructions.
        // Preserve their historical encoding regardless of the requested option.
        let instruction_data = match transaction {
            UiTransactionEncoding::Json | UiTransactionEncoding::JsonParsed => instruction_data,
            _ => TransactionBinaryEncoding::Base58,
        };
        Self {
            transaction,
            instruction_data,
        }
    }
}

impl From<UiTransactionEncoding> for TransactionEncoding {
    fn from(transaction: UiTransactionEncoding) -> Self {
        Self::new(transaction, TransactionBinaryEncoding::Base58)
    }
}

/// Represents types that can be encoded into one of several encoding formats
pub trait Encodable {
    type Encoded;
    fn encode(&self, encoding: UiTransactionEncoding) -> Self::Encoded;
}

/// Represents types that can be encoded into one of several encoding formats
pub trait EncodableWithMeta {
    type Encoded;
    fn encode_with_meta(
        &self,
        encoding: UiTransactionEncoding,
        meta: &TransactionStatusMeta,
    ) -> Self::Encoded;
}

trait JsonAccounts {
    type Encoded;
    fn build_json_accounts(&self) -> Self::Encoded;
}

fn make_ui_partially_decoded_instruction(
    instruction: &CompiledInstruction,
    account_keys: &AccountKeys,
    stack_height: Option<u32>,
    encoding: TransactionBinaryEncoding,
) -> UiPartiallyDecodedInstruction {
    UiPartiallyDecodedInstruction {
        program_id: account_keys[instruction.program_id_index as usize].to_string(),
        accounts: instruction
            .accounts
            .iter()
            .map(|&i| account_keys[i as usize].to_string())
            .collect(),
        data: UiInstructionData::encode(&instruction.data, encoding),
        stack_height,
    }
}

pub fn parse_ui_instruction(
    instruction: &CompiledInstruction,
    account_keys: &AccountKeys,
    stack_height: Option<u32>,
) -> UiInstruction {
    parse_ui_instruction_with_encoding(
        instruction,
        account_keys,
        stack_height,
        TransactionBinaryEncoding::Base58,
    )
}

fn parse_ui_instruction_with_encoding(
    instruction: &CompiledInstruction,
    account_keys: &AccountKeys,
    stack_height: Option<u32>,
    encoding: TransactionBinaryEncoding,
) -> UiInstruction {
    let program_id = &account_keys[instruction.program_id_index as usize];
    if let Ok(parsed_instruction) = parse(program_id, instruction, account_keys, stack_height) {
        UiInstruction::Parsed(UiParsedInstruction::Parsed(parsed_instruction))
    } else {
        UiInstruction::Parsed(UiParsedInstruction::PartiallyDecoded(
            make_ui_partially_decoded_instruction(
                instruction,
                account_keys,
                stack_height,
                encoding,
            ),
        ))
    }
}

/// Maps a list of inner instructions from `solana_sdk` into a list of this
/// crate's representation of inner instructions (with instruction indices).
pub fn map_inner_instructions(
    inner_instructions: solana_message::inner_instruction::InnerInstructionsList,
) -> impl Iterator<Item = InnerInstructions> {
    inner_instructions
        .into_iter()
        .enumerate()
        .map(|(index, instructions)| InnerInstructions {
            index: index as u8,
            instructions: instructions
                .into_iter()
                .map(|info| InnerInstruction {
                    stack_height: Some(u32::from(info.stack_height)),
                    instruction: info.instruction,
                })
                .collect(),
        })
        .filter(|i| !i.instructions.is_empty())
}

pub fn parse_ui_inner_instructions(
    inner_instructions: InnerInstructions,
    account_keys: &AccountKeys,
) -> UiInnerInstructions {
    parse_ui_inner_instructions_with_encoding(
        inner_instructions,
        account_keys,
        TransactionBinaryEncoding::Base58,
    )
}

fn parse_ui_inner_instructions_with_encoding(
    inner_instructions: InnerInstructions,
    account_keys: &AccountKeys,
    encoding: TransactionBinaryEncoding,
) -> UiInnerInstructions {
    UiInnerInstructions {
        index: inner_instructions.index,
        instructions: inner_instructions
            .instructions
            .iter()
            .map(
                |InnerInstruction {
                     instruction: ix,
                     stack_height,
                 }| {
                    parse_ui_instruction_with_encoding(ix, account_keys, *stack_height, encoding)
                },
            )
            .collect(),
    }
}

fn build_simple_ui_transaction_status_meta(
    meta: TransactionStatusMeta,
    show_rewards: bool,
) -> UiTransactionStatusMeta {
    UiTransactionStatusMeta {
        err: meta.status.clone().map_err(Into::into).err(),
        status: meta.status.map_err(Into::into),
        fee: meta.fee,
        pre_balances: meta.pre_balances,
        post_balances: meta.post_balances,
        inner_instructions: OptionSerializer::Skip,
        log_messages: OptionSerializer::Skip,
        pre_token_balances: meta
            .pre_token_balances
            .map(|balance| balance.into_iter().map(Into::into).collect())
            .into(),
        post_token_balances: meta
            .post_token_balances
            .map(|balance| balance.into_iter().map(Into::into).collect())
            .into(),
        rewards: if show_rewards {
            meta.rewards.into()
        } else {
            OptionSerializer::Skip
        },
        loaded_addresses: OptionSerializer::Skip,
        return_data: OptionSerializer::Skip,
        compute_units_consumed: OptionSerializer::Skip,
        cost_units: OptionSerializer::Skip,
        loaded_accounts_data_size: OptionSerializer::Skip,
    }
}

fn parse_ui_transaction_status_meta(
    meta: TransactionStatusMeta,
    static_keys: &[Pubkey],
    show_rewards: bool,
    encoding: TransactionBinaryEncoding,
) -> UiTransactionStatusMeta {
    let account_keys = AccountKeys::new(static_keys, Some(&meta.loaded_addresses));
    UiTransactionStatusMeta {
        err: meta.status.clone().map_err(Into::into).err(),
        status: meta.status.map_err(Into::into),
        fee: meta.fee,
        pre_balances: meta.pre_balances,
        post_balances: meta.post_balances,
        inner_instructions: meta
            .inner_instructions
            .map(|ixs| {
                ixs.into_iter()
                    .map(|ix| {
                        parse_ui_inner_instructions_with_encoding(ix, &account_keys, encoding)
                    })
                    .collect()
            })
            .into(),
        log_messages: meta.log_messages.into(),
        pre_token_balances: meta
            .pre_token_balances
            .map(|balance| balance.into_iter().map(Into::into).collect())
            .into(),
        post_token_balances: meta
            .post_token_balances
            .map(|balance| balance.into_iter().map(Into::into).collect())
            .into(),
        rewards: if show_rewards { meta.rewards } else { None }.into(),
        loaded_addresses: OptionSerializer::Skip,
        return_data: OptionSerializer::or_skip(
            meta.return_data.map(|return_data| return_data.into()),
        ),
        compute_units_consumed: OptionSerializer::or_skip(meta.compute_units_consumed),
        cost_units: OptionSerializer::or_skip(meta.cost_units),
        loaded_accounts_data_size: OptionSerializer::or_skip(meta.loaded_accounts_data_size),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RewardsAndNumPartitions {
    pub rewards: Rewards,
    pub num_partitions: Option<u64>,
}

#[derive(Debug, Error)]
pub enum ConvertBlockError {
    #[error("transactions missing after converted, before: {0}, after: {1}")]
    TransactionsMissing(usize, usize),
}

#[derive(Clone, Debug, PartialEq)]
pub struct ConfirmedBlock {
    pub previous_blockhash: String,
    pub blockhash: String,
    pub parent_slot: Slot,
    pub transactions: Vec<TransactionWithStatusMeta>,
    pub rewards: Rewards,
    pub num_partitions: Option<u64>,
    pub block_time: Option<UnixTimestamp>,
    pub block_height: Option<u64>,
}

// Confirmed block with type guarantees that transaction metadata
// is always present. Used for uploading to BigTable.
#[derive(Clone, Debug, PartialEq)]
pub struct VersionedConfirmedBlock {
    pub previous_blockhash: String,
    pub blockhash: String,
    pub parent_slot: Slot,
    pub transactions: Vec<VersionedTransactionWithStatusMeta>,
    pub rewards: Rewards,
    pub num_partitions: Option<u64>,
    pub block_time: Option<UnixTimestamp>,
    pub block_height: Option<u64>,
}

impl From<VersionedConfirmedBlock> for ConfirmedBlock {
    fn from(block: VersionedConfirmedBlock) -> Self {
        Self {
            previous_blockhash: block.previous_blockhash,
            blockhash: block.blockhash,
            parent_slot: block.parent_slot,
            transactions: block
                .transactions
                .into_iter()
                .map(TransactionWithStatusMeta::Complete)
                .collect(),
            rewards: block.rewards,
            num_partitions: block.num_partitions,
            block_time: block.block_time,
            block_height: block.block_height,
        }
    }
}

impl TryFrom<ConfirmedBlock> for VersionedConfirmedBlock {
    type Error = ConvertBlockError;

    fn try_from(block: ConfirmedBlock) -> Result<Self, Self::Error> {
        let expected_transaction_count = block.transactions.len();

        let txs: Vec<_> = block
            .transactions
            .into_iter()
            .filter_map(|tx| match tx {
                TransactionWithStatusMeta::MissingMetadata(_) => None,
                TransactionWithStatusMeta::Complete(tx) => Some(tx),
            })
            .collect();

        if txs.len() != expected_transaction_count {
            return Err(ConvertBlockError::TransactionsMissing(
                expected_transaction_count,
                txs.len(),
            ));
        }

        Ok(Self {
            previous_blockhash: block.previous_blockhash,
            blockhash: block.blockhash,
            parent_slot: block.parent_slot,
            transactions: txs,
            rewards: block.rewards,
            num_partitions: block.num_partitions,
            block_time: block.block_time,
            block_height: block.block_height,
        })
    }
}

impl ConfirmedBlock {
    pub fn encode_with_options(
        self,
        encoding: impl Into<TransactionEncoding>,
        options: BlockEncodingOptions,
    ) -> Result<UiConfirmedBlock, EncodeError> {
        let encoding = encoding.into();
        let (transactions, signatures) = match options.transaction_details {
            TransactionDetails::Full => (
                Some(
                    self.transactions
                        .into_iter()
                        .map(|tx_with_meta| {
                            tx_with_meta.encode(
                                encoding,
                                options.max_supported_transaction_version,
                                options.show_rewards,
                            )
                        })
                        .collect::<Result<Vec<_>, _>>()?,
                ),
                None,
            ),
            TransactionDetails::Signatures => (
                None,
                Some(
                    self.transactions
                        .into_iter()
                        .map(|tx_with_meta| tx_with_meta.transaction_signature().to_string())
                        .collect(),
                ),
            ),
            TransactionDetails::None => (None, None),
            TransactionDetails::Accounts => (
                Some(
                    self.transactions
                        .into_iter()
                        .map(|tx_with_meta| {
                            tx_with_meta.build_json_accounts(
                                options.max_supported_transaction_version,
                                options.show_rewards,
                            )
                        })
                        .collect::<Result<Vec<_>, _>>()?,
                ),
                None,
            ),
        };
        Ok(UiConfirmedBlock {
            previous_blockhash: self.previous_blockhash,
            blockhash: self.blockhash,
            parent_slot: self.parent_slot,
            transactions,
            signatures,
            rewards: if options.show_rewards {
                Some(self.rewards)
            } else {
                None
            },
            num_reward_partitions: self.num_partitions,
            block_time: self.block_time,
            block_height: self.block_height,
        })
    }
}

// Confirmed block with type guarantees that transaction metadata is always
// present, as well as the entry data and block markers needed to
// cryptographically verify the block. Used for uploading to BigTable.
pub struct VersionedConfirmedBlockWithSplitComponents {
    pub block: VersionedConfirmedBlock,
    pub entries: Vec<EntrySummary>,
    pub markers: Vec<VersionedBlockMarker>,
}

// Data needed to reconstruct an Entry, given an ordered list of transactions in
// a block. Used for uploading to BigTable.
#[derive(Clone, Copy)]
pub struct EntrySummary {
    pub num_hashes: u64,
    pub hash: Hash,
    pub num_transactions: u64,
    pub starting_transaction_index: usize,
}

#[derive(Clone, Debug, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum TransactionWithStatusMeta {
    // Very old transactions may be missing metadata
    MissingMetadata(Transaction),
    // Versioned stored transaction always have metadata
    Complete(VersionedTransactionWithStatusMeta),
}

#[derive(Clone, Debug, PartialEq)]
pub struct VersionedTransactionWithStatusMeta {
    pub transaction: VersionedTransaction,
    pub meta: TransactionStatusMeta,
}

impl TransactionWithStatusMeta {
    pub fn get_status_meta(&self) -> Option<TransactionStatusMeta> {
        match self {
            Self::MissingMetadata(_) => None,
            Self::Complete(tx_with_meta) => Some(tx_with_meta.meta.clone()),
        }
    }

    pub fn get_transaction(&self) -> VersionedTransaction {
        match self {
            Self::MissingMetadata(transaction) => VersionedTransaction::from(transaction.clone()),
            Self::Complete(tx_with_meta) => tx_with_meta.transaction.clone(),
        }
    }

    pub fn transaction_signature(&self) -> &Signature {
        match self {
            Self::MissingMetadata(transaction) => &transaction.signatures[0],
            Self::Complete(VersionedTransactionWithStatusMeta { transaction, .. }) => {
                &transaction.signatures[0]
            }
        }
    }

    pub fn encode(
        self,
        encoding: impl Into<TransactionEncoding>,
        max_supported_transaction_version: Option<u8>,
        show_rewards: bool,
    ) -> Result<EncodedTransactionWithStatusMeta, EncodeError> {
        let encoding = encoding.into();
        match self {
            Self::MissingMetadata(transaction) => Ok(EncodedTransactionWithStatusMeta {
                version: None,
                transaction: encoding
                    .encode_transaction(&transaction.into(), &LoadedAddresses::default()),
                meta: None,
            }),
            Self::Complete(tx_with_meta) => {
                tx_with_meta.encode(encoding, max_supported_transaction_version, show_rewards)
            }
        }
    }

    pub fn account_keys(&self) -> AccountKeys<'_> {
        match self {
            Self::MissingMetadata(tx) => AccountKeys::new(&tx.message.account_keys, None),
            Self::Complete(tx_with_meta) => tx_with_meta.account_keys(),
        }
    }

    fn build_json_accounts(
        self,
        max_supported_transaction_version: Option<u8>,
        show_rewards: bool,
    ) -> Result<EncodedTransactionWithStatusMeta, EncodeError> {
        match self {
            Self::MissingMetadata(ref transaction) => Ok(EncodedTransactionWithStatusMeta {
                version: None,
                transaction: transaction.build_json_accounts(),
                meta: None,
            }),
            Self::Complete(tx_with_meta) => {
                tx_with_meta.build_json_accounts(max_supported_transaction_version, show_rewards)
            }
        }
    }
}

impl VersionedTransactionWithStatusMeta {
    fn validate_version(
        &self,
        max_supported_transaction_version: Option<u8>,
    ) -> Result<Option<TransactionVersion>, EncodeError> {
        match (
            max_supported_transaction_version,
            self.transaction.version(),
        ) {
            // Set to none because old clients can't handle this field
            (None, TransactionVersion::LEGACY) => Ok(None),
            (None, TransactionVersion::Number(version)) => {
                Err(EncodeError::UnsupportedTransactionVersion(version))
            }
            (Some(_), TransactionVersion::LEGACY) => Ok(Some(TransactionVersion::LEGACY)),
            (Some(max_version), TransactionVersion::Number(version)) => {
                if version <= max_version {
                    Ok(Some(TransactionVersion::Number(version)))
                } else {
                    Err(EncodeError::UnsupportedTransactionVersion(version))
                }
            }
        }
    }

    pub fn encode(
        self,
        encoding: impl Into<TransactionEncoding>,
        max_supported_transaction_version: Option<u8>,
        show_rewards: bool,
    ) -> Result<EncodedTransactionWithStatusMeta, EncodeError> {
        let encoding = encoding.into();
        let version = self.validate_version(max_supported_transaction_version)?;

        Ok(EncodedTransactionWithStatusMeta {
            transaction: encoding
                .encode_transaction(&self.transaction, &self.meta.loaded_addresses),
            meta: Some(match encoding.transaction {
                UiTransactionEncoding::JsonParsed => parse_ui_transaction_status_meta(
                    self.meta,
                    self.transaction.message.static_account_keys(),
                    show_rewards,
                    encoding.instruction_data,
                ),
                _ => {
                    let mut meta =
                        UiTransactionStatusMeta::encode(self.meta, encoding.instruction_data);
                    if !show_rewards {
                        meta.rewards = OptionSerializer::None;
                    }
                    meta
                }
            }),
            version,
        })
    }

    pub fn account_keys(&self) -> AccountKeys<'_> {
        AccountKeys::new(
            self.transaction.message.static_account_keys(),
            Some(&self.meta.loaded_addresses),
        )
    }

    fn build_json_accounts(
        self,
        max_supported_transaction_version: Option<u8>,
        show_rewards: bool,
    ) -> Result<EncodedTransactionWithStatusMeta, EncodeError> {
        let version = self.validate_version(max_supported_transaction_version)?;
        let reserved_account_keys = ReservedAccountKeys::new_all_activated();

        let account_keys = match &self.transaction.message {
            VersionedMessage::Legacy(message) => parse_legacy_message_accounts(message),
            VersionedMessage::V0(message) => {
                let loaded_message = LoadedMessage::new_borrowed(
                    message,
                    &self.meta.loaded_addresses,
                    &reserved_account_keys.active,
                );
                parse_v0_message_accounts(&loaded_message)
            }
            VersionedMessage::V1(message) => parse_v1_message_accounts(message),
        };

        Ok(EncodedTransactionWithStatusMeta {
            transaction: EncodedTransaction::Accounts(UiAccountsList {
                signatures: self
                    .transaction
                    .signatures
                    .iter()
                    .map(ToString::to_string)
                    .collect(),
                account_keys,
            }),
            meta: Some(build_simple_ui_transaction_status_meta(
                self.meta,
                show_rewards,
            )),
            version,
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ConfirmedTransactionWithStatusMeta {
    pub slot: Slot,
    pub tx_with_meta: TransactionWithStatusMeta,
    pub block_time: Option<UnixTimestamp>,
    pub index: u32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VersionedConfirmedTransactionWithStatusMeta {
    pub slot: Slot,
    pub tx_with_meta: VersionedTransactionWithStatusMeta,
    pub block_time: Option<UnixTimestamp>,
}

impl ConfirmedTransactionWithStatusMeta {
    pub fn encode(
        self,
        encoding: impl Into<TransactionEncoding>,
        max_supported_transaction_version: Option<u8>,
    ) -> Result<EncodedConfirmedTransactionWithStatusMeta, EncodeError> {
        Ok(EncodedConfirmedTransactionWithStatusMeta {
            slot: self.slot,
            transaction: self.tx_with_meta.encode(
                encoding,
                max_supported_transaction_version,
                true,
            )?,
            block_time: self.block_time,
            transaction_index: Some(self.index),
        })
    }

    pub fn get_transaction(&self) -> VersionedTransaction {
        self.tx_with_meta.get_transaction()
    }
}

impl EncodableWithMeta for VersionedTransaction {
    type Encoded = EncodedTransaction;
    fn encode_with_meta(
        &self,
        encoding: UiTransactionEncoding,
        meta: &TransactionStatusMeta,
    ) -> Self::Encoded {
        TransactionEncoding::from(encoding).encode_transaction(self, &meta.loaded_addresses)
    }
}

impl TransactionEncoding {
    fn encode_transaction(
        self,
        tx: &VersionedTransaction,
        loaded_addresses: &LoadedAddresses,
    ) -> EncodedTransaction {
        let message = match self.transaction {
            UiTransactionEncoding::Json => {
                UiMessage::Raw(UiRawMessage::encode(&tx.message, self.instruction_data))
            }
            UiTransactionEncoding::JsonParsed => match &tx.message {
                VersionedMessage::Legacy(message) => {
                    parse_legacy_message(message, self.instruction_data)
                }
                VersionedMessage::V0(message) => {
                    parse_v0_message(message, loaded_addresses, self.instruction_data)
                }
                VersionedMessage::V1(message) => parse_v1_message(message, self.instruction_data),
            },
            encoding => return tx.encode(encoding),
        };
        EncodedTransaction::Json(UiTransaction {
            signatures: tx.signatures.iter().map(ToString::to_string).collect(),
            message,
        })
    }
}

impl Encodable for VersionedTransaction {
    type Encoded = EncodedTransaction;
    fn encode(&self, encoding: UiTransactionEncoding) -> Self::Encoded {
        match encoding {
            UiTransactionEncoding::Binary => EncodedTransaction::LegacyBinary(
                bs58::encode(serialize_versioned_transaction(self)).into_string(),
            ),
            UiTransactionEncoding::Base58 => EncodedTransaction::Binary(
                bs58::encode(serialize_versioned_transaction(self)).into_string(),
                TransactionBinaryEncoding::Base58,
            ),
            UiTransactionEncoding::Base64 => EncodedTransaction::Binary(
                BASE64_STANDARD.encode(serialize_versioned_transaction(self)),
                TransactionBinaryEncoding::Base64,
            ),
            UiTransactionEncoding::Json | UiTransactionEncoding::JsonParsed => {
                EncodedTransaction::Json(UiTransaction {
                    signatures: self.signatures.iter().map(ToString::to_string).collect(),
                    message: match &self.message {
                        VersionedMessage::Legacy(message) => {
                            message.encode(UiTransactionEncoding::JsonParsed)
                        }
                        VersionedMessage::V0(message) => {
                            message.encode(UiTransactionEncoding::JsonParsed)
                        }
                        VersionedMessage::V1(message) => {
                            message.encode(UiTransactionEncoding::JsonParsed)
                        }
                    },
                })
            }
        }
    }
}

impl Encodable for Transaction {
    type Encoded = EncodedTransaction;
    fn encode(&self, encoding: UiTransactionEncoding) -> Self::Encoded {
        match encoding {
            UiTransactionEncoding::Binary => EncodedTransaction::LegacyBinary(
                bs58::encode(wincode::serialize(self).unwrap()).into_string(),
            ),
            UiTransactionEncoding::Base58 => EncodedTransaction::Binary(
                bs58::encode(wincode::serialize(self).unwrap()).into_string(),
                TransactionBinaryEncoding::Base58,
            ),
            UiTransactionEncoding::Base64 => EncodedTransaction::Binary(
                BASE64_STANDARD.encode(wincode::serialize(self).unwrap()),
                TransactionBinaryEncoding::Base64,
            ),
            UiTransactionEncoding::Json | UiTransactionEncoding::JsonParsed => {
                EncodedTransaction::Json(UiTransaction {
                    signatures: self.signatures.iter().map(ToString::to_string).collect(),
                    message: self.message.encode(encoding),
                })
            }
        }
    }
}

impl JsonAccounts for Transaction {
    type Encoded = EncodedTransaction;
    fn build_json_accounts(&self) -> Self::Encoded {
        EncodedTransaction::Accounts(UiAccountsList {
            signatures: self.signatures.iter().map(ToString::to_string).collect(),
            account_keys: parse_legacy_message_accounts(&self.message),
        })
    }
}

fn parse_ui_instructions(
    instructions: &[CompiledInstruction],
    account_keys: &AccountKeys,
    encoding: TransactionBinaryEncoding,
) -> Vec<UiInstruction> {
    instructions
        .iter()
        .map(|ix| {
            parse_ui_instruction_with_encoding(
                ix,
                account_keys,
                Some(TRANSACTION_LEVEL_STACK_HEIGHT as u32),
                encoding,
            )
        })
        .collect()
}

impl Encodable for Message {
    type Encoded = UiMessage;
    fn encode(&self, encoding: UiTransactionEncoding) -> Self::Encoded {
        if encoding == UiTransactionEncoding::JsonParsed {
            parse_legacy_message(self, TransactionBinaryEncoding::Base58)
        } else {
            UiMessage::Raw(UiRawMessage::from(self))
        }
    }
}

fn parse_legacy_message(message: &Message, encoding: TransactionBinaryEncoding) -> UiMessage {
    let account_keys = AccountKeys::new(&message.account_keys, None);
    UiMessage::Parsed(UiParsedMessage {
        account_keys: parse_legacy_message_accounts(message),
        recent_blockhash: message.recent_blockhash.to_string(),
        instructions: parse_ui_instructions(&message.instructions, &account_keys, encoding),
        address_table_lookups: None,
        transaction_config: None,
    })
}

impl Encodable for v0::Message {
    type Encoded = UiMessage;
    fn encode(&self, encoding: UiTransactionEncoding) -> Self::Encoded {
        if encoding == UiTransactionEncoding::JsonParsed {
            let account_keys = AccountKeys::new(&self.account_keys, None);
            let loaded_addresses = LoadedAddresses::default();
            let loaded_message =
                LoadedMessage::new_borrowed(self, &loaded_addresses, &HashSet::new());
            UiMessage::Parsed(UiParsedMessage {
                account_keys: parse_v0_message_accounts(&loaded_message),
                recent_blockhash: self.recent_blockhash.to_string(),
                instructions: parse_ui_instructions(
                    &self.instructions,
                    &account_keys,
                    TransactionBinaryEncoding::Base58,
                ),
                address_table_lookups: None,
                transaction_config: None,
            })
        } else {
            UiMessage::Raw(UiRawMessage::from(self))
        }
    }
}

impl EncodableWithMeta for v0::Message {
    type Encoded = UiMessage;
    fn encode_with_meta(
        &self,
        encoding: UiTransactionEncoding,
        meta: &TransactionStatusMeta,
    ) -> Self::Encoded {
        if encoding == UiTransactionEncoding::JsonParsed {
            parse_v0_message(
                self,
                &meta.loaded_addresses,
                TransactionBinaryEncoding::Base58,
            )
        } else {
            UiMessage::Raw(UiRawMessage::from(self))
        }
    }
}

fn parse_v0_message(
    message: &v0::Message,
    loaded_addresses: &LoadedAddresses,
    encoding: TransactionBinaryEncoding,
) -> UiMessage {
    let reserved_account_keys = ReservedAccountKeys::new_all_activated();
    let account_keys = AccountKeys::new(&message.account_keys, Some(loaded_addresses));
    let loaded_message =
        LoadedMessage::new_borrowed(message, loaded_addresses, &reserved_account_keys.active);
    UiMessage::Parsed(UiParsedMessage {
        account_keys: parse_v0_message_accounts(&loaded_message),
        recent_blockhash: message.recent_blockhash.to_string(),
        instructions: parse_ui_instructions(&message.instructions, &account_keys, encoding),
        address_table_lookups: Some(
            message
                .address_table_lookups
                .iter()
                .map(Into::into)
                .collect(),
        ),
        transaction_config: None,
    })
}

impl Encodable for solana_message::v1::Message {
    type Encoded = UiMessage;
    fn encode(&self, encoding: UiTransactionEncoding) -> Self::Encoded {
        if encoding == UiTransactionEncoding::JsonParsed {
            parse_v1_message(self, TransactionBinaryEncoding::Base58)
        } else {
            UiMessage::Raw(UiRawMessage::from(self))
        }
    }
}

fn parse_v1_message(
    message: &solana_message::v1::Message,
    encoding: TransactionBinaryEncoding,
) -> UiMessage {
    let account_keys = AccountKeys::new(&message.account_keys, None);
    UiMessage::Parsed(UiParsedMessage {
        account_keys: parse_v1_message_accounts(message),
        recent_blockhash: message.lifetime_specifier.to_string(),
        instructions: parse_ui_instructions(&message.instructions, &account_keys, encoding),
        address_table_lookups: None,
        transaction_config: Some(UiTransactionConfig::from(&message.config)),
    })
}

// A serialized `Vec<TransactionByAddrInfo>` is stored in the `tx-by-addr` table.  The row keys are
// the one's compliment of the slot so that rows may be listed in reverse order
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransactionByAddrInfo {
    pub signature: Signature,          // The transaction signature
    pub err: Option<TransactionError>, // None if the transaction executed successfully
    pub index: u32,                    // Where the transaction is located in the block
    pub memo: Option<String>,          // Transaction memo
    pub block_time: Option<UnixTimestamp>,
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn test_ui_transaction_status_meta_ctors_serialization() {
        let meta = TransactionStatusMeta {
            status: Ok(()),
            fee: 1234,
            pre_balances: vec![1, 2, 3],
            post_balances: vec![4, 5, 6],
            inner_instructions: None,
            log_messages: None,
            pre_token_balances: None,
            post_token_balances: None,
            rewards: None,
            loaded_addresses: LoadedAddresses {
                writable: vec![],
                readonly: vec![],
            },
            return_data: None,
            compute_units_consumed: None,
            cost_units: None,
            loaded_accounts_data_size: None,
        };
        #[rustfmt::skip]
        let expected_json_output_value: serde_json::Value = serde_json::from_str(
            "{\
             \"err\":null,\
             \"status\":{\"Ok\":null},\
             \"fee\":1234,\
             \"preBalances\":[1,2,3],\
             \"postBalances\":[4,5,6],\
             \"innerInstructions\":null,\
             \"logMessages\":null,\
             \"preTokenBalances\":null,\
             \"postTokenBalances\":null,\
             \"rewards\":null,\
             \"loadedAddresses\":{\
                 \"readonly\": [],\
                 \"writable\": []\
             }\
             }",
        )
        .unwrap();
        let ui_meta_from: UiTransactionStatusMeta = meta.clone().into();
        assert_eq!(
            serde_json::to_value(ui_meta_from).unwrap(),
            expected_json_output_value
        );

        #[rustfmt::skip]
        let expected_json_output_value: serde_json::Value = serde_json::from_str(
            "{\
             \"err\":null,\
             \"status\":{\"Ok\":null},\
             \"fee\":1234,\
             \"preBalances\":[1,2,3],\
             \"postBalances\":[4,5,6],\
             \"innerInstructions\":null,\
             \"logMessages\":null,\
             \"preTokenBalances\":null,\
             \"postTokenBalances\":null,\
             \"rewards\":null\
             }",
        )
        .unwrap();
        let ui_meta_parse_with_rewards = parse_ui_transaction_status_meta(
            meta.clone(),
            &[],
            true,
            TransactionBinaryEncoding::Base58,
        );
        assert_eq!(
            serde_json::to_value(ui_meta_parse_with_rewards).unwrap(),
            expected_json_output_value
        );

        let ui_meta_parse_no_rewards =
            parse_ui_transaction_status_meta(meta, &[], false, TransactionBinaryEncoding::Base58);
        assert_eq!(
            serde_json::to_value(ui_meta_parse_no_rewards).unwrap(),
            expected_json_output_value
        );
    }

    #[test]
    fn test_confirmed_transaction_with_status_meta_encode() {
        use solana_transaction::versioned::VersionedTransaction;

        let pubkey1 = solana_pubkey::new_rand();
        let pubkey2 = solana_pubkey::new_rand();

        let message = solana_message::v0::Message {
            header: solana_message::MessageHeader {
                num_required_signatures: 1,
                num_readonly_signed_accounts: 0,
                num_readonly_unsigned_accounts: 1,
            },
            account_keys: vec![pubkey1, pubkey2],
            recent_blockhash: solana_hash::Hash::default(),
            instructions: vec![],
            address_table_lookups: vec![],
        };

        let tx = VersionedTransaction {
            signatures: vec![solana_signature::Signature::from([1u8; 64])],
            message: solana_message::VersionedMessage::V0(message),
        };

        let meta = TransactionStatusMeta {
            status: Ok(()),
            fee: 5000,
            pre_balances: vec![1_000_000, 0],
            post_balances: vec![994_900, 100],
            inner_instructions: None,
            log_messages: None,
            pre_token_balances: None,
            post_token_balances: None,
            rewards: None,
            loaded_addresses: LoadedAddresses::default(),
            return_data: None,
            compute_units_consumed: None,
            cost_units: None,
            loaded_accounts_data_size: None,
        };

        let confirmed_tx = ConfirmedTransactionWithStatusMeta {
            slot: 42,
            tx_with_meta: TransactionWithStatusMeta::Complete(VersionedTransactionWithStatusMeta {
                transaction: tx,
                meta,
            }),
            block_time: Some(1234567890),
            index: 7,
        };

        let encoded = confirmed_tx
            .encode(UiTransactionEncoding::Base64, Some(0))
            .unwrap();

        assert_eq!(encoded.slot, 42);
        assert_eq!(encoded.block_time, Some(1234567890));
        assert_eq!(encoded.transaction_index, Some(7));
    }

    #[test]
    fn test_instruction_data_encoding() {
        use {
            serde_json::json,
            solana_message::{MessageHeader, v1},
        };

        let header = MessageHeader {
            num_required_signatures: 1,
            num_readonly_signed_accounts: 0,
            num_readonly_unsigned_accounts: 1,
        };
        let keys = vec![Pubkey::new_unique(), Pubkey::new_unique()];
        let instructions = vec![CompiledInstruction {
            program_id_index: 1,
            accounts: vec![0],
            data: vec![1, 2],
        }];
        let legacy = Message {
            header,
            account_keys: keys.clone(),
            instructions: instructions.clone(),
            ..Message::default()
        };
        let mut v0 = v0::Message {
            header,
            account_keys: keys.clone(),
            instructions: instructions.clone(),
            address_table_lookups: vec![v0::MessageAddressTableLookup {
                account_key: Pubkey::new_unique(),
                writable_indexes: vec![0],
                readonly_indexes: vec![],
            }],
            ..v0::Message::default()
        };
        v0.instructions[0].accounts.push(2);
        let loaded_key = Pubkey::new_unique();
        let v1 = v1::Message::new(
            header,
            v1::TransactionConfig::empty(),
            Hash::default(),
            keys,
            instructions,
        );
        let meta = TransactionStatusMeta {
            inner_instructions: Some(vec![InnerInstructions {
                index: 0,
                instructions: vec![InnerInstruction {
                    instruction: CompiledInstruction {
                        program_id_index: 1,
                        accounts: vec![],
                        data: vec![],
                    },
                    stack_height: Some(2),
                }],
            }]),
            ..TransactionStatusMeta::default()
        };
        for message in [
            VersionedMessage::Legacy(legacy.clone()),
            VersionedMessage::V0(v0),
            VersionedMessage::V1(v1),
        ] {
            let mut meta = meta.clone();
            let is_v0 = matches!(message, VersionedMessage::V0(_));
            if is_v0 {
                meta.loaded_addresses.writable.push(loaded_key);
            }
            let tx = TransactionWithStatusMeta::Complete(VersionedTransactionWithStatusMeta {
                transaction: VersionedTransaction {
                    signatures: vec![Signature::default()],
                    message,
                },
                meta,
            });
            for encoding in [
                UiTransactionEncoding::Json,
                UiTransactionEncoding::JsonParsed,
            ] {
                let mut expected = json!(tx.clone().encode(encoding, Some(1), true).unwrap());
                let instruction = &mut expected["transaction"]["message"]["instructions"][0];
                if is_v0 && encoding == UiTransactionEncoding::JsonParsed {
                    assert_eq!(instruction["accounts"][1], loaded_key.to_string());
                }
                let outer = &mut instruction["data"];
                assert_eq!(*outer, "5T");
                *outer = json!(["AQI=", "base64"]);
                let inner =
                    &mut expected["meta"]["innerInstructions"][0]["instructions"][0]["data"];
                assert_eq!(*inner, "");
                *inner = json!(["", "base64"]);
                let tagged = TransactionEncoding::new(encoding, TransactionBinaryEncoding::Base64);
                let actual = tx.clone().encode(tagged, Some(1), true).unwrap();
                assert_eq!(json!(actual), expected);
            }
            let binary = UiTransactionEncoding::Base64;
            assert_eq!(
                tx.clone().encode(binary, Some(1), true).unwrap(),
                tx.encode(
                    TransactionEncoding::new(binary, TransactionBinaryEncoding::Base64),
                    Some(1),
                    true
                )
                .unwrap()
            );
        }

        // Transactions from long-term storage may lack metadata.
        let tx = TransactionWithStatusMeta::MissingMetadata(Transaction {
            signatures: vec![Signature::default()],
            message: legacy,
        });
        for encoding in [
            UiTransactionEncoding::Json,
            UiTransactionEncoding::JsonParsed,
        ] {
            let tagged = TransactionEncoding::new(encoding, TransactionBinaryEncoding::Base64);
            let actual = json!(tx.clone().encode(tagged, None, true).unwrap());
            assert!(actual["meta"].is_null());
            assert_eq!(
                actual["transaction"]["message"]["instructions"][0]["data"],
                json!(["AQI=", "base64"])
            );
        }
    }

    #[test]
    fn test_v1_binary_encoding_uses_wire_format() {
        let message = solana_message::v1::Message::new(
            solana_message::MessageHeader {
                num_required_signatures: 1,
                num_readonly_signed_accounts: 0,
                num_readonly_unsigned_accounts: 1,
            },
            solana_message::v1::TransactionConfig::empty(),
            solana_hash::Hash::new_from_array([7; solana_hash::HASH_BYTES]),
            vec![
                solana_pubkey::Pubkey::new_unique(),
                solana_pubkey::Pubkey::new_unique(),
            ],
            vec![],
        );
        let transaction = VersionedTransaction {
            signatures: vec![solana_signature::Signature::default()],
            message: solana_message::VersionedMessage::V1(message),
        };

        let EncodedTransaction::Binary(encoded, TransactionBinaryEncoding::Base64) =
            transaction.encode(UiTransactionEncoding::Base64)
        else {
            panic!("expected binary base64 output");
        };
        let bytes = BASE64_STANDARD.decode(&encoded).unwrap();

        assert_eq!(bytes[0], solana_message::v1::V1_PREFIX);
        assert_eq!(bytes, wincode::serialize(&transaction).unwrap());
        assert_eq!(
            EncodedTransaction::Binary(encoded, TransactionBinaryEncoding::Base64).decode(),
            Some(transaction)
        );
    }
}
