#![cfg(unix)]
use std::collections::VecDeque;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use rustrec_core::{AppConfig, RecorderState};

use crate::args::{build_manual_record_args, build_replay_args, LaunchOptions};
use crate::error::RecorderError;
use crate::gsr_ipc;

const DEFAULT_GSR_BIN: &str = "gpu-screen-recorder";
const MAX_STDERR_LINES: usize = 40;
const STARTUP_CHECK_WINDOW: Duration = Duration::from_millis(400);
const POLL_INTERVAL: Duration = Duration::from_millis(25);
const SIGTERM_GRACE: Duration = Duration::from_secs(1);

pub struct ReplayRecorder {
    binary: PathBuf,
    child: Option<Child>,
    started_at: Option<DateTime<Utc>>,
    ipc_socket: Option<PathBuf>,
    output_dir: Option<PathBuf>,
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
    last_error: Option<String>,
}

impl Default for ReplayRecorder {
    fn default() -> Self {
        Self::new(DEFAULT_GSR_BIN)
    }
}

impl ReplayRecorder {
    pub fn new(binary: impl Into<PathBuf>) -> Self {
        Self {
            binary: binary.into(),
            child: None,
            started_at: None,
            ipc_socket: None,
            output_dir: None,
            stderr_tail: Arc::new(Mutex::new(VecDeque::with_capacity(MAX_STDERR_LINES))),
            last_error: None,
        }
    }

    pub fn stderr_logs(&self) -> Vec<String> {
        self.stderr_tail
            .lock()
            .map(|buf| buf.iter().cloned().collect())
            .unwrap_or_default()
    }

    fn stderr_summary(&self) -> String {
        let logs = self.stderr_logs();
        if logs.is_empty() {
            "çıktı yok".to_string()
        } else {
            logs.join("\n")
        }
    }

    fn clear_process_state(&mut self) {
        self.child = None;
        self.started_at = None;
        if let Some(sock) = self.ipc_socket.take() {
            if sock.exists() {
                let _ = fs::remove_file(sock);
            }
        }
        self.output_dir = None;
    }

    fn poll_running_pid(&mut self) -> Option<u32> {
        let child = self.child.as_mut()?;
        match child.try_wait() {
            Ok(None) => Some(child.id()),
            Ok(Some(status)) => {
                let code = status.code();
                let msg = format!(
                    "gpu-screen-recorder beklenmedik şekilde kapandı (çıkış kodu: {code:?}): {}",
                    self.stderr_summary()
                );
                self.last_error = Some(msg);
                self.clear_process_state();
                None
            }
            Err(err) => {
                self.last_error = Some(format!("Süreç durumu okunamadı: {err}"));
                self.clear_process_state();
                None
            }
        }
    }

    pub fn pid(&mut self) -> Option<u32> {
        self.poll_running_pid()
    }

    pub fn state(&mut self) -> RecorderState {
        if let Some(pid) = self.poll_running_pid() {
            RecorderState::Recording {
                started_at: self.started_at.unwrap_or_else(Utc::now),
                pid,
            }
        } else if let Some(message) = self.last_error.clone() {
            RecorderState::Error { message }
        } else {
            RecorderState::Stopped
        }
    }

