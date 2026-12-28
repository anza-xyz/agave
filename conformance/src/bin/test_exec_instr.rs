use {
    agave_conformance::{exec, instr::execute_instr_proto},
    protosol::protos::InstrFixture,
    std::process::ExitCode,
};

fn main() -> ExitCode {
    exec::run::<InstrFixture>(execute_instr_proto)
}
