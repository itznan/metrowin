use crate::parsers::item::{extract_metadata, is_playlist_browse_id};
use crate::parsers::json_helpers::{
    find_continuation_tokens, largest_thumbnail_url, music_video_type, parse_duration_seconds,
    renderer_flags, run_text, upscale_thumb_s0,
};
use metro_core::{
    MetadataOverrides, PlaybackResume, PlaylistId, PlaylistOccurrence, RadioQueueChip,
    RadioQueuePage, SongItem, VideoId,
};
use serde_json::Value;

pub fn parse_radio_queue_response(response: &Value) -> RadioQueuePage {
    let queue_renderer = response
        .get("contents")
        .and_then(|c| c.get("singleColumnMusicWatchNextResultsRenderer"))
        .and_then(|s| s.get("tabbedRenderer"))
        .and_then(|t| t.get("watchNextTabbedResultsRenderer"))
        .and_then(|w| w.get("tabs"))
        .and_then(Value::as_array)
        .and_then(|tabs| tabs.first())
        .and_then(|t| t.get("tabRenderer"))
        .and_then(|r| r.get("content"))
        .and_then(|c| c.get("musicQueueRenderer"));

    let queue_panel = queue_renderer
        .and_then(|q| q.get("content"))
        .and_then(|c| c.get("playlistPanelRenderer"))
        .or_else(|| {
            response
                .get("continuationContents")
                .and_then(|c| c.get("playlistPanelContinuation"))
        });

    let contents = queue_panel
        .and_then(|p| p.get("contents"))
        .and_then(Value::as_array);
    let songs = contents
        .map(|arr| arr.iter().filter_map(parse_playlist_panel_item).collect())
        .unwrap_or_default();

    let cont_val = queue_panel.and_then(|p| p.get("continuations"));
    let continuation = cont_val
        .and_then(|c| find_continuation_tokens(c).into_iter().next())
        .or_else(|| {
            contents.and_then(|arr| {
                arr.iter().find_map(|el| {
                    find_continuation_tokens(el.get("continuationItemRenderer")?)
                        .into_iter()
                        .next()
                })
            })
        });

    let chips = queue_renderer
        .and_then(|q| q.get("subHeaderChipCloud"))
        .and_then(|s| s.get("chipCloudRenderer"))
        .and_then(|c| c.get("chips"))
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(parse_radio_queue_chip).collect())
        .unwrap_or_default();

    RadioQueuePage {
        songs,
        chips,
        continuation,
    }
}

fn parse_radio_queue_chip(val: &Value) -> Option<RadioQueueChip> {
    let renderer = val.get("chipCloudChipRenderer")?;
    let title = renderer.get("text").and_then(run_text)?;
    let watch = renderer
        .get("navigationEndpoint")?
        .get("queueUpdateCommand")?
        .get("fetchContentsCommand")?
        .get("watchEndpoint")?;
    let raw_playlist_id = watch
        .get("playlistId")
        .and_then(Value::as_str)
        .filter(|s| is_playlist_browse_id(s) || !s.trim().is_empty())?;
    let playlist_id = PlaylistId::new(raw_playlist_id).ok()?;
    let params = watch
        .get("params")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let id = renderer
        .get("uniqueId")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| format!("{playlist_id}:{}", params.as_deref().unwrap_or("")));
    let is_selected = renderer
        .get("isSelected")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Some(RadioQueueChip {
        id,
        title,
        playlist_id,
        params,
        is_selected,
    })
}

pub fn parse_playlist_panel_item(item: &Value) -> Option<SongItem> {
    let renderer = item.get("playlistPanelVideoRenderer").or_else(|| {
        item.get("playlistPanelVideoWrapperRenderer")?
            .get("primaryRenderer")?
            .get("playlistPanelVideoRenderer")
    })?;
    let raw_vid = renderer.get("videoId").and_then(Value::as_str)?;
    let video_id = VideoId::new(raw_vid).ok()?;
    let title = renderer.get("title").and_then(run_text)?;
    let thumbnail = renderer
        .get("thumbnail")
        .and_then(largest_thumbnail_url)
        .map(|u| upscale_thumb_s0(&u));

    let long_runs = renderer
        .get("longBylineText")
        .and_then(|b| b.get("runs"))
        .and_then(Value::as_array);
    let meta =
        long_runs
            .map(|r| extract_metadata(r))
            .unwrap_or_else(|| crate::parsers::item::Metadata {
                artists: Vec::new(),
                album: None,
                duration: None,
                play_count_text: None,
                item_type: None,
                podcast_id: None,
            });
    let mut artists = meta.artists;
    let mut album = meta.album;
    if artists.is_empty()
        && let Some(short_runs) = renderer
            .get("shortBylineText")
            .and_then(|b| b.get("runs"))
            .and_then(Value::as_array)
    {
        let short_meta = extract_metadata(short_runs);
        artists = short_meta.artists;
        if album.is_none() {
            album = short_meta.album;
        }
    }
    let duration_secs =
        parse_duration_seconds(renderer.get("lengthText").and_then(run_text).as_deref());
    let flags = renderer_flags(renderer);

    Some(SongItem {
        id: video_id,
        title,
        thumbnail,
        artists,
        album,
        duration_secs,
        is_explicit: flags.is_explicit,
        explicitness: Some(flags.is_explicit),
        endpoint_params: None,
        library_add_token: None,
        library_remove_token: None,
        music_video_type: music_video_type(renderer).or_else(|| music_video_type(item)),
        is_uploaded: false,
        is_local: false,
        upload_entity_id: None,
        occurrence: PlaylistOccurrence::default(),
        podcast_id: None,
        year: None,
        track_number: None,
        total_track_count: None,
        genre: None,
        queue_source_title: None,
        play_count_text: None,
        is_new: flags.is_new,
        overrides: MetadataOverrides::default(),
        original_queue_item_id: None,
        library_added_at: None,
        library_updated_at: None,
        resume: PlaybackResume::default(),
        is_unavailable: false,
        downloaded_at: None,
    })
}
