// SPDX-License-Identifier: MIT
//! SM8650 (Snapdragon 8 Gen 3) hybrid desktop scheduling & power-profiles engine for TB520FU.
//!
//! Design principles:
//! 1. **Keep EAS (`sched_energy_aware=1`) online 100% of the time**: all 4 CPU policies (`policy0`,
//!    `policy2`, `policy5`, `policy7`) stay on `schedutil`, and cgroup `cpuset.cpus` stays in
//!    default `member` mode (never `root` partition) so root-domain Energy-Aware Scheduling stays
//!    intact across all clusters.
//! 2. **Dedicated `A520` sweet-spot housekeeping island (`cpu0-1 @ <= 1.344 GHz`)**: `policy0`
//!    (2× in-order Cortex-A520) is locked to its `365 MHz .. 1.344 GHz` efficiency sweet spot
//!    (`<= 64.9 mW`, `cost <= 4772`, strictly below the `1.46 GHz` DDR vote step; kernel
//!    `cpufreq_get_pressure` scales its actual capacity to `136` / `13.3%`). `system.slice` daemons,
//!    user housekeeping services (`wireplumber`, `pipewire`/`pipewire-pulse`, portals, keyring,
//!    `tb520fu-clipd`, `waydroid-zui`, `lan-mouse`, unfocused `tb520fu-zui-wm`, `background.slice`)
//!    are confined to `cpuset.cpus = 0-1`.
//! 3. **Pure out-of-order desktop island (`cpu2-7`: `5× A720 + 1× X4`)**: interactive graphical
//!    sessions (`session-*.scope`), `niri`, `filter-chain`, `tb520fu-shell`, `tb520fu-osk`,
//!    focused `tb520fu-zui-wm`, and desktop applications (`app-*.scope`, `foot-server.service`)
//!    run exclusively on `cpuset.cpus = 2-7` — eliminating in-order `A520` straggler stalls in
//!    parallel thread pools (`WebRender`, `dav1d`, `Rayon`, `Mesa`) while allowing `Gold+`
//!    (`cpu5-6`) to idle right at `499 MHz` (`uclamp.min=0` at rest, boosted only on touch gestures).
//! 4. **Mobile sandbox cage (L3 Waydroid)**: `/sys/fs/cgroup/lxc.payload.waydroid` keeps full 8-core
//!    `cpuset.cpus = 0-7` (`sched_getaffinity` consistency); unfocused/screen-off state sets
//!    `cpu.uclamp.max = 10.00` (herding Android background tasks onto `0-1`), while focused state
//!    sets `cpu.uclamp.min = 15.00` (`154 > 136`, routing active Android threads onto `2-7`).
//! 5. **Silicon-fused EPSS knee points**: `power-saver` and `balanced` caps trim pure voltage-wall
//!    ash zones derived from TB520FU's hardware EPSS LUT.

use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::io::RawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, Notify};
use zbus::zvariant::{OwnedValue, Str, Value};

use crate::haptics_stylus::StylusInputState;
use crate::pen_charge::PenTelemetry;
use crate::power_key::{find_niri_socket, is_panel_on};
use crate::sync_util::lock_unpoison;
use crate::telemetry::{SchedTelemetryInput, TelemetryLogger};
use crate::thermal::Sac305ThermalFilter;
use tb520fu_sys::posture::{probe_physical_posture, PhysicalPosture};

/// Canonical single 3-tier thermal budget:
/// - `Nominal` (0): `< 42.0°C` filtered skin & zero cooling state -> full boost, media floor, and bypass workstation floor permitted.
/// - `Warm` (1): `42.0°C .. 43.5°C` (`0.8°C` hysteresis down to `41.2°C`) -> suppress transient gesture boosts and bypass floor elevation.
/// - `Throttled` (2): `>= 43.5°C` or active kernel cooling (`1.0°C` hysteresis down to `42.5°C`) -> clamp Prime/Gold/GPU ceilings and report `high-operating-temperature`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum ThermalLevel {
    Nominal = 0,
    Warm = 1,
    Throttled = 2,
}

impl ThermalLevel {
    #[inline]
    pub fn allows_boost(self) -> bool {
        self == Self::Nominal
    }

    #[inline]
    pub fn is_throttled(self) -> bool {
        self == Self::Throttled
    }
}

