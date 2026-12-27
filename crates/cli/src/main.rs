use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::{Parser, Subcommand};
use rustrec_core::{
    default_socket_path, AppConfig, IpcData, IpcRequest, IpcResponse, RecorderState,
};
use rustrec_daemon::client;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(name = "rustrec", about = "RustRec — yerel oyun klibi (instant replay) yöneticisi")]
struct Cli {
    /// Özel daemon Unix socket yolu
    #[arg(long, global = true)]
    socket: Option<PathBuf>,

    /// Özel config.toml yolu
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum RecordAction {
    /// Uzun (tam oturum) kaydını başlat
    Start,
    /// Uzun (tam oturum) kaydını bitir ve kaydet
    Stop,
    /// Uzun (tam oturum) kaydını başlat/bitir
    Toggle,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Arka plan daemon servisini başlat
    Daemon {
        /// Açılışta replay kaydını otomatik başlat
        #[arg(long)]
        autostart: bool,
    },
    /// Anlık klip kaydını başlat
    Start,
    /// Anlık klip kaydını durdur
    Stop,
    /// Anlık klip kaydını aç/kapat
    Toggle,
    /// Uzun (tam oturum) manuel kaydını yönet
    Record {
        #[command(subcommand)]
        action: RecordAction,
    },
    /// Mikrofonu sessize al / aç
    MuteMic,
    /// Anlık klip kaydet (son X saniye veya tüm süre)
    Save {
        /// Kaydedilecek son saniye sayısı (boş bırakılırsa tüm süre)
        #[arg(long)]
        seconds: Option<u32>,
    },
    /// Daemon ve kayıt durumunu göster
    Status {
        /// JSON formatında yazdır
        #[arg(long)]
        json: bool,
    },
    /// config.toml dosyasını yeniden yükle
    Reload,
    /// Arka plan daemon servisini kapat
    Shutdown,
    /// Klipleri programlara göre özetle
    List,
    /// config.toml dosya yolunu yazdır
    ConfigPath,
    /// gpu-screen-recorder `-sc` kancası için dahili komut
    #[command(hide = true)]
    InternalPostSave {
        raw_path: PathBuf,
        #[arg(default_value = "replay")]
        save_type: String,
    },
}

fn resolve_socket(cli: &Cli) -> PathBuf {
    cli.socket.clone().unwrap_or_else(default_socket_path)
}

fn resolve_config_path(cli: &Cli) -> Result<PathBuf, String> {
    match &cli.config {
        Some(path) => Ok(path.clone()),
        None => AppConfig::default_path().map_err(|e| e.to_string()),
    }
}

fn init_tracing(daemon_mode: bool) {
    let default_filter = if daemon_mode { "info" } else { "warn" };
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_filter));
    let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();
}

fn run(cli: Cli) -> Result<(), String> {
    let socket = resolve_socket(&cli);

    match &cli.command {
        Commands::Daemon { autostart } => {
            init_tracing(true);
            let config_path = resolve_config_path(&cli)?;
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .map_err(|e| format!("Tokio runtime başlatılamadı: {e}"))?;
            rt.block_on(rustrec_daemon::run_daemon(config_path, socket, *autostart))
                .map_err(|e| e.to_string())
        }
        Commands::ConfigPath => {
            let config_path = resolve_config_path(&cli)?;
            println!("{}", config_path.display());
            Ok(())
        }
        Commands::List => {
            let config_path = resolve_config_path(&cli)?;
            let config = AppConfig::load_or_create(&config_path).map_err(|e| e.to_string())?;
            let clips = rustrec_media::scan_library(&config).map_err(|e| e.to_string())?;
            if clips.is_empty() {
                println!("Henüz kayıtlı klip yok ({})", config.general.clips_dir.display());
                return Ok(());
            }

            let mut by_game: BTreeMap<String, Vec<_>> = BTreeMap::new();
            for clip in clips {
                by_game
                    .entry(clip.game.folder_name.clone())
                    .or_default()
                    .push(clip);
            }

            for (game, items) in by_game {
                let total_bytes: u64 = items.iter().map(|c| c.file_size_bytes).sum();
                let total_mb = total_bytes as f64 / (1024.0 * 1024.0);
                println!("{game} ({} klip, {total_mb:.1} MB)", items.len());
                for item in items {
                    let name = item
                        .file_path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("?");
                    println!("  - {name} ({:.1} sn)", item.duration_secs);
                }
            }
            Ok(())
        }
        Commands::Start => {
            init_tracing(false);
            let resp = client::send_request(&socket, &IpcRequest::StartReplay, Duration::from_secs(10))
                .map_err(|e| e.to_string())?;
            handle_response(resp, false)
        }
        Commands::Stop => {
            init_tracing(false);
            let resp = client::send_request(&socket, &IpcRequest::StopReplay, Duration::from_secs(10))
                .map_err(|e| e.to_string())?;
            handle_response(resp, false)
        }
        Commands::Toggle => {
            init_tracing(false);
            let resp =
                client::send_request(&socket, &IpcRequest::ToggleReplay, Duration::from_secs(10))
                    .map_err(|e| e.to_string())?;
            handle_response(resp, false)
        }
        Commands::Record { action } => {
            init_tracing(false);
            let resp = match action {
                RecordAction::Start => {
                    client::start_manual_record(&socket, Duration::from_secs(15))
                }
                RecordAction::Stop => client::stop_manual_record(&socket, Duration::from_secs(30)),
                RecordAction::Toggle => {
                    client::toggle_manual_record(&socket, Duration::from_secs(30))
                }
            }
            .map_err(|e| e.to_string())?;
            handle_response(resp, false)
        }
        Commands::MuteMic => {
            init_tracing(false);
            let resp =
                client::send_request(&socket, &IpcRequest::ToggleMicMute, Duration::from_secs(5))
                    .map_err(|e| e.to_string())?;
            handle_response(resp, false)
        }
        Commands::Save { seconds } => {
            init_tracing(false);
            let resp = client::send_request(
                &socket,
                &IpcRequest::SaveClip { seconds: *seconds },
                Duration::from_secs(30),
            )
            .map_err(|e| e.to_string())?;
            handle_response(resp, false)
        }
        Commands::Status { json } => {
            init_tracing(false);
            let resp = client::send_request(&socket, &IpcRequest::GetStatus, Duration::from_secs(5))
                .map_err(|e| e.to_string())?;
            handle_response(resp, *json)
        }
        Commands::Reload => {
            init_tracing(false);
            let resp =
                client::send_request(&socket, &IpcRequest::ReloadConfig, Duration::from_secs(15))
                    .map_err(|e| e.to_string())?;
            handle_response(resp, false)
        }
        Commands::Shutdown => {
            init_tracing(false);
            let resp = client::send_request(&socket, &IpcRequest::Shutdown, Duration::from_secs(10))
                .map_err(|e| e.to_string())?;
            handle_response(resp, false)
        }
        Commands::InternalPostSave {
            raw_path,
            save_type,
        } => {
            init_tracing(false);
            let resp = client::send_request(
                &socket,
                &IpcRequest::PostSaveHook {
                    raw_path: raw_path.clone(),
                    save_type: save_type.clone(),
                },
                Duration::from_secs(30),
            )
            .map_err(|e| e.to_string())?;
            handle_response(resp, false)
        }
    }
}

