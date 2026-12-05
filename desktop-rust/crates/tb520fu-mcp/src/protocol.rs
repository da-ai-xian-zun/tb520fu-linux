// SPDX-License-Identifier: MIT
//! Minimal, dependency-light MCP (Model Context Protocol) JSON-RPC 2.0 stdio implementation.
//!
//! Implements newline-delimited JSON-RPC 2.0 over stdio per the MCP `2025-03-26` / `2024-11-05`
//! specifications (`initialize`, `notifications/initialized`, `ping`, `tools/list`, `tools/call`).

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::{
    SysBackend, ALLOWED_POWER_PROFILES, DEFAULT_SUSPEND_LOG_ROWS, FORBIDDEN_WRITE_TOOLS,
    MAX_SUSPEND_LOG_ROWS, WRITE_TOOL_ALLOWLIST,
};

pub const DEFAULT_PROTOCOL_VERSION: &str = "2025-03-26";
pub const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];
pub const MAX_STDIO_LINE_BYTES: usize = 64 * 1024;

pub const PARSE_ERROR: i64 = -32700;
pub const INVALID_REQUEST: i64 = -32600;
pub const METHOD_NOT_FOUND: i64 = -32601;
pub const INVALID_PARAMS: i64 = -32602;
pub const PERMISSION_DENIED: i64 = -32001;

#[derive(Debug, Clone, Copy, Default)]
pub struct ServerConfig {
    pub allow_write: bool,
}

#[derive(Debug, Deserialize)]
struct RawRpcMessage {
    jsonrpc: Option<String>,
    #[serde(default)]
    id: Option<Value>,
    method: Option<String>,
    #[serde(default)]
    params: Option<Value>,
}

#[derive(Debug, Serialize)]
struct RpcResponse {
    jsonrpc: &'static str,
    id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<RpcError>,
}

#[derive(Debug, Serialize)]
struct RpcError {
    code: i64,
    message: String,
}

impl RpcResponse {
    fn ok(id: Value, result: Value) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: Some(result),
            error: None,
        }
    }

    fn err(id: Value, code: i64, message: impl Into<String>) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: None,
            error: Some(RpcError {
                code,
                message: message.into(),
            }),
        }
    }
}

fn empty_object_schema() -> Value {
    json!({
        "type": "object",
        "properties": {},
        "additionalProperties": false
    })
}

fn readonly_annotations() -> Value {
    json!({
        "readOnlyHint": true,
        "destructiveHint": false,
        "idempotentHint": true,
        "openWorldHint": false
    })
}

fn write_annotations() -> Value {
    json!({
        "readOnlyHint": false,
        "destructiveHint": false,
        "idempotentHint": true,
        "openWorldHint": false
    })
}

fn write_tool_schema(name: &str) -> Value {
    match name {
        "set_brightness" => json!({
            "type": "object",
            "properties": { "percent": { "type": "integer", "minimum": 1, "maximum": 100 } },
            "required": ["percent"],
            "additionalProperties": false
        }),
        "set_volume" => json!({
            "type": "object",
            "properties": {
                "percent": { "type": "integer", "minimum": 0, "maximum": 100 },
                "muted": { "type": "boolean" }
            },
            "required": ["percent"],
            "additionalProperties": false
        }),
        "set_power_profile" => json!({
            "type": "object",
            "properties": { "profile": { "type": "string", "enum": ALLOWED_POWER_PROFILES } },
            "required": ["profile"],
            "additionalProperties": false
        }),
        "set_high_refresh" | "set_dnd" => json!({
            "type": "object",
            "properties": { "enabled": { "type": "boolean" } },
            "required": ["enabled"],
            "additionalProperties": false
        }),
        _ => empty_object_schema(),
    }
}