pub fn evaluate_thermal_level(
    prev: ThermalLevel,
    skin_c_filt: Option<f64>,
    hw_cooling_active: bool,
) -> ThermalLevel {
    if hw_cooling_active {
        return ThermalLevel::Throttled;
    }
    let Some(t) = skin_c_filt.filter(|v| v.is_finite()) else {
        return prev;
    };
    match prev {
        ThermalLevel::Throttled => {
            if t > 42.5 {
                ThermalLevel::Throttled
            } else if t > 41.2 {
                ThermalLevel::Warm
            } else {
                ThermalLevel::Nominal
            }
        }
        ThermalLevel::Warm => {
            if t >= 43.5 {
                ThermalLevel::Throttled
            } else if t > 41.2 {
                ThermalLevel::Warm
            } else {
                ThermalLevel::Nominal
            }
        }
        ThermalLevel::Nominal => {
            if t >= 43.5 {
                ThermalLevel::Throttled
            } else if t >= 42.0 {
                ThermalLevel::Warm
            } else {
                ThermalLevel::Nominal
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PowerProfile {
    PowerSaver,
    Balanced,
    Performance,
}

impl PowerProfile {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PowerSaver => "power-saver",
            Self::Balanced => "balanced",
            Self::Performance => "performance",
        }
    }

    pub fn parse_strict(s: &str) -> Option<Self> {
        match s.trim() {
            "power-saver" | "powersave" => Some(Self::PowerSaver),
            "balanced" => Some(Self::Balanced),
            "performance" => Some(Self::Performance),
            _ => None,
        }
    }

    pub fn from_str_lossy(s: &str) -> Self {
        Self::parse_strict(s).unwrap_or(Self::Balanced)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ClusterLimits {
    policy_id: u8,
    hw_min_khz: u64,
    hw_max_khz: u64,
    min_khz: u64,
    max_khz: u64,
    rate_limit_us: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProfileTuning {
    clusters: [ClusterLimits; 4],
    cpu_boost: bool,
    migration_cost_ns: u64,
    /// `/proc/sys/kernel/sched_util_clamp_min_rt_default` (0..=1024).
    /// Linux defaults this to `1024`, which forces every unpinned `SCHED_FIFO` kthread
    /// (`gpu-worker`, `crtc_event:107`, `card1-crtc0`) onto `cpu7` (the only core with
    /// `cap == 1024`) and spikes X4 Prime to `3.11 GHz` (`3.58 W` rail) >50% of the time even
    /// during 30 Hz static music playback. Setting `0` in `PowerSaver`/`Balanced` (matching
    /// Android GKI on SM8650) lets EAS place RT kthreads by real PELT util on `A520`/`A720`
    /// (~100–160 mW saved, `policy7` stays 100% at `480 MHz`); `Performance` uses `256` (> A520
    /// `cap=230`, < Gold+ `cap=752`) to bias RT kthreads onto A720 without waking X4.
    rt_uclamp_min_default: u32,
    gpu_min_hz: u64,
    gpu_max_hz: u64,
    /// Sustained floor on `3d00000.gpu` while hardware video decode (`iris`) or high-rate frame
    /// composition (`gpu-irq`) is active at >60 Hz (`366 MHz @ LOW_SVS_D1`, `6.07 GB/s` DDR) vs
    /// <=60 Hz (`310 MHz @ LOW_SVS_D2`, avoiding `155 MHz` GMU IFPC `0x8a1` stalls). NOTE: a
    /// `231 MHz` floor saves ~0.19 W in *fullscreen scanout* (near-zero GPU composite load) but
    /// *costs* ~0.2 W in *tiled* playback: the real composite load makes `simple_ondemand` jump
    /// to 834 MHz repeatedly at the low floor (gpu_avg 499 vs a steady 366), so 366 is the tiled
    /// sweet spot. Keep 366/310 for the tiled desktop; see iris-vaapi/browser-video-power.md.
    gpu_media_min_hz: u64,
    gpu_media_60hz_min_hz: u64,
    /// Gesture/animation pulse target on `3d00000.gpu`.
    gpu_pulse_min_hz: u64,
    /// Sustained A720 floors (`policy2` Gold / `policy5` Gold+) while video/compositor pipeline is
    /// active so 6-stage serial frame handoffs (`iris -> Media -> Compositor -> Viz -> Niri`) do
    /// not crawl at `499 MHz` due to low per-thread duty-cycle PELT averages.
    cpu_gold_media_min_khz: u64,
    cpu_gold_plus_media_min_khz: u64,
    /// Gesture/animation pulse target on `policy5` (2× Cortex-A720 Gold+, higher-efficiency bin).
    cpu_gold_plus_pulse_min_khz: u64,
    /// `session.slice/cpu.uclamp.min` at rest (`0.00` since `2-7` already excludes `A520`, letting
    /// `Gold+` rest at `499 MHz`) vs during gesture/animation pulses.
    l0_uclamp_min_pct: &'static str,
    l0_pulse_uclamp_min_pct: &'static str,
    /// Waydroid unfocused `cpu.weight` & `cpu.uclamp.max` (`10%` <= `13.3%` `A520@1.34G` capacity).
    waydroid_bg_weight: u32,
    waydroid_bg_uclamp_max_pct: &'static str,
    waydroid_fg_uclamp_min_pct: &'static str,
}

const DEFAULT_GPU_BOUNDS_HZ: (u64, u64) = (231_000_000, 834_000_000);

/// Parse `(min_hz, max_hz)` from `/sys/class/devfreq/3d00000.gpu/available_frequencies` so custom
/// GPU OPP tables (e.g. `155 MHz` ultra-low idle + `903 MHz` stock SM8650 turbo unlock) are
/// automatically respected without recompiling the daemon.
pub fn parse_gpu_freq_bounds(avail: &str) -> Option<(u64, u64)> {
    let mut min_hz = u64::MAX;
    let mut max_hz = 0u64;
    for tok in avail.split_whitespace() {
        if let Ok(v) = tok.parse::<u64>() {
            if v > 0 {
                min_hz = min_hz.min(v);
                max_hz = max_hz.max(v);
            }
        }
    }
    if min_hz <= max_hz && max_hz > 0 {
        Some((min_hz, max_hz))
    } else {
        None
    }
}

fn discover_gpu_bounds_hz() -> (u64, u64) {
    let p = Path::new(GPU_DEVFREQ_DIR).join("available_frequencies");
    fs::read_to_string(p)
        .ok()
        .and_then(|s| parse_gpu_freq_bounds(&s))
        .unwrap_or(DEFAULT_GPU_BOUNDS_HZ)
}

/// Sum per-CPU interrupt counts for `iris` (`qcom-iris` VPU hardware decode) and `gpu-irq`
/// (`3d00000.gpu` ring completion) in `/proc/interrupts`.
pub fn parse_media_irq_totals(proc_interrupts: &str) -> (Option<u64>, Option<u64>) {
    let mut iris = None;
    let mut gpu = None;
    for line in proc_interrupts.lines() {
        let last = line.split_whitespace().last();
        if last != Some("iris") && last != Some("gpu-irq") {
            continue;
        }
        let Some((_, after_colon)) = line.split_once(':') else {
            continue;
        };
        let mut count = 0u64;
        let mut matched_any = false;
        for tok in after_colon.split_whitespace() {
            match tok.parse::<u64>() {
                Ok(v) => {
                    count = count.saturating_add(v);
                    matched_any = true;
                }
                Err(_) => break,
            }
        }
        if matched_any {
            if last == Some("iris") {
                iris = Some(count);
            } else {
                gpu = Some(count);
            }
        }
    }
    (iris, gpu)
}

/// True when `qcom-iris` hardware VPU video decode (`>= 18 IRQs/s`, covering 24/30/60fps streams)
/// is active. Non-VPU rendering (WebGL, browser composition, scrolling, software decode) relies
/// directly on kernel proportional `msm_gpu_devfreq` + `schedutil` + 4-tier EAS rather than
/// guessing from `gpu-irq` rate (which previously locked `366 MHz` GPU + `845 MHz` Gold+ on
/// idle webpage/bookshelf micro-animations).
#[inline]
pub fn is_media_irq_rate_active(iris_hz: f64, _gpu_irq_hz: f64) -> bool {
    iris_hz.is_finite() && iris_hz >= 18.0
}

const MEDIA_HOLDOFF_TICKS: u8 = 2;

#[inline]
pub fn advance_media_hold_ticks(prev_ticks: u8, active_sample: bool) -> u8 {
    if active_sample {
        MEDIA_HOLDOFF_TICKS
    } else {
        prev_ticks.saturating_sub(1)
    }
}

/// Silicon-calibrated parameters matching `7.3.3-full6` Two-Island EAS & proportional Adreno DVFS:
/// - `policy0` (2× A520 in-order, `cap=230` -> `actual_cap=136` at `1.344 GHz` sweet spot):
///   dedicated housekeeping island (`system.slice`, user background services, unfocused Waydroid),
///   strictly below the `1.46 GHz` DDR vote step (`<= 64.9 mW`, `cost <= 4772`).
/// - `policy5` (2× A720 Gold+, `cap=752`): higher-efficiency out-of-order bin (`-35..95 mW` vs `policy2`),
///   primary native destination for desktop UI, compositor, and VA-API media threads on `2-7`.
/// - `policy2` (3× A720 Gold, `cap=801`): multi-thread overflow pool up to `2.96 GHz` (`3.15 GHz` Perf).
/// - `policy7` (1× X4 Prime, `cap=1024`): promoted via `!fits_capacity` on `>= 63%` single-core sprints;
///   Balanced trims the `3.30 GHz` `4.64W` ash-zone at `3.11 GHz`.
/// Orthogonal Dual-Budget Scheduling Policy:
/// Folds the former `3 × 4` static profile table into a pure composition of:
/// - `perf_budget` (`PowerProfile`: PowerSaver / Balanced / Performance)
/// - `thermal_budget` (`ThermalLevel`: Nominal / Warm / Throttled)
/// - `posture` (`PhysicalPosture`: LaptopDocked / FoldedTablet / DetachedTablet / LidClosed)
/// - `bypass` (`bool`: true AC bypass workstation mode)
pub fn policy(
    perf_budget: PowerProfile,
    thermal_budget: ThermalLevel,
    posture: PhysicalPosture,
    bypass: bool,
    gpu_bounds_hz: (u64, u64),
) -> ProfileTuning {
    const HW_CLUSTERS: [(u8, u64, u64); 4] = [
        (0, 364_800, 2_265_600), // 2x Cortex-A520 housekeeping sweet-spot island
        (2, 499_200, 3_148_800), // 3x Cortex-A720 Gold
        (5, 499_200, 2_956_800), // 2x Cortex-A720 Gold+
        (7, 480_000, 3_302_400), // 1x Cortex-X4 Prime
    ];

    let (gpu_hw_min, gpu_hw_max) = gpu_bounds_hz;
    let closed = posture == PhysicalPosture::LidClosed;
    let eff_bypass = bypass && thermal_budget.allows_boost() && !closed;

    let (mut max_khz, mut min_khz, rate_us, mut gpu_max, mut gpu_min) = match perf_budget {
        PowerProfile::PowerSaver => (
            [1_344_000, 2_323_200, 2_438_400, 2_169_600],
            [364_800, 499_200, 499_200, 480_000],
            [8_000, 6_000, 5_000, 8_000],
            578_000_000,
            gpu_hw_min,
        ),
        PowerProfile::Balanced => (
            [1_344_000, 2_956_800, 2_956_800, 3_110_400],
            [364_800, 499_200, 499_200, 480_000],
            [5_000, 2_000, 1_000, 2_500],
            834_000_000,
            gpu_hw_min,
        ),
        PowerProfile::Performance => (
            [1_344_000, 3_148_800, 2_956_800, 3_302_400],
            [
                364_800,
                if eff_bypass { 844_800 } else { 729_600 },
                if eff_bypass { 960_000 } else { 844_800 },
                if eff_bypass { 787_200 } else { 480_000 },
            ],
            [4_000, 500, 500, 500],
            gpu_hw_max,
            if eff_bypass { 366_000_000 } else { 310_000_000 },
        ),
    };

    // Orthogonal thermal budget & folded-lid posture envelopes:
    if thermal_budget == ThermalLevel::Throttled || closed {
        max_khz[1] = max_khz[1].min(2_323_200);
        max_khz[2] = max_khz[2].min(2_438_400);
        max_khz[3] = max_khz[3].min(2_169_600);
        min_khz = [364_800, 499_200, 499_200, 480_000];
        gpu_max = gpu_max.min(578_000_000);
        gpu_min = gpu_hw_min;
    } else if thermal_budget == ThermalLevel::Warm {
        // Warm tier suppresses X4 3.30 GHz 4.64W ash-zone & Performance resting floor elevation.
        max_khz[3] = max_khz[3].min(2_956_800);
        min_khz = [364_800, 499_200, 499_200, 480_000];
        gpu_min = gpu_hw_min;
    }

    let mut clusters = [ClusterLimits {
        policy_id: 0,
        hw_min_khz: 0,
        hw_max_khz: 0,
        min_khz: 0,
        max_khz: 0,
        rate_limit_us: 0,
    }; 4];
    for i in 0..4 {
        let (pid, hw_min, hw_max) = HW_CLUSTERS[i];
        let mx = max_khz[i].clamp(hw_min, hw_max);
        let mn = min_khz[i].clamp(hw_min, mx);
        clusters[i] = ClusterLimits {
            policy_id: pid,
            hw_min_khz: hw_min,
            hw_max_khz: hw_max,
            min_khz: mn,
            max_khz: mx,
            rate_limit_us: rate_us[i],
        };
    }

    let boost_ok = thermal_budget.allows_boost() && !closed;
    let (
        cpu_boost,
        migration_cost_ns,
        rt_uclamp_min_default,
        gpu_media_min_hz,
        gpu_media_60hz_min_hz,
        gpu_pulse_min_hz,
        cpu_gold_media_min_khz,
        cpu_gold_plus_media_min_khz,
        cpu_gold_plus_pulse_min_khz,
        l0_uclamp_min_pct,
        l0_pulse_uclamp_min_pct,
        waydroid_bg_weight,
        waydroid_fg_uclamp_min_pct,
    ) = match perf_budget {
        PowerProfile::PowerSaver => (
            false,
            500_000,
            0,
            310_000_000,
            310_000_000,
            366_000_000,
            499_200,
            729_600,
            960_000,
            "0.00",
            "15.00",
            10,
            "15.00",
        ),
        PowerProfile::Balanced => (
            boost_ok,
            250_000,
            0,
            366_000_000,
            310_000_000,
            500_000_000,
            499_200,
            844_800,
            1_190_400,
            "0.00",
            "20.00",
            20,
            "15.00",
        ),
        PowerProfile::Performance => (
            boost_ok,
            200_000,
            if boost_ok { 256 } else { 0 },
            500_000_000,
            422_000_000,
            578_000_000,
            1_075_200,
            1_190_400,
            1_401_600,
            if boost_ok { "10.00" } else { "0.00" },
            "30.00",
            25,
            "20.00",
        ),
    };

    let clamped_gpu_max = gpu_max.min(gpu_hw_max).max(gpu_hw_min);
    let clamped_gpu_min = gpu_min.max(gpu_hw_min).min(clamped_gpu_max);

    ProfileTuning {
        clusters,
        cpu_boost,
        migration_cost_ns,
        rt_uclamp_min_default,
        gpu_min_hz: clamped_gpu_min,
        gpu_max_hz: clamped_gpu_max,
        gpu_media_min_hz,
        gpu_media_60hz_min_hz,
        gpu_pulse_min_hz,
        cpu_gold_media_min_khz,
        cpu_gold_plus_media_min_khz,
        cpu_gold_plus_pulse_min_khz,
        l0_uclamp_min_pct,
        l0_pulse_uclamp_min_pct,
        waydroid_bg_weight,
        waydroid_bg_uclamp_max_pct: "10.00",
        waydroid_fg_uclamp_min_pct,
    }
}

const GPU_DEVFREQ_DIR: &str = "/sys/class/devfreq/3d00000.gpu";
const CGROUP_ROOT: &str = "/sys/fs/cgroup";
const SYSTEM_SLICE_CG: &str = "/sys/fs/cgroup/system.slice";
const USER_SLICE_CG: &str = "/sys/fs/cgroup/user.slice";
const WAYDROID_PAYLOAD_CG: &str = "/sys/fs/cgroup/lxc.payload.waydroid";
/// Foreground Waydroid idle threshold (ms) before capping `cpu.uclamp.max` to keep static
/// reading/browsing sessions (e.g. reader/shopping apps) off the X4 prime core (`cpu7`, cap=1024)
/// while still preserving full Cortex-A720 Gold headroom (`cap=752..801` -> `78.00%`).
const WAYDROID_FG_IDLE_MS: u64 = 45_000;
/// Rearm cadence (ms) for interactive CPU/GPU boost pulses during continuous touch drags or fast
/// OSK typing (`240 ms` pulse window re-extended every `90 ms` -> zero mid-scroll boost dropout).
const PULSE_CONTINUOUS_REARM_MS: u64 = 90;
const HOUSEKEEPING_CPUS: &str = "0-1";
const DESKTOP_BIG_CPUS: &str = "2-7";

#[derive(Debug, Clone)]
pub struct ProfileHold {
    pub cookie: u32,
    pub profile: PowerProfile,
    pub reason: String,
    pub application_id: String,
    pub owner: Option<String>,
}

#[derive(Debug, Clone)]
pub struct SchedSnapshot {
    pub base_profile: PowerProfile,
    pub effective_profile: PowerProfile,
    pub battery_aware: bool,
    pub skin_temp_c: f32,
    pub cpu_temp_c: f32,
    pub thermal_throttled: bool,
    pub eas_enabled: bool,
    pub uclamp_enabled: bool,
    pub bypass_active: bool,
    pub holds: Vec<ProfileHold>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteOrder {
    MaxThenMin,
    MinThenMax,
}

/// Determine safe sysfs write order for `(min, max)` pairs so `new_min <= cur_max` and
/// `new_max >= cur_min` always hold during intermediate writes (prevents kernel `-EINVAL`).
#[inline]
pub fn safe_minmax_write_order(cur_max: u64, new_min: u64) -> WriteOrder {
    if new_min > cur_max {
        WriteOrder::MaxThenMin
    } else {
        WriteOrder::MinThenMax
    }
}

/// Plausible NTC millidegree window; rejects open (`-40_000`), shorted, or overflow values
/// so a bad probe can neither bypass the board fallback nor lock throttling forever.
const NTC_VALID_MIN_MC: i64 = -20_000;
const NTC_VALID_MAX_MC: i64 = 120_000;

struct ThermalPaths {
    /// Physical chassis/skin reference thermistors (`quiet-thermal`, `back-chg-thermal`,
    /// `top-chg-thermal`); note that `skin-msm-thermal` on TB520FU is a SoC-adjacent PCB NTC
    /// (~7-8°C hotter than outer chassis) and is only used if chassis thermistors are absent.
    chassis_temps: Vec<PathBuf>,
    board_fallback: Option<PathBuf>,
    cpu_temps: Vec<PathBuf>,
    cooling_states: Vec<PathBuf>,
}

impl ThermalPaths {
    fn discover() -> Self {
        let mut chassis_temps: Vec<PathBuf> = Vec::new();
        let mut skin_msm: Option<PathBuf> = None;
        let mut msm_fallback: Option<PathBuf> = None;
        let mut cpu_temps: Vec<PathBuf> = Vec::new();

        if let Ok(entries) = fs::read_dir("/sys/class/thermal") {
            for e in entries.flatten() {
                let p = e.path();
                let fname = e.file_name();
                let name = fname.to_string_lossy();
                if name.starts_with("thermal_zone") {
                    let tz_type = fs::read_to_string(p.join("type"))
                        .unwrap_or_default()
                        .trim()
                        .to_string();
                    let temp_p = p.join("temp");
                    if matches!(
                        tz_type.as_str(),
                        "quiet-thermal" | "back-chg-thermal" | "top-chg-thermal"
                    ) {
                        chassis_temps.push(temp_p);
                    } else if tz_type == "skin-msm-thermal" {
                        skin_msm = Some(temp_p);
                    } else if tz_type == "msm-thermal" {
                        msm_fallback = Some(temp_p);
                    } else if tz_type.starts_with("cpuss")
                        || tz_type.starts_with("cpu7-")
                        || tz_type.starts_with("cpu2-")
                    {
                        cpu_temps.push(temp_p);
                    }
                }
            }
        }

        let mut cooling_states: Vec<PathBuf> = Vec::new();
        if let Ok(entries) = fs::read_dir("/sys/class/thermal") {
            for e in entries.flatten() {
                let p = e.path();
                let fname = e.file_name();
                let name = fname.to_string_lossy();
                if name.starts_with("cooling_device") {
                    let cd_type = fs::read_to_string(p.join("type"))
                        .unwrap_or_default()
                        .trim()
                        .to_string();
                    if cd_type.starts_with("cpufreq-") || cd_type.starts_with("devfreq-3d00000.gpu")
                    {
                        cooling_states.push(p.join("cur_state"));
                    }
                }
            }
        }

        Self {
            chassis_temps,
            board_fallback: skin_msm.or(msm_fallback),
            cpu_temps,
            cooling_states,
        }
    }

    fn has_skin_sources(&self) -> bool {
        !self.chassis_temps.is_empty() || self.board_fallback.is_some()
    }

    fn sample(&self) -> (Option<i64>, Option<i64>, bool) {
        let skin_mc = self
            .chassis_temps
            .iter()
            .filter_map(|p| read_ntc_mc(p))
            .max()
            .or_else(|| self.board_fallback.as_ref().and_then(|p| read_ntc_mc(p)));
        let cpu_mc = self
            .cpu_temps
            .iter()
            .filter_map(|p| read_ntc_mc(p))
            .max()
            .or(skin_mc);
        let cooling_active = self
            .cooling_states
            .iter()
            .filter_map(|p| read_i64(p))
            .any(|st| st > 0);
        (skin_mc, cpu_mc, cooling_active)
    }
}

fn read_ntc_mc(p: &Path) -> Option<i64> {
    read_i64(p).filter(|v| (NTC_VALID_MIN_MC..=NTC_VALID_MAX_MC).contains(v))
}

fn read_i64(p: &Path) -> Option<i64> {
    fs::read_to_string(p)
        .ok()
        .and_then(|s| s.trim().parse::<i64>().ok())
}

fn read_u64(p: &Path) -> Option<u64> {
    fs::read_to_string(p)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
}

fn write_if_diff(p: &Path, desired: &str) {
    if let Ok(cur) = fs::read_to_string(p) {
        if cur.trim() == desired.trim() {
            return;
        }
    }
    let _ = fs::write(p, format!("{}\n", desired.trim()));
}

fn write_minmax_pair(min_path: &Path, max_path: &Path, new_min: u64, new_max: u64) {
    let clamped_min = new_min.min(new_max);
    let cur_max = read_u64(max_path).unwrap_or(new_max);
    let min_s = clamped_min.to_string();
    let max_s = new_max.to_string();
    match safe_minmax_write_order(cur_max, clamped_min) {
        WriteOrder::MaxThenMin => {
            write_if_diff(max_path, &max_s);
            write_if_diff(min_path, &min_s);
        }
        WriteOrder::MinThenMax => {
            write_if_diff(min_path, &min_s);
            write_if_diff(max_path, &max_s);
        }
    }
}

#[inline]
pub fn eval_bypass_active(
    charge_limit: u8,
    usb_online: bool,
    cap: i64,
    status: &str,
    current_now_ua: i64,
) -> bool {
    if charge_limit >= 100 || !usb_online {
        return false;
    }
    let st = status.trim().to_ascii_lowercase();
    let cur_ua = current_now_ua.unsigned_abs();
    cap >= (i64::from(charge_limit) - 5) && (st != "charging" || cur_ua < 120_000)
}

fn probe_bypass_active(charge_limit: u8) -> bool {
    if charge_limit >= 100 {
        return false;
    }
    let bat = Path::new("/sys/class/power_supply/qcom-battmgr-bat");
    let usb = Path::new("/sys/class/power_supply/qcom-battmgr-usb");
    let usb_online = read_i64(&usb.join("online")).unwrap_or(0) > 0;
    if !usb_online {
        return false;
    }
    let cap = read_i64(&bat.join("capacity")).unwrap_or(0);
    let status = fs::read_to_string(bat.join("status")).unwrap_or_default();
    let cur_ua = read_i64(&bat.join("current_now")).unwrap_or(0);
    eval_bypass_active(charge_limit, usb_online, cap, &status, cur_ua)
}

#[cfg(test)]
mod fix02_sched_tests {
    use super::*;

    #[test]
    fn bypass_eval_handles_i64_min_current_without_overflow() {
        assert!(!eval_bypass_active(90, true, 90, "Charging", i64::MIN));
        assert!(eval_bypass_active(90, true, 90, "Not charging", i64::MIN));
        assert!(eval_bypass_active(90, true, 88, "Charging", -45_000));
        assert!(!eval_bypass_active(100, true, 100, "Full", 0));
    }

    #[test]
    fn refresh_governor_sanitizes_nan_and_negative_irq_rates() {
        assert_eq!(
            compute_target_refresh_hz(PowerProfile::Balanced, false, 5_000, true, f64::NAN, f64::NAN, 120),
            60
        );
        assert_eq!(
            compute_target_refresh_hz(PowerProfile::Balanced, false, 20_000, false, 0.0, f64::INFINITY, 120),
            30
        );
    }
}

#[derive(Debug)]
struct InnerState {
    base_profile: PowerProfile,
    battery_aware: bool,
    holds: Vec<ProfileHold>,
    next_cookie: u32,
    pulse_until: Option<Instant>,
    media_active: bool,
    waydroid_active: bool,
    charge_limit: u8,
    gpu_bounds_hz: (u64, u64),
    skin_mc: i64,
    cpu_mc: i64,
    sac_skin: Sac305ThermalFilter,
    thermal_level: ThermalLevel,
    eas_enabled: bool,
    uclamp_enabled: bool,
    bypass_active: bool,
    dirty_hw: bool,
}

impl InnerState {
    fn effective_profile(&self) -> PowerProfile {
        // Explicit holds take precedence (`performance` hold wins over `power-saver` hold, matching PPD).
        if self
            .holds
            .iter()
            .any(|h| h.profile == PowerProfile::Performance)
        {
            return PowerProfile::Performance;
        }
        if let Some(last) = self.holds.last() {
            return last.profile;
        }
        self.base_profile
    }

    fn snapshot(&self) -> SchedSnapshot {
        SchedSnapshot {
            base_profile: self.base_profile,
            effective_profile: self.effective_profile(),
            battery_aware: self.battery_aware,
            skin_temp_c: ((self.skin_mc as f32) / 100.0).round() / 10.0,
            cpu_temp_c: ((self.cpu_mc as f32) / 100.0).round() / 10.0,
            thermal_throttled: self.thermal_level.is_throttled(),
            eas_enabled: self.eas_enabled,
            uclamp_enabled: self.uclamp_enabled,
            bypass_active: self.bypass_active,
            holds: self.holds.clone(),
        }
    }
}

#[derive(Debug, Clone)]
enum DbusEvent {
    PropsChanged,
    HoldReleased(u32),
}

pub struct SchedController {
    inner: Mutex<InnerState>,
    cvar: Condvar,
    dbus_tx: Mutex<Option<mpsc::Sender<DbusEvent>>>,
    last_input_ms: AtomicU64,
    last_pulse_ms: AtomicU64,
    applied_refresh_hz: AtomicU32,
    high_refresh: AtomicBool,
    refresh_lock: Mutex<()>,
    pen: Arc<PenTelemetry>,
    stylus: Arc<StylusInputState>,
    telem_hz_flips: AtomicU32,
    telem_pulses: AtomicU32,
    telem_cg_reapplies: AtomicU32,
    /// Pending logind PrepareForSleep event: 0 = none, 1 = sleep, 2 = resume.
    pending_sleep_ev: AtomicU8,
}

fn mono_ms() -> u64 {
    static T0: OnceLock<Instant> = OnceLock::new();
    T0.get_or_init(Instant::now).elapsed().as_millis() as u64
}

/// True when an `/sys/class/input/event*` device represents real user interaction
/// (touchscreen, stylus, magnetic keyboard, touchpad, or external mouse/keyboard)
/// rather than passive chassis switches (`hall-keys`, `Lid`, `Headset Jack`, `pmic_*`).
pub fn is_interactive_input_device(name: &str, abs_cap: &str, rel_cap: &str) -> bool {
    let low = name.trim().to_ascii_lowercase();
    if low.contains("headset")
        || low.contains("hall")
        || low.contains(" lid")
        || low.ends_with("lid")
        || low.contains("pwrkey")
        || low.contains("resin")
        || low == "gpio-keys"
    {
        return false;
    }
    let has_nonzero_hex = |s: &str| {
        s.chars()
            .any(|c| c.is_ascii_hexdigit() && c != '0')
    };
    has_nonzero_hex(abs_cap) || has_nonzero_hex(rel_cap) || low.contains("keyboard")
}

/// Pure-static idle threshold before the panel drops to `30 Hz`. Raised from the old `4 s`
/// so pausing to read comments / titles no longer cold-starts the next scroll at `30 Hz`.
const IDLE_REFRESH_DOWN_MS: u64 = 15_000;

/// Touch-hold window while hardware video is active. Shorter than the desktop idle window
/// so tapping fullscreen / the progress bar doesn't burn `15 s` of `120 Hz` before the
/// panel settles to the video's native tier. Within this window after input: full `120 Hz`.
const VIDEO_INPUT_HOLD_MS: u64 = 3_000;

/// Compute target `DSI-1` refresh rate (`120` / `60` / `30` Hz) for seamless VFP porch
/// switching (`7.3.3-full6c+`).
///
/// Smoothness-first governor with hardware-video frame-rate tiering (2026-11-21):
/// - `Performance` profile or active stylus (`pen_active`): always `120 Hz`.
/// - Hardware video decode (`iris_video`): two tiers by *displayed* fps (`iris_hz / 2`).
///   With `dmabuf-wayland` mpv offloading rendering the GPU is light, so forcing `120 Hz`
///   on 30/60 fps content wasted ~0.5 W of panel scan plus the `366 MHz` GPU floor.
///   `<= 65 fps -> 60 Hz` (GPU media floor follows the `<=60 Hz` branch, `310 MHz`);
///   `> 65 fps -> 120 Hz` (covers 1.25/1.5/2x 60 fps = 150-240 iris IRQ/s, keeps 2x 4K60
///   full-rate). `24/25 fps` film lands on `60 Hz`, NOT `30 Hz` (2:1:1:1 / 3:2 judder).
///   Hysteresis: rising edge needs `iris_hz >= 140` (70 fps), falling edge `iris_hz < 130`
///   (65 fps); `cur_hz` breaks the 130-140 dead band so GOP bursts don't flap the refresh.
///   A short `VIDEO_INPUT_HOLD_MS` touch window keeps full `120 Hz` while scrubbing.
///   **Returns early — must NOT fall through to the `gpu_irq_hz >= 45` branch:** the
///   va-driver GpuCopy + niri composition keep gpu-irq at 150-400+/s even for 30/60 fps
///   video, which would otherwise pin `120 Hz` forever and defeat the tiering.
/// - Non-video desktop: purely input-driven (`120 Hz` within `IDLE_REFRESH_DOWN_MS` of local
///   evdev or remote P2P `InputActivity`; `30 Hz` once idle `>= 15 s`), so background webpage
///   or bookshelf micro-animations (`gpu-irq >= 85/s`) can never trap an untouched screen at
///   `120 Hz` forever.
#[inline]
pub fn compute_target_refresh_hz(
    profile: PowerProfile,
    pen_active: bool,
    since_input_ms: u64,
    iris_video: bool,
    iris_hz: f64,
    _gpu_irq_hz: f64,
    cur_hz: u32,
) -> u32 {
    if profile == PowerProfile::Performance || pen_active {
        return 120;
    }
    let iris_hz = if iris_hz.is_finite() && iris_hz > 0.0 { iris_hz } else { 0.0 };
    if iris_video {
        if since_input_ms < VIDEO_INPUT_HOLD_MS {
            return 120;
        }
        if cur_hz >= 120 {
            if iris_hz < 130.0 {
                60
            } else {
                120
            }
        } else if iris_hz >= 140.0 {
            120
        } else {
            60
        }
    } else if since_input_ms < IDLE_REFRESH_DOWN_MS {
        120
    } else {
        30
    }
}

fn seamless_vfp_kernel_enabled() -> bool {
    if std::env::var("TB520FU_AUTO_REFRESH").as_deref() == Ok("0") {
        return false;
    }
    let Some(val) = fs::read_to_string("/sys/module/msm/parameters/dsi_seamless_vfp").ok() else {
        return false;
    };
    matches!(val.trim(), "Y" | "y" | "1")
}

fn set_niri_dsi_refresh_hz(hz: u32) -> bool {
    let Some(sock_path) = find_niri_socket() else {
        return false;
    };
    let Ok(mut stream) = UnixStream::connect(sock_path) else {
        return false;
    };
    let _ = stream.set_write_timeout(Some(Duration::from_millis(200)));
    let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
    let msg = format!(
        "{{\"Output\":{{\"output\":\"DSI-1\",\"action\":{{\"Mode\":{{\"mode\":{{\"Specific\":{{\"width\":2944,\"height\":1840,\"refresh\":{hz}.0}}}}}}}}}}}}\n"
    );
    if stream.write_all(msg.as_bytes()).is_err() {
        return false;
    }
    let mut reply = [0u8; 128];
    match stream.read(&mut reply) {
        Ok(n) if n > 0 => std::str::from_utf8(&reply[..n])
            .map(|s| s.contains("\"Ok\""))
            .unwrap_or(false),
        _ => false,
    }
}

fn discover_interactive_evdev_paths() -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir("/sys/class/input") else {
        return out;
    };
    for e in entries.flatten() {
        let ev = e.file_name().to_string_lossy().to_string();
        if !ev.starts_with("event") {
            continue;
        }
        let dev_dir = e.path().join("device");
        if crate::hardware::is_waydroid_uinput_clone(&dev_dir) {
            continue;
        }
        let name = fs::read_to_string(dev_dir.join("name")).unwrap_or_default();
        let abs_cap = fs::read_to_string(dev_dir.join("capabilities/abs")).unwrap_or_default();
        let rel_cap = fs::read_to_string(dev_dir.join("capabilities/rel")).unwrap_or_default();
        if is_interactive_input_device(&name, &abs_cap, &rel_cap) {
            out.push(PathBuf::from(format!("/dev/input/{ev}")));
        }
    }
    out
}

fn spawn_input_refresh_listener(
    shutdown: Arc<AtomicBool>,
    shutdown_efd: i32,
    ctrl: Arc<SchedController>,
) -> Option<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("tb520fu-input-rr".into())
        .spawn(move || {
            let inotify_fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
            if inotify_fd >= 0 {
                if let Ok(cdir) = std::ffi::CString::new("/dev/input") {
                    unsafe {
                        libc::inotify_add_watch(
                            inotify_fd,
                            cdir.as_ptr(),
                            libc::IN_CREATE | libc::IN_DELETE | libc::IN_ATTRIB,
                        );
                    }
                }
            }

            let mut open_fds: HashMap<PathBuf, RawFd> = HashMap::new();
            let mut need_scan = true;
            let mut drain_buf = [0u8; 512];
            let mut inotify_buf = [0u8; 1024];

            while !shutdown.load(Ordering::Relaxed) {
                if need_scan {
                    need_scan = false;
                    let wanted = discover_interactive_evdev_paths();
                    open_fds.retain(|p, &mut fd| {
                        if wanted.contains(p) {
                            true
                        } else {
                            unsafe { libc::close(fd) };
                            false
                        }
                    });
                    for p in wanted {
                        if open_fds.contains_key(&p) {
                            continue;
                        }
                        if let Ok(c_path) = std::ffi::CString::new(p.to_string_lossy().as_bytes()) {
                            let fd = unsafe {
                                libc::open(
                                    c_path.as_ptr(),
                                    libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC,
                                )
                            };
                            if fd >= 0 {
                                open_fds.insert(p, fd);
                            }
                        }
                    }
                }

                let mut pfds: Vec<libc::pollfd> = Vec::with_capacity(open_fds.len() + 2);
                if shutdown_efd >= 0 {
                    pfds.push(libc::pollfd {
                        fd: shutdown_efd,
                        events: libc::POLLIN,
                        revents: 0,
                    });
                }
                if inotify_fd >= 0 {
                    pfds.push(libc::pollfd {
                        fd: inotify_fd,
                        events: libc::POLLIN,
                        revents: 0,
                    });
                }
                let ev_start = pfds.len();
                for &fd in open_fds.values() {
                    pfds.push(libc::pollfd {
                        fd,
                        events: libc::POLLIN,
                        revents: 0,
                    });
                }

                // Pure blocking poll (-1) when inotify + shutdown_efd are armed -> 0.0 Hz idle wakeups!
                let timeout_ms: i32 = if inotify_fd >= 0 && shutdown_efd >= 0 {
                    -1
                } else {
                    2000
                };
                if pfds.is_empty() {
                    std::thread::sleep(Duration::from_millis(1000));
                    need_scan = true;
                    continue;
                }

                let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as _, timeout_ms) };
                if shutdown.load(Ordering::Relaxed) {
                    break;
                }
                if rc <= 0 {
                    continue;
                }

                if inotify_fd >= 0 {
                    let in_idx = if shutdown_efd >= 0 { 1 } else { 0 };
                    if (pfds[in_idx].revents & libc::POLLIN) != 0 {
                        loop {
                            let n = unsafe {
                                libc::read(
                                    inotify_fd,
                                    inotify_buf.as_mut_ptr() as *mut _,
                                    inotify_buf.len(),
                                )
                            };
                            if n <= 0 {
                                break;
                            }
                        }
                        std::thread::sleep(Duration::from_millis(120));
                        need_scan = true;
                    }
                }

                let mut got_event = false;
                let mut dead_fds = Vec::new();
                for pfd in &pfds[ev_start..] {
                    if (pfd.revents & libc::POLLIN) != 0 {
                        loop {
                            let n = unsafe {
                                libc::read(pfd.fd, drain_buf.as_mut_ptr() as *mut _, drain_buf.len())
                            };
                            if n > 0 {
                                got_event = true;
                            } else {
                                break;
                            }
                        }
                    }
                    if (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
                        dead_fds.push(pfd.fd);
                    }
                }
                if !dead_fds.is_empty() {
                    open_fds.retain(|_, &mut fd| {
                        if dead_fds.contains(&fd) {
                            unsafe { libc::close(fd) };
                            false
                        } else {
                            true
                        }
                    });
                    need_scan = true;
                }

                if got_event {
                    ctrl.on_interactive_input();
                }
            }

            if inotify_fd >= 0 {
                unsafe { libc::close(inotify_fd) };
            }
            for (_, fd) in open_fds {
                unsafe { libc::close(fd) };
            }
        })
        .ok()
}

impl SchedController {
    pub fn spawn(
        shutdown: Arc<AtomicBool>,
        shutdown_efd: i32,
        initial_profile: PowerProfile,
        initial_charge_limit: u8,
        initial_high_refresh: bool,
        pen: Arc<PenTelemetry>,
        stylus: Arc<StylusInputState>,
    ) -> (
        Arc<Self>,
        Option<std::thread::JoinHandle<()>>,
        Option<std::thread::JoinHandle<()>>,
    ) {
        let thermal = ThermalPaths::discover();
        let (skin_sample, cpu_sample, cooling_active) = thermal.sample();
        let skin_mc = skin_sample.unwrap_or(36_000);
        let cpu_mc = cpu_sample.unwrap_or(skin_mc);
        let eas_enabled =
            read_i64(Path::new("/proc/sys/kernel/sched_energy_aware")).unwrap_or(0) == 1;
        let (task_uclamp_on, cgroup_uclamp_on) = probe_uclamp_support();
        let uclamp_enabled = task_uclamp_on && cgroup_uclamp_on;
        let bypass_active = probe_bypass_active(initial_charge_limit);
        let mut sac_skin = Sac305ThermalFilter::default();
        let skin_filt_opt = skin_sample.map(|mc| sac_skin.step((mc as f64) * 0.001));
        let thermal_level =
            evaluate_thermal_level(ThermalLevel::Nominal, skin_filt_opt, cooling_active);
        let gpu_bounds_hz = discover_gpu_bounds_hz();
        apply_static_irq_affinity();

        let me = Arc::new(Self {
            inner: Mutex::new(InnerState {
                base_profile: initial_profile,
                battery_aware: true,
                holds: Vec::new(),
                next_cookie: 1,
                pulse_until: None,
                media_active: false,
                waydroid_active: false,
                charge_limit: initial_charge_limit,
                gpu_bounds_hz,
                skin_mc,
                cpu_mc,
                sac_skin,
                thermal_level,
                eas_enabled,
                uclamp_enabled,
                bypass_active,
                dirty_hw: true,
            }),
            cvar: Condvar::new(),
            dbus_tx: Mutex::new(None),
            last_input_ms: AtomicU64::new(mono_ms()),
            last_pulse_ms: AtomicU64::new(0),
            applied_refresh_hz: AtomicU32::new(if initial_high_refresh { 120 } else { 60 }),
            high_refresh: AtomicBool::new(initial_high_refresh),
            refresh_lock: Mutex::new(()),
            pen,
            stylus,
            telem_hz_flips: AtomicU32::new(0),
            telem_pulses: AtomicU32::new(0),
            telem_cg_reapplies: AtomicU32::new(0),
            pending_sleep_ev: AtomicU8::new(0),
        });

        let worker = me.clone();
        let shutdown_worker = shutdown.clone();
        let sched_handle = std::thread::Builder::new()
            .name("tb520fu-sched".into())
            .spawn(move || worker.run_worker_loop(shutdown_worker, thermal))
            .ok();

        let input_handle = spawn_input_refresh_listener(shutdown, shutdown_efd, me.clone());
        (me, sched_handle, input_handle)
    }

    pub fn seamless_vfp_active(&self) -> bool {
        self.high_refresh.load(Ordering::Acquire) && seamless_vfp_kernel_enabled()
    }

    /// True when the stylus is undocked (once Hall sensor is initialized) or actively hovering.
    /// Keeps DSI-1 pinned at 120 Hz because NT36532 pen firmware is calibrated exclusively for 120 Hz.
    pub fn is_pen_active(&self) -> bool {
        if self.stylus.hover.load(Ordering::Relaxed) {
            return true;
        }
        self.pen.hall_ready.load(Ordering::Acquire) && !self.pen.docked.load(Ordering::Relaxed)
    }

    /// Mirror live magnetic pen-dock state from `tb520fu-safetyd` into local `PenTelemetry`.
    pub fn update_pen_telemetry(&self, docked: bool, hall_ready: bool) {
        let prev_docked = self.pen.docked.swap(docked, Ordering::Relaxed);
        let prev_ready = self.pen.hall_ready.swap(hall_ready, Ordering::Release);
        if (prev_docked != docked || prev_ready != hall_ready) && is_panel_on() {
            if hall_ready && !docked && self.seamless_vfp_active() {
                let _ = self.request_refresh_hz(120, false);
            }
            self.cvar.notify_one();
        }
    }

    /// Single runtime refresh-rate arbiter for `DSI-1`. Serialized by `refresh_lock`.
    pub fn request_refresh_hz(&self, target_hz: u32, force: bool) -> bool {
        let _g = lock_unpoison(&self.refresh_lock);
        let cur = self.applied_refresh_hz.load(Ordering::Relaxed);
        if !force && cur == target_hz {
            return false;
        }
        if !is_panel_on() {
            if force {
                self.applied_refresh_hz.store(target_hz, Ordering::Relaxed);
            }
            return false;
        }
        if set_niri_dsi_refresh_hz(target_hz) {
            let prev = self.applied_refresh_hz.swap(target_hz, Ordering::Relaxed);
            if prev != target_hz {
                self.telem_hz_flips.fetch_add(1, Ordering::Relaxed);
            }
            lock_unpoison(&self.inner).dirty_hw = true;
            true
        } else {
            false
        }
    }

    /// Update the daemon-owned `high_refresh` policy (true = dynamic 120/60/30 Hz, false = pinned 60 Hz)
    /// without root scraping user-writable KDL files.
    pub fn set_high_refresh(&self, enabled: bool) {
        self.high_refresh.store(enabled, Ordering::Release);
        let target_hz = if enabled { 120 } else { 60 };
        let _ = self.request_refresh_hz(target_hz, true);
        {
            let mut st = lock_unpoison(&self.inner);
            st.dirty_hw = true;
        }
        self.cvar.notify_one();
    }

    pub fn snapshot(&self) -> SchedSnapshot {
        lock_unpoison(&self.inner).snapshot()
    }

    /// Set the user's persistent base profile (per PPD spec, explicit user profile switch releases active holds).
    pub fn set_base_profile(&self, profile: PowerProfile) {
        let mut released_cookies = Vec::new();
        let changed = {
            let mut st = lock_unpoison(&self.inner);
            let prev_eff = st.effective_profile();
            for h in st.holds.drain(..) {
                released_cookies.push(h.cookie);
            }
            let base_changed = st.base_profile != profile;
            st.base_profile = profile;
            st.dirty_hw = true;
            self.cvar.notify_one();
            base_changed || prev_eff != st.effective_profile() || !released_cookies.is_empty()
        };
        for c in released_cookies {
            self.emit_dbus(DbusEvent::HoldReleased(c));
        }
        if changed {
            self.emit_dbus(DbusEvent::PropsChanged);
        }
    }

    pub fn set_battery_aware(&self, enabled: bool) {
        let changed = {
            let mut st = lock_unpoison(&self.inner);
            if st.battery_aware == enabled {
                false
            } else {
                st.battery_aware = enabled;
                true
            }
        };
        if changed {
            self.emit_dbus(DbusEvent::PropsChanged);
        }
    }

    pub fn hold_profile(
        &self,
        profile: PowerProfile,
        reason: String,
        application_id: String,
        owner: Option<String>,
    ) -> u32 {
        const MAX_HOLDS_TOTAL: usize = 64;
        const MAX_HOLDS_PER_OWNER: usize = 8;
        const MAX_HOLD_STR_BYTES: usize = 256;

        fn truncate_utf8(mut s: String, max_bytes: usize) -> String {
            if s.len() > max_bytes {
                let mut end = max_bytes;
                while end > 0 && !s.is_char_boundary(end) {
                    end -= 1;
                }
                s.truncate(end);
            }
            s
        }

        let reason = truncate_utf8(reason, MAX_HOLD_STR_BYTES);
        let application_id = truncate_utf8(application_id, MAX_HOLD_STR_BYTES);

        let cookie = {
            let mut st = lock_unpoison(&self.inner);
            if st.holds.len() >= MAX_HOLDS_TOTAL {
                return 0;
            }
            if let Some(ref own) = owner {
                let own_cnt = st
                    .holds
                    .iter()
                    .filter(|h| h.owner.as_deref() == Some(own.as_str()))
                    .count();
                if own_cnt >= MAX_HOLDS_PER_OWNER {
                    return 0;
                }
            }
            let cookie = st.next_cookie;
            st.next_cookie = st.next_cookie.wrapping_add(1).max(1);
            st.holds.push(ProfileHold {
                cookie,
                profile,
                reason,
                application_id,
                owner,
            });
            st.dirty_hw = true;
            self.cvar.notify_one();
            cookie
        };
        self.emit_dbus(DbusEvent::PropsChanged);
        cookie
    }

    pub fn release_profile(&self, cookie: u32, caller: Option<&str>) -> bool {
        let removed = {
            let mut st = lock_unpoison(&self.inner);
            let before = st.holds.len();
            st.holds.retain(|h| {
                if h.cookie != cookie {
                    return true;
                }
                match caller {
                    Some(c) => h.owner.as_deref() != Some(c),
                    None => false,
                }
            });
            let removed = st.holds.len() != before;
            if removed {
                st.dirty_hw = true;
                self.cvar.notify_one();
            }
            removed
        };
        if removed {
            self.emit_dbus(DbusEvent::HoldReleased(cookie));
            self.emit_dbus(DbusEvent::PropsChanged);
        }
        removed
    }

    pub fn release_holds_for_owner(&self, owner: &str) {
        let mut released = Vec::new();
        {
            let mut st = lock_unpoison(&self.inner);
            st.holds.retain(|h| {
                if h.owner.as_deref() == Some(owner) {
                    released.push(h.cookie);
                    false
                } else {
                    true
                }
            });
            if !released.is_empty() {
                st.dirty_hw = true;
                self.cvar.notify_one();
            }
        }
        if !released.is_empty() {
            for c in released {
                self.emit_dbus(DbusEvent::HoldReleased(c));
            }
            self.emit_dbus(DbusEvent::PropsChanged);
        }
    }

    /// Trigger transient interactive CPU (`policy2` Gold) + GPU (`3d00000.gpu`) boost for touch/animation gestures.
    pub fn pulse_interaction(&self, duration_ms: u16) {
        let ms = duration_ms.clamp(80, 1500) as u64;
        let target = Instant::now() + Duration::from_millis(ms);
        let mut st = lock_unpoison(&self.inner);
        if !st.thermal_level.allows_boost() {
            return;
        }
        if st.pulse_until.is_none_or(|cur| target > cur) {
            st.pulse_until = Some(target);
            st.dirty_hw = true;
            self.telem_pulses.fetch_add(1, Ordering::Relaxed);
            self.cvar.notify_one();
        }
    }

    /// Unified interactive input handler shared by physical evdev (`tb520fu-input-rr`) and
    /// virtual/remote Wayland input (`DaemonReq::InputActivity`):
    /// 1. Fires `pulse_interaction` FIRST so `tb520fu-sched` lifts CPU/GPU floors and uncages
    ///    Waydroid on another core immediately without waiting behind Niri's Unix-socket IPC.
    /// 2. Tracks `last_pulse_ms` separately from `last_input_ms` so continuous 240 Hz touch
    ///    scrolling and rapid OSK typing re-extend the boost every `90 ms` instead of starving.
    pub fn on_interactive_input(&self) {
        self.record_input_at(mono_ms(), is_panel_on());
    }

    fn record_input_at(&self, now: u64, panel_on: bool) {
        let prev_input = self.last_input_ms.swap(now, Ordering::Relaxed);
        if !panel_on {
            return;
        }
        let need_rr_120 =
            self.seamless_vfp_active() && self.applied_refresh_hz.load(Ordering::Relaxed) != 120;
        let prev_pulse = self.last_pulse_ms.load(Ordering::Relaxed);
        if need_rr_120 {
            self.last_pulse_ms.store(now, Ordering::Relaxed);
            self.pulse_interaction(260);
            let _ = self.request_refresh_hz(120, false);
        } else if prev_pulse == 0 || now.saturating_sub(prev_pulse) >= PULSE_CONTINUOUS_REARM_MS {
            self.last_pulse_ms.store(now, Ordering::Relaxed);
            self.pulse_interaction(240);
        }
        // Ensure foreground Waydroid uncages immediately on touch after a long static read even if
        // `pulse_interaction` was skipped due to high chassis temperature.
        if now.saturating_sub(prev_input) >= WAYDROID_FG_IDLE_MS {
            let mut st = lock_unpoison(&self.inner);
            if st.waydroid_active {
                st.dirty_hw = true;
                self.cvar.notify_one();
            }
        }
    }

    /// Record virtual/remote input activity (Wayland virtual pointer/keyboard
    /// that does not emit `/dev/input/event*`) with the same 120 Hz ramp and
    /// interactive boost as local evdev input.
    pub fn notify_remote_input(&self) {
        self.on_interactive_input();
    }

    pub fn set_waydroid_active(&self, active: bool) {
        let mut st = lock_unpoison(&self.inner);
        if st.waydroid_active != active {
            st.waydroid_active = active;
            st.dirty_hw = true;
            self.cvar.notify_one();
        }
    }

    pub fn notify_charge_limit(&self, charge_limit: u8) {
        let mut st = lock_unpoison(&self.inner);
        if st.charge_limit != charge_limit {
            st.charge_limit = charge_limit;
            st.dirty_hw = true;
            self.cvar.notify_one();
        }
    }

    pub fn notify_prepare_sleep(&self) {
        self.pending_sleep_ev.store(1, Ordering::Release);
        self.cvar.notify_one();
    }

    pub fn notify_resumed(&self) {
        {
            let mut st = lock_unpoison(&self.inner);
            st.dirty_hw = true;
        }
        self.pending_sleep_ev.store(2, Ordering::Release);
        self.cvar.notify_one();
    }

    pub fn wake_worker(&self) {
        self.cvar.notify_one();
    }

    fn emit_dbus(&self, ev: DbusEvent) {
        if let Some(tx) = lock_unpoison(&self.dbus_tx).as_ref() {
            let _ = tx.try_send(ev);
        }
    }

    fn build_telem_input<'a>(
        &self,
        event: &'a str,
        screen_on: bool,
        gpu_irq_hz: f64,
        iris_irq_hz: f64,
        drain_counters: bool,
    ) -> SchedTelemetryInput<'a> {
        let (profile, media_active, waydroid_active, bypass_active, skin_mc, cpu_mc) = {
            let st = lock_unpoison(&self.inner);
            (
                st.effective_profile().as_str(),
                st.media_active,
                st.waydroid_active,
                st.bypass_active,
                st.skin_mc,
                st.cpu_mc,
            )
        };
        let (hz_flips, pulses, cg_reapplies) = if drain_counters {
            (
                self.telem_hz_flips.swap(0, Ordering::Relaxed),
                self.telem_pulses.swap(0, Ordering::Relaxed),
                self.telem_cg_reapplies.swap(0, Ordering::Relaxed),
            )
        } else {
            (0, 0, 0)
        };
        let idle_s = mono_ms().saturating_sub(self.last_input_ms.load(Ordering::Relaxed)) / 1000;
        SchedTelemetryInput {
            event,
            screen_on,
            profile,
            refresh_hz: self.applied_refresh_hz.load(Ordering::Relaxed),
            hz_flips,
            pulses,
            cg_reapplies,
            media_active,
            waydroid_active,
            pen_active: self.is_pen_active(),
            bypass_active,
            idle_s,
            skin_mc,
            cpu_mc,
            gpu_irq_hz,
            iris_irq_hz,
        }
    }

    fn run_worker_loop(&self, shutdown: Arc<AtomicBool>, mut thermal: ThermalPaths) {
        const HOUSEKEEP_INTERVAL: Duration = Duration::from_millis(1500);
        const OFFSCREEN_HOUSEKEEP_INTERVAL: Duration = Duration::from_secs(30);
        const OFFSCREEN_PANEL_POLL_INTERVAL: Duration = Duration::from_secs(1);
        const BOOTSTRAP_MEDIA_INTERVAL: Duration = Duration::from_millis(350);
        /// Periodic rediscovery of `/sys/class/thermal` zones (early boot registration or
        /// thermal_zone renumbering after a driver rebind).
        const THERMAL_REDISCOVER_INTERVAL: Duration = Duration::from_secs(60);
        /// Screen-off net-discharging auto-suspend safety net (`25 min` continuous net battery drain
        /// with DPMS off and no active ALSA audio playback -> `systemctl suspend`).
        const OFFSCREEN_DISCHARGE_SUSPEND_DUR: Duration = Duration::from_secs(25 * 60);
        let mut last_housekeep = Instant::now() - Duration::from_secs(60);
        let mut last_thermal_discover = Instant::now();
        let mut last_panel_on = is_panel_on();
        let mut last_cg_sig: u64 = 0;
        let mut last_irq_sample: Option<(Option<u64>, Option<u64>, Instant)> = None;
        let mut media_hold_ticks: u8 = 0;
        let mut iris_video_hold_ticks: u8 = 0;
        let mut last_gpu_irq_hz: f64 = 0.0;
        let mut last_iris_irq_hz: f64 = 0.0;
        let mut media_primed = false;
        let mut telem = TelemetryLogger::new();
        let mut telem_pwr_tick: u8 = 0;
        let mut last_wd_fg_idle = false;
        let mut rr_synced = false;
        let mut wd_leaf_cache: HashMap<PathBuf, WaydroidLeafCacheEntry> = HashMap::new();
        let mut wd_leaf_gen: u64 = 0;
        let mut last_wd_leaf_sync = Instant::now() - Duration::from_secs(60);
        let mut offscreen_discharging_since: Option<Instant> = None;

        telem.emit(
            self.build_telem_input("boot", last_panel_on, 0.0, 0.0, true),
            true,
        );

        loop {
            if shutdown.load(Ordering::Relaxed) {
                telem.emit(
                    self.build_telem_input(
                        "shutdown",
                        is_panel_on(),
                        last_gpu_irq_hz,
                        last_iris_irq_hz,
                        true,
                    ),
                    true,
                );
                let bounds = discover_gpu_bounds_hz();
                apply_cpufreq_and_gpu(
                    &policy(
                        PowerProfile::Balanced,
                        ThermalLevel::Nominal,
                        PhysicalPosture::LaptopDocked,
                        false,
                        bounds,
                    ),
                    false,
                    false,
                    120,
                    false,
                );
                break;
            }

            match self.pending_sleep_ev.swap(0, Ordering::AcqRel) {
                1 => {
                    offscreen_discharging_since = None;
                    telem.emit(
                        self.build_telem_input(
                            "sleep",
                            is_panel_on(),
                            last_gpu_irq_hz,
                            last_iris_irq_hz,
                            true,
                        ),
                        true,
                    );
                }
                2 => {
                    offscreen_discharging_since = None;
                    apply_static_irq_affinity();
                    telem.emit(
                        self.build_telem_input(
                            "resume",
                            is_panel_on(),
                            last_gpu_irq_hz,
                            last_iris_irq_hz,
                            true,
                        ),
                        false,
                    );
                }
                _ => {}
            }

            let now = Instant::now();
            let panel_on_now = is_panel_on();
            let panel_flipped = panel_on_now != last_panel_on;
            let hk_interval = if !panel_on_now {
                OFFSCREEN_HOUSEKEEP_INTERVAL
            } else if media_primed {
                HOUSEKEEP_INTERVAL
            } else {
                BOOTSTRAP_MEDIA_INTERVAL
            };
            let need_housekeep = panel_flipped || now.duration_since(last_housekeep) >= hk_interval;
            let mut degraded_flipped = false;

            if need_housekeep {
                last_housekeep = now;
                if !thermal.has_skin_sources()
                    || now.saturating_duration_since(last_thermal_discover)
                        >= THERMAL_REDISCOVER_INTERVAL
                {
                    thermal = ThermalPaths::discover();
                    last_thermal_discover = now;
                }
                let (skin_sample, cpu_sample, cooling_active) = thermal.sample();
                let eas_on =
                    read_i64(Path::new("/proc/sys/kernel/sched_energy_aware")).unwrap_or(0) == 1;
                let (task_uclamp_on, cgroup_uclamp_on) = probe_uclamp_support();
                let uclamp_both = task_uclamp_on && cgroup_uclamp_on;
                let panel_on = panel_on_now;

                let (cg_sig, media_now, iris_video_now) = if panel_on {
                    let sig = compute_cgroup_topology_sig();
                    let (iris_now, gpu_now) = fs::read_to_string("/proc/interrupts")
                        .ok()
                        .map(|s| parse_media_irq_totals(&s))
                        .unwrap_or((None, None));
                    if let Some((prev_iris, prev_gpu, prev_t)) = last_irq_sample {
                        let dt = now.saturating_duration_since(prev_t).as_secs_f64();
                        if dt >= 0.2 {
                            let iris_hz = match (iris_now, prev_iris) {
                                (Some(c), Some(p)) => (c.saturating_sub(p) as f64) / dt,
                                _ => 0.0,
                            };
                            let gpu_hz = match (gpu_now, prev_gpu) {
                                (Some(c), Some(p)) => (c.saturating_sub(p) as f64) / dt,
                                _ => 0.0,
                            };
                            last_gpu_irq_hz = gpu_hz;
                            let active_sample = is_media_irq_rate_active(iris_hz, gpu_hz);
                            let iris_sample = iris_hz >= 12.0;
                            media_hold_ticks =
                                advance_media_hold_ticks(media_hold_ticks, active_sample);
                            iris_video_hold_ticks =
                                advance_media_hold_ticks(iris_video_hold_ticks, iris_sample);
                            if iris_hz >= 12.0 {
                                last_iris_irq_hz = iris_hz;
                            } else if iris_video_hold_ticks == 0 {
                                last_iris_irq_hz = 0.0;
                            }
                            media_primed = true;
                        }
                    }
                    last_irq_sample = Some((iris_now, gpu_now, now));
                    (sig, media_hold_ticks > 0, iris_video_hold_ticks > 0)
                } else {
                    // Screen off: skip /proc/interrupts, cgroup dir hashing, and /proc nice scans!
                    media_hold_ticks = 0;
                    iris_video_hold_ticks = 0;
                    last_gpu_irq_hz = 0.0;
                    last_iris_irq_hz = 0.0;
                    last_irq_sample = None;
                    media_primed = false;
                    (last_cg_sig, false, false)
                };

                let eff_for_rr = {
                    let mut st = lock_unpoison(&self.inner);
                    let bypass = probe_bypass_active(st.charge_limit);
                    // Single stateful SAC305 low-pass filter + 3-tier thermal budget (`Nominal`/`Warm`/`Throttled`).
                    // If all skin NTC readings fail (`None`), keep the previous filter value and thermal level latch.
                    let skin_filt_opt = skin_sample.map(|mc| st.sac_skin.step((mc as f64) * 0.001));
                    let next_level =
                        evaluate_thermal_level(st.thermal_level, skin_filt_opt, cooling_active);
                    if next_level != st.thermal_level {
                        if next_level.is_throttled() != st.thermal_level.is_throttled() {
                            degraded_flipped = true;
                        }
                        st.thermal_level = next_level;
                        st.dirty_hw = true;
                    }
                    if bypass != st.bypass_active {
                        st.bypass_active = bypass;
                        st.dirty_hw = true;
                    }
                    if media_now != st.media_active {
                        st.media_active = media_now;
                        st.dirty_hw = true;
                    }
                    if panel_on != last_panel_on {
                        last_panel_on = panel_on;
                        if panel_on {
                            self.last_input_ms.store(mono_ms(), Ordering::Relaxed);
                        }
                        st.dirty_hw = true;
                    }
                    if cg_sig != last_cg_sig {
                        if last_cg_sig != 0 {
                            self.telem_cg_reapplies.fetch_add(1, Ordering::Relaxed);
                        }
                        last_cg_sig = cg_sig;
                        st.dirty_hw = true;
                    }
                    let wd_fg_idle_now = panel_on
                        && st.waydroid_active
                        && mono_ms().saturating_sub(self.last_input_ms.load(Ordering::Relaxed))
                            >= WAYDROID_FG_IDLE_MS;
                    if wd_fg_idle_now != last_wd_fg_idle {
                        last_wd_fg_idle = wd_fg_idle_now;
                        st.dirty_hw = true;
                    }
                    if let Some(skin_mc) = skin_sample {
                        st.skin_mc = skin_mc;
                    }
                    if let Some(cpu_mc) = cpu_sample {
                        st.cpu_mc = cpu_mc;
                    }
                    st.eas_enabled = eas_on;
                    st.uclamp_enabled = uclamp_both;
                    st.effective_profile()
                };

                if panel_on && self.seamless_vfp_active() {
                    let since_in =
                        mono_ms().saturating_sub(self.last_input_ms.load(Ordering::Relaxed));
                    let cur_hz = self.applied_refresh_hz.load(Ordering::Relaxed);
                    let target_hz = compute_target_refresh_hz(
                        eff_for_rr,
                        self.is_pen_active(),
                        since_in,
                        iris_video_now,
                        last_iris_irq_hz,
                        last_gpu_irq_hz,
                        cur_hz,
                    );
                    let force_rr = panel_flipped || !rr_synced;
                    if (target_hz != cur_hz || force_rr)
                        && self.request_refresh_hz(target_hz, force_rr)
                    {
                        rr_synced = true;
                    }
                }

                if panel_on {
                    offscreen_discharging_since = None;
                    wd_leaf_gen = wd_leaf_gen.wrapping_add(1);
                    sync_waydroid_leaf_cgroups(&mut wd_leaf_cache, wd_leaf_gen, cgroup_uclamp_on);
                    last_wd_leaf_sync = Instant::now();
                } else {
                    let bypass_now = lock_unpoison(&self.inner).bypass_active;
                    if probe_net_battery_discharging(bypass_now) && !is_alsa_playback_running() {
                        let since = *offscreen_discharging_since.get_or_insert(now);
                        if now.saturating_duration_since(since) >= OFFSCREEN_DISCHARGE_SUSPEND_DUR {
                            offscreen_discharging_since = None;
                            let _ = std::process::Command::new("/usr/bin/systemctl")
                                .arg("suspend")
                                .stdout(std::process::Stdio::null())
                                .stderr(std::process::Stdio::null())
                                .status();
                        }
                    } else {
                        offscreen_discharging_since = None;
                    }
                }

                if panel_flipped {
                    let ev = if panel_on { "screen_on" } else { "screen_off" };
                    telem_pwr_tick = 0;
                    telem.emit(
                        self.build_telem_input(ev, panel_on, last_gpu_irq_hz, last_iris_irq_hz, true),
                        !panel_on,
                    );
                } else if panel_on {
                    telem.accumulate_sample(
                        last_gpu_irq_hz,
                        last_iris_irq_hz,
                        telem_pwr_tick == 0,
                    );
                    telem_pwr_tick = (telem_pwr_tick + 1) % 5;
                    if telem.has_pending_anom() {
                        telem.poll_pending_anom(self.build_telem_input(
                            "anom",
                            true,
                            last_gpu_irq_hz,
                            last_iris_irq_hz,
                            false,
                        ));
                    }
                    if telem.tick_due() {
                        telem.emit(
                            self.build_telem_input(
                                "tick",
                                true,
                                last_gpu_irq_hz,
                                last_iris_irq_hz,
                                true,
                            ),
                            false,
                        );
                    }
                }
            }

            if degraded_flipped {
                self.emit_dbus(DbusEvent::PropsChanged);
            }

            let (apply_args, wait_dur) = {
                let mut st = lock_unpoison(&self.inner);
                let now = Instant::now();
                if st.pulse_until.is_some_and(|until| {
                    now >= until || !st.thermal_level.allows_boost()
                }) {
                    st.pulse_until = None;
                    st.dirty_hw = true;
                }

                let pulsing = st.pulse_until.is_some();
                let args = if st.dirty_hw {
                    st.dirty_hw = false;
                    let eff = st.effective_profile();
                    let thermal_level = st.thermal_level;
                    let posture_now = if !last_panel_on {
                        PhysicalPosture::LidClosed
                    } else {
                        let p = probe_physical_posture();
                        if p == PhysicalPosture::LidClosed {
                            PhysicalPosture::LaptopDocked
                        } else {
                            p
                        }
                    };
                    let thermal_healthy = thermal_level.allows_boost();
                    let media_boost = st.media_active && last_panel_on && thermal_healthy;
                    let (_, cgroup_uclamp_on) = probe_uclamp_support();
                    let wd_fg_idle = last_panel_on
                        && st.waydroid_active
                        && !pulsing
                        && mono_ms().saturating_sub(self.last_input_ms.load(Ordering::Relaxed))
                            >= WAYDROID_FG_IDLE_MS;
                    last_wd_fg_idle = wd_fg_idle;
                    Some((
                        policy(
                            eff,
                            thermal_level,
                            posture_now,
                            st.bypass_active,
                            st.gpu_bounds_hz,
                        ),
                        pulsing,
                        media_boost,
                        st.media_active,
                        self.applied_refresh_hz.load(Ordering::Relaxed),
                        cgroup_uclamp_on,
                        st.waydroid_active,
                        wd_fg_idle,
                        last_panel_on,
                    ))
                } else {
                    None
                };

                let target_hk = if !last_panel_on {
                    OFFSCREEN_HOUSEKEEP_INTERVAL
                } else if media_primed {
                    HOUSEKEEP_INTERVAL
                } else {
                    BOOTSTRAP_MEDIA_INTERVAL
                };
                let next_housekeep = target_hk
                    .saturating_sub(now.duration_since(last_housekeep))
                    .max(Duration::from_millis(50));
                let next_wake = if !last_panel_on {
                    next_housekeep.min(OFFSCREEN_PANEL_POLL_INTERVAL)
                } else {
                    next_housekeep
                };
                let wait = match st.pulse_until {
                    Some(until) => until
                        .saturating_duration_since(now)
                        .min(Duration::from_millis(250))
                        .max(Duration::from_millis(20)),
                    None => next_wake,
                };
                (args, wait)
            };

            if let Some((
                tuning,
                pulsing,
                media_boost,
                media_active,
                refresh_hz,
                cgroup_uclamp_on,
                waydroid_fg,
                wd_fg_idle,
                panel_on,
            )) = apply_args
            {
                apply_cpufreq_and_gpu(&tuning, pulsing, media_boost, refresh_hz, cgroup_uclamp_on);
                apply_cgroups(
                    &tuning,
                    pulsing,
                    cgroup_uclamp_on,
                    waydroid_fg,
                    media_active,
                    wd_fg_idle,
                    panel_on,
                );
                if panel_on
                    && waydroid_fg
                    && last_wd_leaf_sync.elapsed() >= Duration::from_millis(400)
                {
                    wd_leaf_gen = wd_leaf_gen.wrapping_add(1);
                    sync_waydroid_leaf_cgroups(&mut wd_leaf_cache, wd_leaf_gen, cgroup_uclamp_on);
                    last_wd_leaf_sync = Instant::now();
                }
            }

            let guard = lock_unpoison(&self.inner);
            if !guard.dirty_hw && !shutdown.load(Ordering::Relaxed) {
                let _ = self.cvar.wait_timeout(guard, wait_dur);
            }
        }
    }
}

