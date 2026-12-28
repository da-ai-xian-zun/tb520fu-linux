// SPDX-License-Identifier: MIT
//! CLI and socket-activated daemon entry point for `tb520fu-asr`.

use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use tb520fu_asr::{
    bind_or_adopt_listener, default_socket_path, read_wav, serve_with_listener, AsrEngine,
    AsrEvent, EngineConfig, LazySherpaBackend, PipeWireSubprocessCapture, ServerConfig,
    DEFAULT_CHUNK_MS, DEFAULT_IDLE_TIMEOUT_SECS, DEFAULT_MODEL_DIR, LIVE_CHUNK_MS,
};

#[derive(Debug, PartialEq, Eq)]
enum Subcommand {
    Transcribe {
        fast: bool,
        wav_path: PathBuf,
    },
    Serve {
        socket_path: Option<PathBuf>,
        idle_timeout_secs: u64,
    },
}

#[derive(Debug, PartialEq, Eq)]
struct CliArgs {
    model_dir: PathBuf,
    threads: usize,
    sub: Subcommand,
}

enum ParseOutcome {
    Run(CliArgs),
    Help,
    Version,
}

fn usage() -> &'static str {
    "Usage:\n  tb520fu-asr [--model-dir DIR] [--threads N] transcribe [--fast] <FILE.wav>\n  tb520fu-asr [--model-dir DIR] [--threads N] serve [--socket PATH] [--idle-timeout SECS]\n\nOptions:\n  --model-dir DIR       Model directory (default: /usr/share/tb520fu-asr/model)\n  --threads N           ONNX Runtime intra-op CPU threads (default: 1)\n  --fast                Feed 100 ms chunks without sleep and print RTF stats to stderr\n  --socket PATH         Unix socket path (default: $XDG_RUNTIME_DIR/tb520fu-asr.sock)\n  --idle-timeout SECS   Auto-exit after SECS with 0 clients (default: 60)\n  -h, --help            Show this help message\n  -V, --version         Show version"
}

fn parse_cli<I, S>(iter: I) -> Result<ParseOutcome, String>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let mut model_dir = PathBuf::from(DEFAULT_MODEL_DIR);
    let mut threads: usize = 1;
    let mut fast = false;
    let mut socket_path: Option<PathBuf> = None;
    let mut idle_timeout_secs: u64 = DEFAULT_IDLE_TIMEOUT_SECS;
    let mut mode: Option<&str> = None;
    let mut wav_path: Option<PathBuf> = None;

    let mut args = iter.into_iter().map(Into::into);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok(ParseOutcome::Help),
            "-V" | "--version" => return Ok(ParseOutcome::Version),
            "--model-dir" => {
                model_dir = PathBuf::from(args.next().ok_or("--model-dir requires a path")?);
            }
            "--threads" => {
                let v = args.next().ok_or("--threads requires a positive integer")?;
                let n: usize = v.parse().map_err(|_| format!("invalid --threads value: {v}"))?;
                if !(1..=32).contains(&n) {
                    return Err(format!("--threads must be in 1..=32 (got {n})"));
                }
                threads = n;
            }
            "--fast" => fast = true,
            "--socket" => {
                socket_path = Some(PathBuf::from(args.next().ok_or("--socket requires a path")?));
            }
            "--idle-timeout" => {
                let v = args.next().ok_or("--idle-timeout requires seconds")?;
                idle_timeout_secs = v
                    .parse()
                    .map_err(|_| format!("invalid --idle-timeout value: {v}"))?;
            }
            "transcribe" if mode.is_none() => mode = Some("transcribe"),
            "serve" if mode.is_none() => mode = Some("serve"),
            other if other.starts_with('-') => return Err(format!("unknown option: {other}")),
            pos if mode.is_none() => {
                return Err(format!(
                    "unknown subcommand '{pos}' (expected 'transcribe' or 'serve')"
                ));
            }
            pos if mode == Some("transcribe") && wav_path.is_none() => {
                wav_path = Some(PathBuf::from(pos));
            }
            extra => return Err(format!("unexpected extra argument: {extra}")),
        }
    }

    let sub = match mode {
        Some("transcribe") => Subcommand::Transcribe {
            fast,
            wav_path: wav_path.ok_or("missing <FILE.wav> path for 'transcribe'")?,
        },
        Some("serve") => {
            if fast {
                return Err("--fast is only valid with 'transcribe'".into());
            }
            Subcommand::Serve {
                socket_path,
                idle_timeout_secs,
            }
        }
        _ => return Err("missing subcommand ('transcribe' or 'serve')".into()),
    };

    Ok(ParseOutcome::Run(CliArgs {
        model_dir,
        threads,
        sub,
    }))
}

