// SPDX-License-Identifier: MIT
//! Lightweight voice and circle-to-screen assistant orchestrator for TB520FU (`tb520fu-assistant`).
pub mod asr_client;
pub mod b64;
pub mod config;
pub mod http;
pub mod llm;
pub mod mcp_client;
pub use asr_client::{capture_mic_utterance, MAX_ASR_LINE_BYTES};
pub use b64::{decode_base64, encode_base64, parse_pem_certificates, PngAttachment, MAX_IMAGE_BYTES, PNG_MAGIC};
pub use config::{
    default_asr_socket_path, default_config_path, load_file_config, read_secret_file_0600,
    AssistantConfig, FileConfig, ProviderKind, SecretApiKey, DEFAULT_MAX_TOOL_TURNS,
};
pub use llm::{
    run_conversation, AssistantResult, ChatMessage, GeminiProvider, LlmProvider, LlmTurnOutput,
    OpenAiCompatProvider, ToolCall,
};
pub use mcp_client::{read_bounded_line, McpClient, McpToolDef, McpToolOutput, MAX_MCP_LINE_BYTES};