#[inline]
fn compute_effective_gpu_min_hz(
    tuning: &ProfileTuning,
    pulsing: bool,
    media_boost: bool,
    refresh_hz: u32,
) -> u64 {
    let mut gpu_min = tuning.gpu_min_hz;
    if media_boost {
        let media_floor = if refresh_hz <= 60 {
            tuning.gpu_media_60hz_min_hz
        } else {
            tuning.gpu_media_min_hz
        };
        gpu_min = gpu_min.max(media_floor);
    }
    if pulsing {
        gpu_min = gpu_min.max(tuning.gpu_pulse_min_hz);
    }
    gpu_min.min(tuning.gpu_max_hz)
}

#[inline]
fn compute_effective_policy_min_khz(
    c: &ClusterLimits,
    tuning: &ProfileTuning,
    pulsing: bool,
    media_boost: bool,
) -> u64 {
    let mut min_khz = c.min_khz;
    if media_boost {
        if c.policy_id == 2 {
            min_khz = min_khz.max(tuning.cpu_gold_media_min_khz);
        } else if c.policy_id == 5 {
            min_khz = min_khz.max(tuning.cpu_gold_plus_media_min_khz);
        }
    }
    if pulsing && c.policy_id == 5 {
        min_khz = min_khz.max(tuning.cpu_gold_plus_pulse_min_khz);
    }
    min_khz.clamp(c.hw_min_khz, c.max_khz)
}

