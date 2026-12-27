use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::error::MediaError;
use crate::progress::{ffmpeg_path_arg, run_ffmpeg_with_progress};
use crate::trim::{
    append_post_filters_to_graph, build_amix_filter, build_audio_post_filters,
    build_mixed_audio_filter_with_mutes, build_segmented_mixed_audio_filter,
    build_video_concat_filter, clamp_speed, compute_kept_segments, editable_audio_indices,
    merged_mute_ranges_for_stream, suggest_suffixed_path, validate_trim_range, AspectCrop,
    AudioChannelMix, AudioMuteRange, CutRange,
};

const FFMPEG_BIN: &str = "ffmpeg";
static EXTRA_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone)]
pub struct GifExportRequest {
    pub input_path: PathBuf,
    pub output_path: PathBuf,
    pub start_secs: f64,
    pub end_secs: f64,
    pub max_height: u32,
    pub fps: u32,
    pub speed: f64,
    pub aspect_crop: AspectCrop,
    pub cut_ranges: Vec<CutRange>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AudioOnlyFormat {
    #[default]
    Mp3,
    Wav,
}

impl AudioOnlyFormat {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Mp3 => "mp3",
            Self::Wav => "wav",
        }
    }
}

#[derive(Debug, Clone)]
pub struct AudioOnlyExportRequest {
    pub input_path: PathBuf,
    pub output_path: PathBuf,
    pub start_secs: f64,
    pub end_secs: f64,
    pub format: AudioOnlyFormat,
    pub audio_stream_count: usize,
    pub audio_mixes: Vec<AudioChannelMix>,
    pub speed: f64,
    pub fade_in_secs: f64,
    pub fade_out_secs: f64,
    pub normalize_audio: bool,
    pub cut_ranges: Vec<CutRange>,
    pub mute_ranges: Vec<AudioMuteRange>,
}

pub fn suggest_export_path(original: &Path, suffix: &str, ext: &str) -> PathBuf {
    suggest_suffixed_path(original, suffix, ext)
}

