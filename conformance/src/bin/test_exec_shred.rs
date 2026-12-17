use {
    agave_conformance::{exec, shred::execute_shred_parse},
    protosol::protos::ShredParseFixture,
    std::process::ExitCode,
};

fn main() -> ExitCode {
    exec::run::<ShredParseFixture>(|context| execute_shred_parse(&context))
}