fn apply_cpufreq_and_gpu(
    tuning: &ProfileTuning,
    pulsing: bool,
    media_boost: bool,
    refresh_hz: u32,
    _uclamp_on: bool,
) {
    let boost_path = Path::new("/sys/devices/system/cpu/cpufreq/boost");
    if tuning.cpu_boost && boost_path.exists() {
        write_if_diff(boost_path, "1");
    }

    // 1. CPU clusters: always enforce `schedutil` first so EAS stays active across all 4 policies
    for c in &tuning.clusters {
        let base = PathBuf::from(format!("/sys/devices/system/cpu/cpufreq/policy{}", c.policy_id));
        if !base.exists() {
            continue;
        }
        write_if_diff(&base.join("scaling_governor"), "schedutil");

        let target_min = compute_effective_policy_min_khz(c, tuning, pulsing, media_boost);
        let target_max = c.max_khz.clamp(c.hw_min_khz, c.hw_max_khz);
        write_minmax_pair(
            &base.join("scaling_min_freq"),
            &base.join("scaling_max_freq"),
            target_min,
            target_max,
        );

        let rl_path = base.join("schedutil/rate_limit_us");
        if rl_path.exists() {
            let rl = if pulsing {
                c.rate_limit_us.min(500)
            } else {
                c.rate_limit_us
            };
            write_if_diff(&rl_path, &rl.to_string());
        }
    }

    if !tuning.cpu_boost && boost_path.exists() {
        write_if_diff(boost_path, "0");
    }

    let mig_path = Path::new("/sys/kernel/debug/sched/migration_cost_ns");
    if mig_path.exists() {
        write_if_diff(mig_path, &tuning.migration_cost_ns.to_string());
    }

    let rt_uclamp_path = Path::new("/proc/sys/kernel/sched_util_clamp_min_rt_default");
    if rt_uclamp_path.exists() {
        write_if_diff(rt_uclamp_path, &tuning.rt_uclamp_min_default.to_string());
    }

    // 2. Adreno 750 GPU devfreq (`3d00000.gpu`)
    let gpu_dir = Path::new(GPU_DEVFREQ_DIR);
    if gpu_dir.exists() {
        let gpu_min = compute_effective_gpu_min_hz(tuning, pulsing, media_boost, refresh_hz);
        write_minmax_pair(
            &gpu_dir.join("min_freq"),
            &gpu_dir.join("max_freq"),
            gpu_min,
            tuning.gpu_max_hz,
        );
    }
}

/// Probe task-level (`CONFIG_UCLAMP_TASK`) and cgroup-level (`CONFIG_UCLAMP_TASK_GROUP` +
/// delegated `cpu` controller) support independently so `SchedSnapshot.uclamp_enabled` never
/// reports a false positive when group clamping is unavailable.
fn probe_uclamp_support() -> (bool, bool) {
    let task_uclamp = Path::new("/proc/sys/kernel/sched_util_clamp_min").exists();
    let cgroup_uclamp = Path::new("/sys/fs/cgroup/user.slice/cpu.uclamp.min").exists()
        || Path::new("/sys/fs/cgroup/system.slice/cpu.uclamp.min").exists();
    (task_uclamp, cgroup_uclamp)
}

fn enable_subtree_controllers(cg_dir: &Path, wanted: &[&str]) {
    let ctrl_path = cg_dir.join("cgroup.subtree_control");
    let Ok(cur) = fs::read_to_string(&ctrl_path) else {
        return;
    };
    let mut missing: Vec<String> = Vec::new();
    for &w in wanted {
        if !cur.split_whitespace().any(|tok| tok == w) {
            missing.push(format!("+{w}"));
        }
    }
    if !missing.is_empty() {
        let _ = fs::write(&ctrl_path, format!("{}\n", missing.join(" ")));
    }
}

/// Returns `true` if a `session.slice` unit belongs on the `2-7` pure out-of-order desktop island.
/// Housekeeping and audio-mix units in `session.slice` (`pipewire`, `pipewire-pulse`, `wireplumber`,
/// `gvfs`, `xdg-*`, `dbus`, `at-spi`) go to `0-1` (`pipewire`'s `data-loop.0` runs `SCHED_RR prio=20`
/// right alongside `qcom_apr`/`glink-smem` IRQs on `cpu0-1` with ~49–100 µs busy out of 10.67 ms
/// and 0 xruns even at 99% A520 saturation, letting `policy2` Gold sleep 99% of the time).
/// Heavy software DSP (`filter-chain.service`) stays on `2-7`.
pub fn is_session_slice_desktop_unit(unit_name: &str) -> bool {
    matches!(
        unit_name,
        "niri.service"
            | "filter-chain.service"
            | "tb520fu-shell.service"
            | "tb520fu-osk.service"
            | "tb520fu-asr.service"
    )
}

/// Returns `true` if an `app.slice` child is a background housekeeping daemon that belongs on the
/// `0-1` `A520` sweet-spot island rather than the `2-7` interactive desktop island.
pub fn is_app_slice_housekeeping_unit(unit_name: &str) -> bool {
    if unit_name.ends_with(".scope") {
        // User-launched application scopes (`app-com.google.Chrome-*.scope`, etc.) are interactive,
        // except XDG background autostart helpers.
        return unit_name.contains("autostart");
    }
    if !unit_name.ends_with(".service") {
        return false;
    }
    unit_name.contains("autostart")
        || unit_name.starts_with("dconf")
        || unit_name.starts_with("evolution-")
        || unit_name.starts_with("gvfs-")
        || unit_name.starts_with("xdg-")
        || unit_name.starts_with("gnome-keyring")
        || unit_name.starts_with("gcr-")
        || unit_name.starts_with("ssh-agent")
        || unit_name.starts_with("gpg-agent")
        || unit_name.starts_with("mpris-")
        || unit_name.starts_with("tb520fu-idle")
        || unit_name.starts_with("tb520fu-clipd")
        || unit_name.starts_with("tb520fu-kdeconnect")
        || unit_name.starts_with("waydroid-zui")
        || unit_name.starts_with("lan-mouse")
        || unit_name.starts_with("at-spi-")
        || unit_name.starts_with("obex")
        || unit_name.starts_with("tracker-")
        || unit_name.starts_with("localsearch-")
        || unit_name.starts_with("gsd-")
}

/// Resolve target `cpuset.cpus` for an `app.slice` child unit.
/// `tb520fu-zui-wm.service` dynamically tracks `waydroid_fg`: when a ZUI Android window is focused
/// it runs on `2-7` for low-latency 120 Hz DMABUF presentation & touch forwarding; when unfocused
/// it drops to `0-1` so its 33 Hz `poll(30ms)` loop does not wake `cpu5` Gold+.
pub fn app_slice_unit_cpus(unit_name: &str, waydroid_fg: bool) -> &'static str {
    if unit_name == "tb520fu-zui-wm.service" {
        return if waydroid_fg {
            DESKTOP_BIG_CPUS
        } else {
            HOUSEKEEPING_CPUS
        };
    }
    if is_app_slice_housekeeping_unit(unit_name) {
        HOUSEKEEPING_CPUS
    } else {
        DESKTOP_BIG_CPUS
    }
}

fn hash_dir_names(dir: &Path, h: &mut u64) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let name = e.file_name();
        let s = name.to_string_lossy();
        if s.ends_with(".slice") || s.ends_with(".scope") || s.ends_with(".service") {
            let mut v = 0xcbf29ce484222325u64;
            for b in s.as_bytes() {
                v ^= u64::from(*b);
                v = v.wrapping_mul(0x100000001b3);
            }
            // Order-independent XOR mix so readdir ordering never triggers spurious dirty_hw
            *h ^= v;
        }
    }
}