fn prepare_tmp_path(output_path: &Path, default_ext: &str) -> Result<PathBuf, MediaError> {
    let parent = output_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;

    let stem = output_path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("export");
    let ext = output_path
        .extension()
        .and_then(|e| e.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(default_ext);
    let seq = EXTRA_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    Ok(parent.join(format!(".{stem}.tmp.{}.{seq}.{ext}", std::process::id())))
}

fn commit_tmp_file(tmp_path: &Path, output_path: &Path, command_label: &str) -> Result<(), MediaError> {
    let non_empty = fs::metadata(tmp_path).is_ok_and(|m| m.len() > 0);
    if !non_empty {
        let _ = fs::remove_file(tmp_path);
        return Err(MediaError::CommandFailed {
            command: command_label.to_string(),
            code: Some(0),
            stderr: "boş veya eksik çıktı dosyası üretildi".to_string(),
        });
    }
    if let Err(err) = fs::rename(tmp_path, output_path) {
        let _ = fs::remove_file(tmp_path);
        return Err(MediaError::Io(err));
    }
    Ok(())
}

pub fn build_gif_args(req: &GifExportRequest, tmp_output: &Path) -> Result<Vec<String>, MediaError> {
    let input_duration = validate_trim_range(req.start_secs, req.end_secs)?;
    let fps = req.fps.clamp(5, 30);
    let max_height = req.max_height.clamp(120, 1080);
    let speed = clamp_speed(req.speed);

    let mut pre = Vec::new();
    if let Some(crop) = req.aspect_crop.ffmpeg_filter() {
        pre.push(crop.to_string());
    }
    pre.push(format!("scale=-2:min(ih\\,{max_height}):flags=lanczos"));
    pre.push(format!("fps={fps}"));
    if (speed - 1.0).abs() > 0.001 {
        pre.push(format!("setpts=PTS/{speed:.4}"));
    }

    if !req.cut_ranges.is_empty() {
        let segments = compute_kept_segments(req.start_secs, req.end_secs, &req.cut_ranges);
        if segments.is_empty() {
            return Err(MediaError::InvalidRange(
                "kesimler sonrası kalan video süresi en az 0.05 saniye olmalı".to_string(),
            ));
        }
        let v_concat = build_video_concat_filter(&segments);
        let filter = format!(
            "{v_concat};[vcat]{},split[s0][s1];[s0]palettegen=stats_mode=diff[p];[s1][p]paletteuse=dither=bayer[vout]",
            pre.join(",")
        );
        return Ok(vec![
            "-y".to_string(),
            "-i".to_string(),
            ffmpeg_path_arg(&req.input_path).to_string_lossy().into_owned(),
            "-filter_complex".to_string(),
            filter,
            "-map".to_string(),
            "[vout]".to_string(),
            "-an".to_string(),
            ffmpeg_path_arg(tmp_output).to_string_lossy().into_owned(),
        ]);
    }

    let filter = format!(
        "[0:v:0]{},split[s0][s1];[s0]palettegen=stats_mode=diff[p];[s1][p]paletteuse=dither=bayer[vout]",
        pre.join(",")
    );

    Ok(vec![
        "-y".to_string(),
        "-ss".to_string(),
        format!("{:.3}", req.start_secs),
        "-t".to_string(),
        format!("{:.3}", input_duration),
        "-i".to_string(),
        ffmpeg_path_arg(&req.input_path).to_string_lossy().into_owned(),
        "-filter_complex".to_string(),
        filter,
        "-map".to_string(),
        "[vout]".to_string(),
        "-an".to_string(),
        ffmpeg_path_arg(tmp_output).to_string_lossy().into_owned(),
    ])
}

pub fn export_gif(
    req: &GifExportRequest,
    cancel: &AtomicBool,
    on_progress: impl FnMut(f64),
) -> Result<PathBuf, MediaError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(MediaError::Cancelled);
    }

    let input_duration = if req.cut_ranges.is_empty() {
        validate_trim_range(req.start_secs, req.end_secs)?
    } else {
        validate_trim_range(req.start_secs, req.end_secs)?;
        let segs = compute_kept_segments(req.start_secs, req.end_secs, &req.cut_ranges);
        if segs.is_empty() {
            return Err(MediaError::InvalidRange(
                "kesimler sonrası kalan video süresi en az 0.05 saniye olmalı".to_string(),
            ));
        }
        segs.iter().map(|(s, e)| e - s).sum()
    };
    let output_duration = input_duration / clamp_speed(req.speed);
    let tmp_path = prepare_tmp_path(&req.output_path, "gif")?;
    let args = build_gif_args(req, &tmp_path)?;

    if let Err(err) = run_ffmpeg_with_progress(&args, output_duration, cancel, on_progress) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    commit_tmp_file(&tmp_path, &req.output_path, "ffmpeg gif")?;
    Ok(req.output_path.clone())
}

