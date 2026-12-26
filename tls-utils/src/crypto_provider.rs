use rustls::{NamedGroup, crypto::CryptoProvider};

pub fn crypto_provider() -> CryptoProvider {
    // rustls 0.23.48 deprecated `rustls::crypto::ring::default_provider` ("no
    // support for post-quantum algorithms"). We only keep X25519 below, so there
    // is no behavior change; revisit when moving off the ring provider.
    #[allow(deprecated)]
    let mut provider = rustls::crypto::ring::default_provider();
    // Disable all key exchange algorithms except X25519
    provider
        .kx_groups
        .retain(|kx| kx.name() == NamedGroup::X25519);
    provider
}
