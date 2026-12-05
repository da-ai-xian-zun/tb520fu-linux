// SPDX-License-Identifier: GPL-3.0-only

#[derive(Debug, Clone)]
pub struct SearchEntry {
    pub page_id: &'static str,
    pub page_label: &'static str,
    pub section_tag: &'static str,
    pub title: &'static str,
    pub keywords: &'static str,
}

pub const SEARCH_ENTRIES: &[SearchEntry] = &[
    SearchEntry {
        page_id: "wifi",
        page_label: "无线局域网",
        section_tag: "wifi-sw",
        title: "无线局域网与网络共享",
        keywords: "wifi 无线 网络 ip 网关 mac 忘记 扫描 wlan 有线 usb 共享网络 ethernet",
    },
    SearchEntry {
        page_id: "wifi",
        page_label: "无线局域网",
        section_tag: "airplane",
        title: "飞行模式",
        keywords: "飞行 离线 射频 airplane flight mode",
    },
    SearchEntry {
        page_id: "bt",
        page_label: "蓝牙",
        section_tag: "bt-sw",
        title: "蓝牙开关与外设配对",
        keywords: "bluetooth 蓝牙 耳机 buds 配对 外设 lanya erji",
    },
    SearchEntry {
        page_id: "display",
        page_label: "显示与外观",
        section_tag: "skin",
        title: "深浅色界面外观",
        keywords: "外观 主题 深色 浅色 暗黑 暖纸 skin dark light",
    },
    SearchEntry {
        page_id: "display",
        page_label: "显示与外观",
        section_tag: "accent",
        title: "主题强调色",
        keywords: "强调色 主题色 颜色 蓝 紫 青 橙 红 绿 accent color",
    },
    SearchEntry {
        page_id: "display",
        page_label: "显示与外观",
        section_tag: "wallpaper",
        title: "桌面与锁屏壁纸",
        keywords: "壁纸 背景 锁屏壁纸 流羽 极光 星云 素雪 图库 wallpaper background bizhi",
    },
    SearchEntry {
        page_id: "display",
        page_label: "显示与外观",
        section_tag: "bright",
        title: "屏幕亮度与自动调节亮度",
        keywords: "亮度 自动亮度 光感 背光 lux brightness liangdu",
    },
    SearchEntry {
        page_id: "display",
        page_label: "显示与外观",
        section_tag: "hbm",
        title: "户外高亮模式",
        keywords: "hbm 高亮 强光 户外 峰值亮度",
    },
    SearchEntry {
        page_id: "display",
        page_label: "显示与外观",
        section_tag: "hdr",
        title: "HDR 高动态范围",
        keywords: "hdr edr 高动态范围 视频 峰值亮度 dolby pq",
    },
    SearchEntry {
        page_id: "display",
        page_label: "显示与外观",
        section_tag: "eyecare",
        title: "护眼模式",
        keywords: "护眼 蓝光 色温 夜览 night light ctm",
    },
    SearchEntry {
        page_id: "display",
        page_label: "显示与外观",
        section_tag: "reading",
        title: "阅读模式",
        keywords: "阅读 灰阶 黑白 墨水屏 reading",
    },
    SearchEntry {
        page_id: "display",
        page_label: "显示与外观",
        section_tag: "hires",
        title: "高刷新率 (120Hz / 60Hz)",
        keywords: "刷新率 高刷 120 144 60 hz shuaxinlv",
    },
    SearchEntry {
        page_id: "display",
        page_label: "显示与外观",
        section_tag: "autorot",
        title: "自动旋转屏幕",
        keywords: "旋转 横屏 竖屏 重力感应 rotate",
    },
    SearchEntry {
        page_id: "display",
        page_label: "显示与外观",
        section_tag: "presets",
        title: "分栏宽度预设、等比缩放与单列对齐",
        keywords: "分栏 宽度 胶囊 预设 等比缩放 比例 16:10 靠左 居中 对齐 33 50 67 100 niri",
    },
    SearchEntry {
        page_id: "display",
        page_label: "显示与外观",
        section_tag: "scale",
        title: "显示缩放比例",
        keywords: "缩放 分辨率 dpi scale 2x",
    },
    SearchEntry {
        page_id: "display",
        page_label: "显示与外观",
        section_tag: "ext",
        title: "外接显示器",
        keywords: "外接 显示器 副屏 dp 4k monitor",
    },
    SearchEntry {
        page_id: "sound",
        page_label: "声音",
        section_tag: "vol",
        title: "主音量与扬声器输出",
        keywords: "声音 音量 静音 扬声器 输出 speaker volume mute shengyin yinliang",
    },
    SearchEntry {
        page_id: "sound",
        page_label: "声音",
        section_tag: "mic",
        title: "麦克风增益与输入设备",
        keywords: "麦克风 录音 输入 增益 mic pipewire",
    },
    SearchEntry {
        page_id: "notif",
        page_label: "通知与专注",
        section_tag: "dnd",
        title: "勿扰模式与全屏自动勿扰",
        keywords: "勿扰 专注 免打扰 全屏 dnd focus notifications wurao",
    },
    SearchEntry {
        page_id: "notif",
        page_label: "通知与专注",
        section_tag: "dnd-sched",
        title: "定时勿扰",
        keywords: "定时 勿扰 睡眠 日程 时间段 schedule",
    },
    SearchEntry {
        page_id: "notif",
        page_label: "通知与专注",
        section_tag: "banner",
        title: "横幅停留时长",
        keywords: "通知 横幅 弹窗 时长 banner timeout",
    },
    SearchEntry {
        page_id: "notif",
        page_label: "通知与专注",
        section_tag: "lock-notif",
        title: "锁屏通知显示",
        keywords: "锁屏通知 隐私 隐藏 正文 脱敏 lockscreen redact",
    },
    SearchEntry {
        page_id: "notif",
        page_label: "通知与专注",
        section_tag: "notif-apps",
        title: "应用通知开关",
        keywords: "应用通知 屏蔽 应用权限 app notification mute",
    },
    SearchEntry {
        page_id: "power",
        page_label: "电池与电源",
        section_tag: "bypass",
        title: "旁路停充阈值 (80% / 85% / 90%)",
        keywords: "旁路 停充 阈值 护电 充电 保护 80 85 90 电池 老化 功率 bypass charge limit panglu dianchi",
    },
    SearchEntry {
        page_id: "power",
        page_label: "电池与电源",
        section_tag: "profile",
        title: "性能模式 (省电 / 均衡 / 性能)",
        keywords: "性能 省电 均衡 cpu 调度 power profile",
    },
    SearchEntry {
        page_id: "power",
        page_label: "电池与电源",
        section_tag: "idle",
        title: "屏幕常亮、自动锁屏与自动休眠",
        keywords: "屏幕常亮 常亮 不息屏 持久记忆 锁屏 休眠 待机 息屏 caffeine keep awake idle sleep",
    },
    SearchEntry {
        page_id: "power",
        page_label: "电池与电源",
        section_tag: "suslog",
        title: "休眠功耗记录",
        keywords: "掉电 续航 休眠记录 s3 日志",
    },
    SearchEntry {
        page_id: "pen",
        page_label: "手写笔与键鼠",
        section_tag: "pen-bat",
        title: "Lenovo Tab Pen Pro 电量与充电",
        keywords: "手写笔 笔 电量 无线充 85 90 pen stylus shouxiebi",
    },
    SearchEntry {
        page_id: "pen",
        page_label: "手写笔与键鼠",
        section_tag: "pen-gest",
        title: "底角上滑手势、动作映射与悬浮球",
        keywords: "底角 角落 手势 左下角 右下角 便签 批注 控制台 映射 悬浮球 笔球 corner gesture orb",
    },
    SearchEntry {
        page_id: "pen",
        page_label: "手写笔与键鼠",
        section_tag: "touchpad",
        title: "触控板 (轻触点击 / 自然滚动 / 速度)",
        keywords: "触控板 轻触 自然滚动 速度 右键 touchpad chukongban",
    },
    SearchEntry {
        page_id: "pen",
        page_label: "手写笔与键鼠",
        section_tag: "osk",
        title: "屏幕键盘形态、自动弹出与按键音效",
        keywords: "屏幕键盘 软键盘 虚拟键盘 分裂 悬浮 按键音 osk virtual keyboard",
    },
    SearchEntry {
        page_id: "pen",
        page_label: "手写笔与键鼠",
        section_tag: "ime",
        title: "输入法切换快捷键与 Caps Lock 映射",
        keywords: "输入法 拼音 中英切换 fcitx5 capslock ctrl shift space",
    },
    SearchEntry {
        page_id: "pen",
        page_label: "手写笔与键鼠",
        section_tag: "shortcuts",
        title: "系统快捷键总览",
        keywords: "快捷键 热键 键位 批注 便签 总览 shortcut hotkey super",
    },
    SearchEntry {
        page_id: "sys",
        page_label: "系统与关于",
        section_tag: "default-apps",
        title: "默认应用 (浏览器 / PDF / 图片 / 音视频)",
        keywords: "默认应用 打开方式 浏览器 pdf 图片 播放器 mimeapps xdg default browser papers loupe",
    },
    SearchEntry {
        page_id: "sys",
        page_label: "系统与关于",
        section_tag: "passwd",
        title: "登录密码修改",
        keywords: "密码 锁屏密码 账户 安全 pam passwd password mima",
    },
    SearchEntry {
        page_id: "sys",
        page_label: "系统与关于",
        section_tag: "tz",
        title: "日期、时间、时区与系统语言",
        keywords: "时区 时间 语言 中文 ntp timezone locale shiqu",
    },
    SearchEntry {
        page_id: "sys",
        page_label: "系统与关于",
        section_tag: "boot",
        title: "重启进入 Android",
        keywords: "安卓 双系统 引导 重启 android zui",
    },
    SearchEntry {
        page_id: "sys",
        page_label: "系统与关于",
        section_tag: "about",
        title: "关于本机、设备名称与存储空间",
        keywords: "关于 本机 主机名 内核 存储 磁盘 清理 内存 sm8650 tb520fu baobab",
    },
    SearchEntry {
        page_id: "display",
        page_label: "显示与外观",
        section_tag: "window",
        title: "窗口外观：间距、圆角、聚焦边框、动画与字体缩放",
        keywords: "窗口 圆角 间距 gaps 聚焦 边框 动画 速度 字体 缩放 radius border animation font",
    },
    SearchEntry {
        page_id: "display",
        page_label: "显示与外观",
        section_tag: "topbar",
        title: "顶栏显示项：功耗、网速、秒数、电量、托盘折叠",
        keywords: "顶栏 状态栏 功耗 瓦 网速 秒数 电量 百分比 托盘 折叠 topbar watts netspeed",
    },
    SearchEntry {
        page_id: "power",
        page_label: "电池与电源",
        section_tag: "temp",
        title: "皮肤与 CPU 温度",
        keywords: "温度 皮肤 cpu thermal 发热 降频",
    },
    SearchEntry {
        page_id: "cc",
        page_label: "控制中心磁贴",
        section_tag: "cc",
        title: "控制中心磁贴编排",
        keywords: "控制中心 磁贴 快捷开关 排序 编排 tiles control center citie",
    },
    SearchEntry {
        page_id: "shortcuts",
        page_label: "快捷键",
        section_tag: "shortcuts",
        title: "自定义快捷键",
        keywords: "快捷键 组合键 键位 绑定 shortcuts hotkeys binds keyboard kuaijiejian",
    },
    SearchEntry {
        page_id: "link",
        page_label: "互联与容器",
        section_tag: "link",
        title: "并肩模式 · 屏幕相对位置与跨设备互联",
        keywords: "并肩 互联 屏幕 位置 相对位置 方向 左右上下 多屏 触发屏幕 剪贴板 键鼠 共享 lan-mouse clipd bingjian",
    },
    SearchEntry {
        page_id: "link",
        page_label: "互联与容器",
        section_tag: "zui",
        title: "ZUI 安卓容器与 Waydroid 会话",
        keywords: "waydroid zui 容器 安卓 会话 启动 停止 rongqi",
    },
    SearchEntry {
        page_id: "autostart",
        page_label: "开机自启",
        section_tag: "autostart",
        title: "开机自启管理",
        keywords: "自启 开机 启动 autostart startup 服务 应用 ziqi",
    },
];