pub fn build_audio_only_args(
    req: &AudioOnlyExportRequest,
    tmp_output: &Path,
) -> Result<Vec<String>, MediaError> {
    let raw_duration = validate_trim_range(req.start_secs, req.end_secs)?;
    let has_cuts = !req.cut_ranges.is_empty();
    let segments = if has_cuts {
        let segs = compute_kept_segments(req.start_secs, req.end_secs, &req.cut_ranges);
        if segs.is_empty() {
            return Err(MediaError::InvalidRange(
                "kesimler sonrası kalan video süresi en az 0.05 saniye olmalı".to_string(),
            ));
        }
        segs
    } else {
        Vec::new()
    };
    let input_duration = if has_cuts {
        segments.iter().map(|(s, e)| e - s).sum()
    } else {
        raw_duration
    };
    let output_duration = input_duration / clamp_speed(req.speed);
    let post_filters = build_audio_post_filters(
        req.speed,
        req.fade_in_secs,
        req.fade_out_secs,
        req.normalize_audio,
        output_duration,
    );

    let mut args = vec!["-y".to_string()];
    if !has_cuts {
        args.extend([
            "-ss".to_string(),
            format!("{:.3}", req.start_secs),
            "-t".to_string(),
            format!("{:.3}", input_duration),
        ]);
    }
    args.extend([
        "-i".to_string(),
        ffmpeg_path_arg(&req.input_path).to_string_lossy().into_owned(),
        "-vn".to_string(),
    ]);

    if has_cuts {
        let Some(mix_filter) = build_segmented_mixed_audio_filter(
            req.audio_stream_count,
            &req.audio_mixes,
            &segments,
            &req.mute_ranges,
            req.start_secs,
            req.end_secs,
        ) else {
            return Err(MediaError::InvalidRange(
                "dışa aktarılacak aktif ses kanalı bulunamadı".to_string(),
            ));
        };
        let graph = append_post_filters_to_graph(&mix_filter, &post_filters);
        args.extend([
            "-filter_complex".to_string(),
            graph,
            "-map".to_string(),
            "[aout]".to_string(),
        ]);
    } else {
        let any_stream_has_mute = !req.mute_ranges.is_empty()
            && (0..req.audio_stream_count).any(|idx| {
                !merged_mute_ranges_for_stream(
                    idx,
                    &req.mute_ranges,
                    req.start_secs,
                    req.end_secs,
                    req.start_secs,
                )
                .is_empty()
            });

        let mix_filter_opt = if !req.audio_mixes.is_empty() || any_stream_has_mute {
            build_mixed_audio_filter_with_mutes(
                req.audio_stream_count,
                &req.audio_mixes,
                &req.mute_ranges,
                req.start_secs,
                req.end_secs,
                req.start_secs,
            )
        } else if req.audio_stream_count >= 2 {
            Some(build_amix_filter(req.audio_stream_count))
        } else {
            None
        };

        if let Some(mix_filter) = mix_filter_opt {
            let graph = append_post_filters_to_graph(&mix_filter, &post_filters);
            args.extend([
                "-filter_complex".to_string(),
                graph,
                "-map".to_string(),
                "[aout]".to_string(),
            ]);
        } else if req.audio_stream_count == 1 && req.audio_mixes.is_empty() {
            args.extend(["-map".to_string(), "0:a:0".to_string()]);
            if !post_filters.is_empty() {
                args.extend(["-af".to_string(), post_filters.join(",")]);
            }
        } else {
            return Err(MediaError::InvalidRange(
                "dışa aktarılacak aktif ses kanalı bulunamadı".to_string(),
            ));
        }
    }

    match req.format {
        AudioOnlyFormat::Mp3 => {
            args.extend([
                "-c:a".to_string(),
                "libmp3lame".to_string(),
                "-b:a".to_string(),
                "192k".to_string(),
                "-ac".to_string(),
                "2".to_string(),
            ]);
        }
        AudioOnlyFormat::Wav => {
            args.extend([
                "-c:a".to_string(),
                "pcm_s16le".to_string(),
                "-ar".to_string(),
                "48000".to_string(),
                "-ac".to_string(),
                "2".to_string(),
            ]);
        }
    }

    args.push(ffmpeg_path_arg(tmp_output).to_string_lossy().into_owned());
    Ok(args)
}

pub fn export_audio_only(
    req: &AudioOnlyExportRequest,
    cancel: &AtomicBool,
    on_progress: impl FnMut(f64),
) -> Result<PathBuf, MediaError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(MediaError::Cancelled);
    }

    let raw_duration = validate_trim_range(req.start_secs, req.end_secs)?;
    let input_duration = if req.cut_ranges.is_empty() {
        raw_duration
    } else {
        let segs = compute_kept_segments(req.start_secs, req.end_secs, &req.cut_ranges);
        if segs.is_empty() {
            return Err(MediaError::InvalidRange(
                "kesimler sonrası kalan video süresi en az 0.05 saniye olmalı".to_string(),
            ));
        }
        segs.iter().map(|(s, e)| e - s).sum()
    };
    let output_duration = input_duration / clamp_speed(req.speed);
    let tmp_path = prepare_tmp_path(&req.output_path, req.format.extension())?;

    let mut effective_req = req.clone();
    if effective_req.audio_mixes.is_empty() && effective_req.audio_stream_count >= 3 {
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

    let args = build_audio_only_args(&effective_req, &tmp_path)?;
    if let Err(err) = run_ffmpeg_with_progress(&args, output_duration, cancel, on_progress) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    commit_tmp_file(&tmp_path, &req.output_path, "ffmpeg audio export")?;
    Ok(req.output_path.clone())
}

