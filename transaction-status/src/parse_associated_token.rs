use {
    crate::parse_instruction::{
        ParsableProgram, ParseInstructionError, ParsedInstructionEnum, check_num_accounts,
    },
    borsh::BorshDeserialize,
    serde_json::json,
    solana_message::{AccountKeys, compiled_instruction::CompiledInstruction},
    spl_associated_token_account_interface::instruction::{
        AssociatedTokenAccountInstruction, CreateMode,
    },
};

pub fn parse_associated_token(
    instruction: &CompiledInstruction,
    account_keys: &AccountKeys,
) -> Result<ParsedInstructionEnum, ParseInstructionError> {
    match instruction.accounts.iter().max() {
        Some(index) if (*index as usize) < account_keys.len() => {}
        _ => {
            // Runtime should prevent this from ever happening
            return Err(ParseInstructionError::InstructionKeyMismatch(
                ParsableProgram::SplAssociatedTokenAccount,
            ));
        }
    }
    let ata_instruction = if instruction.data.is_empty() {
        AssociatedTokenAccountInstruction::Create
    } else {
        AssociatedTokenAccountInstruction::try_from_slice(&instruction.data).map_err(|_| {
            ParseInstructionError::InstructionNotParsable(
                ParsableProgram::SplAssociatedTokenAccount,
            )
        })?
    };

    match ata_instruction {
        AssociatedTokenAccountInstruction::Create => {
            check_num_associated_token_accounts(&instruction.accounts, 6)?;
            Ok(ParsedInstructionEnum {
                instruction_type: "create".to_string(),
                info: json!({
                    "source": account_keys[instruction.accounts[0] as usize].to_string(),
                    "account": account_keys[instruction.accounts[1] as usize].to_string(),
                    "wallet": account_keys[instruction.accounts[2] as usize].to_string(),
                    "mint": account_keys[instruction.accounts[3] as usize].to_string(),
                    "systemProgram": account_keys[instruction.accounts[4] as usize].to_string(),
                    "tokenProgram": account_keys[instruction.accounts[5] as usize].to_string(),
                }),
            })
        }
        AssociatedTokenAccountInstruction::CreateIdempotent => {
            check_num_associated_token_accounts(&instruction.accounts, 6)?;
            Ok(ParsedInstructionEnum {
                instruction_type: "createIdempotent".to_string(),
                info: json!({
                    "source": account_keys[instruction.accounts[0] as usize].to_string(),
                    "account": account_keys[instruction.accounts[1] as usize].to_string(),
                    "wallet": account_keys[instruction.accounts[2] as usize].to_string(),
                    "mint": account_keys[instruction.accounts[3] as usize].to_string(),
                    "systemProgram": account_keys[instruction.accounts[4] as usize].to_string(),
                    "tokenProgram": account_keys[instruction.accounts[5] as usize].to_string(),
                }),
            })
        }
        AssociatedTokenAccountInstruction::RecoverNested => {
            check_num_associated_token_accounts(&instruction.accounts, 7)?;
            let mut value = json!({
                "nestedSource": account_keys[instruction.accounts[0] as usize].to_string(),
                "nestedMint": account_keys[instruction.accounts[1] as usize].to_string(),
                "destination": account_keys[instruction.accounts[2] as usize].to_string(),
                "nestedOwner": account_keys[instruction.accounts[3] as usize].to_string(),
                "ownerMint": account_keys[instruction.accounts[4] as usize].to_string(),
                "tokenProgram": account_keys[instruction.accounts[6] as usize].to_string(),
            });
            let map = value.as_object_mut().unwrap();
            if let Some(nested_token_program_index) = instruction.accounts.get(7) {
                map.insert(
                    "nestedTokenProgram".to_string(),
                    json!(account_keys[*nested_token_program_index as usize].to_string()),
                );
            }
            let wallet = account_keys[instruction.accounts[5] as usize].to_string();
            // Account data isn't available here, so like `parse_token::parse_signers` we treat
            // any accounts past index 7 (`nestedTokenProgram`) as multisig signers.
            if instruction.accounts.len() > 8 {
                let signers: Vec<String> = instruction.accounts[8..]
                    .iter()
                    .map(|i| account_keys[*i as usize].to_string())
                    .collect();
                map.insert("multisigWallet".to_string(), json!(wallet));
                map.insert("signers".to_string(), json!(signers));
            } else {
                map.insert("wallet".to_string(), json!(wallet));
            }
            Ok(ParsedInstructionEnum {
                instruction_type: "recoverNested".to_string(),
                info: value,
            })
        }
        AssociatedTokenAccountInstruction::CreateWithArgs {
            mode,
            bump,
            account_len,
        } => {
            check_num_associated_token_accounts(&instruction.accounts, 6)?;
            let mode = match mode {
                CreateMode::Always => "always",
                CreateMode::Idempotent => "idempotent",
            };
            let mut value = json!({
                "source": account_keys[instruction.accounts[0] as usize].to_string(),
                "account": account_keys[instruction.accounts[1] as usize].to_string(),
                "wallet": account_keys[instruction.accounts[2] as usize].to_string(),
                "mint": account_keys[instruction.accounts[3] as usize].to_string(),
                "systemProgram": account_keys[instruction.accounts[4] as usize].to_string(),
                "tokenProgram": account_keys[instruction.accounts[5] as usize].to_string(),
                "mode": mode,
                "bump": bump,
                "accountLen": account_len,
            });
            if let Some(rent_index) = instruction.accounts.get(6) {
                value.as_object_mut().unwrap().insert(
                    "rentSysvar".to_string(),
                    json!(account_keys[*rent_index as usize].to_string()),
                );
            }
            Ok(ParsedInstructionEnum {
                instruction_type: "createWithArgs".to_string(),
                info: value,
            })
        }
    }
}

