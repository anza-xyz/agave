use {
    agave_conformance::{block::execute_block_proto, exec},
    protosol::protos::BlockFixture,
    std::process::ExitCode,
};

fn main() -> ExitCode {
    exec::run::<BlockFixture>(|context| execute_block_proto(&context))
}
