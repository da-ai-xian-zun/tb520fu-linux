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

#[cfg(test)]
mod fix04_ctl_tests {
    use super::*;

    #[test]
    fn ctl_rejects_zero_brightness_out_of_range_hbm_and_typo_limit() {
        assert!(run_ctl(&["brightness".into(), "0".into()]).is_err());
        assert!(run_ctl(&["brightness".into(), "101".into()]).is_err());
        assert!(run_ctl(&["hbm".into(), "3".into()]).is_err());
        assert!(run_ctl(&["edr".into(), "-5".into()]).is_err());
        assert!(run_ctl(&["edr".into(), "1024".into(), "9".into()]).is_err());
        assert!(run_ctl(&["charge-limit".into(), "off".into()]).is_err());
        assert!(run_ctl(&["charge-limit".into(), "50".into()]).is_err());
        assert!(run_ctl(&["torch".into(), "invalid".into()]).is_err());
    }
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
                .filter(|p| (1..=100).contains(p))
                .ok_or("usage: tb520fu-daemon ctl brightness <1..100>")?;
            DaemonReq::SetBrightness { percent: pct }
        }
        "hbm" => {
            let lv: u8 = args
                .get(1)
                .and_then(|s| s.parse().ok())
                .filter(|&l| l <= 2)
                .ok_or("usage: tb520fu-daemon ctl hbm <0..2>")?;
            DaemonReq::SetHbm { level: lv }
        }
        "edr" => {
            let raw = match args.get(1).map(|s| s.as_str()) {
                None | Some("off") => None,
                Some(v) => Some(
                    v.parse::<i64>()
                        .ok()
                        .filter(|&r| r >= 0)
                        .ok_or("usage: tb520fu-daemon ctl edr <raw|off> [hbm]")?,
                ),
            };
            let hbm = match args.get(2) {
                None => 0,
                Some(s) => s
                    .parse::<u8>()
                    .ok()
                    .filter(|&l| l <= 2)
                    .ok_or("usage: tb520fu-daemon ctl edr <raw|off> [0..2]")?,
            };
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
            None | Some("toggle") => DaemonReq::ToggleTorch,
            _ => return Err("usage: tb520fu-daemon ctl torch [on|off|toggle]\n       tb520fu-daemon ctl lamp <0..100> [kelvin]".into()),
        },
        "lamp" => {
            let pct: u8 = args
                .get(1)
                .and_then(|s| s.parse::<u8>().ok())
                .filter(|p| *p <= 100)
                .ok_or("usage: tb520fu-daemon ctl lamp <0..100> [1500..10000 K]")?;
            let cct_k = match args.get(2) {
                None => None,
                Some(s) => Some(
                    s.parse::<u16>()
                        .ok()
                        .filter(|k| (1500..=10000).contains(k))
                        .ok_or("usage: tb520fu-daemon ctl lamp <0..100> [1500..10000 K]")?,
                ),
            };
            DaemonReq::SetLamp {
                brightness_pct: pct,
                cct_k,
            }
        }
        "preflash" => {
            let preflash_ms = args
                .get(1)
                .and_then(|s| s.parse::<u16>().ok());
            let main_ms = args.get(2).and_then(|s| s.parse::<u16>().ok());
            let cct_k = args
                .get(3)
                .and_then(|s| s.parse::<u16>().ok())
                .filter(|k| (1500..=10000).contains(k));
            DaemonReq::Preflash {
                preflash_ms,
                main_ms,
                cct_k,
                brightness_pct: None,
            }
        }
        "preflash-cancel" => DaemonReq::CancelPreflash,
        "charge-limit" => {
            let lim: u8 = match args.get(1) {
                None => BYPASS_CHARGE_LIMIT_PCT,
                Some(s) => s
                    .parse::<u8>()
                    .ok()
                    .filter(|l| (60..=100).contains(l))
                    .ok_or("usage: tb520fu-daemon ctl charge-limit [60..100]")?,
            };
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


#[cfg(test)]
mod tests {
    use super::*;

    fn svec(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn g31_ctl_rejects_unknown_subcommand_and_invalid_profile() {
        let err = run_ctl(&svec(&["bogus-cmd"])).unwrap_err();
        assert!(err.contains("unknown subcommand"));
        let err_p = run_ctl(&svec(&["profile", "overclock"])).unwrap_err();
        assert!(err_p.contains("usage: tb520fu-daemon ctl profile"));
    }

    #[test]
    fn g31_ctl_rejects_non_numeric_brightness_hbm_and_edr() {
        assert!(run_ctl(&svec(&["brightness"])).is_err());
        assert!(run_ctl(&svec(&["brightness", "nan"])).is_err());
        assert!(run_ctl(&svec(&["hbm"])).is_err());
        assert!(run_ctl(&svec(&["hbm", "high"])).is_err());
        assert!(run_ctl(&svec(&["edr", "invalid_raw"])).is_err());
    }
}
