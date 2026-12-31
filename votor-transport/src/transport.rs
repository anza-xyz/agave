//! Transport tuning constants for a votor-style workload.
use {
    crate::{ALPENGLOW_ALPN, HANDSHAKE_DRAIN_RATE, MAX_INCOMING_DELAY},
    quinn::{
        ClientConfig, IdleTimeout, ServerConfig, TransportConfig, VarInt,
        congestion::{Controller, ControllerFactory},
        crypto::rustls::{QuicClientConfig, QuicServerConfig},
    },
    rustls::crypto::{CryptoProvider, aws_lc_rs::kx_group::X25519MLKEM768},
    solana_keypair::Keypair,
    solana_tls_utils::{
        crypto_provider, new_dummy_x509_certificate, tls_client_config_builder_with_provider,
        tls_server_config_builder_with_provider,
    },
    std::{
        any::Any,
        sync::Arc,
        time::{Duration, Instant},
    },
};
/// Close connections after this much time without feedback from peer.
/// This should be more than reasonable max time between PING (or data)
/// frames arriving from the peer. We also want to keep this rather short
/// to make sure we reinitiate connections that are truly stuck.
pub(crate) const MAX_IDLE_TIMEOUT: Duration = Duration::from_secs(5);
/// QUIC keep-alive heartbeat. Must be << `MAX_IDLE_TIMEOUT` to avoid
/// connections dying when no vote traffic is available.
pub(crate) const KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(2);
/// MTU used for all datagrams. Path-MTU discovery is disabled, so the initial
/// and minimum MTU are the same; 1280 is the QUIC-spec floor.
const DATAGRAM_MTU: u16 = 1280;

/// Bytes allowed in flight towards any single peer.
const FIXED_CONGESTION_WINDOW: u64 = 1024 * 1024;

/// Votor traffic is rate-limited and latency-critical: backing off on
/// loss would only delay consensus messages without meaningfully relieving congestion
/// so the window is pinned instead of adapting.
#[derive(Clone)]
struct FixedWindowCongestionController;

