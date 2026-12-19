//! tetron-amttui: the engine, without any screen code.
//!
//! The screens and the tests both use it through this library. It finds Intel
//! AMT machines and reads their state. Nothing in here changes a machine yet.
//!
//! How the files fit together:
//! - `hosts`: the list of machines, a file of the user
//! - `discover`: where a machine is now, and is it really that machine
//! - `wsman`: direct questions to AMT, through `curl`
//! - `meshcmd`: the only file that starts `meshcmd`
//! - `amt`: what a machine is and what it says, built from the four above
//! - `proc`: starts every outside program, with a time limit

pub mod amt;
pub mod discover;
pub mod hosts;
pub mod meshcmd;
pub mod proc;
pub mod wsman;
