#![cfg(feature = "agave-unstable-api")]
#![allow(clippy::arithmetic_side_effects)]
pub mod macros;
pub mod measure;

// Clock used for measurements. `std` has no clock on `wasm32-unknown-unknown`
// (`std::time::Instant::now()` panics), so measurements read as zero there and
// the first one logs a warning.
#[cfg(all(target_family = "wasm", target_os = "unknown"))]
pub use no_clock::Instant;
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
pub use std::time::Instant;

#[cfg(all(target_family = "wasm", target_os = "unknown"))]
mod no_clock {
    use std::{sync::Once, time::Duration};

    #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct Instant;

    impl Instant {
        pub fn now() -> Self {
            static WARN: Once = Once::new();
            WARN.call_once(|| {
                log::warn!(
                    "wasm32-unknown-unknown has no clock: SVM timing measurements read as zero"
                );
            });
            Instant
        }

        pub fn elapsed(&self) -> Duration {
            Duration::ZERO
        }

        pub fn duration_since(&self, _earlier: Instant) -> Duration {
            Duration::ZERO
        }
    }
}
