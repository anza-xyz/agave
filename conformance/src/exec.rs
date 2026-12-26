//! Shared driver for the `test_exec_*` fixture runners.

use {
    clap::Parser,
    prost::Message,
    protosol::protos::{
        BlockContext, BlockEffects, BlockFixture, CostContext, CostFixture, CostResult,
        ElfLoaderCtx, ElfLoaderEffects, ElfLoaderFixture, GossipEffects, GossipFixture,
        InstrContext, InstrEffects, InstrFixture, ShredParseContext, ShredParseEffects,
        ShredParseFixture, SyscallContext, SyscallEffects, SyscallFixture, TxnContext, TxnFixture,
        TxnResult, VmSerializationEffects, VmSerializationFixture,
    },
    std::{
        fmt::Debug,
        path::{Path, PathBuf},
        process::ExitCode,
    },
};

pub struct FixtureParts<I, O> {
    pub input: Option<I>,
    pub output: Option<O>,
}

pub trait Fixture: Message + Default {
    type Input;
    type Output: Debug + PartialEq;

    fn into_parts(self) -> FixtureParts<Self::Input, Self::Output>;
}

macro_rules! impl_fixture {
    ($($fixture:ty => ($input:ty, $output:ty)),* $(,)?) => {$(
        impl Fixture for $fixture {
            type Input = $input;
            type Output = $output;

            fn into_parts(self) -> FixtureParts<$input, $output> {
                FixtureParts {
                    input: self.input,
                    output: self.output,
                }
            }
        }
    )*};
}

impl_fixture!(
    BlockFixture => (BlockContext, BlockEffects),
    CostFixture => (CostContext, CostResult),
    ElfLoaderFixture => (ElfLoaderCtx, ElfLoaderEffects),
    InstrFixture => (InstrContext, InstrEffects),
    ShredParseFixture => (ShredParseContext, ShredParseEffects),
    SyscallFixture => (SyscallContext, SyscallEffects),
    TxnFixture => (TxnContext, TxnResult),
    VmSerializationFixture => (InstrContext, VmSerializationEffects),
);

impl Fixture for GossipFixture {
    type Input = Vec<u8>;
    type Output = GossipEffects;

    fn into_parts(self) -> FixtureParts<Vec<u8>, GossipEffects> {
        FixtureParts {
            input: Some(self.input),
            output: self.output,
        }
    }
}

#[derive(Parser)]
#[command(version, about, long_about = None)]
struct Cli {
    inputs: Vec<PathBuf>,
}

pub fn run<F: Fixture>(execute: impl Fn(F::Input) -> F::Output) -> ExitCode {
    let mut all_passed = true;
    for input in Cli::parse().inputs {
        all_passed &= exec_fixture::<F>(&input, &execute);
    }
    if all_passed {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn exec_fixture<F: Fixture>(path: &Path, execute: &impl Fn(F::Input) -> F::Output) -> bool {
    let blob = match std::fs::read(path) {
        Ok(blob) => blob,
        Err(err) => {
            println!("Failed to read {path:?}: {err}");
            return false;
        }
    };
    let Ok(fixture) = F::decode(&blob[..]) else {
        println!("Failed to parse fixture.");
        return false;
    };

    let FixtureParts { input, output } = fixture.into_parts();
    let Some(input) = input else {
        println!("No context found.");
        return false;
    };
    let Some(expected) = output else {
        println!("No fixture found.");
        return false;
    };

    let actual = execute(input);

    let ok = actual == expected;
    if ok {
        println!("OK: {path:?}");
    } else {
        println!("FAIL: {path:?}");
        println!("Expected: {expected:?}");
        println!("Actual: {actual:?}");
    }
    ok
}
