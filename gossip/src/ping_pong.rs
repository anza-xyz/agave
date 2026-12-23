#[cfg(feature = "stable-abi")]
use solana_frozen_abi_macro::{StableAbi, StableAbiSample, frozen_abi};
use {
    crate::{
        cluster_info_metrics::should_report_message_signature, crds::crds_value_overrides,
        crds_data::CrdsData, crds_value::CrdsValue,
    },
    indexmap::IndexMap,
    lazy_lru::LruCache,
    rand::{CryptoRng, Rng},
    solana_hash::Hash,
    solana_keypair::{Keypair, signable::Signable},
    solana_pubkey::Pubkey,
    solana_sanitize::{Sanitize, SanitizeError},
    solana_signature::Signature,
    solana_signer::Signer,
    std::{
        borrow::Cow,
        net::{IpAddr, SocketAddr},
        ops::Range,
        time::{Duration, Instant},
    },
    wincode::{SchemaRead, SchemaWrite},
};

const PING_PONG_HASH_PREFIX: &[u8] = "SOLANA_PING_PONG".as_bytes();
const PONG_SIGNATURE_SAMPLE_LEADING_ZEROS: u32 = 5;
// Max age of a ContactInfo deferred on an outstanding ping, after which it is
// discarded instead of being forwarded for insertion once the pong arrives.
const DEFERRED_CONTACT_INFO_TTL: Duration = Duration::from_secs(10);

// For backward compatibility we are using a const generic parameter here.
// N should always be >= 8 and only the first 8 bytes are used. So the new code
// should only use N == 8.
#[cfg_attr(feature = "stable-abi", derive(StableAbi, StableAbiSample))]
#[derive(Debug, PartialEq, SchemaRead, SchemaWrite)]
pub struct Ping<const N: usize> {
    from: Pubkey,
    token: [u8; N],
    signature: Signature,
}

#[cfg_attr(
    feature = "stable-abi",
    derive(StableAbi, StableAbiSample),
    frozen_abi(
        abi_digest = "Gab1D5ug6ZAB5sRNmBpoM8JyxsixccLLaWxYZwmueVYA",
        abi_serializer = ["wincode"],
        test_roundtrip = "eq_and_wire",
    )
)]
#[derive(Debug, PartialEq, SchemaRead, SchemaWrite)]
// repr(C) makes this struct zero-copy eligible in wincode.
#[repr(C)]
pub struct Pong {
    from: Pubkey,
    hash: Hash, // Hash of received ping token.
    signature: Signature,
}

/// Maintains records of remote nodes which have returned a valid response to a
/// ping message, and on-the-fly ping messages pending a pong response from the
/// remote node.
/// Const generic parameter N corresponds to token size in [`Ping<N>`] type.
pub struct PingCache<const N: usize> {
    // Time-to-live of received pong messages.
    ttl: Duration,
    // Timeout range (ms) waiting for a Pong. Randomized per-entry to stagger expiry.
    outstanding_ping_timeout_ms: Range<u64>,
    // Capacity for the pings store.
    max_pings: usize,
    // Outstanding ping state for each pinged remote node.
    pings: IndexMap<(Pubkey, SocketAddr), OutstandingPing>,
    // Number of entries in `pings` which carry a deferred ContactInfo.
    num_deferred_contact_infos: usize,
    // Verified pong responses from remote nodes.
    pongs: LruCache<(Pubkey, SocketAddr), Instant>,
    // Timestamp of last ping message sent to a remote IP.
    ping_times: LruCache<IpAddr, Instant>,
}

/// A ping sent to a remote node for which no pong has been received yet.
struct OutstandingPing {
    // Deadline by which a pong is expected; once passed the entry may be
    // re-pinged or evicted.
    expiry: Instant,
    // Expected hash in the pong response.
    hash: Hash,
    // Unverified ContactInfo received from the remote node, held until the
    // node responds to the ping. Boxed so that the (vast majority of) entries
    // without a deferred value stay small.
    deferred_contact_info: Option<Box<DeferredContactInfo>>,
}

struct DeferredContactInfo {
    // When the ContactInfo was received.
    received_at: Instant,
    value: CrdsValue,
}

/// max number of slots in [`PingCache::pings`] to probe when looking for a
/// reclaimable entry for a new ping. Probing only happens once the cache is
/// full. The chance of hitting at least one timed-out (evictable) slot is
/// `1 - (1 - f)^MAX_PING_PROBES`, where `f` is the fraction of entries that
/// have timed out. E.g. with `f = 0.5` that is `1 - 0.5^8` ~ 99.6%.
const MAX_PING_PROBES: usize = 8;

impl<const N: usize> Ping<N> {
    pub fn new(token: [u8; N], keypair: &Keypair) -> Self {
        let signature = keypair.sign_message(&token);
        Ping {
            from: keypair.pubkey(),
            token,
            signature,
        }
    }
}