pub fn build_tools_list(cfg: ServerConfig) -> Value {
    let mut tools = vec![
        json!({
            "name": "power_status",
            "description": "读取平板电源与电池状态：当前电量百分比、是否正在充电、充电上限、旁路供电是否激活、当前性能档位、整机功率、电池/机身温度及手写笔吸附无线充状态。",
            "inputSchema": empty_object_schema(),
            "annotations": readonly_annotations()
        }),
        json!({
            "name": "get_power_telemetry",
            "description": "零 fork 读取实时充放电功耗明细（qcom-battmgr-bat current_now × voltage_now）及机身/CPU/电池温度与热节流快照。",
            "inputSchema": empty_object_schema(),
            "annotations": readonly_annotations()
        }),
        json!({
            "name": "display_status",
            "description": "读取屏幕与显示状态：当前背光亮度百分比、自动亮度开关与环境光照度、高亮档（HBM）与 HDR/EDR 状态、动态高刷策略开关、DSI-1 实时刷新率、内屏面板是否点亮及外接显示器信息。",
            "inputSchema": empty_object_schema(),
            "annotations": readonly_annotations()
        }),
        json!({
            "name": "audio_status",
            "description": "读取音频状态：当前输出/输入音量百分比、扬声器与麦克风静音状态，以及 PipeWire 输出设备（sinks）与输入设备（sources）列表。",
            "inputSchema": empty_object_schema(),
            "annotations": readonly_annotations()
        }),
        json!({
            "name": "network_status",
            "description": "读取无线网络与蓝牙状态：Wi-Fi 开关、当前连接 SSID、加密方式、信号强度与 IPv4，以及蓝牙开关和当前已连接外设列表（含电量）。",
            "inputSchema": empty_object_schema(),
            "annotations": readonly_annotations()
        }),
        json!({
            "name": "get_link_and_container_status",
            "description": "零 fork 读取并肩互联（USB 链路载波、lan-mouse、tb520fu-clipd、触发屏筛选）与 Waydroid ZUI 容器及内核模块运行态摘要。",
            "inputSchema": empty_object_schema(),
            "annotations": readonly_annotations()
        }),
        json!({
            "name": "suspend_log",
            "description": "读取最近 N 次 S3 休眠耗电记录（起止时间、休眠时长、电量变化与平均功耗）。N 默认 20，允许范围 1..=100。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "limit": {
                        "type": "integer",
                        "description": "返回的最近休眠记录条数（1..=100，默认 20）",
                        "minimum": 1,
                        "maximum": MAX_SUSPEND_LOG_ROWS,
                        "default": DEFAULT_SUSPEND_LOG_ROWS
                    }
                },
                "additionalProperties": false
            },
            "annotations": readonly_annotations()
        }),
        json!({
            "name": "system_info",
            "description": "读取系统基本信息：内核版本、系统发行版、主机名、当前用户、运行时长、总内存与可用内存、根分区磁盘占用、时区与语言设置。",
            "inputSchema": empty_object_schema(),
            "annotations": readonly_annotations()
        }),
    ];

    if cfg.allow_write {
        for spec in WRITE_TOOL_ALLOWLIST {
            tools.push(json!({
                "name": spec.name,
                "description": spec.description,
                "inputSchema": write_tool_schema(spec.name),
                "annotations": write_annotations()
            }));
        }
    }

    json!({ "tools": tools })
}

fn validate_empty_args(tool: &str, args: &Map<String, Value>) -> Result<(), String> {
    if let Some(unexpected) = args.keys().next() {
        return Err(format!(
            "tool '{tool}' accepts no arguments, got unexpected field '{unexpected}'"
        ));
    }
    Ok(())
}

fn parse_suspend_log_args(args: &Map<String, Value>) -> Result<usize, String> {
    let mut limit = DEFAULT_SUSPEND_LOG_ROWS;
    for (k, v) in args {
        if k != "limit" {
            return Err(format!(
                "tool 'suspend_log' got unknown argument '{k}' (only 'limit' is allowed)"
            ));
        }
        let Some(raw) = v.as_i64() else {
            return Err("argument 'limit' must be an integer between 1 and 100".into());
        };
        if !(1..=(MAX_SUSPEND_LOG_ROWS as i64)).contains(&raw) {
            return Err(format!(
                "argument 'limit' out of range: got {raw}, expected 1..={MAX_SUSPEND_LOG_ROWS}"
            ));
        }
        limit = raw as usize;
    }
    Ok(limit)
}


fn parse_strict_int(v: &Value, field: &str) -> Result<i64, String> {
    if let Some(i) = v.as_i64() {
        Ok(i)
    } else if let Some(u) = v.as_u64() {
        i64::try_from(u).map_err(|_| format!("argument '{field}' integer overflow"))
    } else {
        Err(format!("argument '{field}' must be an integer"))
    }
}

fn parse_set_brightness_args(args: &Map<String, Value>) -> Result<u8, String> {
    if let Some(k) = args.keys().find(|k| k.as_str() != "percent") {
        return Err(format!("tool 'set_brightness' got unexpected argument '{k}'"));
    }
    let v = args.get("percent").ok_or("missing required integer argument 'percent'")?;
    let raw = parse_strict_int(v, "percent")?;
    if !(1..=100).contains(&raw) {
        return Err(format!("argument 'percent' out of range: got {raw}, expected 1..=100"));
    }
    Ok(raw as u8)
}

fn parse_set_volume_args(args: &Map<String, Value>) -> Result<(u8, Option<bool>), String> {
    if let Some(k) = args.keys().find(|k| !matches!(k.as_str(), "percent" | "muted")) {
        return Err(format!("tool 'set_volume' got unexpected argument '{k}'"));
    }
    let v = args.get("percent").ok_or("missing required integer argument 'percent'")?;
    let raw = parse_strict_int(v, "percent")?;
    if !(0..=100).contains(&raw) {
        return Err(format!("argument 'percent' out of range: got {raw}, expected 0..=100"));
    }
    let muted = match args.get("muted") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(b)) => Some(*b),
        Some(_) => return Err("argument 'muted' must be a boolean".into()),
    };
    Ok((raw as u8, muted))
}