fn compute_cgroup_topology_sig() -> u64 {
    let mut sig = if Path::new(WAYDROID_PAYLOAD_CG).exists() {
        1u64
    } else {
        0u64
    };
    let user_root = Path::new(USER_SLICE_CG);
    hash_dir_names(user_root, &mut sig);
    if let Ok(entries) = fs::read_dir(user_root) {
        for e in entries.flatten() {
            let p = e.path();
            let fname = e.file_name();
            let s = fname.to_string_lossy();
            if s.starts_with("user-") && s.ends_with(".slice") {
                hash_dir_names(&p, &mut sig);
                for sub in &["session.slice", "app.slice", "background.slice"] {
                    for svc_dir in fs::read_dir(&p).into_iter().flatten().flatten() {
                        let sp = svc_dir.path();
                        if svc_dir
                            .file_name()
                            .to_string_lossy()
                            .starts_with("user@")
                        {
                            hash_dir_names(&sp.join(sub), &mut sig);
                        }
                    }
                }
            }
        }
    }
    sig
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WaydroidCagePolicy {
    weight: u32,
    uclamp_min: &'static str,
    uclamp_max: &'static str,
}

fn compute_waydroid_cage_policy(
    tuning: &ProfileTuning,
    panel_on: bool,
    waydroid_fg: bool,
    pulsing: bool,
    media_active: bool,
    fg_idle: bool,
) -> WaydroidCagePolicy {
    if !panel_on {
        if media_active {
            WaydroidCagePolicy {
                weight: 10,
                uclamp_min: "0.00",
                uclamp_max: "15.00",
            }
        } else {
            WaydroidCagePolicy {
                weight: 5,
                uclamp_min: "0.00",
                uclamp_max: "10.00",
            }
        }
    } else if !waydroid_fg {
        if media_active {
            WaydroidCagePolicy {
                weight: tuning.waydroid_bg_weight,
                uclamp_min: "0.00",
                uclamp_max: "20.00",
            }
        } else {
            WaydroidCagePolicy {
                weight: tuning.waydroid_bg_weight,
                uclamp_min: "0.00",
                uclamp_max: tuning.waydroid_bg_uclamp_max_pct,
            }
        }
    } else if pulsing {
        WaydroidCagePolicy {
            weight: 100,
            uclamp_min: tuning.waydroid_fg_uclamp_min_pct,
            uclamp_max: "max",
        }
    } else if media_active || !fg_idle {
        WaydroidCagePolicy {
            weight: 100,
            uclamp_min: "0.00",
            uclamp_max: "max",
        }
    } else {
        // Static foreground reading (>= 45s): keep off X4 prime (`cap=1024`) while preserving
        // full Cortex-A720 Gold headroom (`cpu2-4 cap=801 -> 78.2%`, `cpu5-6 cap=752 -> 73.4%`)
        // so `SurfaceFlinger` and reader `RenderThread`s never get frequency-crushed to ~580 MHz.
        WaydroidCagePolicy {
            weight: 100,
            uclamp_min: "0.00",
            uclamp_max: "78.00",
        }
    }
}

fn apply_cgroups(
    tuning: &ProfileTuning,
    pulsing: bool,
    cgroup_uclamp_on: bool,
    waydroid_fg: bool,
    media_active: bool,
    wd_fg_idle: bool,
    panel_on: bool,
) {
    let root_cg = Path::new(CGROUP_ROOT);
    enable_subtree_controllers(root_cg, &["cpuset", "cpu"]);

    // Respect declarative systemd slice drop-ins (`AllowedCPUs=0-1` on system.slice / background.slice)
    // when installed, instead of clobbering systemd-managed top-level slice properties on daemon-reload.
    let has_sys_dropin = Path::new("/etc/systemd/system/system.slice.d/50-tb520fu-cpuset.conf").exists();
    let has_bg_dropin = Path::new("/etc/systemd/user/background.slice.d/50-tb520fu-cpuset.conf").exists();

    // 1. Island 1 (`0-1` A520 @ <= 1.344 GHz sweet spot): all system background daemons
    let sys_cg = Path::new(SYSTEM_SLICE_CG);
    if !has_sys_dropin && sys_cg.exists() {
        write_if_diff(&sys_cg.join("cpuset.cpus"), HOUSEKEEPING_CPUS);
    }

    // 2. Delegate `+cpuset +cpu` through `user.slice` and partition user children into:
    //    - `0-1` housekeeping (`wireplumber`, portals, keyring, `background.slice`, etc.)
    //    - `2-7` pure out-of-order desktop (`session-*.scope`, `niri`, `pipewire`, `shell`, `osk`, GUI apps)
    let user_root = Path::new(USER_SLICE_CG);
    if user_root.exists() {
        enable_subtree_controllers(user_root, &["cpuset", "cpu"]);
        if let Ok(u_entries) = fs::read_dir(user_root) {
            for ue in u_entries.flatten() {
                let u_path = ue.path();
                let u_name = ue.file_name();
                let u_str = u_name.to_string_lossy();
                if !(u_str.starts_with("user-") && u_str.ends_with(".slice")) {
                    continue;
                }
                enable_subtree_controllers(&u_path, &["cpuset", "cpu"]);

                let Ok(children) = fs::read_dir(&u_path) else {
                    continue;
                };
                for ce in children.flatten() {
                    let c_path = ce.path();
                    let c_name = ce.file_name();
                    let c_str = c_name.to_string_lossy();
                    if c_str.starts_with("session-") && c_str.ends_with(".scope") {
                        write_if_diff(&c_path.join("cpuset.cpus"), DESKTOP_BIG_CPUS);
                    } else if c_str.starts_with("user@") && c_str.ends_with(".service") {
                        enable_subtree_controllers(&c_path, &["cpuset", "cpu"]);

                        let bg_slice = c_path.join("background.slice");
                        if !has_bg_dropin && bg_slice.exists() {
                            write_if_diff(&bg_slice.join("cpuset.cpus"), HOUSEKEEPING_CPUS);
                        }

                        let session_slice = c_path.join("session.slice");
                        if session_slice.exists() {
                            enable_subtree_controllers(&session_slice, &["cpuset", "cpu"]);
                            write_if_diff(&session_slice.join("cpu.weight"), "400");
                            if cgroup_uclamp_on {
                                let umin_path = session_slice.join("cpu.uclamp.min");
                                if umin_path.exists() {
                                    let pct = if pulsing {
                                        tuning.l0_pulse_uclamp_min_pct
                                    } else {
                                        tuning.l0_uclamp_min_pct
                                    };
                                    write_if_diff(&umin_path, pct);
                                }
                            }
                            if let Ok(s_units) = fs::read_dir(&session_slice) {
                                for su in s_units.flatten() {
                                    let su_name = su.file_name();
                                    let su_str = su_name.to_string_lossy();
                                    if su_str.ends_with(".service") || su_str.ends_with(".scope") {
                                        let target_cpus = if is_session_slice_desktop_unit(&su_str)
                                        {
                                            DESKTOP_BIG_CPUS
                                        } else {
                                            HOUSEKEEPING_CPUS
                                        };
                                        let su_path = su.path();
                                        write_if_diff(&su_path.join("cpuset.cpus"), target_cpus);
                                        let weight_opt = match su_str.as_ref() {
                                            "niri.service" => Some("400"),
                                            "tb520fu-shell.service" => Some("300"),
                                            _ => None,
                                        };
                                        if let Some(w) = weight_opt {
                                            let wp = su_path.join("cpu.weight");
                                            if wp.exists() {
                                                write_if_diff(&wp, w);
                                            }
                                        }
                                    }
                                }
                            }
                        }

                        let app_slice = c_path.join("app.slice");
                        if app_slice.exists() {
                            enable_subtree_controllers(&app_slice, &["cpuset", "cpu"]);
                            if let Ok(a_units) = fs::read_dir(&app_slice) {
                                for au in a_units.flatten() {
                                    let au_name = au.file_name();
                                    let au_str = au_name.to_string_lossy();
                                    if au_str.ends_with(".service") || au_str.ends_with(".scope") {
                                        let target_cpus =
                                            app_slice_unit_cpus(&au_str, waydroid_fg);
                                        write_if_diff(&au.path().join("cpuset.cpus"), target_cpus);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // 3. L3 Waydroid Android container (`/sys/fs/cgroup/lxc.payload.waydroid`)
    //    Never modify `cpuset.cpus` here so Android apps keep intact 8-core `sched_getaffinity`.
    //    - Focused + touch pulse: boost `uclamp.min` onto `2-7` with uncapped `uclamp.max`/`cpu.max`.
    //    - Focused + post-input idle (>= 15 s, non-media): drop `uclamp.min` to 0 and cap `uclamp.max`
    //      at 35% so static reading/browsing sessions stay off the X4 prime core.
    //    - Unfocused / screen-off: herd onto `0-1` via `uclamp.max` AND enforce a `cpu.max` bandwidth
    //      ceiling so rogue background Android daemons cannot saturate the housekeeping island.
    let wd_cg = Path::new(WAYDROID_PAYLOAD_CG);
    if wd_cg.exists() {
        let policy = compute_waydroid_cage_policy(
            tuning,
            panel_on,
            waydroid_fg,
            pulsing,
            media_active,
            wd_fg_idle,
        );
        write_if_diff(&wd_cg.join("cpu.weight"), &policy.weight.to_string());
        if cgroup_uclamp_on {
            // Write `max` / `min` safely (`cpu.uclamp.min` <= `cpu.uclamp.max` advisory)
            let umin_path = wd_cg.join("cpu.uclamp.min");
            let umax_path = wd_cg.join("cpu.uclamp.max");
            if policy.uclamp_max == "max" {
                if umax_path.exists() {
                    write_if_diff(&umax_path, policy.uclamp_max);
                }
                if umin_path.exists() {
                    write_if_diff(&umin_path, policy.uclamp_min);
                }
            } else {
                if umin_path.exists() {
                    write_if_diff(&umin_path, policy.uclamp_min);
                }
                if umax_path.exists() {
                    write_if_diff(&umax_path, policy.uclamp_max);
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaydroidLeafTier {
    /// Display/Input/Audio/Media/SystemServer/SystemUI/BridgeIME pipeline: never throttled while
    /// container is interactive; inherits parent touch-pulse `uclamp.min` (`<= 20.00`).
    Backbone,
    /// Active Android `TOP_APP` (`0 <= oom_score_adj <= 50`): 4x CFS share + full big-core pulse.
    TopApp,
    /// Secondary side-by-side visible foreground window (`51 <= oom_score_adj <= 102`, excluding
    /// GMS/push helpers): smooth Cortex-A720 Gold budget without stealing X4 prime turbo.
    SecondaryVisible,
    /// Off-screen parked `#3..#5` windows (`103..=299`), GMS persistent services, and vendor
    /// `-800` helpers: herded onto `A520` (`uclamp.max = 12.00 < 13.3%` A520 capacity) while
    /// keeping `Cpus_allowed_list: 0-7` untouched for anti-detection parity.
    PerceptibleBg,
    /// Push daemons (`:push*`), `:background`/`.unstable` helpers, and cached apps (`adj >= 300`):
    /// deep efficiency floor on `A520` (`weight = 5`, `uclamp.max = 6.00`).
    BackgroundCached,
}

impl WaydroidLeafTier {
    pub const fn params(self) -> (u32, &'static str, &'static str) {
        match self {
            Self::Backbone => (200, "20.00", "max"),
            Self::TopApp => (400, "20.00", "max"),
            Self::SecondaryVisible => (150, "0.00", "65.00"),
            Self::PerceptibleBg => (20, "0.00", "12.00"),
            Self::BackgroundCached => (5, "0.00", "6.00"),
        }
    }
}

struct WaydroidLeafCacheEntry {
    host_pid: i32,
    proc_name: String,
    applied_tier: Option<WaydroidLeafTier>,
    seen_gen: u64,
}

/// Explicit whitelist of true interactive display/input/audio/media/system pipeline processes in
/// Waydroid (`Backbone`), avoiding the `oom_score_adj <= -900` trap where ~60 idle Android vendor
/// HAL services (`face`, `fingerprint`, `camera`, `bluetooth`, `factory`, `statsd`, etc.) were
/// granted `weight=200, uclamp.min=20.00`.
pub fn is_waydroid_backbone_process(proc_name: &str) -> bool {
    let p = proc_name.trim();
    let base = p.rsplit('/').next().unwrap_or(p);
    matches!(
        base,
        "surfaceflinger"
            | "gpuservice"
            | "system_server"
            | "com.android.systemui"
            | "com.tb520fu.bridgeime"
            | "tb520fu-inputd"
            | "audioserver"
            | "mediaserver"
            | "media.hwcodec"
            | "media.swcodec"
            | "media.audio.qc.codec"
            | "servicemanager"
            | "hwservicemanager"
            | "vndservicemanager"
            | "zygote"
            | "zygote64"
            | "zygote_next"
    ) || base.contains("display.composer")
        || base.contains("graphics.allocator")
        || base.contains("hardware.audio.service")
}

pub fn classify_waydroid_leaf(oom_score_adj: i32, proc_name: &str) -> WaydroidLeafTier {
    let p = proc_name.trim();
    if p.contains(":push")
        || p.ends_with(":background")
        || p.ends_with(".unstable")
        || p.contains("adservices")
    {
        return WaydroidLeafTier::BackgroundCached;
    }
    if is_waydroid_backbone_process(p) {
        return WaydroidLeafTier::Backbone;
    }
    if (0..=50).contains(&oom_score_adj) {
        return WaydroidLeafTier::TopApp;
    }
    if (51..=102).contains(&oom_score_adj) {
        if p.starts_with("com.google.android.gms")
            || p.starts_with("com.google.android.ext.")
            || p == "com.tb520fu.blankhome"
        {
            return WaydroidLeafTier::PerceptibleBg;
        }
        return WaydroidLeafTier::SecondaryVisible;
    }
    if oom_score_adj < 0 || (103..=299).contains(&oom_score_adj) {
        return WaydroidLeafTier::PerceptibleBg;
    }
    WaydroidLeafTier::BackgroundCached
}

fn read_proc_first_arg(host_pid: i32) -> String {
    let path = format!("/proc/{host_pid}/cmdline");
    if let Ok(bytes) = fs::read(&path) {
        let first = bytes.split(|&b| b == 0 || b == b' ').next().unwrap_or(&[]);
        if !first.is_empty() {
            return String::from_utf8_lossy(first).trim().to_string();
        }
    }
    fs::read_to_string(format!("/proc/{host_pid}/comm"))
        .unwrap_or_default()
        .trim()
        .to_string()
}

fn read_first_pid_in_cgroup(procs_path: &Path) -> Option<i32> {
    let txt = fs::read_to_string(procs_path).ok()?;
    txt.lines().next()?.trim().parse::<i32>().ok().filter(|&p| p > 0)
}

fn write_uclamp_pair_safe(dir: &Path, umin: &str, umax: &str) {
    let umin_path = dir.join("cpu.uclamp.min");
    let umax_path = dir.join("cpu.uclamp.max");
    if umax == "max" {
        if umax_path.exists() {
            write_if_diff(&umax_path, umax);
        }
        if umin_path.exists() {
            write_if_diff(&umin_path, umin);
        }
    } else {
        if umin_path.exists() {
            write_if_diff(&umin_path, umin);
        }
        if umax_path.exists() {
            write_if_diff(&umax_path, umax);
        }
    }
}

/// Delegate `+cpu` down `lxc.payload.waydroid/{apps,system}/uid_*/pid_*` and apply per-process
/// EAS `cpu.weight` + `cpu.uclamp.{min,max}` driven by Android's live `oom_score_adj`, without
/// modifying `cpuset.cpus` (`sched_getaffinity` stays `0-7` across all processes).
fn sync_waydroid_leaf_cgroups(
    cache: &mut HashMap<PathBuf, WaydroidLeafCacheEntry>,
    cur_gen: u64,
    cgroup_uclamp_on: bool,
) {
    let wd_cg = Path::new(WAYDROID_PAYLOAD_CG);
    if !wd_cg.exists() {
        cache.clear();
        return;
    }
    enable_subtree_controllers(wd_cg, &["cpu"]);

    for sub in ["apps", "system"] {
        let sub_dir = wd_cg.join(sub);
        if !sub_dir.exists() {
            continue;
        }
        enable_subtree_controllers(&sub_dir, &["cpu"]);
        if cgroup_uclamp_on {
            // Pass parent `lxc.payload.waydroid/cpu.uclamp.min` (0.00 at rest, 15..20% on pulse)
            // down through intermediate nodes so opted-in TopApp/Backbone leaves receive pulses.
            write_uclamp_pair_safe(&sub_dir, "20.00", "max");
        }
        let Ok(uid_entries) = fs::read_dir(&sub_dir) else {
            continue;
        };
        for ue in uid_entries.flatten() {
            let u_name = ue.file_name();
            if !u_name.to_string_lossy().starts_with("uid_") {
                continue;
            }
            let u_dir = ue.path();
            enable_subtree_controllers(&u_dir, &["cpu"]);
            if cgroup_uclamp_on {
                write_uclamp_pair_safe(&u_dir, "20.00", "max");
            }
            let Ok(pid_entries) = fs::read_dir(&u_dir) else {
                continue;
            };
            for pe in pid_entries.flatten() {
                let p_name = pe.file_name();
                if !p_name.to_string_lossy().starts_with("pid_") {
                    continue;
                }
                let p_dir = pe.path();
                let Some(hpid) = read_first_pid_in_cgroup(&p_dir.join("cgroup.procs")) else {
                    continue;
                };
                let Some(adj) = read_i64(Path::new(&format!("/proc/{hpid}/oom_score_adj"))) else {
                    continue;
                };
                let entry = cache.entry(p_dir.clone()).or_insert_with(|| WaydroidLeafCacheEntry {
                    host_pid: hpid,
                    proc_name: read_proc_first_arg(hpid),
                    applied_tier: None,
                    seen_gen: cur_gen,
                });
                if entry.host_pid != hpid {
                    entry.host_pid = hpid;
                    entry.proc_name = read_proc_first_arg(hpid);
                    entry.applied_tier = None;
                }
                entry.seen_gen = cur_gen;

                let tier = classify_waydroid_leaf(adj as i32, &entry.proc_name);
                if entry.applied_tier != Some(tier) {
                    let (weight, umin, umax) = tier.params();
                    let w_path = p_dir.join("cpu.weight");
                    if w_path.exists() {
                        write_if_diff(&w_path, &weight.to_string());
                    }
                    if cgroup_uclamp_on {
                        write_uclamp_pair_safe(&p_dir, umin, umax);
                    }
                    entry.applied_tier = Some(tier);
                }
            }
        }
    }
    cache.retain(|_, v| v.seen_gen == cur_gen);
}

/// Classify static SM8650 GICv3 & DesignWare PCIe MSI interrupt routing so `CPU0` is no longer
/// piled up with every `aff=0-7 -> effective=0` interrupt (`59.5%` shallow WFI, `83.5% @ >= 557 MHz`):
/// - `2-6` (A720 desktop island): `gpu-irq`, `hfi`, `gmu`, `iris` VPU, `a90000.spi` (`NVT-ts-spi`
///   touchscreen SPI master), and `dwc3` (`10 Gbps` SuperSpeed Plus USB-C controller — `0` IRQs/s
///   when idle/unplugged, `40k+` IRQs/s at `6+ Gbps` which saturates A520 `CPU1` at `~148 MB/s`).
/// - `1` (A520 sibling core): `DW-PCI-MSI*` `ath12k` Wi-Fi (`ce0..ce5`, `DP_EXT_IRQ`, `mhi`, `bhi`),
///   `qcom_pcie_global_irq0`, `ipcc_0` (parent of `glink-smem` + `smp2p-adsp`),
///   `soundwire`/`swr_wake_irq`, and `qcom_geni_serial_uart2` (BT).
/// - `0` (A520 primary housekeeping core): `qcom_geni_serial_uart1` (Pogo keyboard MCU), `ufshcd`
///   UFS storage, and `gpi-dma`/`bam_dma`.
///
/// Never touches SGIs/PPIs (`hwirq < 32`), `arch_mem_timer` (`hwirq = 38`, dynamically steered by
/// kernel tick broadcast), or per-cluster `dcvsh-irq-*`.
pub fn target_static_irq_cpus(chip: &str, hwirq: Option<u64>, actions: &str) -> Option<&'static str> {
    let chip = chip.trim();
    let act = actions.trim();
    if chip.starts_with("DW-PCI-MSI") {
        if act.starts_with("ce") || matches!(act, "DP_EXT_IRQ" | "mhi" | "bhi") {
            return Some("1");
        }
        return None;
    }
    if chip != "GICv3" {
        return None;
    }
    if let Some(hw) = hwirq {
        if hw < 32 || hw == 38 {
            return None;
        }
        if hw == 115 {
            return Some("2-6");
        }
        if (173..=180).contains(&hw) {
            return Some("1");
        }
    }
    if act.is_empty() || act == "(null)" {
        return None;
    }
    match act {
        "gpu-irq" | "hfi" | "gmu" | "iris" | "a90000.spi" | "dwc3" => Some("2-6"),
        "ipcc_0"
        | "qcom_pcie_global_irq0"
        | "soundwire"
        | "swr_wake_irq"
        | "qcom_geni_serial_uart2" => Some("1"),
        "qcom_geni_serial_uart1" | "ufshcd" | "gpi-dma" | "bam_dma" => Some("0"),
        _ => None,
    }
}

fn apply_static_irq_affinity() {
    let Ok(entries) = fs::read_dir("/sys/kernel/irq") else {
        return;
    };
    for e in entries.flatten() {
        let irq_name = e.file_name();
        let irq_str = irq_name.to_string_lossy();
        if !irq_str.chars().all(|c| c.is_ascii_digit()) || irq_str.is_empty() {
            continue;
        }
        let dir = e.path();
        let chip = fs::read_to_string(dir.join("chip_name")).unwrap_or_default();
        let hwirq = read_u64(&dir.join("hwirq"));
        let actions = fs::read_to_string(dir.join("actions")).unwrap_or_default();
        if let Some(target_cpus) = target_static_irq_cpus(&chip, hwirq, &actions) {
            let aff_path = PathBuf::from(format!("/proc/irq/{irq_str}/smp_affinity_list"));
            if aff_path.exists() {
                write_if_diff(&aff_path, target_cpus);
            }
        }
    }
    // Spread 10Gbps `usb0` (cdc_ncm) NET_RX softirq across A720 sibling cores CPU 3,4 (0x18)
    // alongside dwc3 hard IRQ on CPU 2 (unlocks ~785 MB/s vs ~148 MB/s on A520 CPU 1).
    let usb0_rps = Path::new("/sys/class/net/usb0/queues/rx-0/rps_cpus");
    if usb0_rps.exists() {
        write_if_diff(usb0_rps, "18");
    }
}

/// True when the battery is experiencing sustained net discharge (`>= 50 mA` out of the pack
/// while not in charge-limit bypass, charging, or full), covering both pure battery mode and
/// weak/unpowered USB ports that still drain the battery while DPMS is off.
#[inline]
pub fn is_net_battery_discharging(bypass_active: bool, status: &str, current_now_ua: i64) -> bool {
    if bypass_active {
        return false;
    }
    let st = status.trim().to_ascii_lowercase();
    if st == "charging" || st == "full" {
        return false;
    }
    if st == "discharging" {
        current_now_ua.unsigned_abs() >= 50_000
    } else {
        current_now_ua <= -50_000
    }
}

fn probe_net_battery_discharging(bypass_active: bool) -> bool {
    if bypass_active {
        return false;
    }
    let bat = Path::new("/sys/class/power_supply/qcom-battmgr-bat");
    let status = fs::read_to_string(bat.join("status")).unwrap_or_default();
    let cur_ua = read_i64(&bat.join("current_now")).unwrap_or(0);
    is_net_battery_discharging(bypass_active, &status, cur_ua)
}

fn is_alsa_playback_running() -> bool {
    let Ok(cards) = fs::read_dir("/proc/asound") else {
        return false;
    };
    for ce in cards.flatten() {
        let cname = ce.file_name();
        if !cname.to_string_lossy().starts_with("card") {
            continue;
        }
        let Ok(pcms) = fs::read_dir(ce.path()) else {
            continue;
        };
        for pe in pcms.flatten() {
            let pname = pe.file_name();
            let ps = pname.to_string_lossy();
            if !(ps.starts_with("pcm") && ps.ends_with('p')) {
                continue;
            }
            let status_path = pe.path().join("sub0/status");
            if let Ok(txt) = fs::read_to_string(status_path) {
                if txt.lines().next().is_some_and(|l| l.contains("RUNNING")) {
                    return true;
                }
            }
        }
    }
    false
}

// ---------------- Standard D-Bus `PowerProfiles` Server (UPower + legacy hadess) ----------------

fn build_profiles_variant() -> Vec<HashMap<String, OwnedValue>> {
    // Ordered `["power-saver", "balanced", "performance"]` so `powerprofilesctl list` (which
    // iterates `reversed(profiles)`) prints `performance`, `balanced`, `power-saver`.
    ["power-saver", "balanced", "performance"]
        .into_iter()
        .map(|p| {
            let mut m = HashMap::new();
            m.insert("Profile".into(), OwnedValue::from(Str::from(p)));
            m.insert(
                "CpuDriver".into(),
                OwnedValue::from(Str::from("qcom-cpufreq-hw")),
            );
            m.insert(
                "PlatformDriver".into(),
                OwnedValue::from(Str::from("tb520fu-sm8650")),
            );
            m.insert(
                "Driver".into(),
                OwnedValue::from(Str::from("tb520fu-sm8650")),
            );
            m
        })
        .collect()
}

fn build_holds_variant(holds: &[ProfileHold]) -> Vec<HashMap<String, OwnedValue>> {
    holds
        .iter()
        .map(|h| {
            let mut m = HashMap::new();
            m.insert(
                "Profile".into(),
                OwnedValue::from(Str::from(h.profile.as_str())),
            );
            m.insert(
                "Reason".into(),
                OwnedValue::from(Str::from(h.reason.clone())),
            );
            m.insert(
                "ApplicationId".into(),
                OwnedValue::from(Str::from(h.application_id.clone())),
            );
            m
        })
        .collect()
}

struct UPowerProfilesIface {
    sched: Arc<SchedController>,
    persist_cb: Arc<dyn Fn(PowerProfile) + Send + Sync>,
}

#[zbus::interface(name = "org.freedesktop.UPower.PowerProfiles")]
impl UPowerProfilesIface {
    #[zbus(name = "HoldProfile")]
    fn hold_profile(
        &self,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
        profile: &str,
        reason: &str,
        application_id: &str,
    ) -> zbus::fdo::Result<u32> {
        let Some(prof) = PowerProfile::parse_strict(profile) else {
            return Err(zbus::fdo::Error::InvalidArgs(format!(
                "Unsupported power profile '{profile}'"
            )));
        };
        let owner = hdr.sender().map(|s| s.as_str().to_string());
        let cookie = self.sched.hold_profile(
            prof,
            reason.to_string(),
            application_id.to_string(),
            owner,
        );
        if cookie == 0 {
            return Err(zbus::fdo::Error::LimitsExceeded(
                "Too many active power profile holds".into(),
            ));
        }
        Ok(cookie)
    }

    #[zbus(name = "ReleaseProfile")]
    fn release_profile(
        &self,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
        cookie: u32,
    ) -> zbus::fdo::Result<()> {
        let caller = hdr.sender().map(|s| s.as_str());
        if self.sched.release_profile(cookie, caller) {
            Ok(())
        } else {
            Err(zbus::fdo::Error::InvalidArgs(format!(
                "Unknown hold cookie {cookie}"
            )))
        }
    }

    #[zbus(name = "SetActionEnabled")]
    fn set_action_enabled(&self, _action: &str, _enabled: bool) -> zbus::fdo::Result<()> {
        Ok(())
    }

    #[zbus(property, name = "ActiveProfile")]
    fn active_profile(&self) -> String {
        self.sched.snapshot().effective_profile.as_str().into()
    }

    #[zbus(property, name = "ActiveProfile")]
    fn set_active_profile(&self, profile: &str) -> zbus::fdo::Result<()> {
        let Some(prof) = PowerProfile::parse_strict(profile) else {
            return Err(zbus::fdo::Error::InvalidArgs(format!(
                "Unsupported power profile '{profile}'"
            )));
        };
        self.sched.set_base_profile(prof);
        (self.persist_cb)(prof);
        Ok(())
    }

    #[zbus(property, name = "PerformanceInhibited")]
    fn performance_inhibited(&self) -> String {
        String::new()
    }

    #[zbus(property, name = "PerformanceDegraded")]
    fn performance_degraded(&self) -> String {
        if self.sched.snapshot().thermal_throttled {
            "high-operating-temperature".into()
        } else {
            String::new()
        }
    }

    #[zbus(property, name = "Profiles")]
    fn profiles(&self) -> Vec<HashMap<String, OwnedValue>> {
        build_profiles_variant()
    }

    #[zbus(property, name = "Actions")]
    fn actions(&self) -> Vec<String> {
        Vec::new()
    }

    #[zbus(property, name = "ActionsInfo")]
    fn actions_info(&self) -> Vec<HashMap<String, OwnedValue>> {
        Vec::new()
    }

    #[zbus(property, name = "ActiveProfileHolds")]
    fn active_profile_holds(&self) -> Vec<HashMap<String, OwnedValue>> {
        build_holds_variant(&self.sched.snapshot().holds)
    }

    #[zbus(property, name = "BatteryAware")]
    fn battery_aware(&self) -> bool {
        self.sched.snapshot().battery_aware
    }

    #[zbus(property, name = "BatteryAware")]
    fn set_battery_aware(&self, enabled: bool) {
        self.sched.set_battery_aware(enabled);
    }

    #[zbus(property, name = "Version")]
    fn version(&self) -> String {
        "0.30".into()
    }
}

struct LegacyPowerProfilesIface {
    sched: Arc<SchedController>,
    persist_cb: Arc<dyn Fn(PowerProfile) + Send + Sync>,
}

#[zbus::interface(name = "net.hadess.PowerProfiles")]
impl LegacyPowerProfilesIface {
    #[zbus(name = "HoldProfile")]
    fn hold_profile(
        &self,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
        profile: &str,
        reason: &str,
        application_id: &str,
    ) -> zbus::fdo::Result<u32> {
        let Some(prof) = PowerProfile::parse_strict(profile) else {
            return Err(zbus::fdo::Error::InvalidArgs(format!(
                "Unsupported power profile '{profile}'"
            )));
        };
        let owner = hdr.sender().map(|s| s.as_str().to_string());
        let cookie = self.sched.hold_profile(
            prof,
            reason.to_string(),
            application_id.to_string(),
            owner,
        );
        if cookie == 0 {
            return Err(zbus::fdo::Error::LimitsExceeded(
                "Too many active power profile holds".into(),
            ));
        }
        Ok(cookie)
    }

    #[zbus(name = "ReleaseProfile")]
    fn release_profile(
        &self,
        #[zbus(header)] hdr: zbus::message::Header<'_>,
        cookie: u32,
    ) -> zbus::fdo::Result<()> {
        let caller = hdr.sender().map(|s| s.as_str());
        if self.sched.release_profile(cookie, caller) {
            Ok(())
        } else {
            Err(zbus::fdo::Error::InvalidArgs(format!(
                "Unknown hold cookie {cookie}"
            )))
        }
    }

    #[zbus(property, name = "ActiveProfile")]
    fn active_profile(&self) -> String {
        self.sched.snapshot().effective_profile.as_str().into()
    }

    #[zbus(property, name = "ActiveProfile")]
    fn set_active_profile(&self, profile: &str) -> zbus::fdo::Result<()> {
        let Some(prof) = PowerProfile::parse_strict(profile) else {
            return Err(zbus::fdo::Error::InvalidArgs(format!(
                "Unsupported power profile '{profile}'"
            )));
        };
        self.sched.set_base_profile(prof);
        (self.persist_cb)(prof);
        Ok(())
    }

    #[zbus(property, name = "PerformanceInhibited")]
    fn performance_inhibited(&self) -> String {
        String::new()
    }

    #[zbus(property, name = "PerformanceDegraded")]
    fn performance_degraded(&self) -> String {
        if self.sched.snapshot().thermal_throttled {
            "high-operating-temperature".into()
        } else {
            String::new()
        }
    }

    #[zbus(property, name = "Profiles")]
    fn profiles(&self) -> Vec<HashMap<String, OwnedValue>> {
        build_profiles_variant()
    }

    #[zbus(property, name = "Actions")]
    fn actions(&self) -> Vec<String> {
        Vec::new()
    }

    #[zbus(property, name = "ActiveProfileHolds")]
    fn active_profile_holds(&self) -> Vec<HashMap<String, OwnedValue>> {
        build_holds_variant(&self.sched.snapshot().holds)
    }

    #[zbus(property, name = "Version")]
    fn version(&self) -> String {
        "0.30".into()
    }
}

pub fn set_persist_callback_and_attach(
    sched: &Arc<SchedController>,
    cb: impl Fn(PowerProfile) + Send + Sync + 'static,
) {
    let mut guard = lock_unpoison(&PERSIST_HOOK);
    *guard = Some(Arc::new(cb));
    let _ = sched;
}

type PersistHookFn = Arc<dyn Fn(PowerProfile) + Send + Sync>;
static PERSIST_HOOK: Mutex<Option<PersistHookFn>> = Mutex::new(None);

fn invoke_persist_hook(p: PowerProfile) {
    if let Some(cb) = lock_unpoison(&PERSIST_HOOK).clone() {
        cb(p);
    }
}

/// Standard `org.freedesktop.UPower.PowerProfiles` + legacy `net.hadess.PowerProfiles` D-Bus server
/// running directly on `tb520fu-tuned`'s unified Tokio runtime with automatic reconnect on D-Bus drop.
pub async fn run_power_profiles_dbus_task(
    shutdown: Arc<AtomicBool>,
    sched: Arc<SchedController>,
    wake: Arc<Notify>,
) {
    let (tx, mut rx) = mpsc::channel::<DbusEvent>(64);
    *lock_unpoison(&sched.dbus_tx) = Some(tx);

    let mut backoff_s: u64 = 2;
    while !shutdown.load(Ordering::Relaxed) {
        let conn = match zbus::Connection::system().await {
            Ok(c) => {
                backoff_s = 2;
                c
            }
            Err(e) => {
                eprintln!(
                    "tb520fu-tuned[ppd]: system D-Bus connect failed ({e}), retrying in {backoff_s}s"
                );
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(backoff_s)) => {}
                    _ = wake.notified() => {}
                }
                backoff_s = (backoff_s * 2).min(30);
                continue;
            }
        };

        let persist_cb: Arc<dyn Fn(PowerProfile) + Send + Sync> = Arc::new(invoke_persist_hook);
        let upower_iface = UPowerProfilesIface {
            sched: sched.clone(),
            persist_cb: persist_cb.clone(),
        };
        let legacy_iface = LegacyPowerProfilesIface {
            sched: sched.clone(),
            persist_cb,
        };

        let _ = conn
            .object_server()
            .at("/org/freedesktop/UPower/PowerProfiles", upower_iface)
            .await;
        let _ = conn
            .object_server()
            .at("/net/hadess/PowerProfiles", legacy_iface)
            .await;

        for bus_name in [
            "org.freedesktop.UPower.PowerProfiles",
            "net.hadess.PowerProfiles",
        ] {
            if let Err(e) = conn.request_name(bus_name).await {
                eprintln!("tb520fu-tuned[ppd]: D-Bus request_name({bus_name}) warning: {e}");
            }
        }

        // Monitor NameOwnerChanged on the same task so bus drop triggers clean reconnect!
        let mut name_stream = zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .sender("org.freedesktop.DBus")
            .and_then(|b| b.interface("org.freedesktop.DBus"))
            .and_then(|b| b.member("NameOwnerChanged"))
            .map(|b| b.build())
            .ok();
        let mut msg_stream = match name_stream.take() {
            Some(rule) => zbus::MessageStream::for_match_rule(rule, &conn, Some(16))
                .await
                .ok(),
            None => None,
        };

        while !shutdown.load(Ordering::Relaxed) {
            let next_name = async {
                match msg_stream.as_mut() {
                    Some(s) => {
                        std::future::poll_fn(|cx| {
                            zbus::export::futures_core::Stream::poll_next(
                                std::pin::Pin::new(&mut *s),
                                cx,
                            )
                        })
                        .await
                    }
                    None => std::future::pending().await,
                }
            };

            tokio::select! {
                _ = wake.notified() => {
                    if shutdown.load(Ordering::Relaxed) {
                        break;
                    }
                }
                maybe_item = next_name => {
                    match maybe_item {
                        Some(Ok(msg)) => {
                            if let Ok((name, old_owner, new_owner)) =
                                msg.body().deserialize::<(String, String, String)>()
                            {
                                if name.starts_with(':') && !old_owner.is_empty() && new_owner.is_empty() {
                                    sched.release_holds_for_owner(&name);
                                }
                            }
                        }
                        Some(Err(_)) => {}
                        None => {
                            eprintln!("tb520fu-tuned[ppd]: system D-Bus stream closed, reconnecting...");
                            break;
                        }
                    }
                }
                maybe_ev = rx.recv() => {
                    let Some(ev) = maybe_ev else {
                        return;
                    };
                    match ev {
                        DbusEvent::PropsChanged => {
                            let snap = sched.snapshot();
                            let active_str = snap.effective_profile.as_str();
                            let degraded_str = if snap.thermal_throttled {
                                "high-operating-temperature"
                            } else {
                                ""
                            };
                            let holds_val = OwnedValue::try_from(Value::from(build_holds_variant(
                                &snap.holds,
                            )))
                            .ok();

                            for (path, iface) in [
                                (
                                    "/org/freedesktop/UPower/PowerProfiles",
                                    "org.freedesktop.UPower.PowerProfiles",
                                ),
                                ("/net/hadess/PowerProfiles", "net.hadess.PowerProfiles"),
                            ] {
                                let mut changed: HashMap<&str, Value<'_>> = HashMap::new();
                                changed.insert("ActiveProfile", Value::from(active_str));
                                changed.insert("PerformanceDegraded", Value::from(degraded_str));
                                if iface == "org.freedesktop.UPower.PowerProfiles" {
                                    changed.insert("BatteryAware", Value::from(snap.battery_aware));
                                }
                                if let Some(ref hv) = holds_val {
                                    if let Ok(cl) = hv.try_clone() {
                                        changed.insert("ActiveProfileHolds", Value::from(cl));
                                    }
                                }
                                let _ = conn
                                    .emit_signal(
                                        None::<&str>,
                                        path,
                                        "org.freedesktop.DBus.Properties",
                                        "PropertiesChanged",
                                        &(iface, changed, Vec::<&str>::new()),
                                    )
                                    .await;
                            }
                        }
                        DbusEvent::HoldReleased(cookie) => {
                            for (path, iface) in [
                                (
                                    "/org/freedesktop/UPower/PowerProfiles",
                                    "org.freedesktop.UPower.PowerProfiles",
                                ),
                                ("/net/hadess/PowerProfiles", "net.hadess.PowerProfiles"),
                            ] {
                                let _ = conn
                                    .emit_signal(
                                        None::<&str>,
                                        path,
                                        iface,
                                        "ProfileReleased",
                                        &(cookie,),
                                    )
                                    .await;
                            }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minmax_write_order_prevents_einval() {
        // Raising min (960_000) above old max (800_000) must raise max first!
        assert_eq!(
            safe_minmax_write_order(800_000, 960_000),
            WriteOrder::MaxThenMin
        );
        // Lowering max (2_246_400) when new_min (499_200) <= cur_max (3_148_800) writes min first!
        assert_eq!(
            safe_minmax_write_order(3_148_800, 499_200),
            WriteOrder::MinThenMax
        );
    }

    #[test]
    fn thermal_hysteresis_avoids_chatter() {
        assert_eq!(evaluate_thermal_level(ThermalLevel::Nominal, Some(41.9), false), ThermalLevel::Nominal);
        assert_eq!(evaluate_thermal_level(ThermalLevel::Nominal, Some(42.0), false), ThermalLevel::Warm);
        assert_eq!(evaluate_thermal_level(ThermalLevel::Warm, Some(43.4), false), ThermalLevel::Warm);
        // Trips to Throttled at 43.5°C or hardware cooling cur_state > 0
        assert_eq!(evaluate_thermal_level(ThermalLevel::Warm, Some(43.5), false), ThermalLevel::Throttled);
        assert_eq!(evaluate_thermal_level(ThermalLevel::Nominal, Some(39.0), true), ThermalLevel::Throttled);
        // Stays Throttled at 43.0°C until dropping to <= 42.5°C (steps down to Warm, then <= 41.2°C to Nominal)
        assert_eq!(evaluate_thermal_level(ThermalLevel::Throttled, Some(43.0), false), ThermalLevel::Throttled);
        assert_eq!(evaluate_thermal_level(ThermalLevel::Throttled, Some(42.5), false), ThermalLevel::Warm);
        assert_eq!(evaluate_thermal_level(ThermalLevel::Warm, Some(41.2), false), ThermalLevel::Nominal);
    }

    #[test]
    fn h04_04_ntc_window_fallback_fault_latch_and_invalid_extremes() {
        let base = std::env::temp_dir().join(format!(
            "tb520fu-h04-04-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&base).unwrap();
        let chassis = base.join("quiet");
        let fallback = base.join("skin_msm");
        let cpu = base.join("cpu");
        let cooling = base.join("cooling");
        fs::write(&chassis, "-40000\n").unwrap();
        fs::write(&fallback, "46000\n").unwrap();
        fs::write(&cpu, "48000\n").unwrap();
        fs::write(&cooling, "0\n").unwrap();
        let paths = ThermalPaths {
            chassis_temps: vec![chassis.clone()],
            board_fallback: Some(fallback.clone()),
            cpu_temps: vec![cpu.clone()],
            cooling_states: vec![cooling.clone()],
        };
        // `-40_000` open-circuit value is rejected and must not block the 46°C fallback.
        assert_eq!(paths.sample(), (Some(46_000), Some(48_000), false));
        // A valid chassis temperature wins over the fallback.
        fs::write(&chassis, "45500\n").unwrap();
        assert_eq!(paths.sample(), (Some(45_500), Some(48_000), false));
        // Overflow/short/out-of-window values are rejected rather than locking throttle on.
        fs::write(&chassis, "9223372036854775807\n").unwrap();
        fs::write(&fallback, "120001\n").unwrap();
        fs::write(&cpu, "-20001\n").unwrap();
        assert_eq!(paths.sample(), (None, None, false));
        // Inclusive valid window boundaries are accepted.
        fs::write(&chassis, "-20000\n").unwrap();
        assert_eq!(paths.sample(), (Some(-20_000), Some(-20_000), false));
        fs::write(&chassis, "120000\n").unwrap();
        assert_eq!(paths.sample(), (Some(120_000), Some(120_000), false));
        // Hardware cooling cur_state is still observed even when all NTCs are invalid.
        fs::write(&cooling, "1\n").unwrap();
        assert!(paths.sample().2);

        // All-skin-NTC failure (`None`) preserves the previous thermal level latch; OOB values are
        // rejected by the sampler and active cooling still forces `Throttled`.
        assert_eq!(evaluate_thermal_level(ThermalLevel::Nominal, None, false), ThermalLevel::Nominal);
        assert_eq!(evaluate_thermal_level(ThermalLevel::Throttled, None, false), ThermalLevel::Throttled);
        assert_eq!(evaluate_thermal_level(ThermalLevel::Nominal, None, true), ThermalLevel::Throttled);
        assert_eq!(evaluate_thermal_level(ThermalLevel::Nominal, Some(43.5), false), ThermalLevel::Throttled);
        assert_eq!(evaluate_thermal_level(ThermalLevel::Throttled, Some(41.0), false), ThermalLevel::Nominal);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn hold_profile_precedence_and_explicit_override() {
        let mut st = InnerState {
            base_profile: PowerProfile::Balanced,
            battery_aware: true,
            holds: Vec::new(),
            next_cookie: 1,
            pulse_until: None,
            media_active: false,
            waydroid_active: false,
            charge_limit: 90,
            gpu_bounds_hz: DEFAULT_GPU_BOUNDS_HZ,
            skin_mc: 36_000,
            cpu_mc: 40_000,
            sac_skin: Sac305ThermalFilter::default(),
            thermal_level: ThermalLevel::Nominal,
            eas_enabled: true,
            uclamp_enabled: true,
            bypass_active: true,
            dirty_hw: false,
        };
        assert_eq!(st.effective_profile(), PowerProfile::Balanced);

        st.holds.push(ProfileHold {
            cookie: 1,
            profile: PowerProfile::PowerSaver,
            reason: "bg".into(),
            application_id: "app1".into(),
            owner: Some(":1.42".into()),
        });
        assert_eq!(st.effective_profile(), PowerProfile::PowerSaver);

        // `performance` hold wins over `power-saver` hold (e.g. `powerprofilesctl launch cargo build`)
        st.holds.push(ProfileHold {
            cookie: 2,
            profile: PowerProfile::Performance,
            reason: "Running cargo".into(),
            application_id: "cargo".into(),
            owner: Some(":1.99".into()),
        });
        assert_eq!(st.effective_profile(), PowerProfile::Performance);

        // Performance unlocks big-core max frequencies (3.30 GHz X4) while keeping A520 at 1.34 GHz sweet spot
        let perf = policy(
            PowerProfile::Performance,
            ThermalLevel::Nominal,
            PhysicalPosture::LaptopDocked,
            false,
            DEFAULT_GPU_BOUNDS_HZ,
        );
        assert_eq!(perf.clusters[0].max_khz, 1_344_000);
        assert_eq!(perf.clusters[1].max_khz, 3_148_800);
        assert_eq!(perf.clusters[3].max_khz, 3_302_400);
        assert_eq!(perf.rt_uclamp_min_default, 256);

        // Balanced locks A520 at 1.34 GHz sweet spot and trims X4 ash zone at 3.11 GHz
        let bal = policy(
            PowerProfile::Balanced,
            ThermalLevel::Nominal,
            PhysicalPosture::LaptopDocked,
            false,
            DEFAULT_GPU_BOUNDS_HZ,
        );
        assert_eq!(bal.clusters[0].max_khz, 1_344_000);
        assert_eq!(bal.clusters[1].max_khz, 2_956_800);
        assert_eq!(bal.clusters[2].max_khz, 2_956_800);
        assert_eq!(bal.clusters[2].rate_limit_us, 1_000);
        assert_eq!(bal.clusters[3].max_khz, 3_110_400);
        assert_eq!(bal.rt_uclamp_min_default, 0);
        assert_eq!(bal.l0_uclamp_min_pct, "0.00");
        assert_eq!(bal.waydroid_bg_uclamp_max_pct, "10.00");
        assert_eq!(bal.waydroid_fg_uclamp_min_pct, "15.00");

        // PowerSaver clamps A520 at 1.34 GHz (below DDR vote step)
        let ps = policy(
            PowerProfile::PowerSaver,
            ThermalLevel::Nominal,
            PhysicalPosture::LaptopDocked,
            false,
            DEFAULT_GPU_BOUNDS_HZ,
        );
        assert_eq!(ps.clusters[0].max_khz, 1_344_000);
        assert_eq!(ps.clusters[1].max_khz, 2_323_200);
        assert_eq!(ps.clusters[2].max_khz, 2_438_400);
        assert_eq!(ps.clusters[3].max_khz, 2_169_600);
        assert_eq!(ps.rt_uclamp_min_default, 0);
    }

    #[test]
    fn waydroid_cage_policy_pulse_idle_bg_and_screen_off() {
        let bal = policy(
            PowerProfile::Balanced,
            ThermalLevel::Nominal,
            PhysicalPosture::LaptopDocked,
            false,
            DEFAULT_GPU_BOUNDS_HZ,
        );

        // Focused + touch pulse: full boost onto 2-7, uncapped uclamp.max
        let fg_pulse = compute_waydroid_cage_policy(&bal, true, true, true, false, false);
        assert_eq!(fg_pulse.weight, 100);
        assert_eq!(fg_pulse.uclamp_min, "15.00");
        assert_eq!(fg_pulse.uclamp_max, "max");

        // Focused + recently active (<15s): drop uclamp.min to 0 while keeping uclamp.max uncapped
        let fg_recent = compute_waydroid_cage_policy(&bal, true, true, false, false, false);
        assert_eq!(fg_recent.weight, 100);
        assert_eq!(fg_recent.uclamp_min, "0.00");
        assert_eq!(fg_recent.uclamp_max, "max");

        // Focused + static idle (>=45s, no media): cap uclamp.max at 78% to stay off X4 (cap=1024)
        // while preserving full Cortex-A720 Gold headroom (cap=752..801)
        let fg_idle = compute_waydroid_cage_policy(&bal, true, true, false, false, true);
        assert_eq!(fg_idle.weight, 100);
        assert_eq!(fg_idle.uclamp_min, "0.00");
        assert_eq!(fg_idle.uclamp_max, "78.00");

        // Focused + media active even when input-idle: keep uncapped for smooth playback
        let fg_media = compute_waydroid_cage_policy(&bal, true, true, false, true, true);
        assert_eq!(fg_media.uclamp_max, "max");

        // Unfocused background (no media): herd onto 0-1 via uclamp.max <= 10%
        let bg = compute_waydroid_cage_policy(&bal, true, false, false, false, false);
        assert_eq!(bg.weight, bal.waydroid_bg_weight);
        assert_eq!(bg.uclamp_min, "0.00");
        assert_eq!(bg.uclamp_max, "10.00");

        // Unfocused background + media: relaxed uclamp.max for audio playback
        let bg_media = compute_waydroid_cage_policy(&bal, true, false, false, true, false);
        assert_eq!(bg_media.uclamp_max, "20.00");

        // Screen off: low weight + herded onto 0-1
        let off = compute_waydroid_cage_policy(&bal, false, true, false, false, false);
        assert_eq!(off.weight, 5);
        assert_eq!(off.uclamp_max, "10.00");

        let off_media = compute_waydroid_cage_policy(&bal, false, false, false, true, false);
        assert_eq!(off_media.uclamp_max, "15.00");
    }

    #[test]
    fn two_island_cgroup_unit_classification() {
        assert!(is_session_slice_desktop_unit("niri.service"));
        assert!(!is_session_slice_desktop_unit("pipewire.service"));
        assert!(!is_session_slice_desktop_unit("pipewire-pulse.service"));
        assert!(is_session_slice_desktop_unit("filter-chain.service"));
        assert!(is_session_slice_desktop_unit("tb520fu-shell.service"));
        assert!(is_session_slice_desktop_unit("tb520fu-asr.service"));
        assert!(!is_session_slice_desktop_unit("wireplumber.service"));
        assert!(!is_session_slice_desktop_unit("xdg-desktop-portal.service"));
        assert!(!is_session_slice_desktop_unit("gvfs-daemon.service"));

        assert!(!is_app_slice_housekeeping_unit("app-com.google.Chrome-6207.scope"));
        assert!(!is_app_slice_housekeeping_unit("foot-server.service"));
        assert!(is_app_slice_housekeeping_unit("dconf.service"));
        assert!(is_app_slice_housekeeping_unit("gnome-keyring-daemon.service"));
        assert!(is_app_slice_housekeeping_unit("tb520fu-clipd.service"));
        assert!(is_app_slice_housekeeping_unit("tb520fu-kdeconnect.service"));
        assert!(is_app_slice_housekeeping_unit("waydroid-zui.service"));
        assert!(is_app_slice_housekeeping_unit("lan-mouse.service"));
        assert!(is_app_slice_housekeeping_unit(
            "app-org.gnome.Evolution\\x2dalarm\\x2dnotify@autostart.service"
        ));
        assert_eq!(app_slice_unit_cpus("tb520fu-zui-wm.service", false), "0-1");
        assert_eq!(app_slice_unit_cpus("tb520fu-zui-wm.service", true), "2-7");
        assert_eq!(app_slice_unit_cpus("tb520fu-clipd.service", true), "0-1");
        assert_eq!(app_slice_unit_cpus("foot-server.service", false), "2-7");
        assert_eq!(app_slice_unit_cpus("tb520fu-asr.service", false), "2-7");
    }

    #[test]
    fn gpu_and_gold_plus_pulse_and_media_bounds() {
        let custom_opp = "155000000 231000000 310000000 366000000 422000000 500000000 629000000 834000000 903000000\n";
        let bounds = parse_gpu_freq_bounds(custom_opp).unwrap();
        assert_eq!(bounds, (155_000_000, 903_000_000));

        let bal = policy(
            PowerProfile::Balanced,
            ThermalLevel::Nominal,
            PhysicalPosture::LaptopDocked,
            false,
            bounds,
        );
        assert_eq!(bal.gpu_min_hz, 155_000_000);
        assert_eq!(bal.gpu_max_hz, 834_000_000);
        // Idle desktop: 155 MHz GPU + 499 MHz Gold/Gold+
        assert_eq!(compute_effective_gpu_min_hz(&bal, false, false, 30), 155_000_000);
        assert_eq!(
            compute_effective_policy_min_khz(&bal.clusters[1], &bal, false, false),
            499_200
        );
        assert_eq!(
            compute_effective_policy_min_khz(&bal.clusters[2], &bal, false, false),
            499_200
        );

        // Video playback (`media_boost = true`): 310 MHz GPU at <=60 Hz, 366 MHz at 120 Hz;
        // 3-core Gold stays free at 499 MHz while 2-core Gold+ rests at 844.8 MHz sweet spot.
        assert_eq!(compute_effective_gpu_min_hz(&bal, false, true, 60), 310_000_000);
        assert_eq!(compute_effective_gpu_min_hz(&bal, false, true, 120), 366_000_000);
        assert_eq!(
            compute_effective_policy_min_khz(&bal.clusters[1], &bal, false, true),
            499_200
        );
        assert_eq!(
            compute_effective_policy_min_khz(&bal.clusters[2], &bal, false, true),
            844_800
        );

        // Touch pulse during video (`pulsing = true, media_boost = true`): boosts higher, and
        // when touch ends (`pulsing = false, media_boost = true`), returns cleanly to media floor.
        assert_eq!(compute_effective_gpu_min_hz(&bal, true, true, 120), 500_000_000);
        assert_eq!(
            compute_effective_policy_min_khz(&bal.clusters[2], &bal, true, true),
            1_190_400
        );
        assert_eq!(compute_effective_gpu_min_hz(&bal, false, true, 60), 310_000_000);

        let perf = policy(
            PowerProfile::Performance,
            ThermalLevel::Nominal,
            PhysicalPosture::LaptopDocked,
            false,
            bounds,
        );
        assert_eq!(perf.gpu_max_hz, 903_000_000);

        let ps = policy(
            PowerProfile::PowerSaver,
            ThermalLevel::Nominal,
            PhysicalPosture::LaptopDocked,
            false,
            bounds,
        );
        assert_eq!(ps.gpu_min_hz, 155_000_000);
        assert_eq!(ps.gpu_max_hz, 578_000_000);
        assert_eq!(compute_effective_gpu_min_hz(&ps, false, true, 60), 310_000_000);
    }

    #[test]
    fn dynamic_refresh_governor_and_input_filter() {
        // Active input (<15s) or undocked pen or Performance -> 120 Hz
        assert_eq!(
            compute_target_refresh_hz(PowerProfile::Balanced, false, 400, false, 0.0, 10.0, 30),
            120
        );
        assert_eq!(
            compute_target_refresh_hz(PowerProfile::Balanced, true, 9_000, false, 0.0, 5.0, 30),
            120
        );
        assert_eq!(
            compute_target_refresh_hz(PowerProfile::Performance, false, 9_000, false, 0.0, 5.0, 30),
            120
        );
        // Non-VPU webpage/bookshelf animations (even >=85..400 gpu-irq/s) after 15 s without input
        // MUST drop to 30 Hz instead of trapping DSI-1 at 120 Hz forever!
        assert_eq!(
            compute_target_refresh_hz(PowerProfile::Balanced, false, 20_000, false, 0.0, 120.0, 120),
            30
        );
        assert_eq!(
            compute_target_refresh_hz(PowerProfile::Balanced, false, 20_000, false, 0.0, 56.0, 120),
            30
        );
        // Static idle within the 15 s window stays 120 Hz (no 30 Hz cold start)
        assert_eq!(
            compute_target_refresh_hz(PowerProfile::Balanced, false, 3_000, false, 0.0, 12.0, 30),
            120
        );
        assert_eq!(
            compute_target_refresh_hz(PowerProfile::Balanced, false, 5_000, false, 0.0, 12.0, 30),
            120
        );
        // Pure static idle >= 15 s (no input, no video, no animation) -> 30 Hz
        assert_eq!(
            compute_target_refresh_hz(PowerProfile::Balanced, false, 15_000, false, 0.0, 12.0, 30),
            30
        );
        assert_eq!(
            compute_target_refresh_hz(PowerProfile::Balanced, false, 20_000, false, 0.0, 0.0, 30),
            30
        );

        // --- Hardware-video frame-rate tiering (dmabuf-wayland, 2026-11-21) ---
        // ANTI-SHORT-CIRCUIT: 1x 4K60 (iris 120/s = 60fps) must drop to 60 Hz even though
        // gpu_irq is 300/s (>=45). The iris_video branch returns early, never reaching the
        // gpu_irq>=45 clause that would otherwise pin 120 Hz forever.
        assert_eq!(
            compute_target_refresh_hz(PowerProfile::Balanced, false, 4_000, true, 120.0, 300.0, 120),
            60
        );
        // 1x 60fps already at 60 Hz stays 60 Hz (rising edge needs >=140).
        assert_eq!(
            compute_target_refresh_hz(PowerProfile::Balanced, false, 4_000, true, 120.0, 300.0, 60),
            60
        );
        // 2x 4K60 (iris 240/s = 120fps) rises to and holds 120 Hz (full-rate constraint).
        assert_eq!(
            compute_target_refresh_hz(PowerProfile::Balanced, false, 4_000, true, 240.0, 300.0, 60),
            120
        );
        assert_eq!(
            compute_target_refresh_hz(PowerProfile::Balanced, false, 4_000, true, 240.0, 300.0, 120),
            120
        );
        // 1.5x 60fps (90fps, iris 180/s) -> 120 Hz.
        assert_eq!(
            compute_target_refresh_hz(PowerProfile::Balanced, false, 4_000, true, 180.0, 300.0, 60),
            120
        );
        // 24fps film (iris 48/s) lands on 60 Hz, NOT 30 Hz (avoids 2:1:1:1 judder).
        assert_eq!(
            compute_target_refresh_hz(PowerProfile::Balanced, false, 4_000, true, 48.0, 200.0, 120),
            60
        );
        // Touch-hold: input within 3 s of video keeps full 120 Hz while scrubbing.
        assert_eq!(
            compute_target_refresh_hz(PowerProfile::Balanced, false, 1_000, true, 120.0, 300.0, 60),
            120
        );
        // Hysteresis dead band (130-140 iris/s): cur_hz breaks the tie, no flapping.
        assert_eq!(
            compute_target_refresh_hz(PowerProfile::Balanced, false, 4_000, true, 135.0, 300.0, 120),
            120
        );
        assert_eq!(
            compute_target_refresh_hz(PowerProfile::Balanced, false, 4_000, true, 135.0, 300.0, 60),
            60
        );
        // Performance / pen override video tiering -> always 120 Hz.
        assert_eq!(
            compute_target_refresh_hz(PowerProfile::Performance, false, 4_000, true, 120.0, 300.0, 60),
            120
        );
        assert_eq!(
            compute_target_refresh_hz(PowerProfile::Balanced, true, 4_000, true, 120.0, 300.0, 60),
            120
        );

        assert!(is_interactive_input_device(
            "NVTCapacitiveTouchScreen",
            "661800000000000",
            "0"
        ));
        assert!(is_interactive_input_device(
            "Lenovo Keyboard Pack For Yoga Tab",
            "0",
            "0"
        ));
        assert!(is_interactive_input_device(
            "Lenovo Tab Pen Pro Mouse",
            "0",
            "903"
        ));
        assert!(!is_interactive_input_device("hall-keys", "0", "0"));
        assert!(!is_interactive_input_device(
            "Lenovo Keyboard Pack For Yoga Tab Lid",
            "0",
            "0"
        ));
        assert!(!is_interactive_input_device(
            "Lenovo-YogaPadPro-TB520FU Headset Jack",
            "0",
            "0"
        ));
    }

    #[test]
    fn media_irq_parser_and_holdoff_hysteresis() {
        let sample = "\
 172:     445262          0          0          0          0          0          0          0  msm_mdss                   0 Edge      msm
 226:      31217         10          0          0          0          0          0          0  GICv3                    206 Level     iris
 261:    1012897         23          0          0          0          0          0          0  GICv3                    332 Level     gpu-irq
";
        assert_eq!(
            parse_media_irq_totals(sample),
            (Some(31227), Some(1012920))
        );
        assert!(!is_media_irq_rate_active(0.0, 22.0));
        assert!(is_media_irq_rate_active(24.0, 90.0));
        assert!(!is_media_irq_rate_active(0.0, 320.0));

        let mut ticks = 0;
        ticks = advance_media_hold_ticks(ticks, true);
        assert_eq!(ticks, 2);
        ticks = advance_media_hold_ticks(ticks, false);
        assert_eq!(ticks, 1);
        ticks = advance_media_hold_ticks(ticks, false);
        assert_eq!(ticks, 0);
    }

    #[test]
    fn g7_release_profile_enforces_owner_and_bounds_holds_and_dbus_queue() {
        let (tx, mut rx) = mpsc::channel::<DbusEvent>(64);
        let ctrl = SchedController {
            inner: Mutex::new(InnerState {
                base_profile: PowerProfile::Balanced,
                battery_aware: true,
                holds: Vec::new(),
                next_cookie: 1,
                pulse_until: None,
                media_active: false,
                waydroid_active: false,
                charge_limit: 90,
                gpu_bounds_hz: DEFAULT_GPU_BOUNDS_HZ,
                skin_mc: 36_000,
                cpu_mc: 40_000,
                sac_skin: Sac305ThermalFilter::default(),
                thermal_level: ThermalLevel::Nominal,
                eas_enabled: true,
                uclamp_enabled: true,
                bypass_active: true,
                dirty_hw: false,
            }),
            cvar: Condvar::new(),
            dbus_tx: Mutex::new(Some(tx)),
            last_input_ms: AtomicU64::new(0),
            last_pulse_ms: AtomicU64::new(0),
            applied_refresh_hz: AtomicU32::new(120),
            high_refresh: AtomicBool::new(true),
            refresh_lock: Mutex::new(()),
            pen: Arc::new(PenTelemetry::default()),
            stylus: Arc::new(StylusInputState::default()),
            telem_hz_flips: AtomicU32::new(0),
            telem_pulses: AtomicU32::new(0),
            telem_cg_reapplies: AtomicU32::new(0),
            pending_sleep_ev: AtomicU8::new(0),
        };

        let cookie_victim = ctrl.hold_profile(
            PowerProfile::Performance,
            "game-session".into(),
            "org.example.VictimApp".into(),
            Some(":1.42".into()),
        );
        assert_ne!(cookie_victim, 0);
        assert_eq!(ctrl.snapshot().effective_profile, PowerProfile::Performance);

        // Unrelated D-Bus peer cannot release `:1.42`'s hold.
        assert!(!ctrl.release_profile(cookie_victim, Some(":1.99")));
        assert_eq!(ctrl.snapshot().effective_profile, PowerProfile::Performance);

        // Original owner releases cleanly.
        assert!(ctrl.release_profile(cookie_victim, Some(":1.42")));
        assert_eq!(ctrl.snapshot().effective_profile, PowerProfile::Balanced);

        // Per-owner cap (8) & string truncation (<= 256 bytes) & bounded channel (<= 64).
        let big = "X".repeat(4096);
        let mut accepted = 0;
        for _ in 0..16 {
            if ctrl.hold_profile(
                PowerProfile::PowerSaver,
                big.clone(),
                big.clone(),
                Some(":1.99".into()),
            ) != 0
            {
                accepted += 1;
            }
        }
        assert_eq!(accepted, 8);
        let snap = ctrl.snapshot();
        assert_eq!(snap.holds.len(), 8);
        assert!(snap.holds[0].reason.len() <= 256);
        assert!(snap.holds[0].application_id.len() <= 256);

        let mut queued = 0usize;
        while rx.try_recv().is_ok() {
            queued += 1;
        }
        assert!(queued <= 64);
    }

    #[test]
    fn g31_power_profile_parse_strict_and_lossy_variants() {
        assert_eq!(PowerProfile::parse_strict("power-saver"), Some(PowerProfile::PowerSaver));
        assert_eq!(PowerProfile::parse_strict(" powersave\n"), Some(PowerProfile::PowerSaver));
        assert_eq!(PowerProfile::parse_strict("balanced"), Some(PowerProfile::Balanced));
        assert_eq!(PowerProfile::parse_strict("performance"), Some(PowerProfile::Performance));
        assert_eq!(PowerProfile::parse_strict("turbo"), None);
        assert_eq!(PowerProfile::from_str_lossy("unknown"), PowerProfile::Balanced);
    }

    #[test]
    fn g31_tuning_table_invariants_and_custom_gpu_opp_bounds() {
        let custom_gpu = (155_000_000, 903_000_000);
        let ps = policy(
            PowerProfile::PowerSaver,
            ThermalLevel::Nominal,
            PhysicalPosture::LaptopDocked,
            false,
            custom_gpu,
        );
        let bal = policy(
            PowerProfile::Balanced,
            ThermalLevel::Nominal,
            PhysicalPosture::LaptopDocked,
            false,
            custom_gpu,
        );
        let perf_bat = policy(
            PowerProfile::Performance,
            ThermalLevel::Nominal,
            PhysicalPosture::LaptopDocked,
            false,
            custom_gpu,
        );
        let perf_byp = policy(
            PowerProfile::Performance,
            ThermalLevel::Nominal,
            PhysicalPosture::LaptopDocked,
            true,
            custom_gpu,
        );

        assert_eq!(ps.rt_uclamp_min_default, 0);
        assert_eq!(bal.rt_uclamp_min_default, 0);
        assert_eq!(perf_bat.rt_uclamp_min_default, 256);
        for t in [&ps, &bal, &perf_bat, &perf_byp] {
            assert_eq!(t.clusters[0].max_khz, 1_344_000);
            assert!(t.gpu_min_hz >= custom_gpu.0 && t.gpu_max_hz <= custom_gpu.1);
        }
        assert_eq!(perf_byp.gpu_max_hz, 903_000_000);
        assert!(perf_byp.clusters[3].min_khz > perf_bat.clusters[3].min_khz);
    }

    #[test]
    fn g31_parse_gpu_freq_bounds_handles_unsorted_zero_and_empty() {
        assert_eq!(
            parse_gpu_freq_bounds(" 500000000 0 155000000 903000000 bad "),
            Some((155_000_000, 903_000_000))
        );
        assert_eq!(parse_gpu_freq_bounds("0 0   \n"), None);
        assert_eq!(parse_gpu_freq_bounds("not_a_number"), None);
    }

    #[test]
    fn g31_parse_media_irq_totals_handles_multicore_and_malformed_lines() {
        let sample = "\
           CPU0       CPU1       CPU2       CPU3
112:         10         20          5          0  GICv3  192 Level     iris
145:        100        200        300        400  GICv3  221 Level     gpu-irq
199:          1          2          3          4  GICv3   99 Level     other-irq
bad_line_without_colon iris
201:       oops  GICv3  11 Level  iris
";
        assert_eq!(parse_media_irq_totals(sample), (Some(35), Some(1000)));
        assert_eq!(parse_media_irq_totals(""), (None, None));
    }

    #[test]
    fn g31_media_holdoff_ticks_rearm_and_saturating_decay() {
        let t = advance_media_hold_ticks(0, true);
        assert_eq!(t, 2);
        let t = advance_media_hold_ticks(t, false);
        assert_eq!(t, 1);
        let t = advance_media_hold_ticks(t, false);
        assert_eq!(t, 0);
        assert_eq!(advance_media_hold_ticks(0, false), 0);
        assert!(is_media_irq_rate_active(18.0, 0.0));
        assert!(!is_media_irq_rate_active(0.0, 240.0));
        assert!(!is_media_irq_rate_active(17.9, 500.0));
    }

    #[test]
    fn g31_refresh_governor_video_deadband_and_scrub_hold() {
        // Touch scrubbing within 3s holds 120 Hz even on 30fps video
        assert_eq!(
            compute_target_refresh_hz(PowerProfile::Balanced, false, 2_999, true, 60.0, 300.0, 60),
            120
        );
        // Settled 60fps video (120 iris IRQ/s < 130) steps down 120 -> 60 Hz despite high gpu-irq
        assert_eq!(
            compute_target_refresh_hz(PowerProfile::Balanced, false, 4_000, true, 120.0, 350.0, 120),
            60
        );
        // Deadband 130..140 preserves current refresh rate without flapping
        assert_eq!(
            compute_target_refresh_hz(PowerProfile::Balanced, false, 4_000, true, 135.0, 200.0, 120),
            120
        );
        assert_eq!(
            compute_target_refresh_hz(PowerProfile::Balanced, false, 4_000, true, 135.0, 200.0, 60),
            60
        );
        // Rising edge >= 140 promotes 60 -> 120 Hz (e.g. 2x 60fps playback)
        assert_eq!(
            compute_target_refresh_hz(PowerProfile::Balanced, false, 4_000, true, 140.0, 200.0, 60),
            120
        );
    }

    #[test]
    fn g31_refresh_governor_desktop_idle_30hz_and_stylus_override() {
        assert_eq!(
            compute_target_refresh_hz(PowerProfile::Balanced, false, 15_000, false, 0.0, 56.0, 120),
            30
        );
        assert_eq!(
            compute_target_refresh_hz(PowerProfile::Balanced, false, 20_000, false, 0.0, 260.0, 120),
            30
        );
        assert_eq!(
            compute_target_refresh_hz(PowerProfile::Balanced, true, 60_000, false, 0.0, 0.0, 30),
            120
        );
        assert_eq!(
            compute_target_refresh_hz(PowerProfile::Performance, false, 60_000, true, 48.0, 0.0, 60),
            120
        );
    }

    #[test]
    fn g31_waydroid_zui_wm_island_tracks_focus_and_scopes() {
        assert_eq!(app_slice_unit_cpus("tb520fu-zui-wm.service", true), "2-7");
        assert_eq!(app_slice_unit_cpus("tb520fu-zui-wm.service", false), "0-1");
        assert_eq!(app_slice_unit_cpus("app-gnome-autostart.scope", true), "0-1");
        assert_eq!(app_slice_unit_cpus("app-org.mozilla.firefox-123.scope", false), "2-7");
        assert!(is_session_slice_desktop_unit("niri.service"));
        assert!(!is_session_slice_desktop_unit("wireplumber.service"));
    }

    #[test]
    fn g31_interactive_input_filter_rejects_passive_switches() {
        assert!(!is_interactive_input_device("hall-keys", "0", "0"));
        assert!(!is_interactive_input_device("pmic_pwrkey", "0", "0"));
        assert!(!is_interactive_input_device("Lenovo Yoga Tab Lid", "0", "0"));
        assert!(!is_interactive_input_device("gpio-keys", "0", "0"));
        assert!(is_interactive_input_device("NVT-ts", "260800000000003", "0"));
        assert!(is_interactive_input_device("Lenovo Keyboard Pack", "0", "0"));
    }

    #[test]
    fn g31_sched_controller_pen_active_and_base_profile_clears_holds() {
        let pen = Arc::new(PenTelemetry::default());
        let stylus = Arc::new(StylusInputState::default());
        let ctrl = SchedController {
            inner: Mutex::new(InnerState {
                base_profile: PowerProfile::Balanced,
                battery_aware: true,
                holds: Vec::new(),
                next_cookie: 1,
                pulse_until: None,
                media_active: false,
                waydroid_active: false,
                charge_limit: 90,
                gpu_bounds_hz: DEFAULT_GPU_BOUNDS_HZ,
                skin_mc: 35_000,
                cpu_mc: 38_000,
                sac_skin: Sac305ThermalFilter::default(),
                thermal_level: ThermalLevel::Nominal,
                eas_enabled: true,
                uclamp_enabled: true,
                bypass_active: false,
                dirty_hw: false,
            }),
            cvar: Condvar::new(),
            dbus_tx: Mutex::new(None),
            last_input_ms: AtomicU64::new(0),
            last_pulse_ms: AtomicU64::new(0),
            applied_refresh_hz: AtomicU32::new(120),
            high_refresh: AtomicBool::new(true),
            refresh_lock: Mutex::new(()),
            pen: pen.clone(),
            stylus: stylus.clone(),
            telem_hz_flips: AtomicU32::new(0),
            telem_pulses: AtomicU32::new(0),
            telem_cg_reapplies: AtomicU32::new(0),
            pending_sleep_ev: AtomicU8::new(0),
        };
        assert!(!ctrl.is_pen_active());
        pen.hall_ready.store(true, Ordering::Release);
        pen.docked.store(false, Ordering::Relaxed);
        assert!(ctrl.is_pen_active());
        pen.docked.store(true, Ordering::Relaxed);
        assert!(!ctrl.is_pen_active());
        stylus.hover.store(true, Ordering::Relaxed);
        assert!(ctrl.is_pen_active());

        let c1 = ctrl.hold_profile(PowerProfile::Performance, "compile".into(), "rustc".into(), Some(":1.5".into()));
        assert!(c1 > 0);
        assert_eq!(ctrl.snapshot().effective_profile, PowerProfile::Performance);
        ctrl.set_base_profile(PowerProfile::PowerSaver);
        let snap = ctrl.snapshot();
        assert!(snap.holds.is_empty());
        assert_eq!(snap.effective_profile, PowerProfile::PowerSaver);
    }

    #[test]
    fn waydroid_per_process_leaf_classifier_separates_top_app_from_push_and_parked() {
        // Backbone display/input/system daemons
        assert_eq!(
            classify_waydroid_leaf(-1000, "/system/bin/surfaceflinger"),
            WaydroidLeafTier::Backbone
        );
        assert_eq!(
            classify_waydroid_leaf(-900, "system_server"),
            WaydroidLeafTier::Backbone
        );
        assert_eq!(
            classify_waydroid_leaf(-800, "com.android.systemui"),
            WaydroidLeafTier::Backbone
        );
        assert_eq!(
            classify_waydroid_leaf(201, "com.tb520fu.bridgeime"),
            WaydroidLeafTier::Backbone
        );

        // Focused #1 TopApp vs #2 Side-by-Side Visible vs piggybacked :push subprocess
        assert_eq!(
            classify_waydroid_leaf(0, "com.qidian.QDReader"),
            WaydroidLeafTier::TopApp
        );
        assert_eq!(
            classify_waydroid_leaf(102, "com.dragon.read"),
            WaydroidLeafTier::SecondaryVisible
        );
        assert_eq!(
            classify_waydroid_leaf(102, "com.dragon.read:sandboxed_process0"),
            WaydroidLeafTier::SecondaryVisible
        );
        assert_eq!(
            classify_waydroid_leaf(102, "com.dragon.read:push"),
            WaydroidLeafTier::BackgroundCached
        );

        // Off-screen parked #3..#5 windows, GMS persistent services, and vendor -800 helpers -> A520
        assert_eq!(
            classify_waydroid_leaf(103, "com.android.purebilibili"),
            WaydroidLeafTier::PerceptibleBg
        );
        assert_eq!(
            classify_waydroid_leaf(100, "com.google.android.gms"),
            WaydroidLeafTier::PerceptibleBg
        );
        assert_eq!(
            classify_waydroid_leaf(-800, "com.zui.ai.assistant"),
            WaydroidLeafTier::PerceptibleBg
        );

        // Push daemons, adservices, and cached closed apps -> deep efficiency floor
        assert_eq!(
            classify_waydroid_leaf(100, "com.google.android.adservices.api"),
            WaydroidLeafTier::BackgroundCached
        );
        assert_eq!(
            classify_waydroid_leaf(905, "com.qidian.QDReader:pushcore"),
            WaydroidLeafTier::BackgroundCached
        );
        assert_eq!(
            classify_waydroid_leaf(915, "com.android.settings"),
            WaydroidLeafTier::BackgroundCached
        );
        // Vendor -1000 HAL daemons outside the interactive display/input/audio whitelist go to
        // PerceptibleBg (A520 `uclamp.max=12.00`), NOT Backbone (`uclamp.min=20.00`)!
        assert_eq!(
            classify_waydroid_leaf(-1000, "/vendor/bin/hw/vendor.qti.hardware.display.composer-service"),
            WaydroidLeafTier::Backbone
        );
        assert_eq!(
            classify_waydroid_leaf(-1000, "/vendor/bin/hw/android.hardware.biometrics.face@3.0-service.face"),
            WaydroidLeafTier::PerceptibleBg
        );
        assert_eq!(
            classify_waydroid_leaf(-1000, "/vendor/bin/hw/vendor.lenovo.hardware.hyperschedule-service"),
            WaydroidLeafTier::PerceptibleBg
        );
        assert_eq!(
            classify_waydroid_leaf(-1000, "/vendor/bin/hw/wpa_supplicant"),
            WaydroidLeafTier::PerceptibleBg
        );
    }

    #[test]
    fn static_gicv3_irq_routing_and_net_discharge_safety_net() {
        // PPIs (`arch_timer` hw=27) and `arch_mem_timer` (hw=38) stay untouched
        assert_eq!(target_static_irq_cpus("GICv3", Some(27), "arch_timer"), None);
        assert_eq!(target_static_irq_cpus("GICv3", Some(38), "arch_mem_timer"), None);
        // Chained SM8650 `mdss` (hw=115) & direct GPU/VPU/Touch SPIs -> A720 `2-6`
        assert_eq!(target_static_irq_cpus("GICv3", Some(115), "(null)"), Some("2-6"));
        assert_eq!(target_static_irq_cpus("GICv3", Some(332), "gpu-irq"), Some("2-6"));
        assert_eq!(target_static_irq_cpus("GICv3", Some(206), "iris"), Some("2-6"));
        assert_eq!(target_static_irq_cpus("GICv3", Some(389), "a90000.spi"), Some("2-6"));
        // DesignWare PCIe MSI (`ath12k` Wi-Fi) + USB + ADSP `ipcc_0` -> `1`
        assert_eq!(
            target_static_irq_cpus("DW-PCI-MSI-0000:01:00.0", Some(5), "ce2"),
            Some("1")
        );
        assert_eq!(
            target_static_irq_cpus("DW-PCI-MSI-0000:01:00.0", Some(10), "DP_EXT_IRQ"),
            Some("1")
        );
        assert_eq!(target_static_irq_cpus("GICv3", Some(261), "ipcc_0"), Some("1"));
        assert_eq!(target_static_irq_cpus("GICv3", Some(165), "dwc3"), Some("2-6"));
        // Pogo UART (`888000.serial`) + UFS -> `0`
        assert_eq!(
            target_static_irq_cpus("GICv3", Some(493), "qcom_geni_serial_uart1"),
            Some("0")
        );
        assert_eq!(target_static_irq_cpus("GICv3", Some(297), "ufshcd"), Some("0"));

        // Net battery discharge detector
        assert!(!is_net_battery_discharging(true, "Discharging", -200_000));
        assert!(!is_net_battery_discharging(false, "Charging", 0));
        assert!(!is_net_battery_discharging(false, "Full", 0));
        assert!(!is_net_battery_discharging(false, "Discharging", -15_000));
        assert!(is_net_battery_discharging(false, "Discharging", -110_000));
        assert!(is_net_battery_discharging(false, "Not charging", -95_000));
    }

    #[test]
    fn continuous_touch_drag_rearms_pulse_and_fg_reading_preserves_a720_headroom() {
        let pen = Arc::new(PenTelemetry::default());
        let stylus = Arc::new(StylusInputState::default());
        let ctrl = SchedController {
            inner: Mutex::new(InnerState {
                base_profile: PowerProfile::Balanced,
                battery_aware: true,
                holds: Vec::new(),
                next_cookie: 1,
                pulse_until: None,
                media_active: false,
                waydroid_active: true,
                charge_limit: 90,
                gpu_bounds_hz: DEFAULT_GPU_BOUNDS_HZ,
                skin_mc: 32_000,
                cpu_mc: 36_000,
                sac_skin: Sac305ThermalFilter::default(),
                thermal_level: ThermalLevel::Nominal,
                eas_enabled: true,
                uclamp_enabled: true,
                bypass_active: true,
                dirty_hw: false,
            }),
            cvar: Condvar::new(),
            dbus_tx: Mutex::new(None),
            last_input_ms: AtomicU64::new(0),
            last_pulse_ms: AtomicU64::new(0),
            applied_refresh_hz: AtomicU32::new(120),
            high_refresh: AtomicBool::new(false),
            refresh_lock: Mutex::new(()),
            pen,
            stylus,
            telem_hz_flips: AtomicU32::new(0),
            telem_pulses: AtomicU32::new(0),
            telem_cg_reapplies: AtomicU32::new(0),
            pending_sleep_ev: AtomicU8::new(0),
        };

        // Simulate a 500 ms 250 Hz finger scroll (`dt = 4 ms` between evdev packets):
        // previously `now - prev_input_ms` was always 4 ms (< 400 ms), firing only 1 pulse total!
        for step in 0..=125 {
            ctrl.record_input_at(1_000 + step * 4, true);
        }
        let pulses = ctrl.telem_pulses.load(Ordering::Relaxed);
        assert!(
            pulses >= 5,
            "continuous 500ms touch scroll must re-extend interactive boost (got {pulses})"
        );

        let bal = policy(
            PowerProfile::Balanced,
            ThermalLevel::Nominal,
            PhysicalPosture::LaptopDocked,
            true,
            DEFAULT_GPU_BOUNDS_HZ,
        );
        let idle_fg = compute_waydroid_cage_policy(&bal, true, true, false, false, true);
        assert_eq!(idle_fg.weight, 100);
        assert_eq!(idle_fg.uclamp_min, "0.00");
        assert_eq!(idle_fg.uclamp_max, "78.00");
        let bg = compute_waydroid_cage_policy(&bal, true, false, false, false, false);
        assert_eq!(bg.uclamp_max, bal.waydroid_bg_uclamp_max_pct);

        // V2 orthogonal dual-budget policy + SAC305 thermal level tests:
        let mut sac = Sac305ThermalFilter::default();
        let t_rise = sac.step(30.0);
        assert!((t_rise - 30.0).abs() < 1e-6);
        let t_hot = sac.step(44.0);
        let t_cool = sac.step(30.0);
        // Asymmetric SAC305 LPF: heating jump (`+9.52°C`) is ~1.8x faster than cooling drop.
        assert!(t_hot - 30.0 > (t_hot - t_cool));

        let lv_warm = evaluate_thermal_level(ThermalLevel::Nominal, Some(42.4), false);
        assert_eq!(lv_warm, ThermalLevel::Warm);
        let lv_hold = evaluate_thermal_level(lv_warm, Some(41.6), false);
        assert_eq!(lv_hold, ThermalLevel::Warm);
        let lv_cool = evaluate_thermal_level(lv_hold, Some(41.0), false);
        assert_eq!(lv_cool, ThermalLevel::Nominal);
        let lv_throt = evaluate_thermal_level(lv_cool, Some(43.8), false);
        assert_eq!(lv_throt, ThermalLevel::Throttled);

        let perf_throt = policy(
            PowerProfile::Performance,
            ThermalLevel::Throttled,
            PhysicalPosture::FoldedTablet,
            true,
            DEFAULT_GPU_BOUNDS_HZ,
        );
        assert!(!perf_throt.cpu_boost);
        assert_eq!(perf_throt.clusters[3].max_khz, 2_169_600);
        assert_eq!(perf_throt.gpu_max_hz, 578_000_000);
    }
}
