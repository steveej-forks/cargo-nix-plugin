use std::io::{self, Read, Write};
use std::process::ExitCode;

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let mut request = String::new();
    io::stdin().read_to_string(&mut request)?;
    let result = cargo_nix_plugin_core::input::resolve_json(
        &request,
        cargo_nix_plugin_core::input::ResolverAccess::Offline,
    )?;
    serde_json::to_writer(io::stdout().lock(), &result)?;
    io::stdout().write_all(b"\n")?;
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("cargo-nix-resolve: {error}");
            ExitCode::FAILURE
        }
    }
}