impl<const N: usize> Sanitize for Ping<N> {
    fn sanitize(&self) -> Result<(), SanitizeError> {
        self.from.sanitize()?;
        // TODO Add self.token.sanitize()?; when rust's
        // specialization feature becomes stable.
        self.signature.sanitize()
    }
}

impl<const N: usize> Signable for Ping<N> {
    #[inline]
    fn pubkey(&self) -> Pubkey {
        self.from
    }

    #[inline]
    fn signable_data(&self) -> Cow<'_, [u8]> {
        Cow::Borrowed(&self.token)
    }

    #[inline]
    fn get_signature(&self) -> Signature {
        self.signature
    }

    fn set_signature(&mut self, signature: Signature) {
        self.signature = signature;
    }
}

impl Pong {
    pub fn new<const N: usize>(ping: &Ping<N>, keypair: &Keypair) -> Self {
        let hash = hash_ping_token(&ping.token);
        Pong {
            from: keypair.pubkey(),
            hash,
            signature: keypair.sign_message(hash.as_ref()),
        }
    }

    pub fn from(&self) -> &Pubkey {
        &self.from
    }

    pub(crate) fn signature(&self) -> &Signature {
        &self.signature
    }
}

impl Sanitize for Pong {
    fn sanitize(&self) -> Result<(), SanitizeError> {
        self.from.sanitize()?;
        self.hash.sanitize()?;
        self.signature.sanitize()
    }
}

impl Signable for Pong {
    fn pubkey(&self) -> Pubkey {
        self.from
    }

    fn signable_data(&self) -> Cow<'static, [u8]> {
        Cow::Owned(self.hash.as_ref().into())
    }

    fn get_signature(&self) -> Signature {
        self.signature
    }

    fn set_signature(&mut self, signature: Signature) {
        self.signature = signature;
    }
}

impl<const N: usize> PingCache<N> {
    pub fn new(ttl: Duration, outstanding_ping_timeout_ms: Range<u64>, max_pings: usize) -> Self {
        assert!(
            outstanding_ping_timeout_ms.start < outstanding_ping_timeout_ms.end,
            "outstanding_ping_timeout_ms must be non-empty"
        );
        assert!(
            outstanding_ping_timeout_ms.end <= (ttl / 2).as_millis() as u64,
            "outstanding_ping_timeout_ms.end must be <= ttl/2"
        );
        assert!(max_pings > 0, "Must cache nonzero amount of hosts");
        Self {
            ttl,
            outstanding_ping_timeout_ms,
            max_pings,
            pings: IndexMap::with_capacity(max_pings),
            num_deferred_contact_infos: 0,
            pongs: LruCache::new(max_pings),
            ping_times: LruCache::new(max_pings),
        }
    }

    /// Index into `self.pings` of the outstanding challenge this pong answers.
    fn matching_ping_index(&self, pong: &Pong, socket: SocketAddr) -> Option<usize> {
        let remote_node = (pong.pubkey(), socket);
        // We can not just pop an entry from self.pings based on remote_node
        // contents - that value is attacker controlled and could invalidate an
        // in-flight ping.
        let (index, _, ping) = self.pings.get_full(&remote_node)?;
        // check only hash, a late Pong is still perfectly valid.
        (ping.hash == pong.hash).then_some(index)
    }

    /// Returns true if this pong answers a ping this node has outstanding.
    /// Does NOT verify the signature, caller should verify sender signature
    /// before fully confirming the Pong.
    pub fn has_matching_ping(&self, pong: &Pong, socket: SocketAddr) -> bool {
        self.matching_ping_index(pong, socket).is_some()
    }

    /// Checks if the pong hash matches a ping message sent out previously.
    /// If found, it marks remote node as verified at current timestamp and returns true.
    /// Does not verify the signature. Caller MUST have called `pong.verify()` to
    /// confirm sender's identity first.
    pub fn add(&mut self, pong: &Pong, socket: SocketAddr, now: Instant) -> bool {
        self.add_and_take_deferred(pong, socket, now).is_some()
    }

    /// Same as [`PingCache::add`], but additionally hands back the ContactInfo
    /// deferred on the matching outstanding ping (see
    /// [`PingCache::defer_contact_info`]), if any and if it has not expired.
    /// Returns None if the pong does not match any outstanding ping.
    /// Does not verify the signature. Caller MUST have called `pong.verify()`
    /// to confirm sender's identity first.
    pub fn add_and_take_deferred(
        &mut self,
        pong: &Pong,
        socket: SocketAddr,
        now: Instant,
    ) -> Option<Option<CrdsValue>> {
        let index = self.matching_ping_index(pong, socket)?;
        let (_, ping) = self.swap_remove_ping(index);
        let deferred_contact_info = ping
            .deferred_contact_info
            .filter(|deferred| !deferred.is_expired(now))
            .map(|deferred| deferred.value);
        self.pongs.put((pong.pubkey(), socket), now);
        if let Some(sent_time) = self.ping_times.pop(&socket.ip())
            && should_report_message_signature(
                pong.signature(),
                PONG_SIGNATURE_SAMPLE_LEADING_ZEROS,
            )
        {
            let rtt = now.saturating_duration_since(sent_time);
            datapoint_info!(
                "ping_rtt",
                ("peer_ip", socket.ip().to_string(), String),
                ("rtt_us", rtt.as_micros() as i64, i64),
            );
        }
        Some(deferred_contact_info)
    }