    pub fn start(&mut self, config: &AppConfig, opts: LaunchOptions) -> Result<u32, RecorderError> {
        if let Some(pid) = self.poll_running_pid() {
            return Err(RecorderError::AlreadyRunning { pid });
        }

        let args = build_replay_args(config, &opts)?;

        fs::create_dir_all(&opts.output_dir)?;
        if let Some(sock) = &opts.ipc_socket {
            if let Some(parent) = sock.parent().filter(|p| !p.as_os_str().is_empty()) {
                fs::create_dir_all(parent)?;
            }
            if sock.exists() {
                let _ = fs::remove_file(sock);
            }
        }

        if let Ok(mut buf) = self.stderr_tail.lock() {
            buf.clear();
        }
        self.last_error = None;

        tracing::info!(
            binary = %self.binary.display(),
            args = ?args,
            "gpu-screen-recorder replay buffer başlatılıyor"
        );

        let mut child = Command::new(&self.binary)
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    RecorderError::BinaryNotFound(self.binary.to_string_lossy().into_owned())
                } else {
                    RecorderError::Io(e)
                }
            })?;

        let stderr_thread = child.stderr.take().map(|stderr| {
            let tail = Arc::clone(&self.stderr_tail);
            thread::spawn(move || {
                let reader = BufReader::new(stderr);
                for line in reader.lines().map_while(Result::ok) {
                    tracing::debug!(target: "gsr", "{line}");
                    if let Ok(mut buf) = tail.lock() {
                        if buf.len() >= MAX_STDERR_LINES {
                            buf.pop_front();
                        }
                        buf.push_back(line);
                    }
                }
            })
        });

        let pid = child.id();
        let deadline = Instant::now() + STARTUP_CHECK_WINDOW;
        while Instant::now() < deadline {
            match child.try_wait() {
                Ok(Some(status)) => {
                    if let Some(handle) = stderr_thread {
                        let _ = handle.join();
                    }
                    let stderr = self.stderr_summary();
                    if let Some(sock) = &opts.ipc_socket {
                        if sock.exists() {
                            let _ = fs::remove_file(sock);
                        }
                    }
                    return Err(RecorderError::ProcessExitedEarly {
                        code: status.code(),
                        stderr,
                    });
                }
                Ok(None) => {}
                Err(err) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    if let Some(handle) = stderr_thread {
                        let _ = handle.join();
                    }
                    if let Some(sock) = &opts.ipc_socket {
                        if sock.exists() {
                            let _ = fs::remove_file(sock);
                        }
                    }
                    return Err(RecorderError::Io(err));
                }
            }

            if let Some(sock) = &opts.ipc_socket {
                if gsr_ipc::is_socket_alive(sock) {
                    break;
                }
            }
            thread::sleep(POLL_INTERVAL);
        }

        self.started_at = Some(Utc::now());
        self.ipc_socket = opts.ipc_socket;
        self.output_dir = Some(opts.output_dir);
        self.child = Some(child);
        Ok(pid)
    }

    pub fn send_sigusr1(&mut self) -> Result<(), RecorderError> {
        let pid = self.poll_running_pid().ok_or(RecorderError::NotRunning)?;
        send_signal(pid, libc::SIGUSR1, "SIGUSR1")
    }

    pub fn save_replay(
        &mut self,
        seconds: Option<u32>,
        timeout: Duration,
    ) -> Result<Option<PathBuf>, RecorderError> {
        if self.poll_running_pid().is_none() {
            return Err(RecorderError::NotRunning);
        }

        if let Some(sock) = self.ipc_socket.as_deref() {
            match gsr_ipc::send_save_replay(sock, seconds, None, timeout) {
                Ok(path) => return Ok(Some(path)),
                Err(RecorderError::Io(ref err))
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                    ) =>
                {
                    tracing::debug!(socket = %sock.display(), "GSR IPC soketi yok, SIGUSR1 yedeğine geçiliyor");
                }
                Err(err) => return Err(err),
            }
        }

        self.send_sigusr1()?;
        Ok(None)
    }

    pub fn stop(&mut self, timeout: Duration) -> Result<(), RecorderError> {
        let Some(pid) = self.poll_running_pid() else {
            self.clear_process_state();
            return Ok(());
        };

        let mut sent_ipc_stop = false;
        if let Some(sock) = self.ipc_socket.as_deref() {
            sent_ipc_stop = gsr_ipc::send_stop(sock, timeout.min(Duration::from_secs(2))).is_ok();
        }

        if !sent_ipc_stop {
            let _ = send_signal(pid, libc::SIGINT, "SIGINT");
        }

        if !self.wait_for_exit(timeout) {
            let _ = send_signal(pid, libc::SIGTERM, "SIGTERM");
            if !self.wait_for_exit(SIGTERM_GRACE) {
                if let Some(child) = self.child.as_mut() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }

        self.last_error = None;
        self.clear_process_state();
        Ok(())
    }

    fn wait_for_exit(&mut self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(child) = self.child.as_mut() {
                match child.try_wait() {
                    Ok(Some(_)) | Err(_) => return true,
                    Ok(None) => {}
                }
            } else {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(POLL_INTERVAL);
        }
    }
}