pub fn query_search(raw: &str) -> Vec<&'static SearchEntry> {
    let q = raw.trim().to_lowercase();
    if q.is_empty() {
        return Vec::new();
    }
    let tokens: Vec<&str> = q.split_whitespace().collect();
    let mut scored: Vec<(u8, usize, &'static SearchEntry)> = SEARCH_ENTRIES
        .iter()
        .enumerate()
        .filter_map(|(idx, e)| {
            let title_l = e.title.to_lowercase();
            let page_l = e.page_label.to_lowercase();
            let hay = format!("{title_l} {page_l} {}", e.keywords.to_lowercase());
            if !tokens.iter().all(|t| hay.contains(t)) {
                return None;
            }
            let rank = if e.page_id == q || page_l == q {
                0
            } else if title_l.contains(&q) {
                1
            } else if page_l.contains(&q) {
                2
            } else {
                3
            };
            Some((rank, idx, e))
        })
        .collect();
    scored.sort_by_key(|(rank, idx, _)| (*rank, *idx));
    scored.into_iter().map(|(_, _, e)| e).collect()
}

pub fn normalize_page_id(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "wifi" | "network" | "net" | "wlan" => "wifi",
        "bt" | "bluetooth" => "bt",
        "display" | "screen" | "appearance" | "wallpaper" => "display",
        "sound" | "audio" | "volume" => "sound",
        "notif" | "notifications" | "focus" | "dnd" => "notif",
        "power" | "battery" => "power",
        "pen" | "stylus" | "touchpad" | "osk" => "pen",
        "cc" | "tiles" | "control-center" | "quick-toggles" => "cc",
        "shortcuts" | "keys" | "hotkeys" | "binds" | "keyboard" => "shortcuts",
        "link" | "container" | "waydroid" | "zui" | "lan-mouse" => "link",
        "autostart" | "startup" | "boot" => "autostart",
        "sys" | "system" | "about" | "apps" => "sys",
        _ => "display",
    }
}

