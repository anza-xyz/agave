use {
    agave_conformance::{exec, gossip::gossip_decode_to_effects},
    protosol::protos::GossipFixture,
    std::process::ExitCode,
};

fn main() -> ExitCode {
    exec::run::<GossipFixture>(|input| gossip_decode_to_effects(&input))
}