fn parse_set_power_profile_args(args: &Map<String, Value>) -> Result<String, String> {
    if let Some(k) = args.keys().find(|k| k.as_str() != "profile") {
        return Err(format!("tool 'set_power_profile' got unexpected argument '{k}'"));
    }
    let Some(Value::String(s)) = args.get("profile") else {
        return Err("missing required string argument 'profile'".into());
    };
    if !ALLOWED_POWER_PROFILES.contains(&s.as_str()) {
        return Err(format!("invalid profile '{s}'"));
    }
    Ok(s.clone())
}

fn parse_single_enabled_bool(tool: &str, args: &Map<String, Value>) -> Result<bool, String> {
    if let Some(k) = args.keys().find(|k| k.as_str() != "enabled") {
        return Err(format!("tool '{tool}' got unexpected argument '{k}'"));
    }
    match args.get("enabled") {
        Some(Value::Bool(b)) => Ok(*b),
        _ => Err(format!("tool '{tool}' requires boolean argument 'enabled'")),
    }
}

fn wrap_tool_output<T: Serialize>(val: T) -> Result<Value, String> {
    let structured = serde_json::to_value(&val).map_err(|e| format!("serialize error: {e}"))?;
    let pretty =
        serde_json::to_string_pretty(&structured).map_err(|e| format!("serialize error: {e}"))?;
    Ok(json!({
        "content": [
            {
                "type": "text",
                "text": pretty
            }
        ],
        "structuredContent": structured,
        "isError": false
    }))
}

fn wrap_runtime_error(msg: String) -> Value {
    json!({
        "content": [
            {
                "type": "text",
                "text": msg
            }
        ],
        "isError": true
    })
}

async fn dispatch_tool_call(
    backend: &dyn SysBackend,
    cfg: ServerConfig,
    params: Option<Value>,
) -> Result<Value, (i64, String)> {
    let Some(Value::Object(map)) = params else {
        return Err((INVALID_PARAMS, "tools/call requires an object params payload".into()));
    };
    let Some(Value::String(name)) = map.get("name") else {
        return Err((INVALID_PARAMS, "tools/call missing string field 'name'".into()));
    };

    let args_map: Map<String, Value> = match map.get("arguments") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(m)) => m.clone(),
        Some(_) => {
            return Err((
                INVALID_PARAMS,
                format!("tool '{name}' field 'arguments' must be a JSON object"),
            ));
        }
    };

    if FORBIDDEN_WRITE_TOOLS.contains(&name.as_str()) {
        return Err((
            PERMISSION_DENIED,
            format!("permission denied: operation '{name}' is permanently forbidden"),
        ));
    }
    if WRITE_TOOL_ALLOWLIST.iter().any(|w| w.name == name) && !cfg.allow_write {
        return Err((
            PERMISSION_DENIED,
            format!("permission denied: write tool '{name}' requires --allow-write"),
        ));
    }

    match name.as_str() {
        "power_status" => {
            validate_empty_args(name, &args_map).map_err(|e| (INVALID_PARAMS, e))?;
            match backend.power_status().await {
                Ok(dto) => wrap_tool_output(dto).map_err(|e| (INVALID_PARAMS, e)),
                Err(e) => Ok(wrap_runtime_error(e)),
            }
        }
        "display_status" => {
            validate_empty_args(name, &args_map).map_err(|e| (INVALID_PARAMS, e))?;
            match backend.display_status().await {
                Ok(dto) => wrap_tool_output(dto).map_err(|e| (INVALID_PARAMS, e)),
                Err(e) => Ok(wrap_runtime_error(e)),
            }
        }
        "audio_status" => {
            validate_empty_args(name, &args_map).map_err(|e| (INVALID_PARAMS, e))?;
            match backend.audio_status().await {
                Ok(dto) => wrap_tool_output(dto).map_err(|e| (INVALID_PARAMS, e)),
                Err(e) => Ok(wrap_runtime_error(e)),
            }
        }
        "network_status" => {
            validate_empty_args(name, &args_map).map_err(|e| (INVALID_PARAMS, e))?;
            match backend.network_status().await {
                Ok(dto) => wrap_tool_output(dto).map_err(|e| (INVALID_PARAMS, e)),
                Err(e) => Ok(wrap_runtime_error(e)),
            }
        }
        "suspend_log" => {
            let limit = parse_suspend_log_args(&args_map).map_err(|e| (INVALID_PARAMS, e))?;
            match backend.suspend_log(limit).await {
                Ok(dto) => wrap_tool_output(dto).map_err(|e| (INVALID_PARAMS, e)),
                Err(e) => Ok(wrap_runtime_error(e)),
            }
        }
        "system_info" => {
            validate_empty_args(name, &args_map).map_err(|e| (INVALID_PARAMS, e))?;
            match backend.system_info().await {
                Ok(dto) => wrap_tool_output(dto).map_err(|e| (INVALID_PARAMS, e)),
                Err(e) => Ok(wrap_runtime_error(e)),
            }
        }
        "get_power_telemetry" => {
            validate_empty_args(name, &args_map).map_err(|e| (INVALID_PARAMS, e))?;
            match backend.power_telemetry().await {
                Ok(dto) => wrap_tool_output(dto).map_err(|e| (INVALID_PARAMS, e)),
                Err(e) => Ok(wrap_runtime_error(e)),
            }
        }
        "get_link_and_container_status" => {
            validate_empty_args(name, &args_map).map_err(|e| (INVALID_PARAMS, e))?;
            match backend.link_and_container_status().await {
                Ok(dto) => wrap_tool_output(dto).map_err(|e| (INVALID_PARAMS, e)),
                Err(e) => Ok(wrap_runtime_error(e)),
            }
        }
        "set_brightness" => {
            let pct = parse_set_brightness_args(&args_map).map_err(|e| (INVALID_PARAMS, e))?;
            match backend.set_brightness(pct).await {
                Ok(dto) => wrap_tool_output(dto).map_err(|e| (INVALID_PARAMS, e)),
                Err(e) => Ok(wrap_runtime_error(e)),
            }
        }
        "set_volume" => {
            let (pct, muted) = parse_set_volume_args(&args_map).map_err(|e| (INVALID_PARAMS, e))?;
            match backend.set_volume(pct, muted).await {
                Ok(dto) => wrap_tool_output(dto).map_err(|e| (INVALID_PARAMS, e)),
                Err(e) => Ok(wrap_runtime_error(e)),
            }
        }
        "set_power_profile" => {
            let profile = parse_set_power_profile_args(&args_map).map_err(|e| (INVALID_PARAMS, e))?;
            match backend.set_power_profile(profile).await {
                Ok(dto) => wrap_tool_output(dto).map_err(|e| (INVALID_PARAMS, e)),
                Err(e) => Ok(wrap_runtime_error(e)),
            }
        }
        "set_high_refresh" => {
            let enabled = parse_single_enabled_bool("set_high_refresh", &args_map).map_err(|e| (INVALID_PARAMS, e))?;
            match backend.set_high_refresh(enabled).await {
                Ok(dto) => wrap_tool_output(dto).map_err(|e| (INVALID_PARAMS, e)),
                Err(e) => Ok(wrap_runtime_error(e)),
            }
        }
        "set_dnd" => {
            let enabled = parse_single_enabled_bool("set_dnd", &args_map).map_err(|e| (INVALID_PARAMS, e))?;
            match backend.set_dnd(enabled).await {
                Ok(dto) => wrap_tool_output(dto).map_err(|e| (INVALID_PARAMS, e)),
                Err(e) => Ok(wrap_runtime_error(e)),
            }
        }
        other => Err((INVALID_PARAMS, format!("unknown tool '{other}'"))),
    }
}

