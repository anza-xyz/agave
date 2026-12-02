use std::{env, fs, path::PathBuf, process::Command};

const PLUGIN_DIR: &str = "test-plugin";

fn main() {
    println!("cargo::rerun-if-changed={PLUGIN_DIR}");
    if env::var_os("CARGO_FEATURE_DEV_CONTEXT_ONLY_UTILS").is_none() {
        return;
    }
    let target = env::var("TARGET").unwrap();
    let target_dir = PathBuf::from(env::var_os("OUT_DIR").unwrap()).join(PLUGIN_DIR);
    let status = Command::new(env::var_os("CARGO").unwrap())
        .current_dir(PLUGIN_DIR)
        .args(["build", "--lib", "--target", &target, "--target-dir"])
        .arg(&target_dir)
        .status()
        .unwrap();
    assert!(status.success(), "building the test plugin failed");

    // The private target dir holds one build, and cargo copies only its root library out of `deps`.
    let libraries: Vec<_> = fs::read_dir(target_dir.join(&target).join("debug"))
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .is_some_and(|ext| ext == env::consts::DLL_EXTENSION)
        })
        .collect();
    assert_eq!(
        libraries.len(),
        1,
        "expected one test plugin library, found {libraries:?}"
    );
    println!(
        "cargo::rustc-env=AGAVE_GEYSER_TEST_PLUGIN={}",
        libraries[0].display()
    );
}
