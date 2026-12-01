#[cfg(feature = "dev-context-only-utils")]
use qualifier_attr::qualifiers;
#[cfg(feature = "stable-abi")]
use solana_frozen_abi_macro::{StableAbi, StableAbiSample, frozen_abi};
use {
    crate::{contact_info::ContactInfo, crds_data::CrdsData, sigverify_cache::SigVerifyCache},
    rand::Rng,
    solana_hash::Hash,
    solana_keypair::{Keypair, signable::Signable},
    solana_packet::PACKET_DATA_SIZE,
    solana_perf::sigverify::verify_signature,
    solana_pubkey::Pubkey,
    solana_sanitize::{Sanitize, SanitizeError},
    solana_signature::Signature,
    solana_signer::Signer,
    std::{
        borrow::{Borrow, Cow},
        mem::MaybeUninit,
    },
    wincode::{ReadError, ReadResult, SchemaRead, SchemaWrite, config::Config, io::Reader},
};

/// CrdsValue that is replicated across the cluster
#[cfg_attr(
    feature = "stable-abi",
    derive(StableAbi, StableAbiSample),
    frozen_abi(
        abi_digest = "9UXaxWSXS3bfMbPFpX3suTzA86enEdesxBhrjNXenHuD",
        abi_serializer = ["wincode"],
        // `hash` is recomputed from [signature, data] on deserialize, so it can't
        // match an independently-sampled value; verify the wire round-trip only.
        test_roundtrip = "wire_only",
    )
)]
#[derive(Clone, Debug, PartialEq, Eq, SchemaWrite)]
pub struct CrdsValue {
    signature: Signature,
    data: CrdsData,
    #[wincode(skip)]
    // Not on the wire (recomputed on deserialize); keep it out of the sample.
    #[cfg_attr(feature = "stable-abi", stable_abi_sample(with = "Hash::default()"))]
    hash: Hash, // Sha256 hash of [signature, data].
}

impl Sanitize for CrdsValue {
    fn sanitize(&self) -> Result<(), SanitizeError> {
        self.signature.sanitize()?;
        self.data.sanitize()
    }
}

impl Signable for CrdsValue {
    fn pubkey(&self) -> Pubkey {
        self.pubkey()
    }

    fn signable_data(&self) -> Cow<'static, [u8]> {
        Cow::Owned(wincode::serialize(&self.data).expect("failed to serialize CrdsData"))
    }

    fn get_signature(&self) -> Signature {
        self.signature
    }

    fn set_signature(&mut self, signature: Signature) {
        self.signature = signature;
        // Keep self.hash consistent with the new signature: callers (CRDS
        // shards, pull filters, the verified-CRDS cache) treat hash as the
        // value's identity.
        self.hash =
            compute_crds_value_hash(&signature, &self.data).expect("failed to serialize CrdsData");
    }

    // Override the Signable::verify default so that it goes through
    // `verify_signature`. Production code must use `verify_with_cache`.
    fn verify(&self) -> bool {
        verify_signature(
            &self.signature,
            self.pubkey().as_ref(),
            self.signable_data().borrow(),
            /*use_simd0376:*/ false,
        )
    }
}

/// Type of the replicated value
/// These are labels for values in a record that is associated with `Pubkey`
#[derive(PartialEq, Hash, Eq, Clone, Debug)]
pub enum CrdsValueLabel {
    SnapshotHashes(Pubkey),
    ContactInfo(Pubkey),
}

impl CrdsValueLabel {
    pub fn pubkey(&self) -> Pubkey {
        match self {
            CrdsValueLabel::SnapshotHashes(p) => *p,
            CrdsValueLabel::ContactInfo(pubkey) => *pubkey,
        }
    }
}

impl CrdsValue {
    /// Verifies the signature under the strict rules, see
    /// [`verify_signature`]. Test-only: production code must use
    /// [`Self::verify_with_cache`] with the active rules.
    ///
    /// This shadows [`Signable::verify`].
    #[cfg(any(test, feature = "dev-context-only-utils"))]
    #[must_use]
    pub fn verify(&self) -> bool {
        Signable::verify(self)
    }