    /// Attaches an unverified ContactInfo received from `remote_node` to the
    /// ping outstanding for that node, so that it can be handed back by
    /// [`PingCache::add_and_take_deferred`] once the node responds. If a
    /// ContactInfo is already deferred, the newer one according to CRDS
    /// ordering is kept. No-op if there is no outstanding ping for the node
    /// (e.g. the pings store was full), or if `value` is not a ContactInfo
    /// for `remote_node`.
    pub fn defer_contact_info(
        &mut self,
        remote_node: (Pubkey, SocketAddr),
        now: Instant,
        value: &CrdsValue,
    ) {
        let CrdsData::ContactInfo(node) = value.data() else {
            return;
        };
        if node.pubkey() != &remote_node.0 || node.gossip() != Some(remote_node.1) {
            return;
        }
        let Some(ping) = self.pings.get_mut(&remote_node) else {
            return;
        };
        match &mut ping.deferred_contact_info {
            None => {
                ping.deferred_contact_info = Some(Box::new(DeferredContactInfo {
                    received_at: now,
                    value: value.clone(),
                }));
                self.num_deferred_contact_infos += 1;
            }
            Some(deferred) => {
                if deferred.is_expired(now) || crds_value_overrides(value, &deferred.value) {
                    deferred.received_at = now;
                    deferred.value = value.clone();
                }
            }
        }
    }

    /// Number of outstanding pings which carry a deferred ContactInfo.
    pub fn num_deferred_contact_infos(&self) -> usize {
        self.num_deferred_contact_infos
    }

    fn swap_remove_ping(&mut self, index: usize) -> ((Pubkey, SocketAddr), OutstandingPing) {
        let (remote_node, ping) = self
            .pings
            .swap_remove_index(index)
            .expect("index should be in bounds");
        if ping.deferred_contact_info.is_some() {
            self.num_deferred_contact_infos -= 1;
        }
        (remote_node, ping)
    }

    /// Checks if the remote node has been pinged recently. If not, calls the
    /// given function to generates a new ping message, records current
    /// timestamp and hash of ping token, and returns the ping message.
    fn maybe_ping<R: Rng + CryptoRng>(
        &mut self,
        rng: &mut R,
        keypair: &Keypair,
        now: Instant,
        remote_node: (Pubkey, SocketAddr),
    ) -> Option<Ping<N>> {
        // If the existing ping is still in-flight don't send another one.
        let is_new_key = if let Some(ping) = self.pings.get(&remote_node) {
            if now < ping.expiry {
                return None;
            }
            false // existing entry will be updated in-place
        } else {
            true // no entry for this node yet
        };

        // If this is a new entry and the pings store is at capacity,
        // probe random existing entries and evict the first timed-out one
        // (expiry in the past, peer never responded).
        // Decline if all probes are in-flight — avoids evicting challenges
        // still awaiting a Pong.
        if is_new_key && self.pings.len() >= self.max_pings {
            let n = self.pings.len();
            let mut evicted = false;
            for _ in 0..MAX_PING_PROBES {
                let idx = rng.random_range(0..n);
                if let Some((_, ping)) = self.pings.get_index(idx)
                    && now >= ping.expiry
                {
                    // Any ContactInfo deferred on this entry is dropped too.
                    self.swap_remove_ping(idx);
                    evicted = true;
                    break;
                }
            }
            if !evicted {
                return None;
            }
        }

        let token = {
            let mut token = [0u8; N];
            const FILL: usize = std::mem::size_of::<u64>();
            const { assert!(N >= FILL, "N must be >= size_of::<u64>()") };
            let entropy: [u8; FILL] = rng.random();
            *token
                .first_chunk_mut::<FILL>()
                .expect("token is known to fit FILL bytes") = entropy;
            token
        };
        // Deadline by which we expect a reply. Randomized to stagger expiries across entries.
        let expiry = now
            + Duration::from_millis(rng.random_range(
                self.outstanding_ping_timeout_ms.start..self.outstanding_ping_timeout_ms.end,
            ));
        // The hash we expect to see in the Pong message
        let ping_hash = hash_ping_token(&token);
        // On a retry (previous ping timed out without a response), carry over
        // the deferred ContactInfo unless it has expired.
        let deferred_contact_info = self
            .pings
            .get_mut(&remote_node)
            .and_then(|ping| ping.deferred_contact_info.take());
        let deferred_contact_info = match deferred_contact_info {
            Some(deferred) if deferred.is_expired(now) => {
                self.num_deferred_contact_infos -= 1;
                None
            }
            deferred => deferred,
        };
        self.pings.insert(
            remote_node,
            OutstandingPing {
                expiry,
                hash: ping_hash,
                deferred_contact_info,
            },
        );
        self.ping_times.put(remote_node.1.ip(), Instant::now());
        Some(Ping::new(token, keypair))
    }