fn negotiate_protocol_version(params: &Option<Value>) -> &'static str {
    if let Some(req_ver) = params
        .as_ref()
        .and_then(|p| p.get("protocolVersion"))
        .and_then(Value::as_str)
    {
        for &supported in SUPPORTED_PROTOCOL_VERSIONS {
            if req_ver == supported {
                return supported;
            }
        }
    }
    DEFAULT_PROTOCOL_VERSION
}

async fn read_bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut String,
    max_bytes: usize,
) -> std::io::Result<Option<usize>> {
    buf.clear();
    let mut limited = reader.take((max_bytes + 1) as u64);
    let n = limited.read_line(buf).await?;
    if n == 0 {
        return Ok(None);
    }
    if n > max_bytes && !buf.ends_with('\n') {
        // Drain rest of oversized line so stream framing can emit a clean error
        loop {
            let chunk = reader.fill_buf().await?;
            if chunk.is_empty() {
                break;
            }
            if let Some(pos) = chunk.iter().position(|&b| b == b'\n') {
                reader.consume(pos + 1);
                break;
            }
            let len = chunk.len();
            reader.consume(len);
        }
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "JSON-RPC line exceeds maximum length",
        ));
    }
    Ok(Some(n))
}

/// Serve MCP JSON-RPC 2.0 requests over an arbitrary async line stream (`stdin`/`stdout` in
/// production, `tokio::io::duplex` in end-to-end tests).
pub async fn serve_stream<R, W>(
    mut reader: R,
    mut writer: W,
    backend: Arc<dyn SysBackend>,
    cfg: ServerConfig,
) -> std::io::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut initialized = false;
    let mut line = String::new();

    loop {
        let read_res = read_bounded_line(&mut reader, &mut line, MAX_STDIO_LINE_BYTES).await;
        let n = match read_res {
            Ok(None) => break,
            Ok(Some(n)) => n,
            Err(e) if e.kind() == std::io::ErrorKind::InvalidData => {
                let resp = RpcResponse::err(Value::Null, INVALID_REQUEST, e.to_string());
                write_frame(&mut writer, &resp).await?;
                continue;
            }
            Err(e) => return Err(e),
        };
        if n == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let msg: RawRpcMessage = match serde_json::from_str(trimmed) {
            Ok(m) => m,
            Err(e) => {
                let resp = RpcResponse::err(Value::Null, PARSE_ERROR, format!("parse error: {e}"));
                write_frame(&mut writer, &resp).await?;
                continue;
            }
        };

        // Notifications carry no `id` and must never receive a response frame.
        let Some(req_id) = msg.id else {
            continue;
        };

        if msg.jsonrpc.as_deref() != Some("2.0") {
            let resp =
                RpcResponse::err(req_id, INVALID_REQUEST, "expected jsonrpc version '2.0'");
            write_frame(&mut writer, &resp).await?;
            continue;
        }

        let Some(method) = msg.method else {
            let resp = RpcResponse::err(req_id, INVALID_REQUEST, "missing 'method' field");
            write_frame(&mut writer, &resp).await?;
            continue;
        };

        let resp = match method.as_str() {
            "initialize" => {
                initialized = true;
                let ver = negotiate_protocol_version(&msg.params);
                RpcResponse::ok(
                    req_id,
                    json!({
                        "protocolVersion": ver,
                        "capabilities": {
                            "tools": {
                                "listChanged": false
                            }
                        },
                        "serverInfo": {
                            "name": "tb520fu-mcp",
                            "version": env!("CARGO_PKG_VERSION")
                        },
                        "instructions": "联想 Yoga Pad Pro 12.7 (TB520FU) 只读状态查询 MCP 服务。"
                    }),
                )
            }
            "ping" => RpcResponse::ok(req_id, json!({})),
            "tools/list" => {
                if !initialized {
                    RpcResponse::err(
                        req_id,
                        INVALID_REQUEST,
                        "server not initialized: call 'initialize' first",
                    )
                } else {
                    RpcResponse::ok(req_id, build_tools_list(cfg))
                }
            }
            "tools/call" => {
                if !initialized {
                    RpcResponse::err(
                        req_id,
                        INVALID_REQUEST,
                        "server not initialized: call 'initialize' first",
                    )
                } else {
                    match dispatch_tool_call(backend.as_ref(), cfg, msg.params).await {
                        Ok(result) => RpcResponse::ok(req_id, result),
                        Err((code, err_msg)) => RpcResponse::err(req_id, code, err_msg),
                    }
                }
            }
            other => RpcResponse::err(req_id, METHOD_NOT_FOUND, format!("method not found: {other}")),
        };

        write_frame(&mut writer, &resp).await?;
    }

    Ok(())
}

