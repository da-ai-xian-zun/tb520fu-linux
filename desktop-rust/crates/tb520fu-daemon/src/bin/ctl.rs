// SPDX-License-Identifier: MIT
//! `tb520fu-daemon`: Backward-compatible CLI client (`tb520fu-daemon ctl <subcommand>`)
//! for the split `tb520fu-safetyd` + `tb520fu-tuned` control plane.

use std::io::{BufReader, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

use tb520fu_daemon::hardware::BYPASS_CHARGE_LIMIT_PCT;
use tb520fu_daemon::protocol::{
    call_safetyd, read_bounded_line, DaemonReq, DaemonStatus, SafetyReq, SOCK_PATH,
};
use tb520fu_daemon::sched::PowerProfile;

fn send_ipc(req: &DaemonReq) -> Result<DaemonStatus, String> {
    let mut s = UnixStream::connect(SOCK_PATH).map_err(|e| format!("connect {SOCK_PATH}: {e}"))?;
    s.set_read_timeout(Some(Duration::from_secs(2))).ok();
    let mut js = serde_json::to_string(req).map_err(|e| e.to_string())?;
    js.push('\n');
    s.write_all(js.as_bytes()).map_err(|e| e.to_string())?;
    let mut reader = BufReader::new(s);
    let mut reply = String::new();
    read_bounded_line(&mut reader, &mut reply, 65_536)?;
    serde_json::from_str(&reply).map_err(|e| e.to_string())
}

fn run_ctl(args: &[String]) -> Result<(), String> {
    let sub = args.first().map(|s| s.as_str()).unwrap_or("status");
    if sub == "safety-status" {
        let st = call_safetyd(&SafetyReq::Status)?;
        println!(
            "{}",
            serde_json::to_string_pretty(&st).map_err(|e| e.to_string())?
        );
        return Ok(());
    }

    let req = match sub {
        "status" => DaemonReq::Status,
        "profile" => match args.get(1).map(|s| s.as_str()) {
            None => DaemonReq::Status,
            Some(p) => {
                let prof = PowerProfile::parse_strict(p)
                    .ok_or("usage: tb520fu-daemon ctl profile <power-saver|balanced|performance>")?;
                DaemonReq::SetPowerProfile {
                    profile: prof.as_str().into(),
                }
            }
        },
        "autobright" => {
            let on = args.get(1).map(|s| s.as_str()) != Some("off");
            DaemonReq::SetAutobright { enabled: on }
        }
        "brightness" => {
            let pct: u8 = args
                .get(1)
                .and_then(|s| s.parse().ok())
                .ok_or("usage: tb520fu-daemon ctl brightness <1..100>")?;
            DaemonReq::SetBrightness { percent: pct }
        }
        "hbm" => {
            let lv: u8 = args
                .get(1)
                .and_then(|s| s.parse().ok())
                .ok_or("usage: tb520fu-daemon ctl hbm <0..2>")?;
            DaemonReq::SetHbm { level: lv }
        }
        "edr" => {
            let raw = match args.get(1).map(|s| s.as_str()) {
                None | Some("off") => None,
                Some(v) => Some(
                    v.parse::<i64>()
                        .map_err(|_| "usage: tb520fu-daemon ctl edr <raw|off> [hbm]")?,
                ),
            };
            let hbm = args
                .get(2)
                .and_then(|s| s.parse::<u8>().ok())
                .unwrap_or(0)
                .min(2);
            DaemonReq::Edr {
                raw,
                hbm,
                persist: true,
            }
        }
        "high-refresh" => {
            let on = !matches!(args.get(1).map(|s| s.as_str()), Some("off" | "0" | "false"));
            DaemonReq::SetHighRefresh { enabled: on }
        }
        "torch" => match args.get(1).map(|s| s.as_str()) {
            Some("on") => DaemonReq::SetTorch { enabled: true },
            Some("off") => DaemonReq::SetTorch { enabled: false },
            _ => DaemonReq::ToggleTorch,
        },
        "charge-limit" => {
            let lim: u8 = args
                .get(1)
                .and_then(|s| s.parse().ok())
                .unwrap_or(BYPASS_CHARGE_LIMIT_PCT);
            DaemonReq::SetChargeLimit { limit: lim }
        }
        "maintenance" => {
            let on = matches!(args.get(1).map(|s| s.as_str()), Some("on" | "1" | "true"));
            DaemonReq::SetBatteryMaintenance { enabled: on }
        }
        "reboot-android" => DaemonReq::RebootAndroid,
        other => return Err(format!("unknown subcommand '{other}'")),
    };
    let status = send_ipc(&req)?;
    println!(
        "{}",
        serde_json::to_string_pretty(&status).map_err(|e| e.to_string())?
    );
    Ok(())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(|s| s.as_str()) == Some("ctl") {
        if let Err(e) = run_ctl(&args[1..]) {
            eprintln!("tb520fu-daemon ctl error: {e}");
            std::process::exit(1);
        }
        return;
    }
    eprintln!(
        "tb520fu-daemon is now a CLI shim (`tb520fu-daemon ctl <subcommand>`).\n\
         The daemons have been split into:\n  \
         - tb520fu-safetyd.service (hardware safety: power key, lid, Qi pen coil, battery limit, S3)\n  \
         - tb520fu-tuned.service   (policy & sensors: SM8650 EAS, PowerProfiles, ALS/EDR/HBM, dynamic refresh)"
    );
    std::process::exit(2);
}