    /// Verify the signature, short-circuiting on a previously-verified value
    /// hash and otherwise reusing a cached decompressed verifying key. Both
    /// caches are populated only after the signature verifies, so neither can
    /// be seeded with arbitrary entries to evict useful ones.
    ///
    /// `use_simd0376` selects the SIMD-0376 rules instead of `verify_dalek`.
    /// The verifying-key cache is shared by both rules: it holds decoded
    /// points, which do not depend on the rules.
    pub(crate) fn verify_with_cache(&self, cache: &SigVerifyCache, use_simd0376: bool) -> bool {
        if cache.verified_values.contains(&self.hash) {
            return true;
        }
        let pubkey = self.pubkey();
        let signable_data = self.signable_data();
        let message = signable_data.borrow();
        let sig_bytes: [u8; 64] = self.signature.into();
        let signature = solana_ed25519::ed_sigs::Signature::from_bytes(&sig_bytes);
        let verify = |vk: &solana_ed25519::ed_sigs::VerificationKey| {
            if use_simd0376 {
                vk.verify_simd0376(&signature, message).is_ok()
            } else {
                vk.verify_dalek(&signature, message).is_ok()
            }
        };
        let verified = match cache.verifying_keys.get(&pubkey) {
            Some(vk) => verify(&vk),
            None => {
                let Ok(vk) = solana_ed25519::ed_sigs::VerificationKey::try_from(pubkey.as_ref())
                else {
                    return false;
                };
                if !verify(&vk) {
                    return false;
                }
                cache.verifying_keys.insert(pubkey, vk);
                true
            }
        };
        if verified {
            cache.verified_values.insert(self.hash);
        }
        verified
    }

    pub fn new(data: CrdsData, keypair: &Keypair) -> Self {
        let serialized_data = wincode::serialize(&data).unwrap();
        let signature = keypair.sign_message(&serialized_data);
        let hash = hash_signed_data(&signature, &serialized_data);
        Self {
            signature,
            data,
            hash,
        }
    }

    #[cfg(test)]
    pub(crate) fn new_unsigned(data: CrdsData) -> Self {
        let signature = Signature::default();
        let hash = compute_crds_value_hash(&signature, &data).unwrap();
        Self {
            signature,
            data,
            hash,
        }
    }

    /// New random CrdsValue for tests and benchmarks.
    pub fn new_rand<R: Rng>(rng: &mut R, keypair: Option<&Keypair>) -> CrdsValue {
        match keypair {
            None => {
                let keypair = Keypair::new();
                let data = CrdsData::new_rand(rng, Some(keypair.pubkey()));
                Self::new(data, &keypair)
            }
            Some(keypair) => {
                let data = CrdsData::new_rand(rng, Some(keypair.pubkey()));
                Self::new(data, keypair)
            }
        }
    }

    #[inline]
    pub(crate) fn signature(&self) -> &Signature {
        &self.signature
    }

    #[inline]
    #[cfg_attr(feature = "dev-context-only-utils", qualifiers(pub))]
    pub(crate) fn data(&self) -> &CrdsData {
        &self.data
    }

    #[inline]
    pub(crate) fn hash(&self) -> &Hash {
        &self.hash
    }

    /// Totally unsecure unverifiable wallclock of the node that generated this message
    /// Latest wallclock is always picked.
    /// This is used to time out push messages.
    pub(crate) fn wallclock(&self) -> u64 {
        self.data.wallclock()
    }

    pub(crate) fn pubkey(&self) -> Pubkey {
        self.data.pubkey()
    }

    pub fn label(&self) -> CrdsValueLabel {
        let pubkey = self.data.pubkey();
        match self.data {
            CrdsData::SnapshotHashes(_) => CrdsValueLabel::SnapshotHashes(pubkey),
            CrdsData::ContactInfo(_) => CrdsValueLabel::ContactInfo(pubkey),
            // Deprecated: sanitize() rejects these before any caller reaches here.
            CrdsData::LegacyContactInfo(_)
            | CrdsData::Vote(_)
            | CrdsData::LowestSlot(_)
            | CrdsData::EpochSlots(_)
            | CrdsData::LegacySnapshotHashes(_)
            | CrdsData::AccountsHashes(_)
            | CrdsData::LegacyVersion(_)
            | CrdsData::Version(_)
            | CrdsData::DuplicateShred(_)
            | CrdsData::RestartLastVotedForkSlots(_)
            | CrdsData::RestartHeaviestFork(_)
            | CrdsData::NodeInstance(_) => unreachable!("deprecated CrdsData variant"),
        }
    }

    pub(crate) fn contact_info(&self) -> Option<&ContactInfo> {
        let CrdsData::ContactInfo(node) = &self.data else {
            return None;
        };
        Some(node)
    }

    /// Returns the serialized size (in bytes) of the CrdsValue.
    pub fn serialized_size(&self) -> usize {
        wincode::serialized_size(&self)
            .map(usize::try_from)
            .unwrap()
            .unwrap()
    }
}

// sha256(signature || serialized_data), for callers that already serialized.
fn hash_signed_data(signature: &Signature, serialized_data: &[u8]) -> Hash {
    solana_sha256_hasher::hashv(&[signature.as_ref(), serialized_data])
}

