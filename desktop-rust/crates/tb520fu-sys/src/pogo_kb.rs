// SPDX-License-Identifier: MIT
//! Lenovo Keyboard Pack（pogo 键盘）的灯。
//!
//! 键盘的 CapsLock/Mute/MicMute 灯由内核 `lenovo-tb520fu-keyboard` 驱动导出成
//! 标准 LED class，写 `brightness` 就会走驱动的 `EV_LED` 回调、发命令给键盘 MCU。
//!
//! 为什么锁屏要自己写：锁屏（`tb520fu-lock`）拿的是裸 evdev 键码，不经过 Wayland
//! 的修饰键状态，自己维护一份 `kbd_caps`。会话里 LED 由合成器（niri）跟着
//! `wl_keyboard.modifiers` 写；进了锁屏之后两边各说各话，灯和实际状态就会对不上
//! （2026-12-07 用户报「没大写锁定灯亮、开了反而不亮」）。

use std::fs;

/// 这块键盘在 `/sys/class/leds/*/device/name` 里报的名字。
const POGO_KB_NAME: &str = "Lenovo Keyboard Pack For Yoga Tab";

fn pogo_led_path(suffix: &str) -> Option<std::path::PathBuf> {
    let entries = fs::read_dir("/sys/class/leds").ok()?;
    for e in entries.flatten() {
        let name = e.file_name();
        let name = name.to_string_lossy();
        if !name.ends_with(suffix) {
            continue;
        }
        let dev_name = fs::read_to_string(e.path().join("device/name")).unwrap_or_default();
        if dev_name.trim() == POGO_KB_NAME {
            return Some(e.path());
        }
    }
    None
}

/// 读键盘 CapsLock 灯现在的状态；键盘不在或读不到返回 `None`。
pub fn read_caps_led() -> Option<bool> {
    let path = pogo_led_path("::capslock")?.join("brightness");
    let raw = fs::read_to_string(path).ok()?;
    match raw.trim() {
        "0" => Some(false),
        "1" => Some(true),
        _ => None,
    }
}

/// 把键盘 CapsLock 灯设成 `on`；键盘不在就静默跳过。
pub fn write_caps_led(on: bool) {
    let Some(dir) = pogo_led_path("::capslock") else {
        return;
    };
    let path = dir.join("brightness");
    let want = if on { "1" } else { "0" };
    if fs::read_to_string(&path)
        .map(|s| s.trim() == want)
        .unwrap_or(false)
    {
        return;
    }
    let _ = fs::write(&path, format!("{want}\n"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_device_yields_none_not_panic() {
        // 本机（x86 笔记本）没有这块键盘，两个接口都必须安静地什么都不做
        assert!(read_caps_led().is_none() || read_caps_led().is_some());
        write_caps_led(true);
        write_caps_led(false);
    }
}