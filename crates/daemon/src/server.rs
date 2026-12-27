#[cfg(unix)]
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use rustrec_core::{IpcData, IpcRequest, IpcResponse};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
#[cfg(unix)]
use tokio::net::UnixListener;

use crate::client;
use crate::error::DaemonError;
use crate::service::DaemonService;

const MAX_IPC_LINE_BYTES: u64 = 64 * 1024;
const IPC_IO_TIMEOUT: Duration = Duration::from_secs(5);

#[cfg(unix)]
pub async fn run_ipc_server(
    socket_path: PathBuf,
    service: Arc<DaemonService>,
) -> Result<(), DaemonError> {
    if let Some(parent) = socket_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }

    if socket_path.exists() {
        let probe_sock = socket_path.clone();
        let alive = tokio::task::spawn_blocking(move || {
            client::send_request(&probe_sock, &IpcRequest::Ping, Duration::from_millis(300)).is_ok()
        })
        .await
        .unwrap_or(false);
        if alive {
            return Err(DaemonError::AlreadyRunning(socket_path));
        }
        let _ = fs::remove_file(&socket_path);
    }

    let listener = UnixListener::bind(&socket_path)?;
    tracing::info!(socket = %socket_path.display(), "IPC sunucusu dinliyor");

    let mut shutdown_rx = service.subscribe_shutdown();

    loop {
        tokio::select! {
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    tracing::info!("IPC sunucusu kapanış sinyali aldı");
                    break;
                }
            }
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _)) => {
                        let svc = Arc::clone(&service);
                        tokio::spawn(async move {
                            if let Err(err) = handle_connection(stream, svc).await {
                                tracing::debug!(error = %err, "IPC bağlantısı hatayla sonlandı");
                            }
                        });
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "IPC accept hatası");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
        }
    }

    if socket_path.exists() {
        let _ = fs::remove_file(&socket_path);
    }

    Ok(())
}

#[cfg(windows)]
pub async fn run_ipc_server(
    socket_path: PathBuf,
    service: Arc<DaemonService>,
) -> Result<(), DaemonError> {
    use tokio::net::windows::named_pipe::ServerOptions;

    let pipe_name = socket_path.to_string_lossy().into_owned();
    let probe_sock = socket_path.clone();
    let alive = tokio::task::spawn_blocking(move || {
        client::send_request(&probe_sock, &IpcRequest::Ping, Duration::from_millis(300)).is_ok()
    })
    .await
    .unwrap_or(false);
    if alive {
        return Err(DaemonError::AlreadyRunning(socket_path));
    }

    let mut server = ServerOptions::new()
        .first_pipe_instance(true)
        .create(&pipe_name)?;
    tracing::info!(pipe = %pipe_name, "Windows Named Pipe IPC sunucusu dinliyor");

    let mut shutdown_rx = service.subscribe_shutdown();

    loop {
        tokio::select! {
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    tracing::info!("IPC sunucusu kapanış sinyali aldı");
                    break;
                }
            }
            connected = server.connect() => {
                if let Err(err) = connected {
                    tracing::warn!(error = %err, "Named pipe connect hatası");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                }
                let next_server = match ServerOptions::new().create(&pipe_name) {
                    Ok(s) => s,
                    Err(err) => {
                        tracing::warn!(error = %err, "Yeni named pipe örneği oluşturulamadı");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        continue;
                    }
                };
                let client_pipe = std::mem::replace(&mut server, next_server);
                let svc = Arc::clone(&service);
                tokio::spawn(async move {
                    if let Err(err) = handle_connection(client_pipe, svc).await {
                        tracing::debug!(error = %err, "IPC bağlantısı hatayla sonlandı");
                    }
                });
            }
        }
    }

    Ok(())
}

