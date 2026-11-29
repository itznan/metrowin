use metro_core::{
    AudioQuality, BoxFuture, ContentHints, MetroError, MetroResult, PlaybackNetworkState,
    PlaybackOutcomeReport, PlaybackResource, PlaybackResourceKind, PoTokenRequirement, SongItem,
    StreamResolver, VideoId,
};
use std::collections::HashMap;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use tokio_util::sync::CancellationToken;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Default)]
pub struct YtDlpStreamResolver;

impl YtDlpStreamResolver {
    fn format_for(quality: AudioQuality) -> &'static str {
        match quality {
            AudioQuality::Low => "worstaudio[ext=m4a]/worstaudio",
            AudioQuality::Medium => "bestaudio[abr<=128][ext=m4a]/bestaudio[ext=m4a]/bestaudio",
            AudioQuality::High | AudioQuality::Auto => "bestaudio[ext=m4a]/bestaudio",
        }
    }

    fn find_ytdlp_exe() -> PathBuf {
        for candidate in [
            r"C:\Program Files\ytdlp\yt-dlp.exe",
            r"C:\Program Files (x86)\ytdlp\yt-dlp.exe",
        ] {
            let p = PathBuf::from(candidate);
            if p.is_file() {
                return p;
            }
        }
        PathBuf::from("yt-dlp")
    }

    pub fn audio_cache_dir() -> PathBuf {
        let base = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let dir = base.join("MetroWin").join("audio-cache");
        let _ = std::fs::create_dir_all(&dir);
        dir
    }

    fn find_cached_audio(dir: &Path, video_id: &str) -> Option<(PathBuf, &'static str)> {
        for (ext, mime) in [
            ("m4a", "audio/mp4"),
            ("webm", "audio/webm"),
            ("opus", "audio/ogg"),
            ("mp3", "audio/mpeg"),
        ] {
            let p = dir.join(format!("{video_id}.{ext}"));
            if let Ok(meta) = std::fs::metadata(&p)
                && meta.len() > 0
            {
                return Some((p, mime));
            }
        }
        None
    }

    fn build_resource(
        video_id: VideoId,
        filename: &str,
        mime: &str,
        duration_secs: Option<i64>,
        content_length_bytes: Option<u64>,
    ) -> PlaybackResource {
        PlaybackResource {
            video_id,
            kind: PlaybackResourceKind::Direct {
                url: format!("http://audiocache.localhost/{filename}"),
            },
            headers: HashMap::new(),
            required_po_token: PoTokenRequirement::None,
            expires_at_ms: None,
            loudness_db: None,
            perceptual_loudness_db: None,
            content_length_bytes,
            itag: None,
            mime_type: Some(mime.to_owned()),
            codecs: None,
            bitrate: None,
            sample_rate: None,
            duration_secs,
            is_live: false,
            cache_eligible: true,
            require_bounded_range: false,
            use_range_chunks: false,
            range_chunk_size_bytes: 1_048_576,
            video_url: None,
            video_width: None,
            video_height: None,
            video_itag: None,
            video_mime_type: None,
            video_codecs: None,
            video_bitrate: None,
            client_name: "YTDLP".to_owned(),
            profile_id: "ytdlp".to_owned(),
            playback_tracking: None,
            counterpart_video_id: None,
            counterpart_source: None,
        }
    }

    fn resolve_blocking(video_id: &str, quality: AudioQuality) -> MetroResult<PlaybackResource> {
        let validated_id = VideoId::new(video_id)?;
        let cache_dir = Self::audio_cache_dir();

        if let Some((path, mime)) = Self::find_cached_audio(&cache_dir, validated_id.as_str()) {
            let filename = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            let len = std::fs::metadata(&path).ok().map(|m| m.len());
            return Ok(Self::build_resource(
                validated_id,
                filename,
                mime,
                None,
                len,
            ));
        }

        let exe = Self::find_ytdlp_exe();
        let watch_url = format!(
            "https://music.youtube.com/watch?v={}",
            validated_id.as_str()
        );
        let fmt = Self::format_for(quality);
        let output_tpl = cache_dir
            .join(format!("{}.%(ext)s", validated_id.as_str()))
            .to_string_lossy()
            .into_owned();

        let out = Command::new(exe)
            .args([
                "--no-playlist",
                "--no-warnings",
                "--no-part",
                "-f",
                fmt,
                "-o",
                &output_tpl,
                "--print",
                "after_move:%(duration)s",
                &watch_url,
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map_err(|e| MetroError::transport(format!("yt-dlp launch failed: {e}"), true))?;

        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            return Err(MetroError::transport(
                format!("yt-dlp failed: {}", err.trim()),
                true,
            ));
        }

        let stdout = String::from_utf8_lossy(&out.stdout);
        let duration_secs = stdout
            .lines()
            .map(str::trim)
            .find_map(|l| l.parse::<f64>().ok())
            .map(|d| d.round() as i64);

        let (path, mime) = Self::find_cached_audio(&cache_dir, validated_id.as_str())
            .ok_or_else(|| MetroError::transport("yt-dlp finished without cached audio", false))?;
        let filename = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        let len = std::fs::metadata(&path).ok().map(|m| m.len());

        Ok(Self::build_resource(
            validated_id,
            filename,
            mime,
            duration_secs,
            len,
        ))
    }
}

impl StreamResolver for YtDlpStreamResolver {
    fn resolve<'a>(
        &'a self,
        video_id: &'a VideoId,
        _hints: ContentHints,
        quality: AudioQuality,
        _source_song: Option<&'a SongItem>,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, MetroResult<PlaybackResource>> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(MetroError::Cancelled);
            }
            let vid = video_id.as_str().to_owned();
            tokio::task::spawn_blocking(move || Self::resolve_blocking(&vid, quality))
                .await
                .map_err(|e| MetroError::transport(format!("yt-dlp join error: {e}"), true))?
        })
    }

    fn refresh<'a>(
        &'a self,
        video_id: &'a VideoId,
        hints: ContentHints,
        quality: AudioQuality,
        source_song: Option<&'a SongItem>,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, MetroResult<PlaybackResource>> {
        self.resolve(video_id, hints, quality, source_song, cancel)
    }

    fn resolve_remote<'a>(
        &'a self,
        video_id: &'a VideoId,
        hints: ContentHints,
        quality: AudioQuality,
        source_song: Option<&'a SongItem>,
        _refresh: bool,
        _excluded_profiles: &'a [String],
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, MetroResult<PlaybackResource>> {
        self.resolve(video_id, hints, quality, source_song, cancel)
    }

    fn clear_playback_failures<'a>(&'a self, _video_id: &'a VideoId) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }

    fn invalidate_network_scope<'a>(&'a self, _state: PlaybackNetworkState) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }

    fn invalidate_attestation(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }

    fn report_playback_failure(&self, _report: PlaybackOutcomeReport) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }

    fn report_playback_success<'a>(
        &'a self,
        _client_name: Option<&'a str>,
        _hints: ContentHints,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_selection_and_invalid_video_id_guard() {
        assert_eq!(
            YtDlpStreamResolver::format_for(AudioQuality::Low),
            "worstaudio[ext=m4a]/worstaudio"
        );
        assert_eq!(
            YtDlpStreamResolver::format_for(AudioQuality::Auto),
            "bestaudio[ext=m4a]/bestaudio"
        );
        assert!(
            YtDlpStreamResolver::resolve_blocking("bad id with spaces", AudioQuality::Auto)
                .is_err()
        );
    }
}