impl Drop for ReplayRecorder {
    fn drop(&mut self) {
        let _ = self.stop(Duration::from_secs(3));
    }
}

/// Linux `gpu-screen-recorder` ile tam oturum / uzun manuel kayıt yöneticisi.
pub struct ManualRecorder {
    binary: PathBuf,
    child: Option<Child>,
    started_at: Option<DateTime<Utc>>,
    output_file: Option<PathBuf>,
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
}

impl Default for ManualRecorder {
    fn default() -> Self {
        Self::new(DEFAULT_GSR_BIN)
    }
}

impl ManualRecorder {
    pub fn new(binary: impl Into<PathBuf>) -> Self {
        Self {
            binary: binary.into(),
            child: None,
            started_at: None,
            output_file: None,
            stderr_tail: Arc::new(Mutex::new(VecDeque::with_capacity(MAX_STDERR_LINES))),
        }
    }

    fn stderr_summary(&self) -> String {
        let logs = self
            .stderr_tail
            .lock()
            .map(|buf| buf.iter().cloned().collect::<Vec<_>>())
            .unwrap_or_default();
        if logs.is_empty() {
            "çıktı yok".to_string()
        } else {
            logs.join("\n")
        }
    }

    fn poll_running_pid(&mut self) -> Option<u32> {
        let child = self.child.as_mut()?;
        match child.try_wait() {
            Ok(None) => Some(child.id()),
            Ok(Some(_)) | Err(_) => {
                self.child = None;
                self.started_at = None;
                None
            }
        }
    }

    pub fn is_recording(&mut self) -> bool {
        self.poll_running_pid().is_some()
    }

    pub fn started_at(&mut self) -> Option<DateTime<Utc>> {
        if self.poll_running_pid().is_some() {
            self.started_at
        } else {
            None
        }
    }

    pub fn set_mic_muted(&self, _muted: bool) {}

    pub fn set_ptt_active(&self, _active: bool) {}

    pub fn start(
        &mut self,
        config: &AppConfig,
        output_file: PathBuf,
        portal_token_path: Option<PathBuf>,
    ) -> Result<u32, RecorderError> {
        if let Some(pid) = self.poll_running_pid() {
            return Err(RecorderError::AlreadyRunning { pid });
        }

        let args = build_manual_record_args(config, &output_file, portal_token_path.as_deref())?;
        if let Some(parent) = output_file.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }
        if let Ok(mut buf) = self.stderr_tail.lock() {
            buf.clear();
        }

        tracing::info!(
            binary = %self.binary.display(),
            args = ?args,
            output = %output_file.display(),
            "gpu-screen-recorder manuel kayıt başlatılıyor"
        );