// Computes sha256(signature || serialize(data)) using a stack buffer.
// PACKET_DATA_SIZE is always enough since the value originated in a packet.
fn compute_crds_value_hash(signature: &Signature, data: &CrdsData) -> wincode::WriteResult<Hash> {
    let mut buffer = [MaybeUninit::<u8>::uninit(); PACKET_DATA_SIZE];
    let mut writer: &mut [MaybeUninit<u8>] = &mut buffer;
    wincode::serialize_into(&mut writer, data)?;
    let written = PACKET_DATA_SIZE - writer.len();
    // SAFETY: wincode's "Writer for &mut [MaybeUninit<u8>]" initializes every
    // consumed slot before advancing the cursor, so the first "written" bytes are init.
    let bytes = unsafe { std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), written) };
    Ok(hash_signed_data(signature, bytes))
}

// Manual implementation of SchemaRead for CrdsValue in order to populate
// CrdsValue.hash which is skipped in serialization.
unsafe impl<'de, C: Config> SchemaRead<'de, C> for CrdsValue {
    type Dst = Self;
    fn read(reader: impl Reader<'de>, dst: &mut MaybeUninit<Self>) -> ReadResult<()> {
        #[derive(SchemaRead)]
        struct CrdsValueLite {
            signature: Signature,
            data: CrdsData,
        }
        let CrdsValueLite { signature, data } = <CrdsValueLite as SchemaRead<'de, C>>::get(reader)?;
        let hash = compute_crds_value_hash(&signature, &data)
            .map_err(|_| ReadError::Custom("failed to serialize CrdsData"))?;
        dst.write(Self {
            signature,
            data,
            hash,
        });
        Ok(())
    }
}

#[cfg(test)]
mod test {
    use {
        super::*, crate::crds_data::SnapshotHashes, rand::SeedableRng as _, rand_chacha::ChaChaRng,
        solana_keypair::Keypair, solana_signer::Signer, solana_time_utils::timestamp,
        std::str::FromStr,
    };

    #[test]
    fn test_verify_with_cache() {
        let keypair = Keypair::new();
        let wrong_keypair = Keypair::new();
        let mut value = CrdsValue::new_unsigned(CrdsData::from(ContactInfo::new_localhost(
            &keypair.pubkey(),
            0,
        )));
        let cache = SigVerifyCache::new();

        assert!(
            !value.verify_with_cache(&cache, false),
            "unsigned value must not verify"
        );
        assert!(
            cache.verifying_keys.get(&value.pubkey()).is_none(),
            "failed verification must not populate the cache"
        );

        // Wrong signature: rejected, and nothing cached. Checked before any valid
        // insert so we know the rejection itself didn't seed the cache.
        value.sign(&wrong_keypair);
        assert!(
            !value.verify_with_cache(&cache, false),
            "value signed by the wrong key must not verify"
        );
        assert!(
            cache.verifying_keys.get(&value.pubkey()).is_none(),
            "failed verification must not populate the cache"
        );
        assert!(
            !cache.verified_values.contains(&value.hash),
            "failed verification must not populate the verified-value cache"
        );

        // Cold miss: a valid signature verifies and populates both caches.
        value.sign(&keypair);
        assert!(
            value.verify_with_cache(&cache, false),
            "validly signed value must verify"
        );
        assert!(
            cache.verifying_keys.get(&value.pubkey()).is_some(),
            "successful verification must populate the verifying-key cache"
        );
        assert!(
            cache.verified_values.contains(&value.hash),
            "successful verification must populate the verified-value cache"
        );

        // Warm hit: verifies again, now short-circuited by the verified-value cache.
        assert!(
            value.verify_with_cache(&cache, false),
            "validly signed value must verify on a cache hit"
        );
    }

    #[test]
    fn test_verify_with_cache_simd0376() {
        let keypair = Keypair::new();
        let new_value = || {
            let mut value = CrdsValue::new_unsigned(CrdsData::from(ContactInfo::new_localhost(
                &keypair.pubkey(),
                0,
            )));
            // Sign with a torsion component in `R`.
            let signature =
                solana_perf::test_tx::sign_with_torsion_r(&keypair, value.signable_data().borrow());
            value.set_signature(signature);
            value
        };

        // The strict rules reject the signature and cache nothing.
        let cache = SigVerifyCache::new();
        let value = new_value();
        assert!(!value.verify_with_cache(&cache, false));
        assert!(cache.verifying_keys.get(&value.pubkey()).is_none());
        assert!(!cache.verified_values.contains(&value.hash));

        // The SIMD-0376 rules accept it, on both a cold and a warm key cache.
        assert!(value.verify_with_cache(&cache, true));
        assert!(cache.verifying_keys.get(&value.pubkey()).is_some());
        assert!(cache.verified_values.contains(&value.hash));
        // Drop the verified-value cache, so the key cache is hit.
        let mut cache = cache;
        cache.verified_values = crate::sigverify_cache::VerifiedCrdsCache::new();
        assert!(value.verify_with_cache(&cache, true));

        // An honestly signed value verifies under both rules.
        let mut value = new_value();
        value.sign(&keypair);
        for use_simd0376 in [false, true] {
            assert!(value.verify_with_cache(&SigVerifyCache::new(), use_simd0376));
        }
    }

