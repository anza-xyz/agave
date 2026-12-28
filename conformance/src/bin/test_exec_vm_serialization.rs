use {
    agave_conformance::{exec, serialization::execute_vm_serialize},
    protosol::protos::VmSerializationFixture,
    std::process::ExitCode,
};

fn main() -> ExitCode {
    exec::run::<VmSerializationFixture>(execute_vm_serialize)
}