#[cfg(test)]
mod g26_fix_04_tests {
    use super::*;

    #[test]
    fn pinyin_zui_section_tag_and_relevance_ranking_work() {
        assert_eq!(query_search("lanya")[0].page_id, "bt");
        assert_eq!(query_search("panglu")[0].section_tag, "bypass");
        assert_eq!(query_search("bizhi")[0].section_tag, "wallpaper");
        let zui = query_search("waydroid");
        assert_eq!((zui[0].page_id, zui[0].section_tag), ("link", "zui"));
        // Exact page_label match ("快捷键") ranks standalone `shortcuts` page ahead of `pen`
        assert_eq!(query_search("快捷键")[0].page_id, "shortcuts");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_finds_chinese_and_english_keywords() {
        let h1 = query_search("旁路");
        assert_eq!(h1.len(), 1);
        assert_eq!(h1[0].page_id, "power");

        let h2 = query_search("壁纸");
        assert_eq!(h2.len(), 1);
        assert_eq!(h2[0].section_tag, "wallpaper");

        let h3 = query_search("默认应用");
        assert_eq!(h3.len(), 1);
        assert_eq!(h3[0].page_id, "sys");

        let h4 = query_search("勿扰");
        assert!(h4.iter().any(|e| e.page_id == "notif"));
        assert_eq!(normalize_page_id("notifications"), "notif");
    }

    #[test]
    fn empty_whitespace_and_unmatched_special_chars_return_empty() {
        for q in ["", "   ", "\t\n\r ", "???", "nonexistent_404_xyz", "🚀🪐"] {
            assert!(query_search(q).is_empty(), "expected empty hits for {q:?}");
        }
    }

    #[test]
    fn case_insensitive_english_and_mixed_multi_token_conjunction() {
        let bt = query_search("  BLUETOOTH  ");
        assert!(bt.iter().any(|e| e.page_id == "bt" && e.section_tag == "bt-sw"));

        let topbar = query_search("顶栏 网速");
        assert_eq!(topbar.len(), 1);
        assert_eq!((topbar[0].page_id, topbar[0].section_tag), ("display", "topbar"));

        let tp = query_search("Touchpad 自然滚动");
        assert_eq!(tp.len(), 1);
        assert_eq!((tp[0].page_id, tp[0].section_tag), ("pen", "touchpad"));
        assert!(query_search("壁纸 pipewire").is_empty());
    }

    #[test]
    fn all_twelve_pages_are_indexed_with_consistent_labels_and_nonempty_fields() {
        const CANONICAL_PAGES: [(&str, &str); 12] = [
            ("wifi", "无线局域网"),
            ("bt", "蓝牙"),
            ("display", "显示与外观"),
            ("sound", "声音"),
            ("notif", "通知与专注"),
            ("power", "电池与电源"),
            ("pen", "手写笔与键鼠"),
            ("cc", "控制中心磁贴"),
            ("shortcuts", "快捷键"),
            ("link", "互联与容器"),
            ("autostart", "开机自启"),
            ("sys", "系统与关于"),
        ];
        for e in SEARCH_ENTRIES {
            assert!(!e.title.trim().is_empty() && !e.section_tag.trim().is_empty() && !e.keywords.trim().is_empty());
            let expected_lbl = CANONICAL_PAGES.iter().find(|(id, _)| *id == e.page_id).map(|(_, l)| *l).expect("valid page_id");
            assert_eq!(e.page_label, expected_lbl);
        }
        for (pid, _) in CANONICAL_PAGES {
            assert!(SEARCH_ENTRIES.iter().any(|e| e.page_id == pid), "missing page {pid}");
        }
    }

    #[test]
    fn every_entry_section_tag_matches_slint_pulse_bindings() {
        const VALID_TAGS: &[(&str, &[&str])] = &[
            ("wifi", &["wifi-sw", "airplane"]),
            ("bt", &["bt-sw"]),
            ("display", &["skin", "accent", "wallpaper", "window", "topbar", "bright", "hbm", "hdr", "eyecare", "reading", "hires", "autorot", "presets", "scale", "ext"]),
            ("sound", &["vol", "mic"]),
            ("notif", &["dnd", "dnd-sched", "banner", "lock-notif", "notif-apps"]),
            ("power", &["bypass", "profile", "temp", "idle", "suslog"]),
            ("pen", &["pen-bat", "pen-gest", "touchpad", "osk", "ime", "shortcuts"]),
            ("cc", &["cc"]),
            ("shortcuts", &["shortcuts"]),
            ("link", &["link", "zui"]),
            ("autostart", &["autostart"]),
            ("sys", &["default-apps", "passwd", "tz", "boot", "about"]),
        ];
        for e in SEARCH_ENTRIES {
            let allowed = VALID_TAGS.iter().find(|(p, _)| *p == e.page_id).map(|(_, t)| *t).expect("page");
            assert!(allowed.contains(&e.section_tag), "dead section_tag {} on {}", e.section_tag, e.page_id);
        }
    }

    #[test]
    fn normalize_page_id_maps_all_aliases_case_insensitively_and_defaults_to_display() {
        let cases = [
            ("wifi", "wifi"), ("NETWORK", "wifi"), ("wlan", "wifi"), ("  net\n", "wifi"),
            ("bt", "bt"), ("Bluetooth", "bt"),
            ("display", "display"), ("screen", "display"), ("appearance", "display"), ("wallpaper", "display"),
            ("sound", "sound"), ("AUDIO", "sound"), ("volume", "sound"),
            ("notif", "notif"), ("notifications", "notif"), ("focus", "notif"), ("dnd", "notif"),
            ("power", "power"), ("battery", "power"),
            ("pen", "pen"), ("stylus", "pen"), ("touchpad", "pen"), ("osk", "pen"),
            ("cc", "cc"), ("tiles", "cc"), ("control-center", "cc"), ("quick-toggles", "cc"),
            ("shortcuts", "shortcuts"), ("keys", "shortcuts"), ("hotkeys", "shortcuts"), ("binds", "shortcuts"), ("keyboard", "shortcuts"),
            ("link", "link"), ("container", "link"), ("waydroid", "link"), ("zui", "link"), ("lan-mouse", "link"),
            ("autostart", "autostart"), ("startup", "autostart"),
            ("sys", "sys"), ("system", "sys"), ("about", "sys"), ("apps", "sys"),
            ("", "display"), ("unknown-page", "display"), ("../etc/passwd", "display"),
        ];
        for (raw, expected) in cases {
            assert_eq!(normalize_page_id(raw), expected, "failed alias {raw:?}");
        }
    }

    #[test]
    fn each_entry_is_reachable_by_its_own_title() {
        for e in SEARCH_ENTRIES {
            let hits = query_search(e.title);
            assert!(hits.iter().any(|h| h.page_id == e.page_id && h.section_tag == e.section_tag));
        }
    }

    #[test]
    fn search_handles_nul_kdl_delimiters_and_long_queries_without_panic() {
        let long_q = "a".repeat(4096);
        assert!(query_search(&long_q).is_empty());
        assert!(query_search("{\0}/*\"\\").is_empty());
        assert_eq!(normalize_page_id("\0\"{"), "display");
    }
}