    #[test]
    fn test_keys_and_values() {
        let v = CrdsValue::new_unsigned(CrdsData::from(ContactInfo::default()));
        assert_eq!(v.wallclock(), 0);
        let key = *v.contact_info().unwrap().pubkey();
        assert_eq!(v.label(), CrdsValueLabel::ContactInfo(key));
    }

    #[test]
    fn test_signature() {
        let keypair = Keypair::new();
        let wrong_keypair = Keypair::new();
        let mut v = CrdsValue::new_unsigned(CrdsData::from(ContactInfo::new_localhost(
            &keypair.pubkey(),
            timestamp(),
        )));
        verify_signatures(&mut v, &keypair, &wrong_keypair);
    }

    fn serialize_deserialize_value(
        value: &mut CrdsValue,
        keypair: &Keypair,
        cache: &SigVerifyCache,
    ) {
        let num_tries = 10;
        value.sign(keypair);
        let original_signature = value.get_signature();
        for _ in 0..num_tries {
            let serialized_value = wincode::serialize(value).unwrap();
            let deserialized_value: CrdsValue = wincode::deserialize(&serialized_value).unwrap();

            // Signatures shouldn't change
            let deserialized_signature = deserialized_value.get_signature();
            assert_eq!(original_signature, deserialized_signature);

            // After deserializing, check that the signature is still the same
            assert!(deserialized_value.verify_with_cache(cache, false));
        }
    }

    fn verify_signatures(
        value: &mut CrdsValue,
        correct_keypair: &Keypair,
        wrong_keypair: &Keypair,
    ) {
        let cache = SigVerifyCache::new();
        assert!(!value.verify_with_cache(&cache, false));
        assert!(!value.verify());
        assert!(!Signable::verify(value));
        value.sign(correct_keypair);
        assert!(value.verify_with_cache(&cache, false));
        assert!(value.verify());
        assert!(Signable::verify(value));
        value.sign(wrong_keypair);
        assert!(!value.verify_with_cache(&cache, false));
        assert!(!value.verify());
        assert!(!Signable::verify(value));
        serialize_deserialize_value(value, correct_keypair, &cache);
    }

    #[test]
    fn test_serialize_round_trip() {
        let mut rng = ChaChaRng::from_seed(
            bs58::decode("4nHgVgCvVaHnsrg4dYggtvWYYgV3JbeyiRBWupPMt3EG")
                .into_vec()
                .map(<[u8; 32]>::try_from)
                .unwrap()
                .unwrap(),
        );
        let values: Vec<CrdsValue> = vec![
            {
                let keypair = Keypair::new_from_array(rng.random());
                let snapshot_hashes = SnapshotHashes {
                    from: keypair.pubkey(),
                    full: (302_388_000, Hash::new_from_array(rng.random())),
                    incremental: vec![],
                    wallclock: 1_732_045_236_371,
                };
                CrdsValue::new(CrdsData::SnapshotHashes(snapshot_hashes), &keypair)
            },
            {
                let keypair = Keypair::new_from_array(rng.random());
                let snapshot_hashes = SnapshotHashes {
                    from: keypair.pubkey(),
                    full: (302_400_000, Hash::new_from_array(rng.random())),
                    incremental: vec![
                        (302_405_000, Hash::new_from_array(rng.random())),
                        (302_410_000, Hash::new_from_array(rng.random())),
                    ],
                    wallclock: 1_732_053_639_350,
                };
                CrdsValue::new(CrdsData::SnapshotHashes(snapshot_hashes), &keypair)
            },
        ];
        let bytes = wincode::serialize(&values).unwrap();
        // Serialized bytes are fixed and should never change.
        assert_eq!(
            solana_sha256_hasher::hash(&bytes),
            Hash::from_str("BVUEGqFaXe9coKD4ad56PPnFKGmaMXTrJe4976AqWyBE").unwrap()
        );
        // serialize -> deserialize should round trip.
        let wincode_values = wincode::deserialize::<Vec<CrdsValue>>(&bytes).unwrap();
        assert_eq!(wincode_values, values);
    }
}
