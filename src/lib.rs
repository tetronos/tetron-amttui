//! tetron-amttui: the engine, without any screen code.
//!
//! The screens and the tests both use it through this library. It finds Intel
//! AMT machines, reads their state and changes their power state.
//!
//! How the files fit together:
//! - `hosts`: the list of machines, a file of the user
//! - `discover`: where a machine is now, and is it really that machine
//! - `wsman`: direct questions to AMT, through `curl`
//! - `meshcmd`: the only file that starts `meshcmd`
//! - `inventory`: the hardware of a machine
//! - `amt`: what a machine is, says and can be told, built from those above
//! - `machine`: one background worker for each machine in use
//! - `console`: the text console of a machine, serial over LAN
//! - `media`: an image file as the CD of a machine, and starting from it
//! - `session`: what the console and boot media have in common
//! - `web`: MeshCommander in a browser, for the screen of a machine
//! - `output`: a picture for it without a monitor, over SSH
//! - `audit`: the record of every change
//! - `proc`: starts every outside program, with a time limit

pub mod amt;
pub mod audit;
pub mod console;
pub mod discover;
pub mod hosts;
pub mod inventory;
pub mod machine;
pub mod media;
pub mod meshcmd;
pub mod output;
pub mod proc;
pub mod session;
pub mod web;
pub mod wsman;