fn handle_response(resp: IpcResponse, json: bool) -> Result<(), String> {
    if json {
        let out = serde_json::to_string_pretty(&resp).map_err(|e| e.to_string())?;
        println!("{out}");
        return match resp {
            IpcResponse::Ok { .. } => Ok(()),
            IpcResponse::Error { message } => Err(message),
        };
    }

    match resp {
        IpcResponse::Error { message } => Err(message),
        IpcResponse::Ok { data } => match data {
            IpcData::Pong => {
                println!("pong");
                Ok(())
            }
            IpcData::Ack => {
                println!("Tamam");
                Ok(())
            }
            IpcData::Status {
                state,
                replay_seconds,
                clips_dir,
                mic_muted,
                manual_recording,
                manual_started_at: _,
            } => {
                let mic_note = if mic_muted { ", mikrofon: sessiz" } else { "" };
                let manual_note = if manual_recording {
                    ", uzun kayıt: aktif"
                } else {
                    ""
                };
                match state {
                    RecorderState::Recording { pid, .. } => {
                        println!(
                            "Durum: Kayıt aktif (pid: {pid}, süre: {replay_seconds} sn{mic_note}{manual_note}, klasör: {})",
                            clips_dir.display()
                        );
                    }
                    RecorderState::Starting => {
                        println!("Durum: Başlatılıyor{mic_note}{manual_note}");
                    }
                    RecorderState::Stopped => {
                        println!(
                            "Durum: Durduruldu{mic_note}{manual_note} (klasör: {})",
                            clips_dir.display()
                        );
                    }
                    RecorderState::Error { message } => println!("Durum: Hata — {message}"),
                }
                Ok(())
            }
            IpcData::MicMuteState { muted } => {
                if muted {
                    println!("Mikrofon: Sessize alındı");
                } else {
                    println!("Mikrofon: Açık");
                }
                Ok(())
            }
            IpcData::ClipSaved { clip } => {
                println!("Klip kaydedildi: {}", clip.file_path.display());
                Ok(())
            }
        },
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("Hata: {err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_all_subcommands() {
        assert!(Cli::try_parse_from(["rustrec", "daemon", "--autostart"]).is_ok());
        assert!(Cli::try_parse_from(["rustrec", "start"]).is_ok());
        assert!(Cli::try_parse_from(["rustrec", "stop"]).is_ok());
        assert!(Cli::try_parse_from(["rustrec", "toggle"]).is_ok());
        assert!(Cli::try_parse_from(["rustrec", "record", "start"]).is_ok());
        assert!(Cli::try_parse_from(["rustrec", "record", "stop"]).is_ok());
        assert!(Cli::try_parse_from(["rustrec", "record", "toggle"]).is_ok());
        assert!(Cli::try_parse_from(["rustrec", "mute-mic"]).is_ok());
        assert!(Cli::try_parse_from(["rustrec", "save", "--seconds", "30"]).is_ok());
        assert!(Cli::try_parse_from(["rustrec", "status", "--json"]).is_ok());
        assert!(Cli::try_parse_from(["rustrec", "reload"]).is_ok());
        assert!(Cli::try_parse_from(["rustrec", "shutdown"]).is_ok());
        assert!(Cli::try_parse_from(["rustrec", "list"]).is_ok());
        assert!(Cli::try_parse_from(["rustrec", "config-path"]).is_ok());
        assert!(
            Cli::try_parse_from(["rustrec", "internal-post-save", "/tmp/a.mp4", "replay"]).is_ok()
        );
    }
}
