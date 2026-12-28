// SPDX-License-Identifier: MIT
//! `tb520fu-clipd`: unified TLS 1.3 / ChaCha20-Poly1305 P2P Mesh clipboard, lazy chunked
//! file transfer, KVM barrier, and PipeWire multi-speaker sync daemon.
//!
//! Legacy unencrypted/DIY-HMAC v1/v2 TCP servers (`auth.rs`, `--accept-v1`, `--legacy-v2`)
//! have been retired; all sessions run over `mesh_daemon` (`tb520fu_link::transport_tls`).

mod mesh_daemon;
mod portal_clip;
mod proto;
#[allow(clippy::collapsible_match, dead_code)]
mod wl;

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    if matches!(raw_args.first().map(String::as_str), Some("logs" | "log")) {
        std::process::exit(mesh_daemon::run_logs_cli(&raw_args[1..]));
    }
    if raw_args
        .iter()
        .any(|a| matches!(a.as_str(), "--legacy-v2" | "--accept-v1" | "layout"))
    {
        eprintln!("tb520fu-clipd: legacy v1/v2 protocol and layout CLI modes have been removed; use TLS 1.3 mesh & tb520fu-link-panel");
        std::process::exit(2);
    }
    mesh_daemon::run_mesh_daemon(&raw_args).await;
}