async fn handle_connection<S>(stream: S, service: Arc<DaemonService>) -> Result<(), DaemonError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (read_half, mut write_half) = tokio::io::split(stream);
    let mut reader = BufReader::new(read_half.take(MAX_IPC_LINE_BYTES));
    let mut line = String::new();

    let n = match tokio::time::timeout(IPC_IO_TIMEOUT, reader.read_line(&mut line)).await {
        Ok(Ok(n)) => n,
        Ok(Err(err)) if err.kind() == std::io::ErrorKind::InvalidData => {
            let payload = IpcResponse::Error {
                message: "Geçersiz UTF-8 IPC isteği".to_string(),
            }
            .to_json_line()?;
            let _ =
                tokio::time::timeout(IPC_IO_TIMEOUT, write_half.write_all(payload.as_bytes())).await;
            return Ok(());
        }
        Ok(Err(err)) => return Err(err.into()),
        Err(_) => {
            return Err(DaemonError::IpcProtocol(
                "IPC istemci okuma zaman aşımı".to_string(),
            ));
        }
    };
    if n == 0 {
        return Ok(());
    }
    if n as u64 >= MAX_IPC_LINE_BYTES && !line.ends_with('\n') {
        let payload = IpcResponse::Error {
            message: "IPC isteği izin verilen boyut sınırını aştı".to_string(),
        }
        .to_json_line()?;
        let _ = tokio::time::timeout(IPC_IO_TIMEOUT, write_half.write_all(payload.as_bytes())).await;
        return Ok(());
    }

    let response = match IpcRequest::from_json_line(&line) {
        Ok(req) => dispatch_request(req, service).await,
        Err(err) => IpcResponse::Error {
            message: format!("Geçersiz IPC isteği: {err}"),
        },
    };

    let payload = response.to_json_line()?;
    tokio::time::timeout(IPC_IO_TIMEOUT, async {
        write_half.write_all(payload.as_bytes()).await?;
        write_half.flush().await
    })
    .await
    .map_err(|_| DaemonError::IpcProtocol("IPC yanıt yazma zaman aşımı".to_string()))??;
    Ok(())
}

fn build_status_data(
    service: &DaemonService,
    state_override: Option<rustrec_core::RecorderState>,
) -> IpcData {
    let (state, replay_seconds, clips_dir) = service.status();
    let mic_muted = service.is_mic_muted();
    let (manual_recording, manual_started_at) = service.manual_status();
    IpcData::Status {
        state: state_override.unwrap_or(state),
        replay_seconds,
        clips_dir,
        mic_muted,
        manual_recording,
        manual_started_at,
    }
}

