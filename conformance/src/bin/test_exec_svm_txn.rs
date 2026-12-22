use {
    agave_conformance::{exec, svm_txn::execute_txn_proto},
    protosol::protos::TxnFixture,
    std::process::ExitCode,
};

fn main() -> ExitCode {
    exec::run::<TxnFixture>(execute_txn_proto)
}
