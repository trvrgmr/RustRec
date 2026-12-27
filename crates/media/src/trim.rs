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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AspectCrop {
    #[default]
    Original,
    Portrait9x16,
    Square1x1,
}

impl AspectCrop {
    /// Kaynak dikey veya yatay olsa da çift boyutlu güvenli kırpma filtresi üretir.
    pub fn ffmpeg_filter(self) -> Option<&'static str> {
        match self {
            Self::Original => None,
            Self::Portrait9x16 => Some("crop=trunc(min(iw\\,ih*9/16)/2)*2:trunc(ih/2)*2"),
            Self::Square1x1 => Some("crop=trunc(min(iw\\,ih)/2)*2:trunc(min(iw\\,ih)/2)*2"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ExportContainer {
    #[default]
    Mp4,
    Mkv,
    WebM,
}

impl ExportContainer {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Mp4 => "mp4",
            Self::Mkv => "mkv",
            Self::WebM => "webm",
        }
    }

    pub fn video_codec(self) -> &'static str {
        match self {
            Self::Mp4 | Self::Mkv => "libx264",
            Self::WebM => "libvpx-vp9",
        }
    }

    pub fn audio_codec(self) -> &'static str {
        match self {
            Self::Mp4 | Self::Mkv => "aac",
            Self::WebM => "libopus",
        }
    }

    pub fn crf(self, quality: ExportQuality) -> u32 {
        match (self, quality) {
            (Self::Mp4 | Self::Mkv, ExportQuality::High) => 18,
            (Self::Mp4 | Self::Mkv, ExportQuality::Balanced) => 22,
            (Self::Mp4 | Self::Mkv, ExportQuality::Compact) => 26,
            (Self::WebM, ExportQuality::High) => 28,
            (Self::WebM, ExportQuality::Balanced) => 32,
            (Self::WebM, ExportQuality::Compact) => 36,
        }
    }

    pub fn supports_faststart(self) -> bool {
        matches!(self, Self::Mp4)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ExportResolution {
    #[default]
    Original,
    P1080,
    P720,
}

impl ExportResolution {
    pub fn ffmpeg_filter(self) -> Option<&'static str> {
        match self {
            Self::Original => None,
            Self::P1080 => Some("scale=-2:min(ih\\,1080)"),
            Self::P720 => Some("scale=-2:min(ih\\,720)"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ExportFps {
    #[default]
    Original,
    Fps60,
    Fps30,
}

impl ExportFps {
    pub fn ffmpeg_filter(self) -> Option<&'static str> {
        match self {
            Self::Original => None,
            Self::Fps60 => Some("fps=60"),
            Self::Fps30 => Some("fps=30"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ExportQuality {
    #[default]
    High,
    Balanced,
    Compact,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CutRange {
    pub start_secs: f64,
    pub end_secs: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AudioMuteRange {
    pub stream_index: usize,
    pub start_secs: f64,
    pub end_secs: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VideoEditOptions {
    pub speed: f64,
    pub fade_in_secs: f64,
    pub fade_out_secs: f64,
    pub aspect_crop: AspectCrop,
    pub normalize_audio: bool,
    pub container: ExportContainer,
    pub resolution: ExportResolution,
    pub fps: ExportFps,
    pub quality: ExportQuality,
    pub cut_ranges: Vec<CutRange>,
    pub mute_ranges: Vec<AudioMuteRange>,
}

impl Default for VideoEditOptions {
    fn default() -> Self {
        Self {
            speed: 1.0,
            fade_in_secs: 0.0,
            fade_out_secs: 0.0,
            aspect_crop: AspectCrop::Original,
            normalize_audio: false,
            container: ExportContainer::Mp4,
            resolution: ExportResolution::Original,
            fps: ExportFps::Original,
            quality: ExportQuality::High,
            cut_ranges: Vec::new(),
            mute_ranges: Vec::new(),
        }
    }
}

pub(crate) fn clamp_speed(speed: f64) -> f64 {
    if speed.is_finite() {
        speed.clamp(0.5, 2.0)
    } else {
        1.0
    }
}

pub(crate) fn clamp_fade_pair(fade_in_secs: f64, fade_out_secs: f64, output_duration_secs: f64) -> (f64, f64) {
    let dur = if output_duration_secs.is_finite() && output_duration_secs > 0.0 {
        output_duration_secs
    } else {
        0.0
    };
    let mut fade_in = if fade_in_secs.is_finite() {
        fade_in_secs.clamp(0.0, 5.0)
    } else {
        0.0
    };
    let mut fade_out = if fade_out_secs.is_finite() {
        fade_out_secs.clamp(0.0, 5.0)
    } else {
        0.0
    };
    if dur <= 0.0 {
        return (0.0, 0.0);
    }
    let total = fade_in + fade_out;
    if total > dur {
        let ratio = dur / total;
        fade_in *= ratio;
        fade_out *= ratio;
    }
    (fade_in, fade_out)
}

impl VideoEditOptions {
    pub fn clamped_speed(&self) -> f64 {
        clamp_speed(self.speed)
    }

    pub fn output_duration_secs(&self, input_duration_secs: f64) -> f64 {
        input_duration_secs / self.clamped_speed()
    }

    pub fn clamped_fades(&self, output_duration_secs: f64) -> (f64, f64) {
        clamp_fade_pair(self.fade_in_secs, self.fade_out_secs, output_duration_secs)
    }

    pub fn has_video_filters(&self) -> bool {
        !self.cut_ranges.is_empty()
            || self.aspect_crop != AspectCrop::Original
            || self.resolution != ExportResolution::Original
            || self.fps != ExportFps::Original
            || (self.clamped_speed() - 1.0).abs() > 0.001
            || (self.fade_in_secs.is_finite() && self.fade_in_secs > 0.005)
            || (self.fade_out_secs.is_finite() && self.fade_out_secs > 0.005)
    }

    pub fn has_audio_filters(&self) -> bool {
        !self.mute_ranges.is_empty()
            || self.normalize_audio
            || (self.clamped_speed() - 1.0).abs() > 0.001
            || (self.fade_in_secs.is_finite() && self.fade_in_secs > 0.005)
            || (self.fade_out_secs.is_finite() && self.fade_out_secs > 0.005)
    }

    pub fn requires_reencode(&self) -> bool {
        self.has_video_filters()
            || self.has_audio_filters()
            || self.container == ExportContainer::WebM
            || self.quality != ExportQuality::High
    }

    pub fn is_identity(&self) -> bool {
        !self.requires_reencode()
            && self.container == ExportContainer::Mp4
            && self.cut_ranges.is_empty()
            && self.mute_ranges.is_empty()
    }
}

const MIN_KEPT_SEGMENT_SECS: f64 = 0.05;

/// `[trim_start, trim_end]` aralığından `cut_ranges` çıkarıldıktan sonra kalan
/// geçerli (en az `0.05s`) segmentleri sıralı biçimde döndürür.
pub fn compute_kept_segments(
    trim_start: f64,
    trim_end: f64,
    cut_ranges: &[CutRange],
) -> Vec<(f64, f64)> {
    if !trim_start.is_finite() || !trim_end.is_finite() {
        return Vec::new();
    }
    let start = trim_start.max(0.0);
    if trim_end - start < MIN_KEPT_SEGMENT_SECS {
        return Vec::new();
    }

    let mut cuts: Vec<(f64, f64)> = cut_ranges
        .iter()
        .filter(|c| c.start_secs.is_finite() && c.end_secs.is_finite())
        .map(|c| (c.start_secs.clamp(start, trim_end), c.end_secs.clamp(start, trim_end)))
        .filter(|&(s, e)| e - s > 0.001)
        .collect();

    if cuts.is_empty() {
        return vec![(start, trim_end)];
    }

    cuts.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));

    let mut merged: Vec<(f64, f64)> = Vec::with_capacity(cuts.len());
    for (cs, ce) in cuts {
        if let Some(last) = merged.last_mut() {
            if cs <= last.1 + 1e-6 {
                if ce > last.1 {
                    last.1 = ce;
                }
                continue;
            }
        }
        merged.push((cs, ce));
    }

    let mut kept = Vec::new();
    let mut cursor = start;
    for (cs, ce) in merged {
        if cs - cursor >= MIN_KEPT_SEGMENT_SECS {
            kept.push((cursor, cs));
        }
        cursor = cursor.max(ce);
    }
    if trim_end - cursor >= MIN_KEPT_SEGMENT_SECS {
        kept.push((cursor, trim_end));
    }

    kept
}

/// Kırpma + ara kesimler sonrası etkin çıktı süresini (hız bölümü dahil) hesaplar.
pub fn effective_output_duration(trim_start: f64, trim_end: f64, edit: &VideoEditOptions) -> f64 {
    let kept: f64 = compute_kept_segments(trim_start, trim_end, &edit.cut_ranges)
        .into_iter()
        .map(|(s, e)| (e - s).max(0.0))
        .sum();
    kept / edit.clamped_speed()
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
    pub edit: VideoEditOptions,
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

pub(crate) fn resolve_active_audio(
    audio_count: usize,
    mixes: &[AudioChannelMix],
) -> Vec<(usize, f64)> {
    if audio_count == 0 {
        return Vec::new();
    }
    if mixes.is_empty() {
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
    }
}

/// Belirtilen `stream_index` için geçerli, `[window_start, window_end]` aralığına kırpılmış,
/// birleştirilmiş ve `time_offset` kadar kaydırılmış susturma aralıklarını döndürür.
/// Kaynak zamanında çalışan `filter_complex` için `time_offset = 0.0`, giriş `-ss trim_start`
/// kullanıldığında `time_offset = trim_start` verilmelidir.
pub(crate) fn merged_mute_ranges_for_stream(
    stream_index: usize,
    mute_ranges: &[AudioMuteRange],
    window_start: f64,
    window_end: f64,
    time_offset: f64,
) -> Vec<(f64, f64)> {
    if !window_start.is_finite() || !window_end.is_finite() || window_end <= window_start {
        return Vec::new();
    }
    let offset = if time_offset.is_finite() {
        time_offset
    } else {
        0.0
    };
    let mut ranges: Vec<(f64, f64)> = mute_ranges
        .iter()
        .filter(|m| m.stream_index == stream_index && m.start_secs.is_finite() && m.end_secs.is_finite())
        .map(|m| {
            (
                m.start_secs.clamp(window_start, window_end),
                m.end_secs.clamp(window_start, window_end),
            )
        })
        .filter(|&(s, e)| e - s > 0.001)
        .collect();

    if ranges.is_empty() {
        return Vec::new();
    }

    ranges.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));

    let mut merged: Vec<(f64, f64)> = Vec::with_capacity(ranges.len());
    for (s, e) in ranges {
        if let Some(last) = merged.last_mut() {
            if s <= last.1 + 1e-6 {
                if e > last.1 {
                    last.1 = e;
                }
                continue;
            }
        }
        merged.push((s, e));
    }

    merged
        .into_iter()
        .map(|(s, e)| ((s - offset).max(0.0), (e - offset).max(0.0)))
        .filter(|&(s, e)| e - s > 0.001)
        .collect()
}

pub(crate) fn build_mute_filter_chain(
    stream_index: usize,
    mute_ranges: &[AudioMuteRange],
    window_start: f64,
    window_end: f64,
    time_offset: f64,
) -> Vec<String> {
    merged_mute_ranges_for_stream(stream_index, mute_ranges, window_start, window_end, time_offset)
        .into_iter()
        .map(|(s, e)| format!("volume=enable='between(t,{s:.3},{e:.3})':volume=0"))
        .collect()
}

/// Kanal bazlı ses düzeyi, bölgesel susturma ve susturma ayarlarından ffmpeg `-filter_complex`
/// ifadesi üretir. Tüm kanallar sessizse veya ses yoksa `None` döner.
pub(crate) fn build_mixed_audio_filter_with_mutes(
    audio_count: usize,
    mixes: &[AudioChannelMix],
    mute_ranges: &[AudioMuteRange],
    window_start: f64,
    window_end: f64,
    time_offset: f64,
) -> Option<String> {
    let active = resolve_active_audio(audio_count, mixes);
    if active.is_empty() {
        return None;
    }

    let format_stream = |idx: usize, vol: f64| -> String {
        let mut filters = build_mute_filter_chain(idx, mute_ranges, window_start, window_end, time_offset);
        filters.push(format!("volume={vol:.2}"));
        format!("[0:a:{idx}]{}", filters.join(","))
    };

    if active.len() == 1 {
        let (idx, vol) = active[0];
        return Some(format!("{}[aout]", format_stream(idx, vol)));
    }

    let mut parts = Vec::with_capacity(active.len());
    let mut labels = String::new();
    for (pos, &(idx, vol)) in active.iter().enumerate() {
        parts.push(format!("{}[a{pos}]", format_stream(idx, vol)));
        labels.push_str(&format!("[a{pos}]"));
    }
    Some(format!(
        "{};{labels}amix=inputs={}:duration=longest:normalize=0[aout]",
        parts.join(";"),
        active.len()
    ))
}

/// Kanal bazlı ses düzeyi ve susturma ayarlarından ffmpeg `-filter_complex`
/// ifadesi üretir. Tüm kanallar sessizse veya ses yoksa `None` döner.
pub fn build_mixed_audio_filter(audio_count: usize, mixes: &[AudioChannelMix]) -> Option<String> {
    build_mixed_audio_filter_with_mutes(audio_count, mixes, &[], 0.0, 0.0, 0.0)
}

/// Kaynak zamanında `segments` dilimlerini kesip birleştiren video filtre grafiğini üretir (`[vcat]`).
pub(crate) fn build_video_concat_filter(segments: &[(f64, f64)]) -> String {
    if segments.len() == 1 {
        let (s, e) = segments[0];
        return format!("[0:v:0]trim=start={s:.3}:end={e:.3},setpts=PTS-STARTPTS[vcat]");
    }
    let k = segments.len();
    let mut parts = Vec::with_capacity(k + 2);
    let split_labels: Vec<String> = (0..k).map(|i| format!("vsrc_{i}")).collect();
    let split_outs: String = split_labels.iter().map(|l| format!("[{l}]")).collect();
    parts.push(format!("[0:v:0]split={k}{split_outs}"));
    let mut seg_labels = String::new();
    for (i, (s, e)) in segments.iter().enumerate() {
        let seg_lbl = format!("vseg_{i}");
        parts.push(format!(
            "[{}]trim=start={s:.3}:end={e:.3},setpts=PTS-STARTPTS[{seg_lbl}]",
            split_labels[i]
        ));
        seg_labels.push_str(&format!("[{seg_lbl}]"));
    }
    parts.push(format!("{seg_labels}concat=n={k}:v=1:a=0[vcat]"));
    parts.join(";")
}

/// Tek bir ses izi için kaynak zamanında bölgesel susturma uygular, ardından `segments`
/// dilimlerini `atrim`/`asetpts` ile kesip `concat` eder (`[{out_label}]`).
pub(crate) fn build_audio_track_concat_filter(
    stream_index: usize,
    segments: &[(f64, f64)],
    mute_ranges: &[AudioMuteRange],
    window_start: f64,
    window_end: f64,
    out_label: &str,
) -> String {
    let mutes = build_mute_filter_chain(stream_index, mute_ranges, window_start, window_end, 0.0);
    if segments.len() == 1 {
        let (s, e) = segments[0];
        let mut chain = mutes;
        chain.push(format!("atrim=start={s:.3}:end={e:.3}"));
        chain.push("asetpts=PTS-STARTPTS".to_string());
        return format!("[0:a:{stream_index}]{}[{out_label}]", chain.join(","));
    }
    let k = segments.len();
    let mut parts = Vec::with_capacity(k + 2);
    let split_labels: Vec<String> = (0..k)
        .map(|i| format!("asrc_{stream_index}_{i}"))
        .collect();
    let split_outs: String = split_labels.iter().map(|l| format!("[{l}]")).collect();
    if mutes.is_empty() {
        parts.push(format!("[0:a:{stream_index}]asplit={k}{split_outs}"));
    } else {
        parts.push(format!(
            "[0:a:{stream_index}]{},asplit={k}{split_outs}",
            mutes.join(",")
        ));
    }
    let mut seg_labels = String::new();
    for (i, (s, e)) in segments.iter().enumerate() {
        let seg_lbl = format!("aseg_{stream_index}_{i}");
        parts.push(format!(
            "[{}]atrim=start={s:.3}:end={e:.3},asetpts=PTS-STARTPTS[{seg_lbl}]",
            split_labels[i]
        ));
        seg_labels.push_str(&format!("[{seg_lbl}]"));
    }
    parts.push(format!("{seg_labels}concat=n={k}:v=0:a=1[{out_label}]"));
    parts.join(";")
}

/// Çoklu segmentte aktif ses izlerini kaynak zamanında susturur, keser, birleştirir ve tek
/// `[aout]` miksine dönüştürür. Aktif ses kanalı yoksa `None` döner.
pub(crate) fn build_segmented_mixed_audio_filter(
    audio_count: usize,
    mixes: &[AudioChannelMix],
    segments: &[(f64, f64)],
    mute_ranges: &[AudioMuteRange],
    window_start: f64,
    window_end: f64,
) -> Option<String> {
    let active = resolve_active_audio(audio_count, mixes);
    if active.is_empty() || segments.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    let mut labels = Vec::with_capacity(active.len());
    for (pos, &(idx, vol)) in active.iter().enumerate() {
        let track_lbl = format!("a_track_{pos}");
        parts.push(build_audio_track_concat_filter(
            idx,
            segments,
            mute_ranges,
            window_start,
            window_end,
            &track_lbl,
        ));
        if active.len() == 1 {
            if (vol - 1.0).abs() > 0.005 {
                parts.push(format!("[{track_lbl}]volume={vol:.2}[aout]"));
            } else {
                parts.push(format!("[{track_lbl}]anull[aout]"));
            }
            return Some(parts.join(";"));
        }
        if (vol - 1.0).abs() > 0.005 {
            let vol_lbl = format!("a_vol_{pos}");
            parts.push(format!("[{track_lbl}]volume={vol:.2}[{vol_lbl}]"));
            labels.push(vol_lbl);
        } else {
            labels.push(track_lbl);
        }
    }
    let amix_inputs: String = labels.iter().map(|l| format!("[{l}]")).collect();
    parts.push(format!(
        "{amix_inputs}amix=inputs={}:duration=longest:normalize=0[aout]",
        labels.len()
    ));
    Some(parts.join(";"))
}

fn resolve_container(configured: ExportContainer, output_path: &Path) -> ExportContainer {
    if configured != ExportContainer::Mp4 {
        return configured;
    }
    match output_path.extension().and_then(|e| e.to_str()) {
        Some(ext) if ext.eq_ignore_ascii_case("mkv") => ExportContainer::Mkv,
        Some(ext) if ext.eq_ignore_ascii_case("webm") => ExportContainer::WebM,
        _ => ExportContainer::Mp4,
    }
}

pub(crate) fn build_video_filter_chain(
    edit: &VideoEditOptions,
    output_duration_secs: f64,
) -> Option<String> {
    let mut filters = Vec::new();
    if let Some(crop) = edit.aspect_crop.ffmpeg_filter() {
        filters.push(crop.to_string());
    }
    if let Some(scale) = edit.resolution.ffmpeg_filter() {
        filters.push(scale.to_string());
    }
    if let Some(fps) = edit.fps.ffmpeg_filter() {
        filters.push(fps.to_string());
    }
    let speed = edit.clamped_speed();
    if (speed - 1.0).abs() > 0.001 {
        filters.push(format!("setpts=PTS/{speed:.4}"));
    }
    let (fade_in, fade_out) = edit.clamped_fades(output_duration_secs);
    if fade_in > 0.005 {
        filters.push(format!("fade=t=in:st=0:d={fade_in:.3}"));
    }
    if fade_out > 0.005 {
        let out_start = (output_duration_secs - fade_out).max(0.0);
        filters.push(format!("fade=t=out:st={out_start:.3}:d={fade_out:.3}"));
    }
    if filters.is_empty() {
        None
    } else {
        Some(filters.join(","))
    }
}

pub(crate) fn build_atempo_filters(speed: f64) -> Vec<String> {
    let mut rem = clamp_speed(speed);
    if (rem - 1.0).abs() <= 0.001 {
        return Vec::new();
    }
    let mut filters = Vec::new();
    while rem > 2.0 {
        filters.push("atempo=2.0".to_string());
        rem /= 2.0;
    }
    while rem < 0.5 {
        filters.push("atempo=0.5".to_string());
        rem /= 0.5;
    }
    if (rem - 1.0).abs() > 0.001 {
        filters.push(format!("atempo={rem:.4}"));
    }
    filters
}

pub(crate) fn build_audio_post_filters(
    speed: f64,
    fade_in_secs: f64,
    fade_out_secs: f64,
    normalize_audio: bool,
    output_duration_secs: f64,
) -> Vec<String> {
    let mut filters = build_atempo_filters(speed);
    if normalize_audio {
        filters.push("loudnorm=I=-16:TP=-1.5:LRA=11".to_string());
        filters.push("aresample=48000".to_string());
        // Sessiz kaynaklarda loudnorm'un üretebileceği NaN/Inf örneklerini temizler.
        filters.push("aformat=sample_fmts=s16".to_string());
    }
    let (fade_in, fade_out) = clamp_fade_pair(fade_in_secs, fade_out_secs, output_duration_secs);
    if fade_in > 0.005 {
        filters.push(format!("afade=t=in:st=0:d={fade_in:.3}"));
    }
    if fade_out > 0.005 {
        let out_start = (output_duration_secs - fade_out).max(0.0);
        filters.push(format!("afade=t=out:st={out_start:.3}:d={fade_out:.3}"));
    }
    filters
}

pub(crate) fn append_post_filters_to_graph(mix_graph: &str, post_filters: &[String]) -> String {
    if post_filters.is_empty() {
        return mix_graph.to_string();
    }
    let base = mix_graph.strip_suffix("[aout]").unwrap_or(mix_graph);
    format!("{base}[amix_raw];[amix_raw]{}[aout]", post_filters.join(","))
}

fn push_video_encode_args(args: &mut Vec<String>, container: ExportContainer, quality: ExportQuality) {
    let crf = container.crf(quality).to_string();
    match container {
        ExportContainer::Mp4 | ExportContainer::Mkv => {
            args.extend([
                "-c:v".to_string(),
                container.video_codec().to_string(),
                "-preset".to_string(),
                "fast".to_string(),
                "-crf".to_string(),
                crf,
                "-pix_fmt".to_string(),
                "yuv420p".to_string(),
            ]);
        }
        ExportContainer::WebM => {
            args.extend([
                "-c:v".to_string(),
                container.video_codec().to_string(),
                "-crf".to_string(),
                crf,
                "-b:v".to_string(),
                "0".to_string(),
                "-deadline".to_string(),
                "good".to_string(),
                "-cpu-used".to_string(),
                "4".to_string(),
                "-row-mt".to_string(),
                "1".to_string(),
                "-pix_fmt".to_string(),
                "yuv420p".to_string(),
            ]);
        }
    }
}

fn push_audio_encode_args(args: &mut Vec<String>, container: ExportContainer, stereo: bool) {
    let bitrate = match container {
        ExportContainer::Mp4 | ExportContainer::Mkv => "160k",
        ExportContainer::WebM => "128k",
    };
    args.extend([
        "-c:a".to_string(),
        container.audio_codec().to_string(),
    ]);
    if stereo {
        args.extend(["-ac".to_string(), "2".to_string()]);
    }
    args.extend(["-b:a".to_string(), bitrate.to_string()]);
}

pub fn build_trim_args(req: &TrimRequest, tmp_output: &Path) -> Result<Vec<String>, MediaError> {
    let input_duration = validate_trim_range(req.start_secs, req.end_secs)?;
    let has_cuts = !req.edit.cut_ranges.is_empty();
    let has_mutes = !req.edit.mute_ranges.is_empty();
    let container = resolve_container(req.edit.container, tmp_output);

    if has_cuts {
        let segments = compute_kept_segments(req.start_secs, req.end_secs, &req.edit.cut_ranges);
        if segments.is_empty() {
            return Err(MediaError::InvalidRange(
                "kesimler sonrası kalan video süresi en az 0.05 saniye olmalı".to_string(),
            ));
        }
        let kept_duration: f64 = segments.iter().map(|(s, e)| e - s).sum();
        let output_duration = kept_duration / req.edit.clamped_speed();
        let video_filter = build_video_filter_chain(&req.edit, output_duration);
        let audio_post = build_audio_post_filters(
            req.edit.speed,
            req.edit.fade_in_secs,
            req.edit.fade_out_secs,
            req.edit.normalize_audio,
            output_duration,
        );

        let mut args = vec![
            "-y".to_string(),
            "-i".to_string(),
            ffmpeg_path_arg(&req.input_path).to_string_lossy().into_owned(),
        ];

        let mut graph_parts = vec![build_video_concat_filter(&segments)];
        let video_map = if let Some(ref vf) = video_filter {
            graph_parts.push(format!("[vcat]{vf}[vout]"));
            "[vout]"
        } else {
            "[vcat]"
        };

        let mut audio_maps: Vec<String> = Vec::new();
        let mut stereo_audio = false;
        match req.audio_mode {
            AudioExportMode::KeepSeparateTracks => {
                for idx in 0..req.audio_stream_count {
                    let track_lbl = format!("a_track_{idx}");
                    graph_parts.push(build_audio_track_concat_filter(
                        idx,
                        &segments,
                        &req.edit.mute_ranges,
                        req.start_secs,
                        req.end_secs,
                        &track_lbl,
                    ));
                    if audio_post.is_empty() {
                        audio_maps.push(format!("[{track_lbl}]"));
                    } else {
                        let out_lbl = format!("a_out_{idx}");
                        graph_parts.push(format!("[{track_lbl}]{}[{out_lbl}]", audio_post.join(",")));
                        audio_maps.push(format!("[{out_lbl}]"));
                    }
                }
            }
            AudioExportMode::MixToStereo => {
                stereo_audio = true;
                if let Some(mix_graph) = build_segmented_mixed_audio_filter(
                    req.audio_stream_count,
                    &req.audio_mixes,
                    &segments,
                    &req.edit.mute_ranges,
                    req.start_secs,
                    req.end_secs,
                ) {
                    graph_parts.push(append_post_filters_to_graph(&mix_graph, &audio_post));
                    audio_maps.push("[aout]".to_string());
                }
            }
        }

        args.extend([
            "-filter_complex".to_string(),
            graph_parts.join(";"),
            "-map".to_string(),
            video_map.to_string(),
        ]);
        if audio_maps.is_empty() {
            args.push("-an".to_string());
            push_video_encode_args(&mut args, container, req.edit.quality);
        } else {
            for m in &audio_maps {
                args.extend(["-map".to_string(), m.clone()]);
            }
            push_video_encode_args(&mut args, container, req.edit.quality);
            push_audio_encode_args(&mut args, container, stereo_audio);
        }

        if container.supports_faststart() {
            args.extend(["-movflags".to_string(), "+faststart".to_string()]);
        }
        args.push(ffmpeg_path_arg(tmp_output).to_string_lossy().into_owned());
        return Ok(args);
    }

    let start_s = format!("{:.3}", req.start_secs);
    let dur_s = format!("{:.3}", input_duration);

    let effective_mode = if req.mode == TrimMode::FastCopy && !req.edit.requires_reencode() {
        TrimMode::FastCopy
    } else {
        TrimMode::AccurateReencode
    };

    let mut args = vec![
        "-y".to_string(),
        "-ss".to_string(),
        start_s,
    ];
    if effective_mode == TrimMode::AccurateReencode {
        args.extend(["-t".to_string(), dur_s.clone()]);
    }
    args.extend([
        "-i".to_string(),
        ffmpeg_path_arg(&req.input_path).to_string_lossy().into_owned(),
    ]);
    if effective_mode == TrimMode::FastCopy {
        args.extend(["-t".to_string(), dur_s]);
    }

    match effective_mode {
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
            let output_duration = req.edit.output_duration_secs(input_duration);
            let video_filter = build_video_filter_chain(&req.edit, output_duration);
            let audio_post = build_audio_post_filters(
                req.edit.speed,
                req.edit.fade_in_secs,
                req.edit.fade_out_secs,
                req.edit.normalize_audio,
                output_duration,
            );
            let any_stream_has_mute = has_mutes
                && (0..req.audio_stream_count).any(|idx| {
                    !merged_mute_ranges_for_stream(
                        idx,
                        &req.edit.mute_ranges,
                        req.start_secs,
                        req.end_secs,
                        req.start_secs,
                    )
                    .is_empty()
                });

            match req.audio_mode {
                AudioExportMode::KeepSeparateTracks => {
                    if any_stream_has_mute && req.audio_stream_count > 0 {
                        let mut graph_parts = Vec::new();
                        let video_map = if let Some(ref vf) = video_filter {
                            graph_parts.push(format!("[0:v:0]{vf}[vout]"));
                            "[vout]"
                        } else {
                            "0:v:0"
                        };
                        let mut audio_maps = Vec::with_capacity(req.audio_stream_count);
                        for idx in 0..req.audio_stream_count {
                            let mut chain = build_mute_filter_chain(
                                idx,
                                &req.edit.mute_ranges,
                                req.start_secs,
                                req.end_secs,
                                req.start_secs,
                            );
                            chain.extend(audio_post.iter().cloned());
                            if chain.is_empty() {
                                audio_maps.push(format!("0:a:{idx}"));
                            } else {
                                let out_lbl = format!("a_out_{idx}");
                                graph_parts.push(format!("[0:a:{idx}]{}[{out_lbl}]", chain.join(",")));
                                audio_maps.push(format!("[{out_lbl}]"));
                            }
                        }
                        args.extend([
                            "-filter_complex".to_string(),
                            graph_parts.join(";"),
                            "-map".to_string(),
                            video_map.to_string(),
                        ]);
                        for m in &audio_maps {
                            args.extend(["-map".to_string(), m.clone()]);
                        }
                        push_video_encode_args(&mut args, container, req.edit.quality);
                        push_audio_encode_args(&mut args, container, false);
                    } else {
                        args.extend(["-map".to_string(), "0:v:0".to_string()]);
                        if let Some(ref vf) = video_filter {
                            args.extend(["-vf".to_string(), vf.clone()]);
                        }
                        push_video_encode_args(&mut args, container, req.edit.quality);
                        if req.audio_stream_count > 0 {
                            args.extend(["-map".to_string(), "0:a?".to_string()]);
                            if !audio_post.is_empty() {
                                args.extend(["-af".to_string(), audio_post.join(",")]);
                            }
                            push_audio_encode_args(&mut args, container, false);
                        } else {
                            args.push("-an".to_string());
                        }
                    }
                }
                AudioExportMode::MixToStereo => {
                    let filter_opt = if !req.audio_mixes.is_empty() || any_stream_has_mute {
                        build_mixed_audio_filter_with_mutes(
                            req.audio_stream_count,
                            &req.audio_mixes,
                            &req.edit.mute_ranges,
                            req.start_secs,
                            req.end_secs,
                            req.start_secs,
                        )
                    } else if req.audio_stream_count >= 2 {
                        Some(build_amix_filter(req.audio_stream_count))
                    } else {
                        None
                    };

                    if let Some(filter) = filter_opt {
                        let audio_graph = append_post_filters_to_graph(&filter, &audio_post);
                        if let Some(ref vf) = video_filter {
                            args.extend([
                                "-filter_complex".to_string(),
                                format!("[0:v:0]{vf}[vout];{audio_graph}"),
                                "-map".to_string(),
                                "[vout]".to_string(),
                                "-map".to_string(),
                                "[aout]".to_string(),
                            ]);
                        } else {
                            args.extend([
                                "-filter_complex".to_string(),
                                audio_graph,
                                "-map".to_string(),
                                "0:v:0".to_string(),
                                "-map".to_string(),
                                "[aout]".to_string(),
                            ]);
                        }
                        push_video_encode_args(&mut args, container, req.edit.quality);
                        push_audio_encode_args(&mut args, container, true);
                    } else if req.audio_stream_count == 1 && req.audio_mixes.is_empty() {
                        args.extend([
                            "-map".to_string(),
                            "0:v:0".to_string(),
                            "-map".to_string(),
                            "0:a:0".to_string(),
                        ]);
                        if let Some(ref vf) = video_filter {
                            args.extend(["-vf".to_string(), vf.clone()]);
                        }
                        if !audio_post.is_empty() {
                            args.extend(["-af".to_string(), audio_post.join(",")]);
                        }
                        push_video_encode_args(&mut args, container, req.edit.quality);
                        push_audio_encode_args(&mut args, container, true);
                    } else {
                        args.extend([
                            "-map".to_string(),
                            "0:v:0".to_string(),
                            "-an".to_string(),
                        ]);
                        if let Some(ref vf) = video_filter {
                            args.extend(["-vf".to_string(), vf.clone()]);
                        }
                        push_video_encode_args(&mut args, container, req.edit.quality);
                    }
                }
            }
        }
    }

    if container.supports_faststart() {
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
    let will_reencode =
        effective_req.mode == TrimMode::AccurateReencode || effective_req.edit.requires_reencode();
    if will_reencode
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

    let expected_duration = if will_reencode {
        effective_output_duration(
            effective_req.start_secs,
            effective_req.end_secs,
            &effective_req.edit,
        )
    } else {
        duration
    };
    let args = build_trim_args(&effective_req, &tmp_path)?;
    let res = run_ffmpeg_with_progress(&args, expected_duration, cancel, on_progress);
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
            edit: VideoEditOptions::default(),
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

        // MKV ve WebM çıktılarında -movflags +faststart verilmemeli
        let mkv_args = build_trim_args(&req, Path::new("/tmp.mkv")).unwrap();
        assert!(!mkv_args.contains(&"-movflags".to_string()));
        assert!(!mkv_args.contains(&"+faststart".to_string()));

        req.edit.container = ExportContainer::WebM;
        let webm_args = build_trim_args(&req, Path::new("/tmp.webm")).unwrap();
        assert!(webm_args.contains(&"libvpx-vp9".to_string()));
        assert!(!webm_args.contains(&"-movflags".to_string()));
        assert!(!webm_args.contains(&"+faststart".to_string()));
    }

    #[test]
    fn video_edit_options_filter_order_and_clamping() {
        let opts = VideoEditOptions {
            speed: 1.5,
            fade_in_secs: 0.5,
            fade_out_secs: 0.5,
            aspect_crop: AspectCrop::Portrait9x16,
            normalize_audio: true,
            container: ExportContainer::Mp4,
            resolution: ExportResolution::P720,
            fps: ExportFps::Fps30,
            quality: ExportQuality::Balanced,
            ..Default::default()
        };
        assert!(opts.has_video_filters());
        assert!(opts.has_audio_filters());
        assert!(opts.requires_reencode());

        let vf = build_video_filter_chain(&opts, 2.0).unwrap();
        let crop_pos = vf.find("crop=").unwrap();
        let scale_pos = vf.find("scale=-2:min(ih\\,720)").unwrap();
        let fps_pos = vf.find("fps=30").unwrap();
        let pts_pos = vf.find("setpts=PTS/1.5000").unwrap();
        let fi_pos = vf.find("fade=t=in:st=0:d=0.500").unwrap();
        let fo_pos = vf.find("fade=t=out:st=1.500:d=0.500").unwrap();
        assert!(crop_pos < scale_pos && scale_pos < fps_pos && fps_pos < pts_pos && pts_pos < fi_pos && fi_pos < fo_pos);

        // fade_in + fade_out > çıkış süresi olduğunda negatif st oluşmamalı
        let short_opts = VideoEditOptions {
            fade_in_secs: 4.0,
            fade_out_secs: 4.0,
            ..VideoEditOptions::default()
        };
        let (fi, fo) = short_opts.clamped_fades(1.0);
        assert!((fi + fo - 1.0).abs() < 1e-6);
        let short_vf = build_video_filter_chain(&short_opts, 1.0).unwrap();
        assert!(short_vf.contains("fade=t=out:st=0.500:d=0.500"));

        // Hız sınırlandırması
        assert_eq!(VideoEditOptions { speed: 0.1, ..Default::default() }.clamped_speed(), 0.5);
        assert_eq!(VideoEditOptions { speed: 5.0, ..Default::default() }.clamped_speed(), 2.0);
        assert_eq!(VideoEditOptions { speed: f64::NAN, ..Default::default() }.clamped_speed(), 1.0);

        // FastCopy seçili olsa bile edit varsa yeniden kodlamalı
        let req = TrimRequest {
            input_path: PathBuf::from("/in.mp4"),
            output_path: PathBuf::from("/out.mp4"),
            start_secs: 0.0,
            end_secs: 3.0,
            mode: TrimMode::FastCopy,
            audio_mode: AudioExportMode::MixToStereo,
            audio_stream_count: 2,
            audio_mixes: Vec::new(),
            edit: opts,
        };
        let args = build_trim_args(&req, Path::new("/tmp.mp4")).unwrap();
        assert!(args.contains(&"libx264".to_string()));
        assert!(args.contains(&"-filter_complex".to_string()));
        assert!(args.iter().any(|a| a.contains("loudnorm=I=-16:TP=-1.5:LRA=11")));
        assert!(args.iter().any(|a| a.contains("atempo=1.5000")));
    }

    #[test]
    fn trim_video_with_edits_and_containers_end_to_end() {
        let temp = TempDir::new().unwrap();
        let src = temp.path().join("edit_src.mp4");
        create_two_audio_mp4(&src, 5);
        let cancel = AtomicBool::new(false);

        let edit = VideoEditOptions {
            speed: 1.5,
            fade_in_secs: 0.5,
            fade_out_secs: 0.5,
            aspect_crop: AspectCrop::Portrait9x16,
            normalize_audio: true,
            container: ExportContainer::Mp4,
            resolution: ExportResolution::P720,
            fps: ExportFps::Fps30,
            quality: ExportQuality::Balanced,
            ..Default::default()
        };

        let out_mp4 = temp.path().join("edited.mp4");
        let req_mp4 = TrimRequest {
            input_path: src.clone(),
            output_path: out_mp4.clone(),
            start_secs: 0.5,
            end_secs: 3.5,
            mode: TrimMode::AccurateReencode,
            audio_mode: AudioExportMode::MixToStereo,
            audio_stream_count: 2,
            audio_mixes: Vec::new(),
            edit: edit.clone(),
        };
        trim_video(&req_mp4, &cancel, |_| {}).unwrap();
        let p_mp4 = probe_video(&out_mp4).unwrap();
        assert!(p_mp4.height > p_mp4.width, "9:16 dikey kırpma bekleniyor: {}x{}", p_mp4.width, p_mp4.height);
        assert!(p_mp4.height <= 720);
        assert!(p_mp4.duration_secs >= 1.6 && p_mp4.duration_secs <= 2.4, "beklenen ~2.0s, gelen {}", p_mp4.duration_secs);
        assert_eq!(p_mp4.audio_streams.len(), 1);
        assert_eq!(p_mp4.audio_streams[0].codec, "aac");

        let out_mkv = temp.path().join("edited.mkv");
        let req_mkv = TrimRequest {
            output_path: out_mkv.clone(),
            edit: VideoEditOptions {
                container: ExportContainer::Mkv,
                ..edit.clone()
            },
            ..req_mp4.clone()
        };
        trim_video(&req_mkv, &cancel, |_| {}).unwrap();
        let p_mkv = probe_video(&out_mkv).unwrap();
        assert!(p_mkv.height > p_mkv.width);
        assert_eq!(p_mkv.audio_streams.len(), 1);
        assert_eq!(p_mkv.audio_streams[0].codec, "aac");

        let out_webm = temp.path().join("edited.webm");
        let req_webm = TrimRequest {
            output_path: out_webm.clone(),
            edit: VideoEditOptions {
                container: ExportContainer::WebM,
                quality: ExportQuality::Compact,
                ..edit
            },
            ..req_mp4
        };
        trim_video(&req_webm, &cancel, |_| {}).unwrap();
        let p_webm = probe_video(&out_webm).unwrap();
        assert!(p_webm.height > p_webm.width);
        assert_eq!(p_webm.audio_streams.len(), 1);
        assert_eq!(p_webm.audio_streams[0].codec, "opus");
        assert!(p_webm.duration_secs >= 1.6 && p_webm.duration_secs <= 2.4);
    }

    #[test]
    fn portrait_crop_on_tall_source_does_not_fail() {
        let temp = TempDir::new().unwrap();
        let src = temp.path().join("portrait.mp4");
        let status = Command::new("ffmpeg")
            .args([
                "-y", "-v", "error", "-f", "lavfi", "-i",
                "color=c=teal:s=360x640:d=2:r=30",
                "-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p",
            ])
            .arg(&src)
            .status()
            .expect("ffmpeg çalışmalı");
        assert!(status.success());

        let out = temp.path().join("portrait_out.mp4");
        let req = TrimRequest {
            input_path: src,
            output_path: out.clone(),
            start_secs: 0.0,
            end_secs: 1.5,
            mode: TrimMode::FastCopy,
            audio_mode: AudioExportMode::KeepSeparateTracks,
            audio_stream_count: 0,
            audio_mixes: Vec::new(),
            edit: VideoEditOptions {
                aspect_crop: AspectCrop::Portrait9x16,
                ..Default::default()
            },
        };
        let cancel = AtomicBool::new(false);
        trim_video(&req, &cancel, |_| {}).unwrap();
        let probe = probe_video(&out).unwrap();
        assert_eq!(probe.width, 360);
        assert_eq!(probe.height, 640);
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
            edit: VideoEditOptions::default(),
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
            edit: VideoEditOptions::default(),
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

        let four_track = vec![
            make_stream(1, "Birleşik (Oyun / Masaüstü + Sohbet (Discord) + Mikrofon)"),
            make_stream(2, "Oyun / Masaüstü"),
            make_stream(3, "Sohbet (Discord)"),
            make_stream(4, "Mikrofon"),
        ];
        assert_eq!(editable_audio_indices(&four_track), vec![1, 2, 3]);
        let mixes_4: Vec<AudioChannelMix> = editable_audio_indices(&four_track)
            .into_iter()
            .map(|i| AudioChannelMix {
                stream_index: i,
                volume: 1.0,
                muted: false,
            })
            .collect();
        assert_eq!(
            build_mixed_audio_filter(four_track.len(), &mixes_4).as_deref(),
            Some("[0:a:1]volume=1.00[a0];[0:a:2]volume=1.00[a1];[0:a:3]volume=1.00[a2];[a0][a1][a2]amix=inputs=3:duration=longest:normalize=0[aout]")
        );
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
            edit: VideoEditOptions::default(),
        };
        trim_video(&req, &cancel, |_| {}).unwrap();
        let out_probe = probe_video(&out_mkv).unwrap();
        assert_eq!(out_probe.audio_streams.len(), 1);
        assert_eq!(out_probe.audio_streams[0].channels, 2);
        assert!(out_probe.duration_secs >= 2.0 && out_probe.duration_secs <= 3.0);
    }

    #[test]
    fn compute_kept_segments_and_is_identity_edge_cases() {
        assert_eq!(compute_kept_segments(1.0, 5.0, &[]), vec![(1.0, 5.0)]);
        // Overlapping cuts
        assert_eq!(
            compute_kept_segments(
                0.0,
                5.0,
                &[
                    CutRange { start_secs: 1.0, end_secs: 2.5 },
                    CutRange { start_secs: 2.0, end_secs: 3.5 },
                ]
            ),
            vec![(0.0, 1.0), (3.5, 5.0)]
        );
        // Adjacent cuts
        assert_eq!(
            compute_kept_segments(
                0.0,
                5.0,
                &[
                    CutRange { start_secs: 1.0, end_secs: 2.0 },
                    CutRange { start_secs: 2.0, end_secs: 3.0 },
                ]
            ),
            vec![(0.0, 1.0), (3.0, 5.0)]
        );
        // Out-of-range cuts
        assert_eq!(
            compute_kept_segments(
                1.0,
                5.0,
                &[
                    CutRange { start_secs: -2.0, end_secs: 1.5 },
                    CutRange { start_secs: 4.5, end_secs: 10.0 },
                    CutRange { start_secs: 7.0, end_secs: 9.0 },
                ]
            ),
            vec![(1.5, 4.5)]
        );
        // Full cut returns empty
        assert!(compute_kept_segments(
            0.0,
            5.0,
            &[CutRange { start_secs: 0.0, end_secs: 5.0 }]
        )
        .is_empty());
        // Invalid / tiny / NaN cuts ignored
        assert_eq!(
            compute_kept_segments(
                0.0,
                5.0,
                &[
                    CutRange { start_secs: 3.0, end_secs: 1.0 },
                    CutRange { start_secs: f64::NAN, end_secs: 2.0 },
                    CutRange { start_secs: 1.0, end_secs: 1.0005 },
                ]
            ),
            vec![(0.0, 5.0)]
        );

        let default_opts = VideoEditOptions::default();
        assert!(default_opts.is_identity());
        let with_cut = VideoEditOptions {
            cut_ranges: vec![CutRange { start_secs: 1.0, end_secs: 2.0 }],
            ..Default::default()
        };
        assert!(!with_cut.is_identity());
        assert!(with_cut.requires_reencode());
        assert!((effective_output_duration(0.0, 5.0, &with_cut) - 4.0).abs() < 1e-6);
        let with_speed_and_cut = VideoEditOptions {
            speed: 2.0,
            ..with_cut
        };
        assert!((effective_output_duration(0.0, 5.0, &with_speed_and_cut) - 2.0).abs() < 1e-6);

        let with_mute = VideoEditOptions {
            mute_ranges: vec![AudioMuteRange {
                stream_index: 0,
                start_secs: 1.0,
                end_secs: 2.0,
            }],
            ..Default::default()
        };
        assert!(!with_mute.is_identity());
        assert!(with_mute.requires_reencode());

        // Full cut must return InvalidRange from build_trim_args
        let full_cut_req = TrimRequest {
            input_path: PathBuf::from("/in.mp4"),
            output_path: PathBuf::from("/out.mp4"),
            start_secs: 0.0,
            end_secs: 5.0,
            mode: TrimMode::FastCopy,
            audio_mode: AudioExportMode::MixToStereo,
            audio_stream_count: 1,
            audio_mixes: Vec::new(),
            edit: VideoEditOptions {
                cut_ranges: vec![CutRange { start_secs: 0.0, end_secs: 5.0 }],
                ..Default::default()
            },
        };
        assert!(matches!(
            build_trim_args(&full_cut_req, Path::new("/tmp.mp4")),
            Err(MediaError::InvalidRange(_))
        ));
    }

    #[test]
    fn trim_video_middle_cut_and_regional_audio_mute_end_to_end() {
        let temp = TempDir::new().unwrap();
        let src = temp.path().join("cut_mute_src.mp4");
        let status = Command::new("ffmpeg")
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=navy:s=320x180:d=5:r=30",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000:duration=5",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=880:sample_rate=48000:duration=5",
                "-map",
                "0:v:0",
                "-map",
                "1:a:0",
                "-map",
                "2:a:0",
                "-t",
                "5",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
            ])
            .arg(ffmpeg_path_arg(&src))
            .status()
            .expect("ffmpeg çalışmalı");
        assert!(status.success());

        let cancel = AtomicBool::new(false);

        // 1) Middle cut: 5s clip with [1.5, 3.5] cut -> ~3.0s output (even when FastCopy requested)
        let cut_out = temp.path().join("cut_middle.mp4");
        let cut_req = TrimRequest {
            input_path: src.clone(),
            output_path: cut_out.clone(),
            start_secs: 0.0,
            end_secs: 5.0,
            mode: TrimMode::FastCopy,
            audio_mode: AudioExportMode::KeepSeparateTracks,
            audio_stream_count: 2,
            audio_mixes: Vec::new(),
            edit: VideoEditOptions {
                cut_ranges: vec![CutRange { start_secs: 1.5, end_secs: 3.5 }],
                ..Default::default()
            },
        };
        let cut_args = build_trim_args(&cut_req, &cut_out).unwrap();
        assert!(!cut_args.windows(2).any(|w| w[0] == "-c" && w[1] == "copy"));
        assert!(!cut_args.contains(&"-ss".to_string()));
        assert!(cut_args.contains(&"-filter_complex".to_string()));

        trim_video(&cut_req, &cancel, |_| {}).unwrap();
        let cut_probe = probe_video(&cut_out).unwrap();
        assert_eq!(cut_probe.audio_streams.len(), 2);
        assert!(
            cut_probe.duration_secs >= 2.7 && cut_probe.duration_secs <= 3.3,
            "beklenen ~3.0s, gelen {}",
            cut_probe.duration_secs
        );

        // 2) Regional AudioMuteRange on track 1 (second track) in [1.5, 3.5] while track 0 stays audible
        let mute_out = temp.path().join("mute_track2.mp4");
        let mute_req = TrimRequest {
            input_path: src,
            output_path: mute_out.clone(),
            start_secs: 0.0,
            end_secs: 5.0,
            mode: TrimMode::FastCopy,
            audio_mode: AudioExportMode::KeepSeparateTracks,
            audio_stream_count: 2,
            audio_mixes: Vec::new(),
            edit: VideoEditOptions {
                mute_ranges: vec![AudioMuteRange {
                    stream_index: 1,
                    start_secs: 1.5,
                    end_secs: 3.5,
                }],
                ..Default::default()
            },
        };
        trim_video(&mute_req, &cancel, |_| {}).unwrap();
        let mute_probe = probe_video(&mute_out).unwrap();
        assert_eq!(mute_probe.audio_streams.len(), 2);
        assert!(
            mute_probe.duration_secs >= 4.7 && mute_probe.duration_secs <= 5.3,
            "beklenen ~5.0s, gelen {}",
            mute_probe.duration_secs
        );

        let wf_dir = temp.path().join("wf");
        let t0_peaks =
            crate::waveform::extract_track_waveform_peaks(&mute_out, &wf_dir, "m", 0, 50).unwrap();
        let t1_peaks =
            crate::waveform::extract_track_waveform_peaks(&mute_out, &wf_dir, "m", 1, 50).unwrap();
        // Middle buckets (2.0s..3.0s -> indices 20..30)
        let t0_mid_max = t0_peaks[20..30].iter().copied().fold(0.0f32, f32::max);
        let t1_mid_max = t1_peaks[20..30].iter().copied().fold(0.0f32, f32::max);
        let t1_start_max = t1_peaks[2..10].iter().copied().fold(0.0f32, f32::max);
        assert!(
            t0_mid_max > 0.5,
            "track 0 orta bölgede duyulabilir olmalı: {t0_mid_max}"
        );
        assert!(
            t1_mid_max < 0.05,
            "track 1 orta bölgede susturulmuş olmalı: {t1_mid_max}"
        );
        assert!(
            t1_start_max > 0.5,
            "track 1 başlangıçta duyulabilir olmalı: {t1_start_max}"
        );
    }
}
