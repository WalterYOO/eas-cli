mod cli;
mod config;
mod eas;
mod error;
mod keychain;
mod mime;
mod service;
mod smime;
mod store;
mod wbxml;

use clap::Parser;

fn main() {
    let _cli = cli::Cli::parse();
    eprintln!("eas-cli: P1 scaffold only; commands are not implemented yet");
    std::process::exit(1);
}