fn check_num_associated_token_accounts(
    accounts: &[u8],
    num: usize,
) -> Result<(), ParseInstructionError> {
    check_num_accounts(accounts, num, ParsableProgram::SplAssociatedTokenAccount)
}

#[cfg(test)]
mod test {
    use {
        super::*,
        solana_instruction::AccountMeta,
        solana_message::Message,
        solana_pubkey::Pubkey,
        solana_sdk_ids::sysvar,
        spl_associated_token_account_interface::{
            address::{
                get_associated_token_address_and_bump_seed,
                get_associated_token_address_with_program_id,
            },
            instruction::{
                CreateArgs, create_associated_token_account,
                create_associated_token_account_idempotent,
                create_associated_token_account_with_args, recover_nested,
                recover_nested_with_signers, recover_nested_with_token_programs,
                recover_nested_with_token_programs_and_signers,
            },
            program::id as associated_token_program_id,
        },
        test_case::test_case,
    };

    #[test]
    fn test_parse_create_deprecated() {
        let funder = Pubkey::new_unique();
        let wallet_address = Pubkey::new_unique();
        let mint = Pubkey::new_unique();
        let token_program_id = spl_token_interface::id();
        let associated_account_address =
            get_associated_token_address_with_program_id(&wallet_address, &mint, &token_program_id);
        // mimic the deprecated instruction
        let mut create_ix =
            create_associated_token_account(&funder, &wallet_address, &mint, &token_program_id);
        create_ix.data = vec![];
        create_ix
            .accounts
            .push(AccountMeta::new_readonly(sysvar::rent::id(), false));
        let mut message = Message::new(&[create_ix], None);
        let compiled_instruction = &mut message.instructions[0];
        let expected_parsed_ix = ParsedInstructionEnum {
            instruction_type: "create".to_string(),
            info: json!({
                "source": funder.to_string(),
                "account": associated_account_address.to_string(),
                "wallet": wallet_address.to_string(),
                "mint": mint.to_string(),
                "systemProgram": solana_sdk_ids::system_program::id().to_string(),
                "tokenProgram": token_program_id.to_string(),
            }),
        };
        assert_eq!(
            parse_associated_token(
                compiled_instruction,
                &AccountKeys::new(&message.account_keys, None)
            )
            .unwrap(),
            expected_parsed_ix,
        );

        // after popping rent account, parsing should still succeed
        let rent_account_index = compiled_instruction
            .accounts
            .iter()
            .position(|index| message.account_keys[*index as usize] == sysvar::rent::id())
            .unwrap();
        compiled_instruction.accounts.remove(rent_account_index);
        assert_eq!(
            parse_associated_token(
                compiled_instruction,
                &AccountKeys::new(&message.account_keys, None)
            )
            .unwrap(),
            expected_parsed_ix,
        );

        // after popping another account, parsing should fail
        compiled_instruction.accounts.pop();
        assert!(
            parse_associated_token(
                compiled_instruction,
                &AccountKeys::new(&message.account_keys, None)
            )
            .is_err()
        );
    }