fn emit_events(stdout: &mut impl Write, events: &[AsrEvent]) -> Result<(), String> {
    if events.is_empty() {
        return Ok(());
    }
    for ev in events {
        writeln!(stdout, "{}", ev.to_json_line().map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
    }
    stdout.flush().map_err(|e| e.to_string())
}

static SIG_STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_sig(_sig: libc::c_int) {
    SIG_STOP.store(true, Ordering::SeqCst);
}

fn run(cli: CliArgs) -> Result<(), String> {
    match cli.sub {
        Subcommand::Transcribe { fast, wav_path } => {
            let wav = read_wav(&wav_path)?;
            let audio_secs = wav.duration_secs();

            let t_load = Instant::now();
            let engine = AsrEngine::new(EngineConfig {
                model_dir: cli.model_dir,
                num_threads: cli.threads,
                ..EngineConfig::default()
            })
            .map_err(|e| e.to_string())?;
            let mut session = engine.start_session().map_err(|e| e.to_string())?;
            let load_secs = t_load.elapsed().as_secs_f64();

            let mut out = io::stdout().lock();
            let t_decode = Instant::now();
            for (idx, chunk) in wav.chunks_ms(DEFAULT_CHUNK_MS).enumerate() {
                let events = session
                    .accept_pcm_f32(chunk, wav.sample_rate, wav.channels)
                    .map_err(|e| e.to_string())?;
                emit_events(&mut out, &events)?;
                if !fast {
                    let target = Duration::from_millis(u64::from(DEFAULT_CHUNK_MS) * ((idx as u64) + 1));
                    if let Some(rem) = target.checked_sub(t_decode.elapsed()) {
                        thread::sleep(rem);
                    }
                }
            }
            emit_events(&mut out, &session.finish().map_err(|e| e.to_string())?)?;
            let decode_secs = t_decode.elapsed().as_secs_f64();

            if fast {
                let rtf = if audio_secs > 0.0 {
                    decode_secs / audio_secs
                } else {
                    0.0
                };
                eprintln!(
                    "tb520fu-asr: audio={audio_secs:.3}s load={load_secs:.3}s decode={decode_secs:.3}s rtf={rtf:.4} threads={} family={} runtime={} model={}",
                    engine.num_threads(),
                    engine.resolved_model().kind.family_name(),
                    engine.runtime_version(),
                    engine.resolved_model().root_dir.display()
                );
            }
            Ok(())
        }
        Subcommand::Serve {
            socket_path,
            idle_timeout_secs,
        } => {
            unsafe {
                libc::signal(libc::SIGPIPE, libc::SIG_IGN);
                libc::signal(libc::SIGTERM, handle_sig as *const () as libc::sighandler_t);
                libc::signal(libc::SIGINT, handle_sig as *const () as libc::sighandler_t);
            }
            let sock = match socket_path {
                Some(p) => p,
                None => default_socket_path()?,
            };
            let (listener, sd_owned) = bind_or_adopt_listener(&sock)?;
            let backend = Arc::new(LazySherpaBackend::new(EngineConfig {
                model_dir: cli.model_dir,
                num_threads: cli.threads,
                ..EngineConfig::default()
            }));
            let capture = Arc::new(PipeWireSubprocessCapture);
            let shutdown = Arc::new(AtomicBool::new(false));
            let shutdown_watcher = Arc::clone(&shutdown);
            thread::spawn(move || {
                while !SIG_STOP.load(Ordering::SeqCst) {
                    thread::sleep(Duration::from_millis(200));
                }
                shutdown_watcher.store(true, Ordering::SeqCst);
            });

            let res = serve_with_listener(
                listener,
                ServerConfig {
                    idle_timeout: Duration::from_secs(idle_timeout_secs),
                    chunk_ms: LIVE_CHUNK_MS,
                },
                backend,
                capture,
                shutdown,
            );
            if !sd_owned {
                let _ = std::fs::remove_file(&sock);
            }
            res
        }
    }
}

fn main() -> ExitCode {
    match parse_cli(std::env::args().skip(1)) {
        Ok(ParseOutcome::Help) => {
            println!("{}", usage());
            ExitCode::SUCCESS
        }
        Ok(ParseOutcome::Version) => {
            println!("tb520fu-asr {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Ok(ParseOutcome::Run(cli)) => match run(cli) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("tb520fu-asr error: {e}");
                ExitCode::FAILURE
            }
        },
        Err(e) => {
            eprintln!("tb520fu-asr error: {e}\n\n{}", usage());
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_argument_parsing_supports_transcribe_and_serve() {
        let Ok(ParseOutcome::Run(a)) = parse_cli([
            "--model-dir",
            "/tmp/m1",
            "--threads",
            "4",
            "transcribe",
            "--fast",
            "s.wav",
        ]) else {
            panic!("expected Run")
        };
        assert_eq!(a.model_dir, PathBuf::from("/tmp/m1"));
        assert_eq!(a.threads, 4);
        assert_eq!(
            a.sub,
            Subcommand::Transcribe {
                fast: true,
                wav_path: PathBuf::from("s.wav")
            }
        );

        let Ok(ParseOutcome::Run(b)) = parse_cli(["serve", "--idle-timeout", "45"]) else {
            panic!("expected Serve")
        };
        assert_eq!(b.model_dir, PathBuf::from(DEFAULT_MODEL_DIR));
        assert_eq!(
            b.sub,
            Subcommand::Serve {
                socket_path: None,
                idle_timeout_secs: 45
            }
        );

        assert!(parse_cli(["transcribe"]).is_err());
        assert!(parse_cli(["--threads", "0", "serve"]).is_err());
    }
}
