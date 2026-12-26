use {
    agave_conformance::{cost::execute_cost, exec},
    protosol::protos::CostFixture,
    std::process::ExitCode,
};

fn main() -> ExitCode {
    exec::run::<CostFixture>(|context| execute_cost(&context))
}
