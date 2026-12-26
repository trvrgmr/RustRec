use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use rustrec_core::AudioStreamInfo;

use crate::error::MediaError;
use crate::progress::{ffmpeg_path_arg, run_ffmpeg_with_progress};

pub const COMBINED_AUDIO_TRACK_TITLE: &str = "Birleşik (Oyun + Mikrofon)";

pub fn is_combined_audio_track(stream: &AudioStreamInfo) -> bool {
    stream.title.as_deref().is_some_and(|t| {
        let low = t.trim().to_lowercase();
        low.contains("birleşik") || low.contains("birlesik") || low.contains("combined")
    })
}

/// 3-kanallı kliplerde (0: Birleşik, 1: Oyun/Masaüstü, 2: Mikrofon) düzenleyici mikserinin
/// çift ses üretmemesi için yalnızca bağımsız iz indekslerini döndürür.
pub fn editable_audio_indices(streams: &[AudioStreamInfo]) -> Vec<usize> {
    if streams.len() >= 3 && is_combined_audio_track(&streams[0]) {
        (1..streams.len()).collect()
    } else {
        (0..streams.len()).collect()
    }
}

static TRIM_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrimMode {
    FastCopy,
    AccurateReencode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioExportMode {
    KeepSeparateTracks,
    MixToStereo,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AudioChannelMix {
    pub stream_index: usize,
    pub volume: f64,
    pub muted: bool,
}

#[derive(Debug, Clone)]
pub struct TrimRequest {
    pub input_path: PathBuf,
    pub output_path: PathBuf,
    pub start_secs: f64,
    pub end_secs: f64,
    pub mode: TrimMode,
    pub audio_mode: AudioExportMode,
    pub audio_stream_count: usize,
    pub audio_mixes: Vec<AudioChannelMix>,
}

pub fn validate_trim_range(start_secs: f64, end_secs: f64) -> Result<f64, MediaError> {
    if !start_secs.is_finite() || !end_secs.is_finite() {
        return Err(MediaError::InvalidRange(
            "başlangıç ve bitiş süreleri geçerli sayılar olmalı".to_string(),
        ));
    }
    if start_secs < 0.0 {
        return Err(MediaError::InvalidRange(
            "başlangıç süresi negatif olamaz".to_string(),
        ));
    }
    let duration = end_secs - start_secs;
    if duration < 0.1 {
        return Err(MediaError::InvalidRange(
            "kırpılan süre en az 0.1 saniye olmalı".to_string(),
        ));
    }
    Ok(duration)
}

pub fn suggest_trimmed_output_path(original: &Path) -> PathBuf {
    suggest_suffixed_path(original, "trim", "mp4")
}

pub(crate) fn suggest_suffixed_path(original: &Path, suffix: &str, ext: &str) -> PathBuf {
    let parent = original
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let stem = original
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("clip");

    let first = parent.join(format!("{stem}_{suffix}.{ext}"));
    if !first.exists() {
        return first;
    }

    let mut counter: u32 = 2;
    loop {
        let candidate = parent.join(format!("{stem}_{suffix}_{counter}.{ext}"));
        if !candidate.exists() {
            return candidate;
        }
        counter += 1;
    }
}

pub(crate) fn build_amix_filter(audio_count: usize) -> String {
    let inputs: String = (0..audio_count).map(|i| format!("[0:a:{i}]")).collect();
    format!("{inputs}amix=inputs={audio_count}:duration=longest:normalize=0[aout]")
}

/// Kanal bazlı ses düzeyi ve susturma ayarlarından ffmpeg `-filter_complex`
/// ifadesi üretir. Tüm kanallar sessizse veya ses yoksa `None` döner.
pub fn build_mixed_audio_filter(audio_count: usize, mixes: &[AudioChannelMix]) -> Option<String> {
    if audio_count == 0 {
        return None;
    }

    let active: Vec<(usize, f64)> = if mixes.is_empty() {
        (0..audio_count).map(|i| (i, 1.0)).collect()
    } else {
        let mut seen = HashSet::new();
        mixes
            .iter()
            .filter(|m| {
                m.stream_index < audio_count
                    && !m.muted
                    && m.volume.is_finite()
                    && m.volume > 0.001
                    && seen.insert(m.stream_index)
            })
            .map(|m| (m.stream_index, m.volume.clamp(0.0, 2.0)))
            .collect()
    };

    if active.is_empty() {
        return None;
    }

    if active.len() == 1 {
        let (idx, vol) = active[0];
        return Some(format!("[0:a:{idx}]volume={vol:.2}[aout]"));
    }

    let mut parts = Vec::with_capacity(active.len());
    let mut labels = String::new();
    for (pos, (idx, vol)) in active.iter().enumerate() {
        parts.push(format!("[0:a:{idx}]volume={vol:.2}[a{pos}]"));
        labels.push_str(&format!("[a{pos}]"));
    }
    Some(format!(
        "{};{labels}amix=inputs={}:duration=longest:normalize=0[aout]",
        parts.join(";"),
        active.len()
    ))
}

pub fn build_trim_args(req: &TrimRequest, tmp_output: &Path) -> Result<Vec<String>, MediaError> {
    let duration = validate_trim_range(req.start_secs, req.end_secs)?;
    let start_s = format!("{:.3}", req.start_secs);
    let dur_s = format!("{:.3}", duration);

    let mut args = vec![
        "-y".to_string(),
        "-ss".to_string(),
        start_s,
        "-i".to_string(),
        ffmpeg_path_arg(&req.input_path).to_string_lossy().into_owned(),
        "-t".to_string(),
        dur_s,
    ];

    match req.mode {
        TrimMode::FastCopy => {
            args.extend([
                "-map".to_string(),
                "0:v:0".to_string(),
                "-map".to_string(),
                "0:a?".to_string(),
                "-c".to_string(),
                "copy".to_string(),
            ]);
        }
        TrimMode::AccurateReencode => {
            match req.audio_mode {
                AudioExportMode::KeepSeparateTracks => {
                    args.extend([
                        "-map".to_string(),
                        "0:v:0".to_string(),
                        "-c:v".to_string(),
                        "libx264".to_string(),
                        "-preset".to_string(),
                        "fast".to_string(),
                        "-crf".to_string(),
                        "18".to_string(),
                        "-pix_fmt".to_string(),
                        "yuv420p".to_string(),
                    ]);
                    if req.audio_stream_count > 0 {
                        args.extend([
                            "-map".to_string(),
                            "0:a?".to_string(),
                            "-c:a".to_string(),
                            "aac".to_string(),
                            "-b:a".to_string(),
                            "160k".to_string(),
                        ]);
                    } else {
                        args.push("-an".to_string());
                    }
                }
                AudioExportMode::MixToStereo => {
                    let filter_opt = if !req.audio_mixes.is_empty() {
                        build_mixed_audio_filter(req.audio_stream_count, &req.audio_mixes)
                    } else if req.audio_stream_count >= 2 {
                        Some(build_amix_filter(req.audio_stream_count))
                    } else {
                        None
                    };

                    if let Some(filter) = filter_opt {
                        args.extend([
                            "-filter_complex".to_string(),
                            filter,
                            "-map".to_string(),
                            "0:v:0".to_string(),
                            "-map".to_string(),
                            "[aout]".to_string(),
                            "-c:v".to_string(),
                            "libx264".to_string(),
                            "-preset".to_string(),
                            "fast".to_string(),
                            "-crf".to_string(),
                            "18".to_string(),
                            "-pix_fmt".to_string(),
                            "yuv420p".to_string(),
                            "-c:a".to_string(),
                            "aac".to_string(),
                            "-ac".to_string(),
                            "2".to_string(),
                            "-b:a".to_string(),
                            "160k".to_string(),
                        ]);
                    } else if req.audio_stream_count == 1 && req.audio_mixes.is_empty() {
                        args.extend([
                            "-map".to_string(),
                            "0:v:0".to_string(),
                            "-map".to_string(),
                            "0:a:0".to_string(),
                            "-c:v".to_string(),
                            "libx264".to_string(),
                            "-preset".to_string(),
                            "fast".to_string(),
                            "-crf".to_string(),
                            "18".to_string(),
                            "-pix_fmt".to_string(),
                            "yuv420p".to_string(),
                            "-c:a".to_string(),
                            "aac".to_string(),
                            "-ac".to_string(),
                            "2".to_string(),
                            "-b:a".to_string(),
                            "160k".to_string(),
                        ]);
                    } else {
                        args.extend([
                            "-map".to_string(),
                            "0:v:0".to_string(),
                            "-an".to_string(),
                            "-c:v".to_string(),
                            "libx264".to_string(),
                            "-preset".to_string(),
                            "fast".to_string(),
                            "-crf".to_string(),
                            "18".to_string(),
                            "-pix_fmt".to_string(),
                            "yuv420p".to_string(),
                        ]);
                    }
                }
            }
        }
    }

    let is_mkv = tmp_output
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("mkv"));
    if !is_mkv {
        args.extend(["-movflags".to_string(), "+faststart".to_string()]);
    }
    args.push(ffmpeg_path_arg(tmp_output).to_string_lossy().into_owned());

    Ok(args)
}

pub fn trim_video(
    req: &TrimRequest,
    cancel: &AtomicBool,
    on_progress: impl FnMut(f64),
) -> Result<PathBuf, MediaError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(MediaError::Cancelled);
    }

    let duration = validate_trim_range(req.start_secs, req.end_secs)?;
    let parent = req
        .output_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;

    let stem = req
        .output_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("clip");
    let ext = req
        .output_path
        .extension()
        .and_then(|e| e.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("mp4");
    let seq = TRIM_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{stem}.tmp.{}.{seq}.{ext}", std::process::id()));

    let mut effective_req = req.clone();
    if effective_req.mode == TrimMode::AccurateReencode
        && effective_req.audio_mode == AudioExportMode::MixToStereo
        && effective_req.audio_mixes.is_empty()
        && effective_req.audio_stream_count >= 3
    {
        if let Ok(probe) = crate::probe::probe_video(&effective_req.input_path) {
            let editable = editable_audio_indices(&probe.audio_streams);
            if !editable.is_empty() && editable.len() < probe.audio_streams.len() {
                effective_req.audio_stream_count = probe.audio_streams.len();
                effective_req.audio_mixes = editable
                    .into_iter()
                    .map(|idx| AudioChannelMix {
                        stream_index: idx,
                        volume: 1.0,
                        muted: false,
                    })
                    .collect();
            }
        }
    }

    let args = build_trim_args(&effective_req, &tmp_path)?;
    let res = run_ffmpeg_with_progress(&args, duration, cancel, on_progress);
    if let Err(err) = res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = fs::rename(&tmp_path, &req.output_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(MediaError::Io(err));
    }

    Ok(req.output_path.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::probe_video;
    use std::process::Command;
    use tempfile::TempDir;

    fn create_two_audio_mp4(path: &Path, duration_secs: u32) {
        let color = format!("color=c=navy:s=640x360:d={duration_secs}:r=30");
        let status = Command::new("ffmpeg")
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                &color,
                "-f",
                "lavfi",
                "-i",
                "anullsrc=r=48000:cl=stereo",
                "-f",
                "lavfi",
                "-i",
                "anullsrc=r=48000:cl=stereo",
                "-map",
                "0:v:0",
                "-map",
                "1:a:0",
                "-map",
                "2:a:0",
                "-t",
                &duration_secs.to_string(),
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-g",
                "30",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
            ])
            .arg(path)
            .status()
            .expect("ffmpeg çalıştırılabilmeli");
        assert!(status.success());
    }

    #[test]
    fn validate_trim_range_rejects_bad_ranges() {
        assert!(validate_trim_range(-1.0, 2.0).is_err());
        assert!(validate_trim_range(3.0, 3.0).is_err());
        assert!(validate_trim_range(3.0, 3.05).is_err());
        assert!(validate_trim_range(f64::NAN, 2.0).is_err());
        assert!((validate_trim_range(1.0, 4.5).unwrap() - 3.5).abs() < 1e-6);
    }

    #[test]
    fn build_trim_args_for_all_modes() {
        let mut req = TrimRequest {
            input_path: PathBuf::from("/in.mp4"),
            output_path: PathBuf::from("/out.mp4"),
            start_secs: 1.0,
            end_secs: 4.0,
            mode: TrimMode::FastCopy,
            audio_mode: AudioExportMode::KeepSeparateTracks,
            audio_stream_count: 2,
            audio_mixes: Vec::new(),
        };
        let fast = build_trim_args(&req, Path::new("/tmp.mp4")).unwrap();
        assert!(fast.windows(2).any(|w| w[0] == "-c" && w[1] == "copy"));
        assert!(fast.contains(&"+faststart".to_string()));

        req.mode = TrimMode::AccurateReencode;
        let sep = build_trim_args(&req, Path::new("/tmp.mp4")).unwrap();
        assert!(sep.contains(&"libx264".to_string()));
        assert!(!sep.contains(&"-filter_complex".to_string()));

        req.audio_mode = AudioExportMode::MixToStereo;
        let mix = build_trim_args(&req, Path::new("/tmp.mp4")).unwrap();
        assert!(mix.contains(&"-filter_complex".to_string()));
        assert!(mix.iter().any(|a| a.contains("amix=inputs=2")));

        assert_eq!(
            build_mixed_audio_filter(
                2,
                &[
                    AudioChannelMix { stream_index: 0, volume: 0.7, muted: false },
                    AudioChannelMix { stream_index: 1, volume: 1.2, muted: false },
                ]
            ),
            Some("[0:a:0]volume=0.70[a0];[0:a:1]volume=1.20[a1];[a0][a1]amix=inputs=2:duration=longest:normalize=0[aout]".to_string())
        );
        assert_eq!(
            build_mixed_audio_filter(
                2,
                &[
                    AudioChannelMix { stream_index: 0, volume: 0.8, muted: false },
                    AudioChannelMix { stream_index: 1, volume: 1.0, muted: true },
                ]
            ),
            Some("[0:a:0]volume=0.80[aout]".to_string())
        );
        assert_eq!(
            build_mixed_audio_filter(
                2,
                &[
                    AudioChannelMix { stream_index: 0, volume: 0.0, muted: false },
                    AudioChannelMix { stream_index: 1, volume: 1.0, muted: true },
                ]
            ),
            None
        );
        // Tekrarlanan stream_index ve NaN/Infinity koruması
        assert_eq!(
            build_mixed_audio_filter(
                2,
                &[
                    AudioChannelMix { stream_index: 0, volume: 0.9, muted: false },
                    AudioChannelMix { stream_index: 0, volume: 0.5, muted: false },
                    AudioChannelMix { stream_index: 1, volume: f64::NAN, muted: false },
                ]
            ),
            Some("[0:a:0]volume=0.90[aout]".to_string())
        );

        // 0 ses kanallı KeepSeparateTracks -> -an
        req.audio_mode = AudioExportMode::KeepSeparateTracks;
        req.audio_stream_count = 0;
        let silent_sep = build_trim_args(&req, Path::new("/tmp.mp4")).unwrap();
        assert!(silent_sep.contains(&"-an".to_string()));
        assert!(silent_sep.contains(&"+faststart".to_string()));

        // MKV çıktısında -movflags +faststart verilmemeli
        let mkv_args = build_trim_args(&req, Path::new("/tmp.mkv")).unwrap();
        assert!(!mkv_args.contains(&"-movflags".to_string()));
        assert!(!mkv_args.contains(&"+faststart".to_string()));
    }

    #[test]
    fn trim_video_fast_copy_and_accurate_mix_end_to_end() {
        let temp = TempDir::new().unwrap();
        let src = temp.path().join("CS2-21-12-26-23:04.mp4");
        create_two_audio_mp4(&src, 6);

        let cancel = AtomicBool::new(false);

        let out_fast = suggest_trimmed_output_path(&src);
        let req_fast = TrimRequest {
            input_path: src.clone(),
            output_path: out_fast.clone(),
            start_secs: 1.0,
            end_secs: 4.0,
            mode: TrimMode::FastCopy,
            audio_mode: AudioExportMode::KeepSeparateTracks,
            audio_stream_count: 2,
            audio_mixes: Vec::new(),
        };
        trim_video(&req_fast, &cancel, |_| {}).unwrap();
        let probe_fast = probe_video(&out_fast).unwrap();
        assert_eq!(probe_fast.audio_streams.len(), 2);
        assert!(probe_fast.duration_secs >= 2.5 && probe_fast.duration_secs <= 3.6);

        let out_mix = temp.path().join("mix.mp4");
        let req_mix = TrimRequest {
            input_path: src,
            output_path: out_mix.clone(),
            start_secs: 1.0,
            end_secs: 4.0,
            mode: TrimMode::AccurateReencode,
            audio_mode: AudioExportMode::MixToStereo,
            audio_stream_count: 2,
            audio_mixes: Vec::new(),
        };
        trim_video(&req_mix, &cancel, |_| {}).unwrap();
        let probe_mix = probe_video(&out_mix).unwrap();
        assert_eq!(probe_mix.audio_streams.len(), 1);
        assert_eq!(probe_mix.audio_streams[0].channels, 2);
        assert_eq!(probe_mix.audio_streams[0].codec, "aac");
        assert!(probe_mix.duration_secs >= 2.5 && probe_mix.duration_secs <= 3.5);
    }

    #[test]
    fn editable_audio_indices_skips_combined_track_only_for_three_track_clips() {
        let make_stream = |idx: u32, title: &str| AudioStreamInfo {
            index: idx,
            codec: "aac".to_string(),
            channels: 2,
            sample_rate: 48_000,
            title: Some(title.to_string()),
        };

        let three_track = vec![
            make_stream(1, COMBINED_AUDIO_TRACK_TITLE),
            make_stream(2, "Oyun / Masaüstü"),
            make_stream(3, "Mikrofon"),
        ];
        assert_eq!(editable_audio_indices(&three_track), vec![1, 2]);

        let mixes: Vec<AudioChannelMix> = editable_audio_indices(&three_track)
            .into_iter()
            .map(|i| AudioChannelMix {
                stream_index: i,
                volume: 1.0,
                muted: false,
            })
            .collect();
        assert_eq!(
            build_mixed_audio_filter(three_track.len(), &mixes).as_deref(),
            Some("[0:a:1]volume=1.00[a0];[0:a:2]volume=1.00[a1];[a0][a1]amix=inputs=2:duration=longest:normalize=0[aout]")
        );

        let legacy_two_track = vec![
            make_stream(1, "Oyun / Masaüstü"),
            make_stream(2, "Mikrofon"),
        ];
        assert_eq!(editable_audio_indices(&legacy_two_track), vec![0, 1]);
    }

    #[test]
    fn trim_video_mkv_and_three_track_mix_end_to_end() {
        let temp = TempDir::new().unwrap();
        let src = temp.path().join("three_track.mp4");
        let status = Command::new("ffmpeg")
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=navy:s=320x180:d=4:r=30",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000:duration=4",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=880:sample_rate=48000:duration=4",
                "-filter_complex",
                "[1:a:0]asplit=2[d_mix][d_iso];[2:a:0]asplit=2[m_mix][m_iso];[d_mix][m_mix]amix=inputs=2:duration=longest:normalize=0[mixed]",
                "-map",
                "0:v:0",
                "-map",
                "[mixed]",
                "-map",
                "[d_iso]",
                "-map",
                "[m_iso]",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                "-movflags",
                "+faststart+use_metadata_tags",
                "-metadata:s:a:0",
                "title=Birleşik (Oyun + Mikrofon)",
                "-metadata:s:a:1",
                "title=Oyun / Masaüstü",
                "-metadata:s:a:2",
                "title=Mikrofon",
            ])
            .arg(ffmpeg_path_arg(&src))
            .status()
            .expect("ffmpeg çalışmalı");
        assert!(status.success());

        let cancel = AtomicBool::new(false);
        let out_mkv = temp.path().join("trimmed_3track.mkv");
        let req = TrimRequest {
            input_path: src,
            output_path: out_mkv.clone(),
            start_secs: 0.5,
            end_secs: 3.0,
            mode: TrimMode::AccurateReencode,
            audio_mode: AudioExportMode::MixToStereo,
            audio_stream_count: 3,
            audio_mixes: Vec::new(),
        };
        trim_video(&req, &cancel, |_| {}).unwrap();
        let out_probe = probe_video(&out_mkv).unwrap();
        assert_eq!(out_probe.audio_streams.len(), 1);
        assert_eq!(out_probe.audio_streams[0].channels, 2);
        assert!(out_probe.duration_secs >= 2.0 && out_probe.duration_secs <= 3.0);
    }
}