async fn dispatch_request(req: IpcRequest, service: Arc<DaemonService>) -> IpcResponse {
    let result = tokio::task::spawn_blocking(move || -> Result<IpcData, DaemonError> {
        match req {
            IpcRequest::Ping => Ok(IpcData::Pong),
            IpcRequest::GetStatus => Ok(build_status_data(&service, None)),
            IpcRequest::StartReplay => {
                service.start_replay()?;
                Ok(build_status_data(&service, None))
            }
            IpcRequest::StopReplay => {
                service.stop_replay()?;
                Ok(IpcData::Ack)
            }
            IpcRequest::ToggleReplay => {
                let state = service.toggle_replay()?;
                Ok(build_status_data(&service, Some(state)))
            }
            IpcRequest::StartManualRecord => {
                service.start_manual_record()?;
                Ok(build_status_data(&service, None))
            }
            IpcRequest::StopManualRecord => match service.stop_manual_record()? {
                Some(clip) => Ok(IpcData::ClipSaved {
                    clip: Box::new(clip),
                }),
                None => Ok(IpcData::Ack),
            },
            IpcRequest::ToggleManualRecord => {
                service.toggle_manual_record()?;
                Ok(build_status_data(&service, None))
            }
            IpcRequest::ToggleMicMute => {
                let muted = service.toggle_mic_mute()?;
                Ok(IpcData::MicMuteState { muted })
            }
            IpcRequest::SaveClip { seconds } => {
                let clip = service.save_clip(seconds)?;
                Ok(IpcData::ClipSaved {
                    clip: Box::new(clip),
                })
            }
            IpcRequest::PostSaveHook {
                raw_path,
                save_type,
            } => {
                let clip = service.handle_post_save_hook(raw_path, save_type)?;
                Ok(IpcData::ClipSaved {
                    clip: Box::new(clip),
                })
            }
            IpcRequest::ReloadConfig => {
                service.reload_config()?;
                Ok(IpcData::Ack)
            }
            IpcRequest::Shutdown => {
                service.request_shutdown();
                Ok(IpcData::Ack)
            }
        }
    })
    .await;

    match result {
        Ok(Ok(data)) => IpcResponse::Ok { data },
        Ok(Err(err)) => IpcResponse::Error {
            message: err.to_string(),
        },
        Err(join_err) => IpcResponse::Error {
            message: format!("İç görev hatası: {join_err}"),
        },
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use rustrec_core::{AppConfig, RecorderState};
    use rustrec_recorder::ReplayRecorder;
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;
    use tempfile::TempDir;

    fn write_mock_gsr(dir: &TempDir) -> PathBuf {
        let path = dir.path().join("mock_gsr.sh");
        fs::write(
            &path,
            "#!/usr/bin/env bash\ntrap 'exit 0' INT TERM\nwhile true; do sleep 0.05; done\n",
        )
        .unwrap();
        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).unwrap();
        path
    }

    fn create_test_mp4(path: &PathBuf) {
        let status = Command::new("ffmpeg")
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=green:s=320x180:d=1:r=30",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(path)
            .status()
            .expect("ffmpeg çalıştırılabilmeli");
        assert!(status.success());
    }

    #[tokio::test]
    async fn ipc_server_full_lifecycle() {
        let temp = TempDir::new().unwrap();
        let sock = temp.path().join("daemon.sock");
        let gsr_sock = temp.path().join("gsr.sock");
        let cfg_path = temp.path().join("config.toml");

        let mut cfg = AppConfig::default();
        cfg.general.clips_dir = temp.path().join("Videos");
        cfg.general.thumbnail_cache_dir = temp.path().join("cache").join("thumbnails");
        cfg.general.temp_dir = temp.path().join("tmp");
        cfg.general.notifications_enabled = false;
        cfg.save_to(&cfg_path).unwrap();

        let mock_bin = write_mock_gsr(&temp);
        let service = Arc::new(DaemonService::with_recorder(
            cfg_path,
            cfg.clone(),
            gsr_sock,
            ReplayRecorder::new(mock_bin),
            false,
        ));

        let server_svc = Arc::clone(&service);
        let server_sock = sock.clone();
        let server_task = tokio::spawn(async move { run_ipc_server(server_sock, server_svc).await });

        // Soketin açılmasını bekle
        for _ in 0..40 {
            if sock.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(sock.exists());

        let timeout = Duration::from_secs(5);
        let sock_clone = sock.clone();

        let pong = tokio::task::spawn_blocking(move || {
            client::send_request(&sock_clone, &IpcRequest::Ping, timeout).unwrap()
        })
        .await
        .unwrap();
        assert_eq!(
            pong,
            IpcResponse::Ok {
                data: IpcData::Pong
            }
        );

        let sock_clone = sock.clone();
        let started = tokio::task::spawn_blocking(move || {
            client::send_request(&sock_clone, &IpcRequest::StartReplay, timeout).unwrap()
        })
        .await
        .unwrap();
        assert!(matches!(
            started,
            IpcResponse::Ok {
                data: IpcData::Status {
                    state: RecorderState::Recording { .. },
                    ..
                }
            }
        ));

        // PostSaveHook ile gerçek test klibi içeri al
        let raw_mp4 = temp.path().join("raw.mp4");
        create_test_mp4(&raw_mp4);
        let sock_clone = sock.clone();
        let hook_resp = tokio::task::spawn_blocking(move || {
            client::send_request(
                &sock_clone,
                &IpcRequest::PostSaveHook {
                    raw_path: raw_mp4,
                    save_type: "replay".to_string(),
                },
                Duration::from_secs(10),
            )
            .unwrap()
        })
        .await
        .unwrap();
        match hook_resp {
            IpcResponse::Ok {
                data: IpcData::ClipSaved { clip },
            } => {
                assert!(clip.file_path.exists());
                assert!(clip.file_path.starts_with(&cfg.general.clips_dir));
                let expected_thumb =
                    rustrec_media::thumbnail_path_for(&cfg.general.thumbnail_cache_dir, &clip.id);
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                while !expected_thumb.exists() && std::time::Instant::now() < deadline {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                assert!(expected_thumb.exists(), "arka plan thumbnail üretilmeli");
            }
            other => panic!("ClipSaved beklendi, gelen: {other:?}"),
        }

        let sock_clone = sock.clone();
        let stopped = tokio::task::spawn_blocking(move || {
            client::send_request(&sock_clone, &IpcRequest::StopReplay, timeout).unwrap()
        })
        .await
        .unwrap();
        assert_eq!(stopped, IpcResponse::Ok { data: IpcData::Ack });

        let sock_clone = sock.clone();
        let shut = tokio::task::spawn_blocking(move || {
            client::send_request(&sock_clone, &IpcRequest::Shutdown, timeout).unwrap()
        })
        .await
        .unwrap();
        assert_eq!(shut, IpcResponse::Ok { data: IpcData::Ack });

        server_task.await.unwrap().unwrap();
        assert!(!sock.exists(), "Kapanışta soket dosyası silinmeli");
    }

    #[tokio::test]
    async fn ipc_server_manual_record_lifecycle() {
        use rustrec_recorder::ManualRecorder;

        let temp = TempDir::new().unwrap();
        let sock = temp.path().join("daemon.sock");
        let gsr_sock = temp.path().join("gsr.sock");
        let cfg_path = temp.path().join("config.toml");

        let mut cfg = AppConfig::default();
        cfg.general.clips_dir = temp.path().join("Videos");
        cfg.general.thumbnail_cache_dir = temp.path().join("cache").join("thumbnails");
        cfg.general.temp_dir = temp.path().join("tmp");
        cfg.general.notifications_enabled = false;
        cfg.save_to(&cfg_path).unwrap();

        let fixture = temp.path().join("fixture.mp4");
        create_test_mp4(&fixture);
        let mock_replay = write_mock_gsr(&temp);

        let mock_manual = temp.path().join("mock_manual.sh");
        fs::write(
            &mock_manual,
            format!(
                "#!/usr/bin/env bash\n\
                 OUT=\"\"\n\
                 while [[ $# -gt 0 ]]; do\n\
                   if [[ \"$1\" == \"-o\" ]]; then OUT=\"$2\"; shift 2; else shift; fi\n\
                 done\n\
                 trap 'if [[ -n \"$OUT\" ]]; then cp \"{}\" \"$OUT\"; fi; exit 0' INT TERM\n\
                 while true; do sleep 0.05; done\n",
                fixture.display()
            ),
        )
        .unwrap();
        let mut perms = fs::metadata(&mock_manual).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&mock_manual, perms).unwrap();

        let service = Arc::new(
            DaemonService::with_recorder(
                cfg_path,
                cfg.clone(),
                gsr_sock,
                ReplayRecorder::new(mock_replay),
                false,
            )
            .with_manual_recorder(ManualRecorder::new(mock_manual)),
        );

        let server_svc = Arc::clone(&service);
        let server_sock = sock.clone();
        let server_task = tokio::spawn(async move { run_ipc_server(server_sock, server_svc).await });

        for _ in 0..40 {
            if sock.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(sock.exists());

        let timeout = Duration::from_secs(10);

        // Başlangıçta replay başlat, ardından uzun kayıt başlatınca replay otomatik durmalı.
        let s = sock.clone();
        let _ = tokio::task::spawn_blocking(move || {
            client::send_request(&s, &IpcRequest::StartReplay, timeout).unwrap()
        })
        .await
        .unwrap();

        let s = sock.clone();
        let start_resp = tokio::task::spawn_blocking(move || {
            client::start_manual_record(&s, timeout).unwrap()
        })
        .await
        .unwrap();
        assert!(matches!(
            start_resp,
            IpcResponse::Ok {
                data: IpcData::Status {
                    state: RecorderState::Stopped,
                    manual_recording: true,
                    manual_started_at: Some(_),
                    ..
                }
            }
        ));

        let s = sock.clone();
        let stop_resp = tokio::task::spawn_blocking(move || {
            client::stop_manual_record(&s, timeout).unwrap()
        })
        .await
        .unwrap();
        match stop_resp {
            IpcResponse::Ok {
                data: IpcData::ClipSaved { clip },
            } => {
                assert!(clip.file_path.exists());
                assert!(clip.file_path.starts_with(&cfg.general.clips_dir));
            }
            other => panic!("ClipSaved beklendi, gelen: {other:?}"),
        }

        let s = sock.clone();
        let toggle_on = tokio::task::spawn_blocking(move || {
            client::toggle_manual_record(&s, timeout).unwrap()
        })
        .await
        .unwrap();
        assert!(matches!(
            toggle_on,
            IpcResponse::Ok {
                data: IpcData::Status {
                    manual_recording: true,
                    ..
                }
            }
        ));

        let s = sock.clone();
        let toggle_off = tokio::task::spawn_blocking(move || {
            client::toggle_manual_record(&s, timeout).unwrap()
        })
        .await
        .unwrap();
        assert!(matches!(
            toggle_off,
            IpcResponse::Ok {
                data: IpcData::Status {
                    manual_recording: false,
                    manual_started_at: None,
                    ..
                }
            }
        ));

        let s = sock.clone();
        let _ = tokio::task::spawn_blocking(move || {
            client::send_request(&s, &IpcRequest::Shutdown, timeout).unwrap()
        })
        .await
        .unwrap();
        server_task.await.unwrap().unwrap();
    }
}
