//! `pcms-gui` — the graphical manager for the separate `pcms` CLI.
//!
//! Running this binary opens the manager window. It does not add or
//! change any `pcms` subcommand.

#[path = "../gui/mod.rs"]
mod gui;

fn main() {
    gui::run();
}
