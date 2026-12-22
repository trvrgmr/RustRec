use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use crate::error::MediaError;

const FFMPEG_BIN: &str = "ffmpeg";

fn is_windows_drive_path(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
}

/// `ffmpeg` ve `ffprobe` komutlarında göreceli yollardaki `:` karakterinin URL protokolü
/// olarak yorumlanmasını önler (`CS2-21-12-26-23:04.mp4` -> `./CS2-21-12-26-23:04.mp4`).
/// Windows sürücü harfli mutlak yollar (`C:\...`) olduğu gibi bırakılır.
pub(crate) fn ffmpeg_path_arg(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    if path.is_absolute() || is_windows_drive_path(&raw) {
        return path.to_path_buf();
    }
    let has_colon_before_slash = raw
        .split(['/', '\\'])
        .next()
        .is_some_and(|first| first.contains(':'));
    if has_colon_before_slash {
        Path::new(".").join(path)
    } else {
        path.to_path_buf()
    }
}

fn parse_out_time_secs(line: &str) -> Option<f64> {
    if let Some(val) = line.strip_prefix("out_time_us=") {
        let us = val.trim().parse::<f64>().ok()?;
        return (us >= 0.0).then_some(us / 1_000_000.0);
    }
    if let Some(val) = line.strip_prefix("out_time_ms=") {
        // ffmpeg `-progress` çıktısında `out_time_ms` tarihsel olarak mikrosaniye cinsindendir.
        let us = val.trim().parse::<f64>().ok()?;
        return (us >= 0.0).then_some(us / 1_000_000.0);
    }
    None
}

/// `ffmpeg` komutunu `-progress pipe:1` ile çalıştırır, ilerlemeyi `0.0..=1.0`
/// aralığında raporlar ve `cancel` bayrağı set edildiğinde süreci sonlandırır.
pub fn run_ffmpeg_with_progress(
    args: &[String],
    expected_duration_secs: f64,
    cancel: &AtomicBool,
    mut on_progress: impl FnMut(f64),
) -> Result<(), MediaError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(MediaError::Cancelled);
    }

    let ffmpeg = rustrec_core::resolve_bundled_binary(FFMPEG_BIN);
    let mut cmd = Command::new(&ffmpeg);
    rustrec_core::configure_background_command(&mut cmd);
    let mut child = cmd
        .args(["-progress", "pipe:1", "-nostats", "-v", "error"])
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                MediaError::BinaryNotFound(FFMPEG_BIN.to_string())
            } else {
                MediaError::Io(e)
            }
        })?;

    let stderr_buf = Arc::new(Mutex::new(String::new()));
    let stderr_thread = child.stderr.take().map(|stderr| {
        let buf = Arc::clone(&stderr_buf);
        thread::spawn(move || {
            let reader = BufReader::new(stderr);
            for line in reader.lines().map_while(Result::ok) {
                if let Ok(mut s) = buf.lock() {
                    if s.len() < 4096 {
                        if !s.is_empty() {
                            s.push('\n');
                        }
                        s.push_str(&line);
                    }
                }
            }
        })
    });

    let stdout_pipe = child.stdout.take();
    let mut was_cancelled = false;

    if let Some(stdout) = stdout_pipe {
        let reader = BufReader::new(stdout);
        for line in reader.lines().map_while(Result::ok) {
            if cancel.load(Ordering::Relaxed) {
                was_cancelled = true;
                let _ = child.kill();
                break;
            }
            if expected_duration_secs > 0.0 {
                if let Some(secs) = parse_out_time_secs(&line) {
                    let ratio = (secs / expected_duration_secs).clamp(0.0, 1.0);
                    on_progress(ratio);
                }
            }
            if line.trim() == "progress=end" {
                break;
            }
        }
    }

    // Çıkış sırasında hâlâ çalışıyorsa iptal kontrolü yap.
    let status = loop {
        if cancel.load(Ordering::Relaxed) && !was_cancelled {
            was_cancelled = true;
            let _ = child.kill();
        }
        match child.try_wait()? {
            Some(status) => break status,
            None => thread::sleep(Duration::from_millis(25)),
        }
    };

    if let Some(handle) = stderr_thread {
        let _ = handle.join();
    }

    if was_cancelled || cancel.load(Ordering::Relaxed) {
        return Err(MediaError::Cancelled);
    }

    if !status.success() {
        let stderr = stderr_buf
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default();
        return Err(MediaError::CommandFailed {
            command: FFMPEG_BIN.to_string(),
            code: status.code(),
            stderr,
        });
    }

    on_progress(1.0);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ffmpeg_path_arg_guards_relative_colon_paths() {
        assert_eq!(
            ffmpeg_path_arg(Path::new("/home/yunus/Videos/CS2/CS2-21-12-26-23:04.mp4")),
            PathBuf::from("/home/yunus/Videos/CS2/CS2-21-12-26-23:04.mp4")
        );
        assert_eq!(
            ffmpeg_path_arg(Path::new("CS2-21-12-26-23:04.mp4")),
            PathBuf::from("./CS2-21-12-26-23:04.mp4")
        );
        assert_eq!(
            ffmpeg_path_arg(Path::new("sub/CS2-21-12-26-23:04.mp4")),
            PathBuf::from("sub/CS2-21-12-26-23:04.mp4")
        );
        assert_eq!(
            ffmpeg_path_arg(Path::new("./CS2-21-12-26-23:04.mp4")),
            PathBuf::from("./CS2-21-12-26-23:04.mp4")
        );
    }
}
