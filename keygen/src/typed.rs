use {
    super::TypedSigner,
    ml_dsa::{Keypair as _, MlDsa44, SigningKey},
    solana_derivation_path::DerivationPath,
    solana_keypair::{Keypair, seed_derivable::keypair_from_seed_and_derivation_path},
    solana_message::v1,
    solana_pubkey::Pubkey,
    solana_sha256_hasher::{hash, hashv},
    solana_signer::Signer,
    std::error::Error,
};

const ML_DSA_44: u8 = 1;
const V2_PREFIX: u8 = 0x82;
const EDGENET_MAX_SIZE: usize = 8192;

fn address(key: &SigningKey<MlDsa44>) -> (Pubkey, u8) {
    let digest = hash(&key.verifying_key().encode());
    Pubkey::find_program_address(
        &[b"typed-signer", &[ML_DSA_44], digest.as_ref()],
        &Pubkey::default(), // System program
    )
}

impl TypedSigner {
    pub fn ml_dsa(seed: &[u8; 64], path: Option<DerivationPath>) -> Result<Self, Box<dyn Error>> {
        // Files store the FIPS 204 xi directly. Preserve existing pathless files
        // and mnemonic backups. For paths use Solana hardened child derivation
        // followed by the SIMD-0759 seed-to-xi domain separator.
        let xi = match path {
            None => hashv(&[b"solana-keygen:ml-dsa-44:", seed]),
            Some(path) => {
                let child = keypair_from_seed_and_derivation_path(seed, Some(path))?;
                hashv(&[b"solana-ml-dsa-44-key-derive-v1", child.secret_bytes()])
            }
        };
        Ok(Self::MlDsa44(xi.to_bytes()))
    }

    pub fn pubkey(&self) -> Pubkey {
        match self {
            Self::Ed25519(seed) => Keypair::new_from_array(*seed).pubkey(),
            Self::MlDsa44(xi) => address(&SigningKey::from_seed(&(*xi).into())).0,
        }
    }

    fn append_signature(
        &self,
        tx: &mut Vec<u8>,
        len: usize,
        expected: Pubkey,
    ) -> Result<(), Box<dyn Error>> {
        match self {
            Self::Ed25519(seed) => {
                let key = Keypair::new_from_array(*seed);
                if key.pubkey() != expected {
                    return Err(format!("expected signer {expected}").into());
                }
                let signature = key.try_sign_message(&tx[..len])?;
                tx.push(0);
                tx.extend_from_slice(signature.as_ref());
            }
            Self::MlDsa44(xi) => {
                let key = SigningKey::from_seed(&(*xi).into());
                let (signer, bump) = address(&key);
                if signer != expected {
                    return Err(format!("expected signer {expected}").into());
                }
                let signature = key
                    .expanded_key()
                    .sign_deterministic(&tx[..len], signer.as_ref())
                    .map_err(|_| "ML-DSA-44 signing failed")?;
                tx.extend_from_slice(&[ML_DSA_44, bump]);
                tx.extend_from_slice(&key.verifying_key().encode());
                tx.extend_from_slice(&signature.encode());
            }
        }
        Ok(())
    }
}

pub fn sign_transaction(
    mut message: Vec<u8>,
    signers: &[TypedSigner],
) -> Result<Vec<u8>, Box<dyn Error>> {
    if message.first() != Some(&V2_PREFIX) || message.len() > EDGENET_MAX_SIZE {
        return Err("expected an unsigned v2 message".into());
    }
    // SIMD-0759 reuses the v1 message body, including its signer ordering.
    let body = v1::deserialize(&message[1..])?;
    body.validate()?;
    let len = message.len();
    if body.serialize()[1..] != message[1..] {
        return Err("noncanonical message or trailing bytes".into());
    }
    if signers.len() != usize::from(body.header.num_required_signatures) {
        return Err(format!("expected {} signers", body.header.num_required_signatures).into());
    }
    for (signer, expected) in signers.iter().zip(body.account_keys) {
        signer.append_signature(&mut message, len, expected)?;
        if message.len() > EDGENET_MAX_SIZE {
            return Err("signed transaction exceeds 8192 bytes".into());
        }
    }
    Ok(message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hardened_paths_are_reproducible() {
        let seed = [42; 64];
        let derive = |path| {
            let path = DerivationPath::from_absolute_path_str(path).unwrap();
            TypedSigner::ml_dsa(&seed, Some(path)).unwrap().pubkey()
        };
        let first = derive("m/44'/501'/0'/0'");
        assert_eq!(first, derive("m/44/501/0/0"));
        assert_ne!(first, derive("m/44'/501'/1'/0'"));
        assert_ne!(first, TypedSigner::ml_dsa(&seed, None).unwrap().pubkey());
    }

    #[test]
    fn mixed_signatures_cover_only_the_message() {
        let ed = Keypair::new_from_array([7; 32]);
        let ml = SigningKey::<MlDsa44>::from_seed(&[8; 32].into());
        let (payer, bump) = address(&ml);
        let mut message = v1::Message {
            header: solana_message::MessageHeader {
                num_required_signatures: 2,
                ..Default::default()
            },
            account_keys: vec![payer, ed.pubkey()],
            ..Default::default()
        }
        .serialize();
        message[0] = V2_PREFIX;
        let mut signers = [TypedSigner::MlDsa44([8; 32]), TypedSigner::Ed25519([7; 32])];
        let tx = sign_transaction(message.clone(), &signers).unwrap();
        let records = &tx[message.len()..];
        assert_eq!(records.len(), 3734 + 65);
        assert_eq!(records[..2], [1, bump]);
        let vk = ml.verifying_key();
        assert_eq!(&records[2..1314], vk.encode().as_slice());
        let sig = ml_dsa::Signature::try_from(&records[1314..3734]).unwrap();
        assert!(vk.verify_with_context(&message, payer.as_ref(), &sig));
        assert!(!vk.verify_with_context(&message, &[], &sig));
        assert_eq!(records[3734], 0);
        assert_eq!(&records[3735..], ed.sign_message(&message).as_ref());
        assert!(sign_transaction(tx, &signers).is_err());
        assert!(sign_transaction(message.clone(), &signers[..1]).is_err());
        signers.reverse();
        assert!(sign_transaction(message, &signers).is_err());
    }
}