    #[test]
    fn test_parse_create() {
        let funder = Pubkey::new_unique();
        let wallet_address = Pubkey::new_unique();
        let mint = Pubkey::new_unique();
        let token_program_id = Pubkey::new_unique();
        let associated_account_address =
            get_associated_token_address_with_program_id(&wallet_address, &mint, &token_program_id);
        let create_ix =
            create_associated_token_account(&funder, &wallet_address, &mint, &token_program_id);
        let mut message = Message::new(&[create_ix], None);
        let compiled_instruction = &mut message.instructions[0];
        assert_eq!(
            parse_associated_token(
                compiled_instruction,
                &AccountKeys::new(&message.account_keys, None)
            )
            .unwrap(),
            ParsedInstructionEnum {
                instruction_type: "create".to_string(),
                info: json!({
                    "source": funder.to_string(),
                    "account": associated_account_address.to_string(),
                    "wallet": wallet_address.to_string(),
                    "mint": mint.to_string(),
                    "systemProgram": solana_sdk_ids::system_program::id().to_string(),
                    "tokenProgram": token_program_id.to_string(),
                })
            }
        );
        compiled_instruction.accounts.pop();
        assert!(
            parse_associated_token(
                compiled_instruction,
                &AccountKeys::new(&message.account_keys, None)
            )
            .is_err()
        );
    }

    #[test]
    fn test_parse_create_idempotent() {
        let funder = Pubkey::new_unique();
        let wallet_address = Pubkey::new_unique();
        let mint = Pubkey::new_unique();
        let token_program_id = Pubkey::new_unique();
        let associated_account_address =
            get_associated_token_address_with_program_id(&wallet_address, &mint, &token_program_id);
        let create_ix = create_associated_token_account_idempotent(
            &funder,
            &wallet_address,
            &mint,
            &token_program_id,
        );
        let mut message = Message::new(&[create_ix], None);
        let compiled_instruction = &mut message.instructions[0];
        assert_eq!(
            parse_associated_token(
                compiled_instruction,
                &AccountKeys::new(&message.account_keys, None)
            )
            .unwrap(),
            ParsedInstructionEnum {
                instruction_type: "createIdempotent".to_string(),
                info: json!({
                    "source": funder.to_string(),
                    "account": associated_account_address.to_string(),
                    "wallet": wallet_address.to_string(),
                    "mint": mint.to_string(),
                    "systemProgram": solana_sdk_ids::system_program::id().to_string(),
                    "tokenProgram": token_program_id.to_string(),
                })
            }
        );
        compiled_instruction.accounts.pop();
        assert!(
            parse_associated_token(
                compiled_instruction,
                &AccountKeys::new(&message.account_keys, None)
            )
            .is_err()
        );
    }

