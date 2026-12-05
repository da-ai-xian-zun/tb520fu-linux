// SPDX-License-Identifier: MIT
use std::process::ExitCode;
use std::sync::Arc;

use tokio::io::BufReader;

use tb520fu_mcp::protocol::{serve_stream, ServerConfig};
use tb520fu_mcp::RealSysBackend;

fn print_help() {
    eprintln!(
        "Usage: tb520fu-mcp [--allow-write]\n\n\
         Stdio Model Context Protocol (MCP) server for Lenovo Yoga Pad Pro 12.7 (TB520FU).\n\n\
         Options:\n\
           --allow-write  Enable the 5 low-risk reversible desktop adjustment tools\n\
           -h, --help     Show this help message\n\
           -V, --version  Show version"
    );
}

fn parse_cli<I: IntoIterator<Item = String>>(args: I) -> Result<Option<ServerConfig>, String> {
    let mut cfg = ServerConfig::default();
    for arg in args {
        match arg.as_str() {
            "--allow-write" => cfg.allow_write = true,
            "-h" | "--help" => {
                print_help();
                return Ok(None);
            }
            "-V" | "--version" => {
                println!("tb520fu-mcp {}", env!("CARGO_PKG_VERSION"));
                return Ok(None);
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    Ok(Some(cfg))
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let cfg = match parse_cli(std::env::args().skip(1)) {
        Ok(Some(c)) => c,
        Ok(None) => return ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("tb520fu-mcp: {e}");
            print_help();
            return ExitCode::from(2);
        }
    };

    let stdin = BufReader::new(tokio::io::stdin());
    let stdout = tokio::io::stdout();
    let backend = Arc::new(RealSysBackend);

    if let Err(e) = serve_stream(stdin, stdout, backend, cfg).await {
        eprintln!("tb520fu-mcp: stdio error: {e}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_allow_write_and_rejects_unknown_flags() {
        let def = parse_cli(Vec::<String>::new()).unwrap().unwrap();
        assert!(!def.allow_write);

        let w = parse_cli(vec!["--allow-write".into()]).unwrap().unwrap();
        assert!(w.allow_write);

        assert!(parse_cli(vec!["--listen".into()]).is_err());
    }
}
