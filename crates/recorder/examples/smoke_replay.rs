use std::path::PathBuf;
use std::thread;
use std::time::Duration;

use rustrec_core::{AppConfig, CaptureTarget};
use rustrec_recorder::{discover, LaunchOptions, ReplayRecorder};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("=== Monitörler ===");
    for m in discover::list_monitors()? {
        println!("  {} ({}x{})", m.name, m.width, m.height);
    }

    println!("=== Ses Cihazları ===");
    for d in discover::list_audio_devices()? {
        println!(
            "  {} | {} | input={} default={}",
            d.id, d.description, d.is_input, d.is_default
        );
    }

    let caps = discover::query_system_info()?;
    println!("=== Sistem Bilgisi ===");
    println!("  Sürüm: {:?}", caps.gsr_version);
    println!("  Sunucu: {:?}", caps.display_server);
    println!("  GPU: {:?} ({:?})", caps.gpu_vendor, caps.card_path);
    println!("  Codec'ler: {:?}", caps.video_codecs);

    let mut cfg = AppConfig::default();
    cfg.recorder.replay_seconds = 5;
    cfg.recorder.capture_target = CaptureTarget::Screen;
    cfg.audio.desktop.enabled = true;
    cfg.audio.desktop.source = "default_output".to_string();
    cfg.audio.microphone.enabled = true;
    cfg.audio.microphone.source = "default_input".to_string();

    let base = PathBuf::from("/tmp/rustrec-smoke");
    let opts = LaunchOptions {
        output_dir: base.join("out"),
        ipc_socket: Some(base.join("gsr.sock")),
        post_save_script: None,
        portal_token_path: None,
    };

    let mut recorder = ReplayRecorder::default();
    let pid = recorder.start(&cfg, opts)?;
    println!("Replay buffer başlatıldı (pid: {pid}), 3 saniye bekleniyor...");
    thread::sleep(Duration::from_secs(3));

    match recorder.save_replay(None, Duration::from_secs(15))? {
        Some(path) => println!("SAVED_CLIP={}", path.display()),
        None => println!("SAVED_CLIP=SIGUSR1_SENT"),
    }

    recorder.stop(Duration::from_secs(5))?;
    println!("Replay buffer durduruldu.");
    Ok(())
}