    #[test]
    fn test_parse_recover_nested() {
        let wallet_address = Pubkey::new_unique();
        let owner_mint = Pubkey::new_unique();
        let nested_mint = Pubkey::new_unique();
        let token_program_id = Pubkey::new_unique();
        let owner_associated_account_address = get_associated_token_address_with_program_id(
            &wallet_address,
            &owner_mint,
            &token_program_id,
        );
        let nested_associated_account_address = get_associated_token_address_with_program_id(
            &owner_associated_account_address,
            &nested_mint,
            &token_program_id,
        );
        let destination_associated_account_address = get_associated_token_address_with_program_id(
            &wallet_address,
            &nested_mint,
            &token_program_id,
        );
        let recover_ix = recover_nested(
            &wallet_address,
            &owner_mint,
            &nested_mint,
            &token_program_id,
        );
        let mut message = Message::new(&[recover_ix], None);
        let compiled_instruction = &mut message.instructions[0];
        assert_eq!(
            parse_associated_token(
                compiled_instruction,
                &AccountKeys::new(&message.account_keys, None)
            )
            .unwrap(),
            ParsedInstructionEnum {
                instruction_type: "recoverNested".to_string(),
                info: json!({
                    "nestedSource": nested_associated_account_address.to_string(),
                    "nestedMint": nested_mint.to_string(),
                    "destination": destination_associated_account_address.to_string(),
                    "nestedOwner": owner_associated_account_address.to_string(),
                    "ownerMint": owner_mint.to_string(),
                    "wallet": wallet_address.to_string(),
                    "tokenProgram": token_program_id.to_string(),
                })
            }
        );
        compiled_instruction.accounts.pop();
        assert!(
            parse_associated_token(
                compiled_instruction,
                &AccountKeys::new(&message.account_keys, None)
            )
            .is_err()
        );
    }

    #[test_case(CreateMode::Always, "always", 0, true; "always_default")]
    #[test_case(CreateMode::Idempotent, "idempotent", 180, false; "idempotent_no_rent")]
    fn test_parse_create_with_args(
        mode: CreateMode,
        expected_mode: &str,
        account_len: u32,
        include_rent: bool,
    ) {
        let funder = Pubkey::new_unique();
        let wallet_address = Pubkey::new_unique();
        let mint = Pubkey::new_unique();
        let token_program_id = Pubkey::new_unique();
        let (associated_account_address, bump) = get_associated_token_address_and_bump_seed(
            &wallet_address,
            &mint,
            &associated_token_program_id(),
            &token_program_id,
        );

        let mut args = CreateArgs::new(mode).with_account_len(account_len);
        if !include_rent {
            args = args.without_rent_sysvar();
        }
        let create_ix = create_associated_token_account_with_args(
            &funder,
            &wallet_address,
            &mint,
            &token_program_id,
            args,
        );
        let message = Message::new(&[create_ix], None);
        let account_keys = AccountKeys::new(&message.account_keys, None);

        let mut expected_info = json!({
            "source": funder.to_string(),
            "account": associated_account_address.to_string(),
            "wallet": wallet_address.to_string(),
            "mint": mint.to_string(),
            "systemProgram": solana_sdk_ids::system_program::id().to_string(),
            "tokenProgram": token_program_id.to_string(),
            "mode": expected_mode,
            "bump": bump,
            "accountLen": account_len,
        });
        if include_rent {
            expected_info.as_object_mut().unwrap().insert(
                "rentSysvar".to_string(),
                json!(sysvar::rent::id().to_string()),
            );
        }

        assert_eq!(
            parse_associated_token(&message.instructions[0], &account_keys).unwrap(),
            ParsedInstructionEnum {
                instruction_type: "createWithArgs".to_string(),
                info: expected_info,
            }
        );
    }