async fn write_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    resp: &RpcResponse,
) -> std::io::Result<()> {
    let encoded = serde_json::to_string(resp)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    writer.write_all(encoded.as_bytes()).await?;
    writer.write_all(b"\n").await?;
    writer.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    use crate::{
        ActiveWifiDto, AudioEndpointDto, AudioStatusDto, BluetoothConnectedDto, BoxFuture,
        BrightnessUpdateDto, DisplayStatusDto, DndUpdateDto, ExternalDisplayDto,
        HighRefreshUpdateDto, LinkAndContainerStatusDto, NetworkStatusDto, PowerProfileUpdateDto,
        PowerStatusDto, PowerTelemetryDto, SuspendLogDto, SuspendLogRowDto, SystemInfoDto,
        VolumeUpdateDto,
    };
    use tokio::io::BufReader;

    struct StubBackend {
        writes: AtomicUsize,
        brightness: Mutex<u8>,
    }

    impl StubBackend {
        fn new() -> Self {
            Self {
                writes: AtomicUsize::new(0),
                brightness: Mutex::new(42),
            }
        }
        fn write_calls(&self) -> usize {
            self.writes.load(Ordering::SeqCst)
        }
    }

    impl SysBackend for StubBackend {
        fn power_status(&self) -> BoxFuture<'_, Result<PowerStatusDto, String>> {
            Box::pin(async {
                Ok(PowerStatusDto {
                    battery_percent: 88,
                    charging: false,
                    usb_online: true,
                    charge_limit_percent: 90,
                    bypass_active: true,
                    battery_maintenance: Some(false),
                    power_profile: "balanced".into(),
                    power_watts: 4.2,
                    battery_temp_c: 31.5,
                    battery_health_pct: 100,
                    skin_temp_c: Some(33.1),
                    cpu_temp_c: Some(39.4),
                    thermal_throttled: Some(false),
                    pen_docked: true,
                    pen_charging: Some(false),
                    pen_level: 90,
                    daemon_reachable: true,
                })
            })
        }

        fn power_telemetry(&self) -> BoxFuture<'_, Result<PowerTelemetryDto, String>> {
            Box::pin(async {
                Ok(PowerTelemetryDto {
                    realtime_watts: Some(3.84),
                    signed_watts: Some(-3.84),
                    current_ma: Some(-960.0),
                    voltage_mv: Some(4000.0),
                    discharging: Some(true),
                    skin_temp_c: Some(33.1),
                    cpu_temp_c: Some(39.4),
                    battery_temp_c: Some(31.5),
                    thermal_throttled: Some(false),
                    thermal_source: "daemon".into(),
                    bypass_active: false,
                    charge_limit_percent: 90,
                    power_profile: "balanced".into(),
                })
            })
        }

        fn display_status(&self) -> BoxFuture<'_, Result<DisplayStatusDto, String>> {
            let b = *self.brightness.lock().unwrap();
            Box::pin(async move {
                Ok(DisplayStatusDto {
                    brightness_percent: Some(b),
                    autobright_enabled: Some(true),
                    ambient_lux: Some(320.0),
                    hbm_level: Some(0),
                    max_hbm_level: Some(2),
                    hbm_throttled: Some(false),
                    edr_active: Some(false),
                    high_refresh_enabled: true,
                    dsi_refresh_hz: Some(120.0),
                    dsi_current_mode: Some("2944x1840@120.000".into()),
                    panel_powered_on: Some(true),
                    dsi_scale: 2.0,
                    dsi_hdr_enabled: true,
                    dsi_hdr_peak_nits: 900,
                    external_output: Some(ExternalDisplayDto {
                        name: "DP-1".into(),
                        enabled: true,
                        current_mode: "3840x2160@120.000".into(),
                        position: "above".into(),
                    }),
                })
            })
        }

        fn audio_status(&self) -> BoxFuture<'_, Result<AudioStatusDto, String>> {
            Box::pin(async {
                Ok(AudioStatusDto {
                    output_volume_percent: 55,
                    output_muted: false,
                    input_volume_percent: 80,
                    input_muted: true,
                    outputs: vec![AudioEndpointDto { id: 48, name: "Speaker".into(), is_default: true }],
                    inputs: vec![AudioEndpointDto { id: 51, name: "Internal Microphone".into(), is_default: true }],
                })
            })
        }

        fn network_status(&self) -> BoxFuture<'_, Result<NetworkStatusDto, String>> {
            Box::pin(async {
                Ok(NetworkStatusDto {
                    wifi_enabled: true,
                    wifi_active: Some(ActiveWifiDto {
                        ssid: "Home5G".into(),
                        security: "WPA3".into(),
                        signal_percent: 86,
                        ipv4: "198.51.100.12".into(),
                        gateway: "198.51.100.1".into(),
                        mac: "02:00:00:11:22:33".into(),
                    }),
                    wired_summary: None,
                    bluetooth_enabled: true,
                    bluetooth_discovering: false,
                    bluetooth_connected_devices: vec![BluetoothConnectedDto {
                        name: "Lenovo Tab Pen Pro".into(),
                        mac: "AA:11:22:33:44:55".into(),
                        kind: "手写笔".into(),
                        battery_percent: Some(90),
                    }],
                })
            })
        }

        fn link_and_container_status(&self) -> BoxFuture<'_, Result<LinkAndContainerStatusDto, String>> {
            Box::pin(async {
                Ok(LinkAndContainerStatusDto {
                    usb_link_present: true,
                    usb_link_carrier: true,
                    usb_operstate: "up".into(),
                    lan_mouse_active: Some(true),
                    lan_mouse_enabled: Some(true),
                    clipd_active: Some(true),
                    clipd_enabled: Some(true),
                    output_filter: "eDP-1".into(),
                    peer_outputs: vec!["eDP-1".into(), "DP-1".into()],
                    waydroid_zui_unit_active: Some(false),
                    waydroid_container_active: Some(true),
                    waydroid_lxc_running: true,
                    zui_kmod_loaded: true,
                    dnd_enabled: false,
                })
            })
        }

        fn suspend_log(&self, limit: usize) -> BoxFuture<'_, Result<SuspendLogDto, String>> {
            Box::pin(async move {
                let entries = vec![SuspendLogRowDto {
                    started_at: "11-26 00:15".into(),
                    duration: "7h 30m".into(),
                    delta_capacity: "89% -> 88% (-1%)".into(),
                    average_power: "13.2 mA".into(),
                }]
                .into_iter()
                .take(limit)
                .collect::<Vec<_>>();
                Ok(SuspendLogDto { limit, count: entries.len(), entries })
            })
        }

        fn system_info(&self) -> BoxFuture<'_, Result<SystemInfoDto, String>> {
            Box::pin(async {
                Ok(SystemInfoDto {
                    kernel: "7.3.6-tb8".into(),
                    os_pretty: "Debian GNU/Linux 13 (trixie)".into(),
                    hostname: "yoga-tb520fu".into(),
                    current_user: "debian".into(),
                    uptime: Some("1 天 2 小时 03 分".into()),
                    uptime_secs: Some(93_784),
                    memory_total: "16 GB".into(),
                    memory_available_mib: Some(11_000),
                    memory_total_mib: Some(15_472),
                    root_storage: "已用 24.5 GB / 128.0 GB".into(),
                    timezone: "Asia/Shanghai".into(),
                    locale: "zh_CN.UTF-8".into(),
                    ntp_enabled: true,
                })
            })
        }

        fn set_brightness(&self, percent: u8) -> BoxFuture<'_, Result<BrightnessUpdateDto, String>> {
            self.writes.fetch_add(1, Ordering::SeqCst);
            *self.brightness.lock().unwrap() = percent;
            Box::pin(async move {
                Ok(BrightnessUpdateDto { brightness_percent: percent, autobright_enabled: Some(false) })
            })
        }

        fn set_volume(&self, percent: u8, muted: Option<bool>) -> BoxFuture<'_, Result<VolumeUpdateDto, String>> {
            self.writes.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                Ok(VolumeUpdateDto { output_volume_percent: percent, output_muted: muted.unwrap_or(false) })
            })
        }

        fn set_power_profile(&self, profile: String) -> BoxFuture<'_, Result<PowerProfileUpdateDto, String>> {
            self.writes.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move { Ok(PowerProfileUpdateDto { power_profile: profile }) })
        }

        fn set_high_refresh(&self, enabled: bool) -> BoxFuture<'_, Result<HighRefreshUpdateDto, String>> {
            self.writes.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move { Ok(HighRefreshUpdateDto { high_refresh_enabled: enabled }) })
        }

        fn set_dnd(&self, enabled: bool) -> BoxFuture<'_, Result<DndUpdateDto, String>> {
            self.writes.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move { Ok(DndUpdateDto { dnd_enabled: enabled }) })
        }
    }

    async fn roundtrip(
        client_w: &mut (impl AsyncWrite + Unpin),
        client_r: &mut (impl AsyncBufRead + Unpin),
        req: Value,
    ) -> Value {
        let s = serde_json::to_string(&req).unwrap();
        client_w.write_all(s.as_bytes()).await.unwrap();
        client_w.write_all(b"\n").await.unwrap();
        client_w.flush().await.unwrap();

        let mut line = String::new();
        let n = client_r.read_line(&mut line).await.unwrap();
        assert!(n > 0, "expected JSON-RPC reply line");
        serde_json::from_str(&line).unwrap()
    }

    #[tokio::test]
    async fn e2e_readonly_default_hides_and_blocks_all_write_tools() {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (srv_r, srv_w) = tokio::io::split(server_io);
        let (cli_r, mut cli_w) = tokio::io::split(client_io);
        let mut cli_r = BufReader::new(cli_r);

        let stub = Arc::new(StubBackend::new());
        let stub_srv = stub.clone();
        let srv_task = tokio::spawn(async move {
            serve_stream(BufReader::new(srv_r), srv_w, stub_srv, ServerConfig { allow_write: false })
                .await
                .unwrap();
        });

        let pre = roundtrip(&mut cli_w, &mut cli_r, json!({"jsonrpc": "2.0", "id": 0, "method": "tools/list"})).await;
        assert_eq!(pre["error"]["code"], INVALID_REQUEST);

        let _ = roundtrip(
            &mut cli_w,
            &mut cli_r,
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-03-26"}}),
        )
        .await;
        cli_w.write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n").await.unwrap();
        cli_w.flush().await.unwrap();

        let list_resp = roundtrip(&mut cli_w, &mut cli_r, json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})).await;
        let tools = list_resp["result"]["tools"].as_array().unwrap();
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(
            names,
            vec![
                "power_status",
                "get_power_telemetry",
                "display_status",
                "audio_status",
                "network_status",
                "get_link_and_container_status",
                "suspend_log",
                "system_info"
            ]
        );
        for t in tools {
            assert_eq!(t["annotations"]["readOnlyHint"], true);
        }

        let tele = roundtrip(&mut cli_w, &mut cli_r, json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "get_power_telemetry"}})).await;
        assert_eq!(tele["result"]["structuredContent"]["realtime_watts"], 3.84);

        let link = roundtrip(&mut cli_w, &mut cli_r, json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "get_link_and_container_status"}})).await;
        assert_eq!(link["result"]["structuredContent"]["usb_link_carrier"], true);

        let disp = roundtrip(&mut cli_w, &mut cli_r, json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"name": "display_status"}})).await;
        assert_eq!(disp["result"]["structuredContent"]["dsi_refresh_hz"], 120.0);

        let sys = roundtrip(&mut cli_w, &mut cli_r, json!({"jsonrpc": "2.0", "id": 6, "method": "tools/call", "params": {"name": "system_info"}})).await;
        assert_eq!(sys["result"]["structuredContent"]["uptime_secs"], 93_784);
        assert_eq!(sys["result"]["structuredContent"]["memory_available_mib"], 11_000);

        for (id, call) in [
            (10, json!({"name": "set_brightness", "arguments": {"percent": 60}})),
            (11, json!({"name": "set_volume", "arguments": {"percent": 30, "muted": true}})),
            (12, json!({"name": "set_power_profile", "arguments": {"profile": "power-saver"}})),
            (13, json!({"name": "set_high_refresh", "arguments": {"enabled": false}})),
            (14, json!({"name": "set_dnd", "arguments": {"enabled": true}})),
            (15, json!({"name": "reboot_android", "arguments": {}})),
        ] {
            let denied = roundtrip(&mut cli_w, &mut cli_r, json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": call})).await;
            assert_eq!(denied["error"]["code"], PERMISSION_DENIED);
        }
        assert_eq!(stub.write_calls(), 0);

        cli_w.shutdown().await.unwrap();
        drop(cli_w);
        drop(cli_r);
        srv_task.await.unwrap();
    }

    #[tokio::test]
    async fn e2e_allow_write_executes_allowlist_and_rejects_bad_or_forbidden_calls() {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (srv_r, srv_w) = tokio::io::split(server_io);
        let (cli_r, mut cli_w) = tokio::io::split(client_io);
        let mut cli_r = BufReader::new(cli_r);

        let stub = Arc::new(StubBackend::new());
        let stub_srv = stub.clone();
        let srv_task = tokio::spawn(async move {
            serve_stream(BufReader::new(srv_r), srv_w, stub_srv, ServerConfig { allow_write: true })
                .await
                .unwrap();
        });

        let _ = roundtrip(
            &mut cli_w,
            &mut cli_r,
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18"}}),
        )
        .await;

        let list_resp = roundtrip(&mut cli_w, &mut cli_r, json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})).await;
        let tools = list_resp["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 13);

        let r1 = roundtrip(&mut cli_w, &mut cli_r, json!({"jsonrpc": "2.0", "id": 10, "method": "tools/call", "params": {"name": "set_brightness", "arguments": {"percent": 75}}})).await;
        assert_eq!(r1["result"]["structuredContent"]["brightness_percent"], 75);

        let r2 = roundtrip(&mut cli_w, &mut cli_r, json!({"jsonrpc": "2.0", "id": 11, "method": "tools/call", "params": {"name": "set_volume", "arguments": {"percent": 40, "muted": true}}})).await;
        assert_eq!(r2["result"]["structuredContent"]["output_volume_percent"], 40);
        assert_eq!(r2["result"]["structuredContent"]["output_muted"], true);

        let r3 = roundtrip(&mut cli_w, &mut cli_r, json!({"jsonrpc": "2.0", "id": 12, "method": "tools/call", "params": {"name": "set_power_profile", "arguments": {"profile": "power-saver"}}})).await;
        assert_eq!(r3["result"]["structuredContent"]["power_profile"], "power-saver");

        let r4 = roundtrip(&mut cli_w, &mut cli_r, json!({"jsonrpc": "2.0", "id": 13, "method": "tools/call", "params": {"name": "set_high_refresh", "arguments": {"enabled": false}}})).await;
        assert_eq!(r4["result"]["structuredContent"]["high_refresh_enabled"], false);

        let r5 = roundtrip(&mut cli_w, &mut cli_r, json!({"jsonrpc": "2.0", "id": 14, "method": "tools/call", "params": {"name": "set_dnd", "arguments": {"enabled": true}}})).await;
        assert_eq!(r5["result"]["structuredContent"]["dnd_enabled"], true);
        assert_eq!(stub.write_calls(), 5);

        for (id, bad) in [
            (20, json!({"name": "set_brightness", "arguments": {"percent": 0}})),
            (21, json!({"name": "set_brightness", "arguments": {"percent": 150}})),
            (22, json!({"name": "set_brightness", "arguments": {"percent": 50.5}})),
            (23, json!({"name": "set_brightness", "arguments": {"percent": 50, "extra": 1}})),
            (24, json!({"name": "set_volume", "arguments": {"percent": -1}})),
            (25, json!({"name": "set_volume", "arguments": {"percent": 101}})),
            (26, json!({"name": "set_volume", "arguments": {"percent": 50, "muted": "yes"}})),
            (27, json!({"name": "set_power_profile", "arguments": {"profile": "powersave"}})),
            (28, json!({"name": "set_power_profile", "arguments": {"profile": "turbo"}})),
            (29, json!({"name": "set_high_refresh", "arguments": {"enabled": 1}})),
            (30, json!({"name": "set_dnd", "arguments": {}})),
        ] {
            let resp = roundtrip(&mut cli_w, &mut cli_r, json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": bad})).await;
            assert_eq!(resp["error"]["code"], INVALID_PARAMS, "id={id} got {resp}");
        }
        assert_eq!(stub.write_calls(), 5);

        for (id, forbidden) in [
            (40, "reboot_android"),
            (41, "power_off"),
            (42, "shutdown"),
            (43, "change_password"),
            (44, "connect_wifi"),
            (45, "set_charge_limit"),
            (46, "exec_shell"),
        ] {
            let denied = roundtrip(&mut cli_w, &mut cli_r, json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": forbidden}})).await;
            assert_eq!(denied["error"]["code"], PERMISSION_DENIED);
        }

        let unk = roundtrip(&mut cli_w, &mut cli_r, json!({"jsonrpc": "2.0", "id": 50, "method": "tools/call", "params": {"name": "nonexistent_tool"}})).await;
        assert_eq!(unk["error"]["code"], INVALID_PARAMS);
        assert_eq!(stub.write_calls(), 5);

        cli_w.shutdown().await.unwrap();
        drop(cli_w);
        drop(cli_r);
        srv_task.await.unwrap();
    }
}
