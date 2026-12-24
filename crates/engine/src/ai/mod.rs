//! What agents and other clients may ask of a vault beyond reading it: changes that wait in a
//! queue outside the vault until a person accepts them.

mod changes;
mod diff;

pub use changes::*;
pub use diff::*;
