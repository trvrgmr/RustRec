//! `ffprobe` metadata, `ffmpeg` thumbnails, waveform, filmstrip, library ingest, trimming & Discord export.

pub mod discord;
pub mod error;
pub mod export_extra;
pub mod library;
pub mod probe;
pub mod progress;
pub mod thumbnail;
pub mod trim;
pub mod waveform;

pub use discord::{
    calculate_discord_plan, cleanup_all_discord_exports, cleanup_stale_discord_exports,
    discord_temp_dir, export_for_discord, one_off_discord_output_path,
    prepare_one_off_discord_output, remove_one_off_discord_export, suggest_discord_output_path,
    DiscordEncodingPlan, DiscordExportRequest, DEFAULT_DISCORD_TEMP_MAX_AGE,
};
pub use error::MediaError;
pub use export_extra::{
    build_audio_only_args, build_gif_args, capture_frame_png, export_audio_only, export_gif,
    suggest_export_path, AudioOnlyExportRequest, AudioOnlyFormat, GifExportRequest,
};
pub use library::{
    compute_clips_dir_fingerprint, delete_clip_caches, ingest_raw_clip, load_clip_metadata,
    metadata_dir_for, move_file_safely, prune_orphaned_caches, rename_clip, sanitize_clip_stem,
    save_clip_metadata, scan_library, update_clip_metadata, ClipsDirFingerprint,
};
pub use probe::{parse_ffprobe_json, parse_frame_rate, probe_video, ProbeResult};
pub use progress::run_ffmpeg_with_progress;
pub use thumbnail::{
    clip_id_for_path, generate_thumbnail, pick_thumbnail_timestamp, thumbnail_path_for,
    DEFAULT_THUMB_WIDTH,
};
pub use trim::{
    build_mixed_audio_filter, build_trim_args, compute_kept_segments, editable_audio_indices,
    effective_output_duration, is_combined_audio_track, suggest_trimmed_output_path, trim_video,
    validate_trim_range, AspectCrop, AudioChannelMix, AudioExportMode, AudioMuteRange, CutRange,
    ExportContainer, ExportFps, ExportQuality, ExportResolution, TrimMode, TrimRequest,
    VideoEditOptions, COMBINED_AUDIO_TRACK_TITLE,
};
pub use waveform::{
    compute_peaks_from_pcm_s16le, extract_editable_track_waveforms, extract_filmstrip_frames,
    extract_filmstrip_sprite, extract_track_waveform_peaks, extract_waveform_peaks,
    filmstrip_cache_dir, sprite_path_for, waveform_cache_dir, SpriteSheetInfo,
    DEFAULT_FILMSTRIP_FRAMES, DEFAULT_HOVER_FRAMES, DEFAULT_SPRITE_FRAME_HEIGHT,
    DEFAULT_SPRITE_FRAME_WIDTH, DEFAULT_WAVEFORM_BUCKETS,
};
