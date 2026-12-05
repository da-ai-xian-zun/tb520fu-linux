// SPDX-License-Identifier: MIT
use std::{env, io, path::PathBuf, process::ExitCode, time::Duration};
use tb520fu_assistant::{
    capture_mic_utterance, default_config_path, load_file_config, run_conversation,
    AssistantConfig, FileConfig, GeminiProvider, LlmProvider, McpClient, OpenAiCompatProvider,
    PngAttachment, ProviderKind,
};
fn print_usage() {
    eprintln!(
        "Usage: tb520fu-assistant [OPTIONS] [PROMPT]\n\
         Options:\n  \
           --config <PATH>       0600 TOML config (default: ~/.config/tb520fu/assistant.toml)\n  \
           --provider <KIND>     openai | gemini\n  \
           --endpoint <URL>      LLM base URL (http:// or https://)\n  \
           --model <NAME>        Model identifier\n  \
           --prompt, -p <TEXT>   User text prompt\n  \
           --voice               Capture one utterance from tb520fu-asr.sock (mic)\n  \
           --image <PNG_PATH>    Attach circle-to-screen PNG screenshot\n  \
           --mcp-bin <PATH>      Path to tb520fu-mcp binary\n  \
           --asr-sock <PATH>     Path to tb520fu-asr.sock\n  \
           --max-turns <N>       Max tool-calling rounds (1..=16, default 5)\n  \
           --allow-write         Explicitly pass --allow-write to tb520fu-mcp\n  \
           -h, --help            Show help\n\
         Credentials: TB520FU_ASSISTANT_API_KEY or 0600 config/key file only (never CLI argv)."
    );
}
#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    match run_cli().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => { eprintln!("tb520fu-assistant: {e}"); ExitCode::FAILURE }
    }
}
async fn run_cli() -> io::Result<()> {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() || args.iter().any(|a| matches!(a.as_str(), "-h" | "--help")) {
        print_usage();
        return Ok(());
    }
    let (mut cfg_path, mut ov_provider) = (None::<PathBuf>, None::<ProviderKind>);
    let (mut ov_endpoint, mut ov_model, mut prompt_opt) = (None, None, None::<String>);
    let (mut use_voice, mut allow_write) = (false, false);
    let (mut img_path, mut mcp_bin, mut asr_sock, mut max_turns) = (None::<PathBuf>, None, None, None);
    let mut free_words = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--api-key" => {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "--api-key on CLI is forbidden; use TB520FU_ASSISTANT_API_KEY or a 0600 config file",
                ));
            }
            "--config" => { i += 1; cfg_path = Some(PathBuf::from(args.get(i).ok_or_else(|| bad_arg("--config"))?)); }
            "--provider" => {
                i += 1;
                ov_provider = Some(match args.get(i).map(String::as_str) {
                    Some("openai" | "openai-compat") => ProviderKind::OpenAi,
                    Some("gemini") => ProviderKind::Gemini,
                    _ => return Err(bad_arg("--provider expects openai or gemini")),
                });
            }
            "--endpoint" => { i += 1; ov_endpoint = Some(args.get(i).ok_or_else(|| bad_arg("--endpoint"))?.clone()); }
            "--model" => { i += 1; ov_model = Some(args.get(i).ok_or_else(|| bad_arg("--model"))?.clone()); }
            "--prompt" | "-p" => { i += 1; prompt_opt = Some(args.get(i).ok_or_else(|| bad_arg("--prompt"))?.clone()); }
            "--voice" => use_voice = true,
            "--allow-write" => allow_write = true,
            "--image" => { i += 1; img_path = Some(PathBuf::from(args.get(i).ok_or_else(|| bad_arg("--image"))?)); }
            "--mcp-bin" => { i += 1; mcp_bin = Some(PathBuf::from(args.get(i).ok_or_else(|| bad_arg("--mcp-bin"))?)); }
            "--asr-sock" => { i += 1; asr_sock = Some(PathBuf::from(args.get(i).ok_or_else(|| bad_arg("--asr-sock"))?)); }
            "--max-turns" => {
                i += 1;
                max_turns = Some(args.get(i).and_then(|s| s.parse::<usize>().ok()).ok_or_else(|| bad_arg("--max-turns"))?);
            }
            other if other.starts_with('-') => return Err(bad_arg(other)),
            word => free_words.push(word.to_string()),
        }
        i += 1;
    }
    let resolved_cfg_path = cfg_path.clone().unwrap_or_else(default_config_path);
    let mut fc = if cfg_path.is_some() || resolved_cfg_path.exists() {
        load_file_config(&resolved_cfg_path)?
    } else {
        FileConfig::default()
    };
    if let Some(p) = ov_provider { fc.provider = Some(p); }
    if let Some(e) = ov_endpoint { fc.endpoint = Some(e); }
    if let Some(m) = ov_model { fc.model = Some(m); }
    if allow_write { fc.allow_write = true; }
    if let Some(b) = mcp_bin { fc.mcp_bin = Some(b); }
    if let Some(s) = asr_sock { fc.asr_socket = Some(s); }
    if let Some(t) = max_turns { fc.max_tool_turns = Some(t); }
    let cfg = AssistantConfig::from_file_and_env(fc)?;
    let screenshot = img_path.as_deref().map(PngAttachment::load_path).transpose()?;
    let mut prompt_parts = Vec::new();
    if use_voice {
        prompt_parts.push(capture_mic_utterance(&cfg.asr_socket, Duration::from_millis(cfg.asr_timeout_ms)).await?);
    }
    if let Some(p) = prompt_opt { prompt_parts.push(p); }
    if !free_words.is_empty() { prompt_parts.push(free_words.join(" ")); }
    let mut mcp = McpClient::spawn(&cfg.mcp_bin, cfg.allow_write, Duration::from_millis(cfg.mcp_timeout_ms)).await?;
    let provider_box: Box<dyn LlmProvider> = match cfg.provider {
        ProviderKind::OpenAi => Box::new(OpenAiCompatProvider::new(&cfg.endpoint, &cfg.model, cfg.api_key.clone())),
        ProviderKind::Gemini => Box::new(GeminiProvider::new(&cfg.endpoint, &cfg.model, cfg.api_key.clone())),
    };
    let out = run_conversation(provider_box.as_ref(), &mut mcp, prompt_parts.join("\n"), screenshot, cfg.max_tool_turns).await?;
    println!("{}", out.answer);
    Ok(())
}
fn bad_arg(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, format!("invalid CLI argument: {msg}"))
}