    #[test]
    fn test_parse_create_with_args_wire_layout_and_extra_accounts() {
        let funder = Pubkey::new_unique();
        let wallet_address = Pubkey::new_unique();
        let mint = Pubkey::new_unique();
        let token_program_id = Pubkey::new_unique();
        let associated_account_address =
            get_associated_token_address_with_program_id(&wallet_address, &mint, &token_program_id);
        let create_ix = create_associated_token_account_with_args(
            &funder,
            &wallet_address,
            &mint,
            &token_program_id,
            CreateArgs::new(CreateMode::Always),
        );
        let mut message = Message::new(&[create_ix], None);
        let account_keys = AccountKeys::new(&message.account_keys, None);
        let compiled_instruction = &mut message.instructions[0];

        // Raw wire layout (discriminator 3, idempotent mode 1, bump 0, account_len 1000 LE)
        let mut data = vec![3, 1, 0];
        data.extend_from_slice(&1000u32.to_le_bytes());
        compiled_instruction.data = data;
        // Extra trailing account beyond rentSysvar (index 6) is ignored
        compiled_instruction.accounts.push(0);

        assert_eq!(
            parse_associated_token(compiled_instruction, &account_keys).unwrap(),
            ParsedInstructionEnum {
                instruction_type: "createWithArgs".to_string(),
                info: json!({
                    "source": funder.to_string(),
                    "account": associated_account_address.to_string(),
                    "wallet": wallet_address.to_string(),
                    "mint": mint.to_string(),
                    "systemProgram": solana_sdk_ids::system_program::id().to_string(),
                    "tokenProgram": token_program_id.to_string(),
                    "rentSysvar": sysvar::rent::id().to_string(),
                    "mode": "idempotent",
                    "bump": 0,
                    "accountLen": 1000,
                }),
            }
        );
    }

    #[test_case(&[3, 2, 0, 0, 0, 0, 0]; "invalid_mode")]
    #[test_case(&[3]; "only_discriminator")]
    #[test_case(&[3, 0, 255, 0, 0]; "truncated_account_len")]
    #[test_case(&[3, 1, 0, 0, 0, 0, 0, 0]; "trailing_byte")]
    fn test_parse_create_with_args_invalid_data(invalid_data: &[u8]) {
        let create_ix = create_associated_token_account_with_args(
            &Pubkey::new_unique(),
            &Pubkey::new_unique(),
            &Pubkey::new_unique(),
            &Pubkey::new_unique(),
            CreateArgs::new(CreateMode::Always).without_rent_sysvar(),
        );
        let mut message = Message::new(&[create_ix], None);
        let account_keys = AccountKeys::new(&message.account_keys, None);
        message.instructions[0].data = invalid_data.to_vec();

        assert!(matches!(
            parse_associated_token(&message.instructions[0], &account_keys),
            Err(ParseInstructionError::InstructionNotParsable(
                ParsableProgram::SplAssociatedTokenAccount
            ))
        ));
    }

    #[test]
    fn test_parse_create_with_args_invalid_accounts() {
        let create_ix = create_associated_token_account_with_args(
            &Pubkey::new_unique(),
            &Pubkey::new_unique(),
            &Pubkey::new_unique(),
            &Pubkey::new_unique(),
            CreateArgs::new(CreateMode::Always).without_rent_sysvar(),
        );
        let mut message = Message::new(&[create_ix], None);
        let account_keys = AccountKeys::new(&message.account_keys, None);
        let compiled_instruction = &mut message.instructions[0];

        // Out-of-range optional rentSysvar index rejected
        compiled_instruction.accounts.push(u8::MAX);
        assert!(matches!(
            parse_associated_token(compiled_instruction, &account_keys),
            Err(ParseInstructionError::InstructionKeyMismatch(
                ParsableProgram::SplAssociatedTokenAccount
            ))
        ));

        // Fewer than 6 accounts rejected
        compiled_instruction.accounts.truncate(5);
        assert!(matches!(
            parse_associated_token(compiled_instruction, &account_keys),
            Err(ParseInstructionError::InstructionKeyMismatch(
                ParsableProgram::SplAssociatedTokenAccount
            ))
        ));
    }

