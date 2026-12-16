mod batch;
mod cdp;
mod cli;
mod config;
mod daemon;
mod display;
mod error;
mod frame;
mod grammar;
mod lock;
mod mcp;
mod output;
mod profile_diagnostics;
mod router;
mod tool_filter;

#[cfg(test)]
mod tests;

use std::io::Write;

fn main() {
    let code = match cli::run() {
        Ok(()) => 0,
        Err(error) => {
            let _ = writeln!(std::io::stderr(), "error: {error}");
            error.exit_code()
        }
    };
    std::process::exit(code);
}