pub fn capture_frame_png(
    input_path: &Path,
    timestamp_secs: f64,
    aspect_crop: AspectCrop,
    output_path: &Path,
) -> Result<PathBuf, MediaError> {
    if !timestamp_secs.is_finite() || timestamp_secs < 0.0 {
        return Err(MediaError::InvalidRange(
            "kare zamanı geçerli ve sıfırdan büyük veya eşit olmalı".to_string(),
        ));
    }

    let tmp_path = prepare_tmp_path(output_path, "png")?;
    let ts = format!("{timestamp_secs:.3}");

    let ffmpeg = rustrec_core::resolve_bundled_binary(FFMPEG_BIN);
    let mut cmd = Command::new(&ffmpeg);
    rustrec_core::configure_background_command(&mut cmd);
    cmd.args(["-y", "-v", "error", "-ss", &ts, "-i"])
        .arg(ffmpeg_path_arg(input_path))
        .args(["-frames:v", "1"]);
    if let Some(crop) = aspect_crop.ffmpeg_filter() {
        cmd.args(["-vf", crop]);
    }
    cmd.arg(ffmpeg_path_arg(&tmp_path));

    let output = cmd.output().map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        if e.kind() == std::io::ErrorKind::NotFound {
            MediaError::BinaryNotFound(FFMPEG_BIN.to_string())
        } else {
            MediaError::Io(e)
        }
    })?;

    if !output.status.success() {
        let _ = fs::remove_file(&tmp_path);
        return Err(MediaError::CommandFailed {
            command: format!("{FFMPEG_BIN} frame {}", input_path.display()),
            code: output.status.code(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }

    commit_tmp_file(&tmp_path, output_path, "ffmpeg frame")?;
    Ok(output_path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::probe_video;
    use tempfile::TempDir;

    fn create_sample_video(path: &Path, duration_secs: u32, width: u32, height: u32) {
        let color = format!("color=c=crimson:s={width}x{height}:d={duration_secs}:r=30");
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
                &format!("sine=frequency=440:sample_rate=48000:duration={duration_secs}"),
                "-f",
                "lavfi",
                "-i",
                &format!("sine=frequency=880:sample_rate=48000:duration={duration_secs}"),
                "-map",
                "0:v:0",
                "-map",
                "1:a:0",
                "-map",
                "2:a:0",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
            ])
            .arg(path)
            .status()
            .expect("ffmpeg çalışmalı");
        assert!(status.success());
    }

    #[test]
    fn suggest_export_path_deduplicates_names() {
        let temp = TempDir::new().unwrap();
        let src = temp.path().join("klip.mp4");
        let p1 = suggest_export_path(&src, "gif", "gif");
        assert_eq!(p1.file_name().unwrap(), "klip_gif.gif");
        fs::write(&p1, b"x").unwrap();
        let p2 = suggest_export_path(&src, "gif", "gif");
        assert_eq!(p2.file_name().unwrap(), "klip_gif_2.gif");
    }

    #[test]
    fn export_gif_end_to_end_produces_valid_gif89a() {
        let temp = TempDir::new().unwrap();
        let src = temp.path().join("clip.mp4");
        create_sample_video(&src, 3, 640, 360);

        let out = temp.path().join("clip.gif");
        let req = GifExportRequest {
            input_path: src,
            output_path: out.clone(),
            start_secs: 0.2,
            end_secs: 2.0,
            max_height: 240,
            fps: 12,
            speed: 1.5,
            aspect_crop: AspectCrop::Square1x1,
            cut_ranges: Vec::new(),
        };
        let cancel = AtomicBool::new(false);
        export_gif(&req, &cancel, |_| {}).unwrap();

        let bytes = fs::read(&out).unwrap();
        assert!(bytes.len() > 100);
        assert_eq!(&bytes[..6], b"GIF89a");
    }

    #[test]
    fn export_audio_only_mp3_and_wav_end_to_end() {
        let temp = TempDir::new().unwrap();
        let src = temp.path().join("clip.mp4");
        create_sample_video(&src, 4, 320, 180);
        let cancel = AtomicBool::new(false);

        let out_mp3 = temp.path().join("audio.mp3");
        let req_mp3 = AudioOnlyExportRequest {
            input_path: src.clone(),
            output_path: out_mp3.clone(),
            start_secs: 0.5,
            end_secs: 3.5,
            format: AudioOnlyFormat::Mp3,
            audio_stream_count: 2,
            audio_mixes: vec![
                AudioChannelMix { stream_index: 0, volume: 1.0, muted: false },
                AudioChannelMix { stream_index: 1, volume: 0.6, muted: false },
            ],
            speed: 1.5,
            fade_in_secs: 0.4,
            fade_out_secs: 0.4,
            normalize_audio: true,
            cut_ranges: Vec::new(),
            mute_ranges: Vec::new(),
        };
        export_audio_only(&req_mp3, &cancel, |_| {}).unwrap();
        let p_mp3 = probe_video(&out_mp3).unwrap();
        assert_eq!(p_mp3.audio_streams.len(), 1);
        assert_eq!(p_mp3.audio_streams[0].codec, "mp3");
        assert!(p_mp3.duration_secs >= 1.6 && p_mp3.duration_secs <= 2.4);

        let out_wav = temp.path().join("audio.wav");
        let req_wav = AudioOnlyExportRequest {
            output_path: out_wav.clone(),
            format: AudioOnlyFormat::Wav,
            ..req_mp3
        };
        export_audio_only(&req_wav, &cancel, |_| {}).unwrap();
        let p_wav = probe_video(&out_wav).unwrap();
        assert_eq!(p_wav.audio_streams.len(), 1);
        assert_eq!(p_wav.audio_streams[0].codec, "pcm_s16le");
        assert!(p_wav.duration_secs >= 1.6 && p_wav.duration_secs <= 2.4);
    }

    #[test]
    fn export_audio_only_rejects_all_muted_or_zero_tracks() {
        let req = AudioOnlyExportRequest {
            input_path: PathBuf::from("/in.mp4"),
            output_path: PathBuf::from("/out.mp3"),
            start_secs: 0.0,
            end_secs: 2.0,
            format: AudioOnlyFormat::Mp3,
            audio_stream_count: 0,
            audio_mixes: Vec::new(),
            speed: 1.0,
            fade_in_secs: 0.0,
            fade_out_secs: 0.0,
            normalize_audio: false,
            cut_ranges: Vec::new(),
            mute_ranges: Vec::new(),
        };
        assert!(build_audio_only_args(&req, Path::new("/tmp.mp3")).is_err());

        let muted = AudioOnlyExportRequest {
            audio_stream_count: 2,
            audio_mixes: vec![
                AudioChannelMix { stream_index: 0, volume: 1.0, muted: true },
                AudioChannelMix { stream_index: 1, volume: 0.0, muted: false },
            ],
            ..req
        };
        assert!(build_audio_only_args(&muted, Path::new("/tmp.mp3")).is_err());
    }

    #[test]
    fn capture_frame_png_signature_and_aspect_crop() {
        let temp = TempDir::new().unwrap();
        let src = temp.path().join("clip.mp4");
        create_sample_video(&src, 2, 640, 360);

        let png_sq = temp.path().join("frame_sq.png");
        capture_frame_png(&src, 0.5, AspectCrop::Square1x1, &png_sq).unwrap();
        let bytes = fs::read(&png_sq).unwrap();
        assert!(bytes.len() > 24);
        assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
        let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        assert_eq!(w, 360);
        assert_eq!(h, 360);

        let png_9x16 = temp.path().join("frame_9x16.png");
        capture_frame_png(&src, 0.5, AspectCrop::Portrait9x16, &png_9x16).unwrap();
        let b2 = fs::read(&png_9x16).unwrap();
        assert_eq!(&b2[..8], b"\x89PNG\r\n\x1a\n");
        let w2 = u32::from_be_bytes([b2[16], b2[17], b2[18], b2[19]]);
        let h2 = u32::from_be_bytes([b2[20], b2[21], b2[22], b2[23]]);
        assert_eq!(w2, 202);
        assert_eq!(h2, 360);

        let png_bad = temp.path().join("bad.png");
        assert!(capture_frame_png(&src, -1.0, AspectCrop::Original, &png_bad).is_err());
    }
}