    /// Returns true if the remote node has responded to a ping message.
    /// Removes expired pong messages. In order to extend verification before
    /// expiration, if the pong message is not too recent, and the node has not
    /// been pinged recently, calls the given function to generates a new ping
    /// message, records current timestamp and hash of ping token, and returns
    /// the ping message.
    /// Caller should verify if the socket address is valid. (e.g. by using
    /// ContactInfo::is_valid_address).
    pub fn check<R: Rng + CryptoRng>(
        &mut self,
        rng: &mut R,
        keypair: &Keypair,
        now: Instant,
        remote_node: (Pubkey, SocketAddr),
    ) -> (bool, Option<Ping<N>>) {
        let (check, should_ping) = match self.pongs.get(&remote_node) {
            None => (false, true),
            Some(t) => {
                let age = now.saturating_duration_since(*t);
                // Pop if the pong message has expired.
                if age > self.ttl {
                    self.pongs.pop(&remote_node);
                    (false, true)
                } else {
                    // If the pong message is not too recent, generate a new ping
                    // message to extend remote node verification.
                    (true, age > self.ttl / 4)
                }
            }
        };
        let ping = should_ping
            .then(|| self.maybe_ping(rng, keypair, now, remote_node))
            .flatten();
        (check, ping)
    }

    /// Only for tests and simulations.
    #[cfg(feature = "dev-context-only-utils")]
    pub fn mock_pong(&mut self, node: Pubkey, socket: SocketAddr, now: Instant) {
        self.pongs.put((node, socket), now);
    }
}

impl DeferredContactInfo {
    fn is_expired(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.received_at) > DEFERRED_CONTACT_INFO_TTL
    }
}