        let mut child = Command::new(&self.binary)
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    RecorderError::BinaryNotFound(self.binary.to_string_lossy().into_owned())
                } else {
                    RecorderError::Io(e)
                }
            })?;

        let stderr_thread = child.stderr.take().map(|stderr| {
            let tail = Arc::clone(&self.stderr_tail);
            thread::spawn(move || {
                let reader = BufReader::new(stderr);
                for line in reader.lines().map_while(Result::ok) {
                    tracing::debug!(target: "gsr-manual", "{line}");
                    if let Ok(mut buf) = tail.lock() {
                        if buf.len() >= MAX_STDERR_LINES {
                            buf.pop_front();
                        }
                        buf.push_back(line);
                    }
                }
            })
        });

        let pid = child.id();
        let deadline = Instant::now() + STARTUP_CHECK_WINDOW;
        while Instant::now() < deadline {
            match child.try_wait() {
                Ok(Some(status)) => {
                    if let Some(handle) = stderr_thread {
                        let _ = handle.join();
                    }
                    return Err(RecorderError::ProcessExitedEarly {
                        code: status.code(),
                        stderr: self.stderr_summary(),
                    });
                }
                Ok(None) => {}
                Err(err) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    if let Some(handle) = stderr_thread {
                        let _ = handle.join();
                    }
                    return Err(RecorderError::Io(err));
                }
            }
            thread::sleep(POLL_INTERVAL);
        }

        self.started_at = Some(Utc::now());
        self.output_file = Some(output_file);
        self.child = Some(child);
        Ok(pid)
    }

    pub fn stop(&mut self, timeout: Duration) -> Result<Option<PathBuf>, RecorderError> {
        let Some(pid) = self.poll_running_pid() else {
            self.child = None;
            self.started_at = None;
            let saved = self.output_file.take().filter(|p| {
                fs::metadata(p).map(|m| m.is_file() && m.len() > 0).unwrap_or(false)
            });
            return Ok(saved);
        };

        // MP4/MKV moov atom başlığının temiz yazılması için önce SIGINT gönder.
        let _ = send_signal(pid, libc::SIGINT, "SIGINT");
        if !self.wait_for_exit(timeout) {
            let _ = send_signal(pid, libc::SIGTERM, "SIGTERM");
            if !self.wait_for_exit(SIGTERM_GRACE) {
                if let Some(child) = self.child.as_mut() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }

        self.child = None;
        self.started_at = None;
        let saved = self.output_file.take().filter(|p| {
            fs::metadata(p).map(|m| m.is_file() && m.len() > 0).unwrap_or(false)
        });
        Ok(saved)
    }

    fn wait_for_exit(&mut self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(child) = self.child.as_mut() {
                match child.try_wait() {
                    Ok(Some(_)) | Err(_) => return true,
                    Ok(None) => {}
                }
            } else {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(POLL_INTERVAL);
        }
    }
}

impl Drop for ManualRecorder {
    fn drop(&mut self) {
        let _ = self.stop(Duration::from_secs(3));
    }
}

