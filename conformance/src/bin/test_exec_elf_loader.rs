use {
    agave_conformance::{elf_loader::execute_elf_loader, exec},
    protosol::protos::ElfLoaderFixture,
    std::process::ExitCode,
};

fn main() -> ExitCode {
    exec::run::<ElfLoaderFixture>(|context| execute_elf_loader(&context))
}