fn hash_ping_token<const N: usize>(token: &[u8; N]) -> Hash {
    solana_sha256_hasher::hashv(&[PING_PONG_HASH_PREFIX, token])
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{
            cluster_info::{GOSSIP_PING_CACHE_OUTSTANDING_PING_TIMEOUT_MS, GOSSIP_PING_CACHE_TTL},
            contact_info::ContactInfo,
        },
        std::{
            collections::HashSet,
            iter::repeat_with,
            net::{Ipv4Addr, SocketAddrV4},
        },
    };

    #[test]
    fn test_ping_pong() {
        let mut rng = rand::rng();
        let keypair = Keypair::new();
        let ping = Ping::<32>::new(rng.random(), &keypair);
        assert!(ping.verify());
        assert!(ping.sanitize().is_ok());

        let pong = Pong::new(&ping, &keypair);
        assert!(pong.verify());
        assert!(pong.sanitize().is_ok());
        assert_eq!(
            solana_sha256_hasher::hashv(&[PING_PONG_HASH_PREFIX, &ping.token]),
            pong.hash
        );
    }

    #[test]
    fn test_ping_cache() {
        let now = Instant::now();
        let mut rng = rand::rng();
        let ttl = Duration::from_millis(256);
        let delay = ttl / 64;
        let delay_ms = delay.as_millis() as u64;
        let mut cache = PingCache::new(ttl, delay_ms..delay_ms + 1, /*cap=*/ 1000);
        let this_node = Keypair::new();
        let sockets: Vec<_> = (1u8..=3)
            .map(|i| {
                SocketAddr::V4(SocketAddrV4::new(
                    Ipv4Addr::new(i, i, i, i),
                    8000 + i as u16,
                ))
            })
            .collect();
        let keypairs: Vec<_> = repeat_with(Keypair::new).take(sockets.len()).collect();
        let remote_nodes: Vec<(&Keypair, SocketAddr)> = (0..sockets.len() * 2)
            .map(|i| (&keypairs[i % sockets.len()], sockets[i % sockets.len()]))
            .collect();

        // Initially all checks should fail. The first observation of each node
        // should create a ping packet.
        let mut seen_nodes = HashSet::<(Pubkey, SocketAddr)>::new();
        let pings: Vec<Option<Ping<32>>> = remote_nodes
            .iter()
            .map(|(keypair, socket)| {
                let node = (keypair.pubkey(), *socket);
                let (check, ping) = cache.check(&mut rng, &this_node, now, node);
                assert!(!check);
                assert_eq!(seen_nodes.insert(node), ping.is_some());
                ping
            })
            .collect();

        let now = now + Duration::from_millis(1);
        for ((keypair, socket), ping) in remote_nodes.iter().zip(&pings) {
            match ping {
                None => {
                    // Already have a recent ping packets for nodes, so no new
                    // ping packet will be generated.
                    let node = (keypair.pubkey(), *socket);
                    let (check, ping) = cache.check(&mut rng, &this_node, now, node);
                    assert!(check);
                    assert!(ping.is_none());
                }
                Some(ping) => {
                    let pong = Pong::new(ping, keypair);
                    assert!(cache.add(&pong, *socket, now));
                }
            }
        }

        let now = now + Duration::from_millis(1);
        // All nodes now have a recent pong packet.
        for (keypair, socket) in &remote_nodes {
            let node = (keypair.pubkey(), *socket);
            let (check, ping) = cache.check(&mut rng, &this_node, now, node);
            assert!(check);
            assert!(ping.is_none());
        }

        let now = now + ttl / 4 + Duration::from_millis(1);
        // All nodes still have a valid pong packet, but the cache will create
        // a new ping packet to extend verification.
        seen_nodes.clear();
        for (keypair, socket) in &remote_nodes {
            let node = (keypair.pubkey(), *socket);
            let (check, ping) = cache.check(&mut rng, &this_node, now, node);
            assert!(check);
            assert_eq!(seen_nodes.insert(node), ping.is_some());
        }

        let now = now + Duration::from_millis(1);
        // All nodes still have a valid pong packet, and a very recent ping
        // packet pending response. So no new ping packet will be created.
        for (keypair, socket) in &remote_nodes {
            let node = (keypair.pubkey(), *socket);
            let (check, ping) = cache.check(&mut rng, &this_node, now, node);
            assert!(check);
            assert!(ping.is_none());
        }

        let now = now + ttl;
        // Pong packets have expired. The first observation of each node will
        // remove the expired pong packet from cache and create a new ping packet.
        // check should be false because the pong is expired
        seen_nodes.clear();
        for (keypair, socket) in &remote_nodes {
            let node = (keypair.pubkey(), *socket);
            let (check, ping) = cache.check(&mut rng, &this_node, now, node);
            if seen_nodes.insert(node) {
                assert!(!check, "Expired pong should return check=false");
                assert!(
                    ping.is_some(),
                    "Should generate ping to re-verify expired node"
                );
            } else {
                assert!(!check);
                assert!(ping.is_none());
            }
        }

        let now = now + Duration::from_millis(1);
        // No valid pong packet in the cache. A recent ping packet already
        // created, so no new one will be created.
        for (keypair, socket) in &remote_nodes {
            let node = (keypair.pubkey(), *socket);
            let (check, ping) = cache.check(&mut rng, &this_node, now, node);
            assert!(!check);
            assert!(ping.is_none());
        }

        let now = now + ttl / 64;
        // No valid pong packet in the cache. Another ping packet will be
        // created for the first observation of each node.
        seen_nodes.clear();
        for (keypair, socket) in &remote_nodes {
            let node = (keypair.pubkey(), *socket);
            let (check, ping) = cache.check(&mut rng, &this_node, now, node);
            assert!(!check);
            assert_eq!(seen_nodes.insert(node), ping.is_some());
        }
    }

    #[test]
    fn test_ping_cache_full_no_stale() {
        // Verify that when the pings cache is at capacity and all entries are
        // fresh, new pings are declined rather than evicting in-flight ones.
        let mut rng = rand::rng();
        let this_node = Keypair::new();
        let cap = 3usize;
        let mut cache = PingCache::<32>::new(
            GOSSIP_PING_CACHE_TTL,
            GOSSIP_PING_CACHE_OUTSTANDING_PING_TIMEOUT_MS,
            cap,
        );
        let sockets: Vec<SocketAddr> = (1u8..=4)
            .map(|i| SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(i, i, i, i), 8000)))
            .collect();
        let keypairs: Vec<Keypair> = (0..4).map(|_| Keypair::new()).collect();

        // Fill cache to capacity (3 entries)
        let mut pings = Vec::new();
        for i in 0..cap {
            let node = (keypairs[i].pubkey(), sockets[i]);
            let (check, ping) = cache.check(&mut rng, &this_node, Instant::now(), node);
            assert!(!check, "No pong yet, check should be false");
            assert!(ping.is_some(), "Should issue ping for entry {i}");
            pings.push((i, ping.unwrap()));
        }
        assert_eq!(cache.pings.len(), cap, "Cache should be at capacity");

        // 4th new node must be declined — cache full, no stale entries
        let node4 = (keypairs[3].pubkey(), sockets[3]);
        let (check, ping) = cache.check(&mut rng, &this_node, Instant::now(), node4);
        assert!(!check, "No pong, check should be false");
        assert!(
            ping.is_none(),
            "Must decline new ping when cache is full and no stale entries"
        );

        // Complete handshake for node 0 — frees one slot
        let (idx0, ping0) = &pings[0];
        let pong0 = Pong::new(ping0, &keypairs[*idx0]);
        assert!(
            cache.add(&pong0, sockets[0], Instant::now()),
            "Valid pong should be accepted"
        );
        assert_eq!(
            cache.pings.len(),
            cap - 1,
            "One slot should have been freed"
        );

        // Now 4th node should get a ping
        let (check, ping) = cache.check(&mut rng, &this_node, Instant::now(), node4);
        assert!(!check, "No pong for node4 yet");
        assert!(
            ping.is_some(),
            "Should issue ping for node4 after slot freed"
        );
    }

    #[test]
    fn test_ping_cache_full_with_stale() {
        // Verify that when the pings cache is at capacity and entries are timed
        // out (age >= outstanding_ping_timeout, peer never responded), a new
        // ping reclaims a stale slot.
        let mut rng = rand::rng();
        let this_node = Keypair::new();
        let cap = 3usize;
        let mut cache = PingCache::<32>::new(
            GOSSIP_PING_CACHE_TTL,
            GOSSIP_PING_CACHE_OUTSTANDING_PING_TIMEOUT_MS,
            cap,
        );
        let sockets: Vec<SocketAddr> = (1u8..=4)
            .map(|i| SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(i, i, i, i), 8000)))
            .collect();
        let keypairs: Vec<Keypair> = (0..4).map(|_| Keypair::new()).collect();
        let now = Instant::now();

        // Fill cache to capacity with nodes that won't answer pongs
        for i in 0..cap {
            let node = (keypairs[i].pubkey(), sockets[i]);
            let (_, ping) = cache.check(&mut rng, &this_node, now, node);
            assert!(ping.is_some(), "Should issue ping for entry {i}");
        }
        assert_eq!(cache.pings.len(), cap, "Cache should be at capacity");

        // Advance time so all in-flight pings are now stale
        let expired =
            now + Duration::from_millis(GOSSIP_PING_CACHE_OUTSTANDING_PING_TIMEOUT_MS.end + 1);

        // 4th node should get a ping by reclaiming a stale slot
        let node4 = (keypairs[3].pubkey(), sockets[3]);
        // The 8-probe eviction is normally probabilistic; but with all entries
        // stale, we expect it to always succeed.
        let (check, ping) = cache.check(&mut rng, &this_node, expired, node4);
        assert!(!check, "No pong for node4");
        assert!(
            ping.is_some(),
            "Should issue ping for node4 by reclaiming a stale entry"
        );
        assert_eq!(
            cache.pings.len(),
            cap,
            "Net size unchanged: one evicted, one inserted"
        );
    }

    #[test]
    fn test_add_consumes_challenge_but_has_matching_ping_does_not() {
        let mut rng = rand::rng();
        let this_node = Keypair::new();
        let now = Instant::now();
        let mut cache = PingCache::<32>::new(
            GOSSIP_PING_CACHE_TTL,
            GOSSIP_PING_CACHE_OUTSTANDING_PING_TIMEOUT_MS,
            /*cap=*/ 1000,
        );
        let socket = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(10, 10, 10, 10), 8000));
        let keypair = Keypair::new();
        let node = (keypair.pubkey(), socket);

        let stray = Pong::new(&Ping::<32>::new(rng.random(), &keypair), &keypair);
        assert!(!cache.has_matching_ping(&stray, socket));
        assert!(!cache.add(&stray, socket, now));
        assert!(
            cache.pongs.get(&node).is_none(),
            "a pong answering no issued challenge must not verify the node"
        );

        let (check, ping) = cache.check(&mut rng, &this_node, now, node);
        assert!(!check);
        let pong = Pong::new(&ping.expect("first check must issue a ping"), &keypair);
        assert_eq!(cache.pings.len(), 1);

        let other_socket = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(12, 12, 12, 12), 8001));
        assert!(
            !cache.add(&pong, other_socket, now),
            "the pong must only match the socket it was challenged on"
        );
        assert_eq!(
            cache.pings.len(),
            1,
            "a miss must not consume the challenge"
        );

        assert!(cache.has_matching_ping(&pong, socket));
        assert_eq!(
            cache.pings.len(),
            1,
            "a peek must leave the challenge outstanding for the verified pong"
        );
        assert!(
            cache.pongs.get(&node).is_none(),
            "node must stay unverified until add is called"
        );

        assert!(cache.add(&pong, socket, now));
        assert_eq!(cache.pings.len(), 0, "matching ping must be consumed");
        assert!(
            cache.check(&mut rng, &this_node, now, node).0,
            "add must mark the node verified"
        );

        assert!(
            !cache.has_matching_ping(&pong, socket),
            "the consumed challenge must not match a replay"
        );
        assert!(!cache.add(&pong, socket, now));
    }

    #[test]
    fn test_expired_pong_returns_check_false() {
        let mut rng = rand::rng();
        let this_node = Keypair::new();
        let remote_socket = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(10, 10, 10, 10), 8000));
        let remote_node_keypair = Keypair::new();
        let remote_node = (remote_node_keypair.pubkey(), remote_socket);
        let mut now = Instant::now();
        let mut cache = PingCache::<32>::new(
            GOSSIP_PING_CACHE_TTL,
            GOSSIP_PING_CACHE_OUTSTANDING_PING_TIMEOUT_MS,
            /*cap=*/ 1000,
        );

        // Add a pong for the remote node
        cache.mock_pong(remote_node.0, remote_node.1, now);

        // Verify the pong is valid. `check` should return true
        let (check, ping) = cache.check(&mut rng, &this_node, now, remote_node);
        assert!(check, "Pong should be valid immediately after adding");
        assert!(ping.is_none(), "Should not generate ping for recent pong");

        // Advance time past TTL to expire the pong
        now = now + GOSSIP_PING_CACHE_TTL + Duration::from_secs(1);

        // After expiration, check should return false but should_ping should be true (to re-verify)
        let (check, ping) = cache.check(&mut rng, &this_node, now, remote_node);
        assert!(!check, "Expired pong should return check=false");
        assert!(
            ping.is_some(),
            "Should generate ping to re-verify expired node"
        );
    }

    fn new_contact_info(keypair: &Keypair, socket: SocketAddr) -> CrdsValue {
        let mut node = ContactInfo::new_localhost(&keypair.pubkey(), /*wallclock:*/ 1_000);
        node.set_gossip(socket).unwrap();
        CrdsValue::new(CrdsData::ContactInfo(node), keypair)
    }

    fn new_deferred_contact_info_cache(cap: usize) -> PingCache<32> {
        PingCache::<32>::new(
            GOSSIP_PING_CACHE_TTL,
            GOSSIP_PING_CACHE_OUTSTANDING_PING_TIMEOUT_MS,
            cap,
        )
    }

    #[test]
    fn test_defer_contact_info_requires_outstanding_ping() {
        let mut rng = rand::rng();
        let this_node = Keypair::new();
        let now = Instant::now();
        let mut cache = new_deferred_contact_info_cache(/*cap=*/ 1);
        let keypairs: Vec<_> = repeat_with(Keypair::new).take(2).collect();
        let socket = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 1), 8000));
        let other_socket = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 2), 8000));
        let node = (keypairs[0].pubkey(), socket);
        let value = new_contact_info(&keypairs[0], socket);

        // No outstanding ping for the node: nothing is deferred.
        cache.defer_contact_info(node, now, &value);
        assert_eq!(cache.num_deferred_contact_infos(), 0);

        let (check, ping) = cache.check(&mut rng, &this_node, now, node);
        assert!(!check);
        let ping = ping.unwrap();

        // Values which do not belong to the pinged node are not deferred.
        cache.defer_contact_info(node, now, &new_contact_info(&keypairs[1], socket));
        cache.defer_contact_info(node, now, &new_contact_info(&keypairs[0], other_socket));
        assert_eq!(cache.num_deferred_contact_infos(), 0);

        // Pings store is full (and its entry still in flight), so the 2nd node
        // is neither pinged nor has its ContactInfo deferred.
        let node1 = (keypairs[1].pubkey(), other_socket);
        let (check, ping1) = cache.check(&mut rng, &this_node, now, node1);
        assert!(!check);
        assert!(ping1.is_none());
        cache.defer_contact_info(node1, now, &new_contact_info(&keypairs[1], other_socket));
        assert_eq!(cache.num_deferred_contact_infos(), 0);

        cache.defer_contact_info(node, now, &value);
        assert_eq!(cache.num_deferred_contact_infos(), 1);
        let pong = Pong::new(&ping, &keypairs[0]);
        // A pong from the wrong socket does not release the deferred value.
        assert_eq!(cache.add_and_take_deferred(&pong, other_socket, now), None);
        assert_eq!(cache.num_deferred_contact_infos(), 1);
        assert_eq!(
            cache.add_and_take_deferred(&pong, socket, now),
            Some(Some(value))
        );
        assert_eq!(cache.num_deferred_contact_infos(), 0);
        // Replayed pong matches nothing.
        assert_eq!(cache.add_and_take_deferred(&pong, socket, now), None);
    }

    #[test]
    fn test_deferred_contact_info_retry() {
        let mut rng = rand::rng();
        let this_node = Keypair::new();
        let mut cache = new_deferred_contact_info_cache(/*cap=*/ 16);
        let keypair = Keypair::new();
        let socket = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 1), 8000));
        let node = (keypair.pubkey(), socket);
        let value = new_contact_info(&keypair, socket);
        let ping_timeout = Duration::from_millis(GOSSIP_PING_CACHE_OUTSTANDING_PING_TIMEOUT_MS.end);

        let now = Instant::now();
        let (_, ping) = cache.check(&mut rng, &this_node, now, node);
        let first_ping = ping.unwrap();
        cache.defer_contact_info(node, now, &value);

        // The first ping times out and is retried: the deferred value is
        // carried over to the new ping.
        let now = now + ping_timeout;
        let (check, ping) = cache.check(&mut rng, &this_node, now, node);
        assert!(!check);
        let second_ping = ping.unwrap();
        assert_eq!(cache.num_deferred_contact_infos(), 1);
        // The pong for the superseded ping does not match.
        let stale_pong = Pong::new(&first_ping, &keypair);
        assert_eq!(cache.add_and_take_deferred(&stale_pong, socket, now), None);

        // Retrying again after the deferral TTL drops the deferred value.
        let now = now + DEFERRED_CONTACT_INFO_TTL;
        let (_, ping) = cache.check(&mut rng, &this_node, now, node);
        let third_ping = ping.unwrap();
        assert_eq!(cache.num_deferred_contact_infos(), 0);
        let pong = Pong::new(&second_ping, &keypair);
        assert_eq!(cache.add_and_take_deferred(&pong, socket, now), None);
        let pong = Pong::new(&third_ping, &keypair);
        assert_eq!(cache.add_and_take_deferred(&pong, socket, now), Some(None));
    }

    #[test]
    fn test_deferred_contact_info_expired_is_replaced() {
        let mut rng = rand::rng();
        let this_node = Keypair::new();
        let mut cache = new_deferred_contact_info_cache(/*cap=*/ 16);
        let keypair = Keypair::new();
        let socket = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 1), 8000));
        let node = (keypair.pubkey(), socket);
        let newer = new_contact_info(&keypair, socket);
        let older = {
            let CrdsData::ContactInfo(node) = newer.data() else {
                unreachable!()
            };
            let mut node = node.clone();
            node.set_wallclock(node.wallclock() - 1);
            CrdsValue::new(CrdsData::ContactInfo(node), &keypair)
        };

        let now = Instant::now();
        let (_, ping) = cache.check(&mut rng, &this_node, now, node);
        let ping = ping.unwrap();
        cache.defer_contact_info(node, now, &newer);
        // Older value is ignored while the deferred value is live...
        cache.defer_contact_info(node, now, &older);
        // ...but replaces it once the deferred value has expired.
        let now = now + DEFERRED_CONTACT_INFO_TTL + Duration::from_millis(1);
        cache.defer_contact_info(node, now, &older);
        assert_eq!(cache.num_deferred_contact_infos(), 1);
        let pong = Pong::new(&ping, &keypair);
        assert_eq!(
            cache.add_and_take_deferred(&pong, socket, now),
            Some(Some(older))
        );
    }

    #[test]
    fn test_deferred_contact_info_dropped_on_eviction() {
        let mut rng = rand::rng();
        let this_node = Keypair::new();
        let cap = 4;
        let mut cache = new_deferred_contact_info_cache(cap);
        let keypairs: Vec<_> = repeat_with(Keypair::new).take(2 * cap).collect();
        let sockets: Vec<_> = (0..2 * cap as u8)
            .map(|i| SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, i), 8000)))
            .collect();

        let now = Instant::now();
        for (keypair, socket) in keypairs.iter().zip(&sockets).take(cap) {
            let node = (keypair.pubkey(), *socket);
            assert!(cache.check(&mut rng, &this_node, now, node).1.is_some());
            cache.defer_contact_info(node, now, &new_contact_info(keypair, *socket));
        }
        assert_eq!(cache.num_deferred_contact_infos(), cap);

        // All pings have timed out; new nodes evict them along with their
        // deferred values.
        let now = now + Duration::from_millis(GOSSIP_PING_CACHE_OUTSTANDING_PING_TIMEOUT_MS.end);
        let mut num_evicted = 0;
        for (keypair, socket) in keypairs.iter().zip(&sockets).skip(cap) {
            let node = (keypair.pubkey(), *socket);
            if cache.check(&mut rng, &this_node, now, node).1.is_some() {
                num_evicted += 1;
            }
        }
        assert!(num_evicted > 0);
        assert_eq!(cache.pings.len(), cap);
        assert_eq!(cache.num_deferred_contact_infos(), cap - num_evicted);
        assert_eq!(
            cache.num_deferred_contact_infos(),
            cache
                .pings
                .values()
                .filter(|ping| ping.deferred_contact_info.is_some())
                .count()
        );
    }
}