impl Controller for FixedWindowCongestionController {
    fn on_congestion_event(&mut self, _: Instant, _: Instant, _: bool, _: u64) {}
    fn on_mtu_update(&mut self, _: u16) {}
    fn window(&self) -> u64 {
        FIXED_CONGESTION_WINDOW
    }
    fn initial_window(&self) -> u64 {
        FIXED_CONGESTION_WINDOW
    }
    fn clone_box(&self) -> Box<dyn Controller> {
        Box::new(self.clone())
    }
    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

impl ControllerFactory for FixedWindowCongestionController {
    fn build(self: Arc<Self>, _: Instant, _: u16) -> Box<dyn Controller> {
        Box::new(FixedWindowCongestionController)
    }
}

/// Max number of connection attempts quinn buffers *per endpoint* before it starts
/// dropping Initials outright.
#[allow(clippy::arithmetic_side_effects)]
pub(crate) fn compute_max_incoming(num_endpoints: usize) -> usize {
    debug_assert!(num_endpoints > 0, "an endpoint needs at least one socket");
    let per_endpoint_rate = HANDSHAKE_DRAIN_RATE / num_endpoints;
    (per_endpoint_rate * MAX_INCOMING_DELAY.as_millis() as usize / 1000).max(1)
}

/// Creates a new transport config for datagram mode.
///
/// Datagram buffers are set to hold one second of traffic at `max_datagrams_per_second_per_peer`.
pub(crate) fn new_transport_config(max_datagrams_per_second_per_peer: usize) -> TransportConfig {
    let max_idle =
        IdleTimeout::try_from(MAX_IDLE_TIMEOUT).expect("MAX_IDLE_TIMEOUT fits IdleTimeout");
    let mut cfg = TransportConfig::default();
    // Ingress and egress get the same budget: one second of MTU-sized
    // datagrams at the max admitted rate.
    let data_buffer = max_datagrams_per_second_per_peer.saturating_mul(DATAGRAM_MTU as usize);
    cfg.datagram_receive_buffer_size(Some(data_buffer))
        .datagram_send_buffer_size(data_buffer)
        .initial_mtu(DATAGRAM_MTU)
        .min_mtu(DATAGRAM_MTU)
        .mtu_discovery_config(None)
        .keep_alive_interval(Some(KEEP_ALIVE_INTERVAL))
        .enable_segmentation_offload(false)
        .max_idle_timeout(Some(max_idle))
        .congestion_controller_factory(Arc::new(FixedWindowCongestionController))
        // Datagrams only - disable streams entirely.
        .max_concurrent_bidi_streams(VarInt::from(0u8))
        .max_concurrent_uni_streams(VarInt::from(0u8));
    cfg
}

fn votor_crypto_provider() -> CryptoProvider {
    let mut provider = crypto_provider();
    // Prefer hybrid key exchange while keeping X25519 for older peers.
    provider.kx_groups.insert(0, X25519MLKEM768);
    provider
}

/// Build the rustls + quinn server config.
#[allow(clippy::arithmetic_side_effects)]
pub(crate) fn new_server_config(
    keypair: &Keypair,
    max_datagrams_per_second_per_peer: usize,
    num_endpoints: usize,
) -> ServerConfig {
    let (cert, key) = new_dummy_x509_certificate(keypair);
    let mut tls = tls_server_config_builder_with_provider(votor_crypto_provider())
        .with_single_cert(vec![cert], key)
        .expect("rustls accepts our self-signed solana cert/key pair");
    tls.alpn_protocols = vec![ALPENGLOW_ALPN.to_vec()];
    tls.max_early_data_size = 0;
    let quic = QuicServerConfig::try_from(tls)
        .expect("TLS 1.3-only config yields an initial cipher suite");
    let mut cfg = ServerConfig::with_crypto(Arc::new(quic));
    cfg.incoming_buffer_size((DATAGRAM_MTU * 2) as u64);
    let max_incoming = compute_max_incoming(num_endpoints);
    cfg.incoming_buffer_size_total(max_incoming as u64 * DATAGRAM_MTU as u64);
    cfg.max_incoming(max_incoming);
    cfg.retry_token_lifetime(MAX_IDLE_TIMEOUT);
    cfg.transport_config(Arc::new(new_transport_config(
        max_datagrams_per_second_per_peer,
    )));
    cfg.migration(false);
    cfg
}

/// Build the rustls + quinn client config.
pub(crate) fn new_client_config(
    keypair: &Keypair,
    max_datagrams_per_second_per_peer: usize,
) -> ClientConfig {
    let (cert, key) = new_dummy_x509_certificate(keypair);
    let mut tls = tls_client_config_builder_with_provider(votor_crypto_provider())
        .with_client_auth_cert(vec![cert], key)
        .expect("rustls accepts our solana cert/key pair");
    tls.enable_early_data = false;
    tls.alpn_protocols = vec![ALPENGLOW_ALPN.to_vec()];
    let quic = QuicClientConfig::try_from(tls).expect("TLS config should be valid");
    let mut cfg = ClientConfig::new(Arc::new(quic));
    cfg.transport_config(Arc::new(new_transport_config(
        max_datagrams_per_second_per_peer,
    )));
    cfg
}

#[cfg(test)]
mod tests {
    use {
        super::{compute_max_incoming, votor_crypto_provider},
        crate::{
            HANDSHAKE_DRAIN_RATE, HANDSHAKE_GLOBAL_RATE, HANDSHAKE_WORKERS_PER_ENDPOINT,
            MAX_ENDPOINTS, MAX_INCOMING_DELAY,
        },
        rustls::NamedGroup,
    };

    #[test]
    fn votor_key_exchange_preference() {
        let provider = votor_crypto_provider();
        let groups = provider.kx_groups.iter().map(|group| group.name());
        assert!(groups.eq([NamedGroup::X25519MLKEM768, NamedGroup::X25519]));
    }

    #[test]
    fn max_incoming_splits_across_endpoints() {
        // One endpoint owns the entire drain budget for one full delay window.
        let total_buffered_handshakes = HANDSHAKE_DRAIN_RATE
            .saturating_mul(MAX_INCOMING_DELAY.as_millis() as usize)
            .saturating_div(1000);
        assert_eq!(
            compute_max_incoming(1),
            total_buffered_handshakes,
            "a lone endpoint should buffer MAX_INCOMING_DELAY worth of the HANDSHAKE_DRAIN_RATE \
             drain budget",
        );

        for num_endpoints in 1..=MAX_ENDPOINTS {
            let queue_length = compute_max_incoming(num_endpoints);

            let even_share = total_buffered_handshakes as f32 / num_endpoints as f32;
            assert!(
                (queue_length as f32 - even_share).abs() < 2.0,
                "each of {num_endpoints} should buffer ~{even_share} Initials, got {queue_length}",
            );
            assert!(even_share > 8.0, "sanity");

            let num_accept_loops = num_endpoints.saturating_mul(HANDSHAKE_WORKERS_PER_ENDPOINT);
            let per_loop_rate = HANDSHAKE_GLOBAL_RATE as f64 / num_accept_loops as f64;
            let per_endpoint_rate = per_loop_rate * HANDSHAKE_WORKERS_PER_ENDPOINT as f64;
            let delay_secs = queue_length as f64 / per_endpoint_rate;
            assert!(
                delay_secs <= MAX_INCOMING_DELAY.as_secs_f64(),
                "with {num_endpoints} endpoints a queued attempt waits up to {delay_secs}s, over \
                 the MAX_INCOMING_DELAY budget",
            );
        }
    }
}
