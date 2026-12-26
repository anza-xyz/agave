use {
    agave_conformance::{exec, syscall::execute_vm_syscall},
    protosol::protos::SyscallFixture,
    std::process::ExitCode,
};

fn main() -> ExitCode {
    exec::run::<SyscallFixture>(execute_vm_syscall)
}
