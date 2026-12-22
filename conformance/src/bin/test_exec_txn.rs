use {
    agave_conformance::{exec, txn::execute_txn_proto},
    protosol::protos::TxnFixture,
    std::process::ExitCode,
};

fn main() -> ExitCode {
    exec::run::<TxnFixture>(|context| execute_txn_proto(&context))
}
