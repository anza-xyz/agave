#![cfg(feature = "agave-unstable-api")]

mod state;
mod version;
pub mod vote_processor;
pub mod vote_state;

pub use solana_vote_interface::{
    authorized_voters, error as vote_error, instruction as vote_instruction,
    program::{check_id, id},
};
#[cfg(feature = "dev-context-only-utils")]
pub use state::VoteState;