fn send_signal(pid: u32, signal: libc::c_int, signal_name: &'static str) -> Result<(), RecorderError> {
    // SAFETY: `pid` geçerli bir alt süreç kimliği ve `signal` standart POSIX sinyal sabitidir.
    let rc = unsafe { libc::kill(pid as libc::pid_t, signal) };
    if rc == 0 {
        Ok(())
    } else {
        Err(RecorderError::SignalFailed {
            signal: signal_name,
            pid,
            source: std::io::Error::last_os_error(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use tempfile::TempDir;

    fn write_mock_script(dir: &TempDir, name: &str, body: &str) -> PathBuf {
        let path = dir.path().join(name);
        fs::write(&path, body).unwrap();
        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).unwrap();
        path
    }

    #[test]
    fn mock_process_start_sigusr1_and_sigint_stop() {
        let temp = TempDir::new().unwrap();
        let marker = temp.path().join("sigusr1_hit");
        let script = write_mock_script(
            &temp,
            "mock_gsr.sh",
            &format!(
                "#!/usr/bin/env bash\n\
                 trap 'echo hit > \"{}\"' USR1\n\
                 trap 'exit 0' INT TERM\n\
                 while true; do sleep 0.05; done\n",
                marker.display()
            ),
        );

        let mut recorder = ReplayRecorder::new(script);
        assert_eq!(recorder.state(), RecorderState::Stopped);

        let cfg = AppConfig::default();
        let opts = LaunchOptions {
            output_dir: temp.path().join("out"),
            ipc_socket: None,
            post_save_script: None,
            portal_token_path: None,
        };

        let pid = recorder.start(&cfg, opts).unwrap();
        assert!(matches!(
            recorder.state(),
            RecorderState::Recording { pid: p, .. } if p == pid
        ));

        let saved = recorder.save_replay(None, Duration::from_secs(2)).unwrap();
        assert!(saved.is_none());

        let deadline = Instant::now() + Duration::from_secs(2);
        while !marker.exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(25));
        }
        assert!(marker.exists(), "SIGUSR1 marker dosyası oluşmalı");

        recorder.stop(Duration::from_secs(2)).unwrap();
        assert_eq!(recorder.state(), RecorderState::Stopped);
    }

    #[test]
    fn mock_process_reports_early_exit_with_stderr() {
        let temp = TempDir::new().unwrap();
        let script = write_mock_script(
            &temp,
            "fail_gsr.sh",
            "#!/usr/bin/env bash\necho 'fatal test error' >&2\nexit 2\n",
        );

        let mut recorder = ReplayRecorder::new(script);
        let cfg = AppConfig::default();
        let opts = LaunchOptions {
            output_dir: temp.path().join("out"),
            ipc_socket: None,
            post_save_script: None,
            portal_token_path: None,
        };

        let err = recorder.start(&cfg, opts).unwrap_err();
        match err {
            RecorderError::ProcessExitedEarly { code, stderr } => {
                assert_eq!(code, Some(2));
                assert!(stderr.contains("fatal test error"), "stderr: {stderr}");
            }
            other => panic!("ProcessExitedEarly beklendi, gelen: {other:?}"),
        }
    }

    #[test]
    fn mock_process_unexpected_crash_transitions_to_error_state() {
        let temp = TempDir::new().unwrap();
        let script = write_mock_script(
            &temp,
            "crash_later_gsr.sh",
            "#!/usr/bin/env bash\nsleep 0.6\necho 'simulated gpu reset' >&2\nexit 1\n",
        );

        let mut recorder = ReplayRecorder::new(script);
        let cfg = AppConfig::default();
        let opts = LaunchOptions {
            output_dir: temp.path().join("out"),
            ipc_socket: None,
            post_save_script: None,
            portal_token_path: None,
        };

        let _pid = recorder.start(&cfg, opts).unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut saw_error = false;
        while Instant::now() < deadline {
            if matches!(recorder.state(), RecorderState::Error { .. }) {
                saw_error = true;
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }

        assert!(saw_error, "beklenmedik kapanış Error durumuna geçmeli");
        assert!(matches!(
            recorder.save_replay(None, Duration::from_secs(1)),
            Err(RecorderError::NotRunning)
        ));
    }

    #[test]
    fn manual_recorder_start_sigint_stop_returns_output_file() {
        let temp = TempDir::new().unwrap();
        let output_file = temp.path().join("manual_dir").join("session.mp4");
        let script = write_mock_script(
            &temp,
            "mock_manual_gsr.sh",
            &format!(
                "#!/usr/bin/env bash\n\
                 trap 'echo mp4data > \"{}\"; exit 0' INT TERM\n\
                 while true; do sleep 0.05; done\n",
                output_file.display()
            ),
        );

        let mut manual = ManualRecorder::new(script);
        assert!(!manual.is_recording());
        assert!(manual.started_at().is_none());

        let cfg = AppConfig::default();
        let pid = manual.start(&cfg, output_file.clone(), None).unwrap();
        assert!(pid > 0);
        assert!(manual.is_recording());
        assert!(manual.started_at().is_some());

        let saved = manual.stop(Duration::from_secs(3)).unwrap();
        assert_eq!(saved.as_deref(), Some(output_file.as_path()));
        assert!(!manual.is_recording());
        assert!(manual.started_at().is_none());
    }
}
