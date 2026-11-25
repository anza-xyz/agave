fn main() {
    println!(
        "cargo::rustc-env=PLUGIN_BUILD_ID={}",
        std::env::var("OUT_DIR").unwrap()
    );
}