    #[test]
    fn test_parse_recover_nested_with_token_programs() {
        let wallet_address = Pubkey::new_unique();
        let owner_mint = Pubkey::new_unique();
        let nested_mint = Pubkey::new_unique();
        let owner_token_program_id = Pubkey::new_unique();
        let nested_token_program_id = Pubkey::new_unique();
        let owner_associated_account_address = get_associated_token_address_with_program_id(
            &wallet_address,
            &owner_mint,
            &owner_token_program_id,
        );
        let nested_associated_account_address = get_associated_token_address_with_program_id(
            &owner_associated_account_address,
            &nested_mint,
            &nested_token_program_id,
        );
        let destination_associated_account_address = get_associated_token_address_with_program_id(
            &wallet_address,
            &nested_mint,
            &nested_token_program_id,
        );

        let recover_ix = recover_nested_with_token_programs(
            &wallet_address,
            &owner_mint,
            &nested_mint,
            &owner_token_program_id,
            &nested_token_program_id,
        );
        let message = Message::new(&[recover_ix], None);
        assert_eq!(
            parse_associated_token(
                &message.instructions[0],
                &AccountKeys::new(&message.account_keys, None)
            )
            .unwrap(),
            ParsedInstructionEnum {
                instruction_type: "recoverNested".to_string(),
                info: json!({
                    "nestedSource": nested_associated_account_address.to_string(),
                    "nestedMint": nested_mint.to_string(),
                    "destination": destination_associated_account_address.to_string(),
                    "nestedOwner": owner_associated_account_address.to_string(),
                    "ownerMint": owner_mint.to_string(),
                    "wallet": wallet_address.to_string(),
                    "tokenProgram": owner_token_program_id.to_string(),
                    "nestedTokenProgram": nested_token_program_id.to_string(),
                })
            }
        );
    }

    #[test_case(false; "same_token_program")]
    #[test_case(true; "mixed_token_programs")]
    fn test_parse_recover_nested_multisig(mixed_programs: bool) {
        let multisig_wallet = Pubkey::new_unique();
        let signer1 = Pubkey::new_unique();
        let signer2 = Pubkey::new_unique();
        let owner_mint = Pubkey::new_unique();
        let nested_mint = Pubkey::new_unique();
        let owner_token_program_id = Pubkey::new_unique();
        let nested_token_program_id = if mixed_programs {
            Pubkey::new_unique()
        } else {
            owner_token_program_id
        };
        let owner_ata = get_associated_token_address_with_program_id(
            &multisig_wallet,
            &owner_mint,
            &owner_token_program_id,
        );
        let nested_ata = get_associated_token_address_with_program_id(
            &owner_ata,
            &nested_mint,
            &nested_token_program_id,
        );
        let destination_ata = get_associated_token_address_with_program_id(
            &multisig_wallet,
            &nested_mint,
            &nested_token_program_id,
        );
        let recover_ix = if mixed_programs {
            recover_nested_with_token_programs_and_signers(
                &multisig_wallet,
                &owner_mint,
                &nested_mint,
                &owner_token_program_id,
                &nested_token_program_id,
                &[&signer1, &signer2],
            )
        } else {
            recover_nested_with_signers(
                &multisig_wallet,
                &owner_mint,
                &nested_mint,
                &owner_token_program_id,
                &[&signer1, &signer2],
            )
        };

        let mut message = Message::new(&[recover_ix], None);
        let account_keys = AccountKeys::new(&message.account_keys, None);
        assert_eq!(
            parse_associated_token(&message.instructions[0], &account_keys).unwrap(),
            ParsedInstructionEnum {
                instruction_type: "recoverNested".to_string(),
                info: json!({
                    "nestedSource": nested_ata.to_string(),
                    "nestedMint": nested_mint.to_string(),
                    "destination": destination_ata.to_string(),
                    "nestedOwner": owner_ata.to_string(),
                    "ownerMint": owner_mint.to_string(),
                    "multisigWallet": multisig_wallet.to_string(),
                    "tokenProgram": owner_token_program_id.to_string(),
                    "nestedTokenProgram": nested_token_program_id.to_string(),
                    "signers": [signer1.to_string(), signer2.to_string()],
                })
            }
        );

        // Out-of-range trailing signer index rejected
        *message.instructions[0].accounts.last_mut().unwrap() = u8::MAX;
        assert!(matches!(
            parse_associated_token(&message.instructions[0], &account_keys),
            Err(ParseInstructionError::InstructionKeyMismatch(
                ParsableProgram::SplAssociatedTokenAccount
            ))
        ));
    }
}
