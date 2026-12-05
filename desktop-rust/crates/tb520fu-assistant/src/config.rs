// SPDX-License-Identifier: MIT
//! Configuration and `0600` non-symlink credential loading with redaction guards.
use serde::Deserialize;
use std::{
    env, fmt,
    fs::{self, OpenOptions},
    io::{self, Read},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};
pub const DEFAULT_MAX_TOOL_TURNS: usize = 5;
pub const MAX_ALLOWED_TOOL_TURNS: usize = 16;
pub const DEFAULT_MCP_TIMEOUT_MS: u64 = 5_000;
pub const DEFAULT_ASR_TIMEOUT_MS: u64 = 15_000;
const MAX_CONFIG_BYTES: u64 = 64 * 1024;
#[derive(Clone, Default, PartialEq, Eq)]
pub struct SecretApiKey(String);
impl SecretApiKey {
    pub fn new(raw: impl Into<String>) -> Self { Self(raw.into().trim().to_string()) }
    pub fn is_empty(&self) -> bool { self.0.is_empty() }
    pub(crate) fn expose(&self) -> &str { &self.0 }
}
impl fmt::Debug for SecretApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str("\"[REDACTED]\"") }
}
impl fmt::Display for SecretApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str("[REDACTED]") }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderKind {
    #[serde(alias = "openai-compat", alias = "openai_compat")]
    OpenAi,
    Gemini,
}
#[derive(Debug, Default, Deserialize)]
pub struct FileConfig {
    pub provider: Option<ProviderKind>,
    pub endpoint: Option<String>,
    pub model: Option<String>,
    pub api_key: Option<String>,
    pub api_key_file: Option<PathBuf>,
    #[serde(default)]
    pub allow_write: bool,
    pub max_tool_turns: Option<usize>,
    pub mcp_timeout_ms: Option<u64>,
    pub asr_timeout_ms: Option<u64>,
    pub mcp_bin: Option<PathBuf>,
    pub asr_socket: Option<PathBuf>,
}
#[derive(Debug, Clone)]
pub struct AssistantConfig {
    pub provider: ProviderKind,
    pub endpoint: String,
    pub model: String,
    pub api_key: SecretApiKey,
    pub allow_write: bool,
    pub max_tool_turns: usize,
    pub mcp_timeout_ms: u64,
    pub asr_timeout_ms: u64,
    pub mcp_bin: PathBuf,
    pub asr_socket: PathBuf,
}
pub fn default_config_path() -> PathBuf {
    env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).filter(|p| p.is_absolute())
        .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("tb520fu/assistant.toml")
}
pub fn default_asr_socket_path() -> PathBuf {
    env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).filter(|p| p.is_absolute())
        .unwrap_or_else(|| PathBuf::from(format!("/run/user/{}", unsafe { libc::geteuid() })))
        .join("tb520fu-asr.sock")
}
pub fn read_secret_file_0600(path: &Path) -> io::Result<String> {
    if fs::symlink_metadata(path)?.file_type().is_symlink() {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "refusing symlink config/key file"));
    }
    let f = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(path)?;
    let meta = f.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "config path is not a regular file"));
    }
    let mode = meta.permissions().mode() & 0o777;
    if (mode & 0o077) != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("insecure mode {mode:04o} on {}; must be 0600", path.display()),
        ));
    }
    if meta.len() > MAX_CONFIG_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "config file exceeds 64 KiB limit"));
    }
    let mut buf = String::new();
    f.take(MAX_CONFIG_BYTES + 1).read_to_string(&mut buf)?;
    if buf.len() as u64 > MAX_CONFIG_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "config file exceeds 64 KiB limit"));
    }
    Ok(buf)
}
pub fn load_file_config(path: &Path) -> io::Result<FileConfig> {
    toml::from_str(&read_secret_file_0600(path)?)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("invalid config TOML: {e}")))
}
impl AssistantConfig {
    pub fn from_file_and_env(fc: FileConfig) -> io::Result<Self> {
        let provider = fc.provider.unwrap_or(ProviderKind::OpenAi);
        let endpoint = fc.endpoint.or_else(|| env::var("TB520FU_ASSISTANT_ENDPOINT").ok())
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing LLM endpoint URL"))?;
        let model = fc.model.or_else(|| env::var("TB520FU_ASSISTANT_MODEL").ok())
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing LLM model name"))?;
        let key_str = if let Ok(v) = env::var("TB520FU_ASSISTANT_API_KEY") {
            v
        } else if let Some(ref kp) = fc.api_key_file {
            read_secret_file_0600(kp)?
        } else {
            fc.api_key.unwrap_or_default()
        };
        let api_key = SecretApiKey::new(key_str);
        if api_key.is_empty() {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "missing API key"));
        }
        let turns = fc.max_tool_turns.unwrap_or(DEFAULT_MAX_TOOL_TURNS);
        if turns == 0 || turns > MAX_ALLOWED_TOOL_TURNS {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "max_tool_turns out of range 1..=16"));
        }
        Ok(Self {
            provider,
            endpoint: endpoint.trim().to_string(),
            model: model.trim().to_string(),
            api_key,
            allow_write: fc.allow_write,
            max_tool_turns: turns,
            mcp_timeout_ms: fc.mcp_timeout_ms.unwrap_or(DEFAULT_MCP_TIMEOUT_MS).max(100),
            asr_timeout_ms: fc.asr_timeout_ms.unwrap_or(DEFAULT_ASR_TIMEOUT_MS).max(200),
            mcp_bin: fc.mcp_bin.unwrap_or_else(|| PathBuf::from("tb520fu-mcp")),
            asr_socket: fc.asr_socket.unwrap_or_else(default_asr_socket_path),
        })
    }
}
