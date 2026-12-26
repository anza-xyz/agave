#![cfg(feature = "agave-unstable-api")]
//! Shared event types for Agave validators and typed subscribers.
//!
//! Enable `agave-unstable-api` and use the version matching the validator.
//! On Linux, pass the validator's event directory as the first argument.
//!
//! ```no_run
//! use agave_event_system::subscriber::StreamExplorer;
//! use agave_event_types::replay::{SLOT_EVENT_STREAM, SlotEvent};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let directory = std::env::args_os().nth(1).expect("event directory");
//! let explorer = StreamExplorer::new(directory.into());
//! let stream = explorer.available_streams()
//!     .find(|stream| stream.stream_name() == &SLOT_EVENT_STREAM)
//!     .expect("replay slot event stream");
//! let mut subscriber = stream.try_connect_typed::<SlotEvent>()?;
//! let event = subscriber.recv_timeout(std::time::Duration::from_secs(5))?.decode()?;
//! println!("{event:?}");
//! # Ok(())
//! # }
//! ```

/// Slot lifecycle events published by replay.
pub mod replay;
