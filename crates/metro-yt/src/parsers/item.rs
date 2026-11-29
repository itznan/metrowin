use metro_core::{
    AlbumItem, AlbumTiny, ArtistItem, ArtistTiny, BrowseId, BrowseItem, ChannelId, EpisodeItem,
    MUSIC_VIDEO_TYPE_OMV, MediaItem, MetadataOverrides, PlaybackResume, PlaylistId, PlaylistItem,
    PlaylistOccurrence, PlaylistOccurrenceId, PodcastItem, SongItem, VideoId,
};
use regex::Regex;
use serde_json::Value;
use std::collections::HashSet;
use std::sync::LazyLock;

use crate::parsers::json_helpers::{
    browse_id, browse_page_type, browse_params, find_first_object, is_metadata_separator,
    largest_thumbnail_url, music_video_type, parse_duration_seconds, primitive_text,
    renderer_flags, run_text, upscale_thumb_s0,
};

static WHITESPACE_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s+").expect("valid whitespace regex"));
static LOCALIZED_COUNT_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\p{N}+[.,]\p{N}+\s+.+").expect("valid localized count regex"));
static AUDIENCE_WORD_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:views|plays|listeners|audience)\b").expect("valid audience regex")
});
static YEAR_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\d{4}$").expect("valid year regex"));
static PODCAST_DATE_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:today|yesterday|just now|\d+\s*(?:minutes?|hours?|days?|weeks?|months?|years?|mo|[smhdwy])\s+ago|(?:jan(?:uary)?|feb(?:ruary)?|mar(?:ch)?|apr(?:il)?|may|jun(?:e)?|jul(?:y)?|aug(?:ust)?|sep(?:t(?:ember)?)?|oct(?:ober)?|nov(?:ember)?|dec(?:ember)?)\.?\s+\d{1,2}(?:,\s*\d{4})?|\d{1,2}[/-]\d{1,2}[/-]\d{2,4})$",
    )
    .expect("valid podcast date regex")
});
static TEXT_DURATION_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:(\d+)\s*(?:hr|hrs|h|hours?))?\s*(?:(\d+)\s*(?:min|mins|m|minutes?))?\s*(?:(\d+)\s*(?:s|secs?|seconds?))?$")
        .expect("valid text duration regex")
});
static SCALED_SUFFIX_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i).*[kmbtq]$").expect("valid scaled suffix regex"));

pub fn parse_item(val: &Value) -> Option<MediaItem> {
    let obj = val.as_object()?;
    if let Some(cat) = obj.get("musicCategoryListItemRenderer")
        && cat.is_object()
    {
        return parse_category_item(cat).map(MediaItem::from);
    }
    if let Some(nav) = obj.get("musicNavigationButtonRenderer")
        && nav.is_object()
    {
        return parse_category_item(nav).map(MediaItem::from);
    }
    if let Some(multi) = obj.get("musicMultiRowListItemRenderer")
        && multi.is_object()
    {
        return parse_multi_row(multi);
    }
    let unwrapped = unwrap_renderer(val);
    parse_renderer(unwrapped)
}

fn unwrap_renderer(val: &Value) -> &Value {
    for key in [
        "musicResponsiveListItemRenderer",
        "musicTwoRowItemRenderer",
        "musicNavigationButtonRenderer",
        "musicMultiRowListItemRenderer",
    ] {
        if let Some(inner) = val.get(key).filter(|v| v.is_object()) {
            return unwrap_renderer(inner);
        }
    }
    val
}

fn parse_renderer(item: &Value) -> Option<MediaItem> {
    if let Some(nav_btn) = parse_navigation_button(item) {
        return Some(MediaItem::from(nav_btn));
    }
    if item
        .get("onTap")
        .and_then(|o| watch_endpoint(Some(o)))
        .and_then(|w| w.get("videoId"))
        .and_then(Value::as_str)
        .is_some()
        && item.get("title").is_some_and(|v| !v.is_null())
        && let Some(multi) = parse_multi_row(item)
    {
        return Some(multi);
    }
    if item.get("playbackProgress").is_some_and(|v| !v.is_null())
        && let Some(multi) = parse_multi_row(item)
    {
        return Some(multi);
    }
    if item.get("flexColumns").is_some_and(|v| !v.is_null())
        || item.get("playlistItemData").is_some_and(|v| !v.is_null())
    {
        return parse_responsive_item(item);
    }
    parse_two_row_item(item)
}

fn parse_navigation_button(item: &Value) -> Option<BrowseItem> {
    let title = item
        .get("buttonText")
        .and_then(run_text)
        .or_else(|| item.get("text").and_then(run_text))?;
    let endpoint = item
        .get("clickCommand")
        .or_else(|| item.get("navigationEndpoint"))?;
    let id = BrowseId::new(browse_id(Some(endpoint))?).ok()?;
    Some(BrowseItem {
        id,
        title,
        thumbnail: None,
        params: browse_params(Some(endpoint)),
        subtitle: None,
    })
}

fn parse_category_item(item: &Value) -> Option<BrowseItem> {
    let title = item
        .get("buttonText")
        .and_then(run_text)
        .or_else(|| item.get("text").and_then(run_text))
        .or_else(|| item.get("title").and_then(run_text))?;
    let endpoint = item
        .get("clickCommand")
        .or_else(|| item.get("navigationEndpoint"))
        .or_else(|| item.get("onTap"))?;
    let id = BrowseId::new(browse_id(Some(endpoint))?).ok()?;
    Some(BrowseItem {
        id,
        title,
        thumbnail: None,
        params: browse_params(Some(endpoint)),
        subtitle: None,
    })
}

pub fn parse_uploaded_song_renderer(renderer: &Value) -> Option<SongItem> {
    let raw_video_id = renderer
        .get("playlistItemData")
        .and_then(|d| d.get("videoId"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .or_else(|| {
            renderer
                .get("overlay")
                .and_then(|o| o.get("musicItemThumbnailOverlayRenderer"))
                .and_then(|m| m.get("content"))
                .and_then(|c| c.get("musicPlayButtonRenderer"))
                .and_then(|p| p.get("playNavigationEndpoint"))
                .and_then(|n| n.get("watchEndpoint"))
                .and_then(|w| w.get("videoId"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
        })
        .or_else(|| {
            find_first_object(renderer, "watchEndpoint")
                .and_then(|w| w.get("videoId"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
        })?;
    let video_id = VideoId::new(raw_video_id).ok()?;

    let title = flex_column_text_obj(renderer, 0).and_then(run_text)?;
    let artist_runs = flex_column_text_obj(renderer, 1)
        .and_then(|t| t.get("runs"))
        .and_then(Value::as_array);
    let album_runs = flex_column_text_obj(renderer, 2)
        .and_then(|t| t.get("runs"))
        .and_then(Value::as_array);

    let artists = artist_runs
        .map(|runs| {
            runs.iter()
                .filter_map(|run| {
                    let name = run
                        .get("text")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !is_metadata_separator(s))?;
                    let id = browse_id(run.get("navigationEndpoint"))
                        .and_then(|raw| ChannelId::new(raw).ok());
                    Some(ArtistTiny {
                        id,
                        name: name.to_owned(),
                        thumbnail: None,
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let album = album_runs.and_then(|runs| {
        runs.iter().find_map(|run| {
            let name = run
                .get("text")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !is_metadata_separator(s))?;
            let id =
                browse_id(run.get("navigationEndpoint")).and_then(|raw| BrowseId::new(raw).ok());
            Some(AlbumTiny {
                id,
                name: name.to_owned(),
            })
        })
    });

    let flags = renderer_flags(renderer);
    let upload_entity_id = find_first_object(renderer, "musicDeletePrivatelyOwnedEntityCommand")
        .and_then(|c| c.get("entityId"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let set_video_id = renderer
        .get("playlistItemData")
        .and_then(|d| d.get("playlistSetVideoId"))
        .and_then(Value::as_str)
        .and_then(|s| PlaylistOccurrenceId::new(s).ok());

    Some(SongItem {
        id: video_id,
        title,
        thumbnail: item_thumbnail(renderer),
        artists,
        album,
        duration_secs: fixed_column_duration(renderer),
        is_explicit: flags.is_explicit,
        explicitness: Some(flags.is_explicit),
        endpoint_params: None,
        library_add_token: None,
        library_remove_token: None,
        music_video_type: music_video_type(renderer),
        is_uploaded: true,
        is_local: false,
        upload_entity_id,
        occurrence: PlaylistOccurrence {
            set_video_id,
            ..Default::default()
        },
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

pub fn parse_uploaded_song_items(contents: &[Value]) -> Vec<SongItem> {
    contents
        .iter()
        .filter_map(|item| {
            let renderer = item
                .get("musicResponsiveListItemRenderer")
                .filter(|v| v.is_object())
                .or_else(|| {
                    item.get("flexColumns")
                        .is_some_and(|v| !v.is_null())
                        .then_some(item)
                })?;
            parse_uploaded_song_renderer(renderer)
        })
        .collect()
}

fn parse_multi_row(item: &Value) -> Option<MediaItem> {
    let title =
        first_run_text(item.get("title")).or_else(|| first_run_text(item.get("secondTitle")))?;
    let overlay_nav = item
        .get("overlay")
        .and_then(|o| o.get("musicItemThumbnailOverlayRenderer"))
        .and_then(|m| m.get("content"))
        .and_then(|c| c.get("musicPlayButtonRenderer"))
        .and_then(|p| p.get("playNavigationEndpoint"));
    let endpoint = item
        .get("onTap")
        .or_else(|| item.get("navigationEndpoint"))
        .or_else(|| item.get("playNavigationEndpoint"))
        .or(overlay_nav)?;
    let watch = watch_endpoint(Some(endpoint))?;
    let video_id = watch.get("videoId").and_then(Value::as_str)?;
    let set_video_id = watch
        .get("playlistSetVideoId")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);

    let progress = item
        .get("playbackProgress")
        .and_then(|p| p.get("musicPlaybackProgressRenderer"));
    let duration_val = progress.and_then(|p| p.get("durationText"));
    let duration_display = duration_val
        .and_then(run_text)
        .map(|s| {
            s.trim_matches(|c: char| c.is_whitespace() || c == '•' || c == '·')
                .to_owned()
        })
        .filter(|s| !s.is_empty());
    let duration = duration_val
        .and_then(|v| v.get("runs"))
        .and_then(Value::as_array)
        .and_then(|runs| {
            runs.iter()
                .filter_map(|r| parse_duration_seconds(r.get("text").and_then(Value::as_str)))
                .next()
        })
        .or_else(|| parse_duration_seconds(duration_display.as_deref()))
        .or_else(|| fixed_column_duration(item));

    let metadata_runs = runs_of(item.get("secondSubtitle"))
        .filter(|r| !r.is_empty())
        .or_else(|| runs_of(item.get("secondarySubtitle")).filter(|r| !r.is_empty()))
        .or_else(|| runs_of(item.get("secondTitle")))
        .unwrap_or_default();
    let meta = extract_metadata(&metadata_runs);
    let flags = renderer_flags(item);

    if flags.is_podcast {
        let (views, date, text_dur) = episode_stats(item);
        let eff_duration = duration.or(text_dur).or(meta.duration);
        let progress_percent = progress
            .and_then(|p| p.get("playbackProgressPercentage"))
            .and_then(Value::as_u64)
            .and_then(|v| u8::try_from(v).ok());
        let position_ms = watch
            .get("startTimeSeconds")
            .and_then(Value::as_i64)
            .map(|s| s.saturating_mul(1000));
        return Some(MediaItem::from(EpisodeItem {
            id: VideoId::new(video_id).ok()?,
            title: title.clone(),
            thumbnail: item_thumbnail(item),
            author: meta.artists.into_iter().next(),
            publish_date_text: date,
            view_count_text: views,
            duration_secs: eff_duration,
            description: item
                .get("description")
                .and_then(run_text)
                .map(|s| s.trim().to_owned()),
            podcast_id: meta.podcast_id.and_then(|id| BrowseId::new(id).ok()),
            saved: false,
            playlist_set_video_id: set_video_id.and_then(|s| PlaylistOccurrenceId::new(s).ok()),
            library_added_at: None,
            library_updated_at: None,
            subtitle: item
                .get("subtitle")
                .and_then(run_text)
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty()),
            duration_text: duration_display,
            resume: PlaybackResume {
                position_ms,
                progress_percent,
            },
            is_unavailable: is_unavailable(item, &title, eff_duration),
        }));
    }

    let eff_duration = duration.or(meta.duration);
    Some(MediaItem::from(SongItem {
        id: VideoId::new(video_id).ok()?,
        title: title.clone(),
        thumbnail: item_thumbnail(item),
        artists: meta.artists,
        album: meta.album,
        duration_secs: eff_duration,
        is_explicit: flags.is_explicit,
        explicitness: Some(flags.is_explicit),
        endpoint_params: None,
        library_add_token: None,
        library_remove_token: None,
        music_video_type: music_video_type(item),
        is_uploaded: false,
        is_local: false,
        upload_entity_id: None,
        occurrence: PlaylistOccurrence {
            set_video_id: set_video_id.and_then(|s| PlaylistOccurrenceId::new(s).ok()),
            ..Default::default()
        },
        podcast_id: meta.podcast_id.and_then(|id| BrowseId::new(id).ok()),
        year: None,
        track_number: None,
        total_track_count: None,
        genre: None,
        queue_source_title: None,
        play_count_text: meta.play_count_text,
        is_new: flags.is_new,
        overrides: MetadataOverrides::default(),
        original_queue_item_id: None,
        library_added_at: None,
        library_updated_at: None,
        resume: PlaybackResume::default(),
        is_unavailable: is_unavailable(item, &title, eff_duration),
        downloaded_at: None,
    }))
}

fn parse_responsive_item(item: &Value) -> Option<MediaItem> {
    if music_video_type(item)
        .as_deref()
        .is_some_and(|t| metro_core::is_uploaded_type(Some(t)))
        || find_first_object(item, "musicDeletePrivatelyOwnedEntityCommand").is_some()
    {
        return parse_uploaded_song_renderer(item).map(MediaItem::from);
    }

    let flex_columns = item
        .get("flexColumns")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let title = flex_columns
        .first()
        .and_then(|c| c.get("musicResponsiveListItemFlexColumnRenderer"))
        .and_then(|r| r.get("text"))
        .and_then(|t| first_run_text(Some(t)))
        .or_else(|| {
            if item.get("playlistItemData").is_some_and(|v| !v.is_null()) {
                Some(String::new())
            } else {
                None
            }
        })?;

    let endpoint = item
        .get("navigationEndpoint")
        .filter(|v| v.is_object())
        .or_else(|| item.get("onTap").filter(|v| v.is_object()));
    let b_id = browse_id(endpoint);
    let page_type = browse_page_type(endpoint);

    let video_id = item
        .get("playlistItemData")
        .and_then(|d| d.get("videoId"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .or_else(|| {
            watch_endpoint(endpoint)
                .and_then(|w| w.get("videoId"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
        })
        .or_else(|| {
            item.get("overlay")
                .and_then(|o| o.get("musicItemThumbnailOverlayRenderer"))
                .and_then(|m| m.get("content"))
                .and_then(|c| c.get("musicPlayButtonRenderer"))
                .and_then(|p| p.get("playNavigationEndpoint"))
                .and_then(|p| watch_endpoint(Some(p)))
                .and_then(|w| w.get("videoId"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
        })
        .or_else(|| {
            flex_columns
                .first()
                .and_then(|c| flex_column_runs(Some(c)))
                .and_then(|runs| runs.first())
                .and_then(|r| r.get("navigationEndpoint"))
                .and_then(|n| watch_endpoint(Some(n)))
                .and_then(|w| w.get("videoId"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
        });

    let set_video_id = item
        .get("playlistItemData")
        .and_then(|d| d.get("playlistSetVideoId"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .or_else(|| {
            item.get("playlistSetVideoId")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
        })
        .or_else(|| {
            watch_endpoint(endpoint)
                .and_then(|w| w.get("playlistSetVideoId"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
        });

    let thumbnail = item_thumbnail(item);
    let is_album = b_id
        .as_deref()
        .is_some_and(|b| is_album_page_type(page_type.as_deref()) || is_album_browse_id(b));

    if let Some(vid) = video_id
        && !is_album
    {
        let mut metadata_runs: Vec<Value> = Vec::new();
        for col in flex_columns.iter().skip(1) {
            if let Some(runs) = flex_column_runs(Some(col)) {
                metadata_runs.extend(runs.iter().cloned());
            }
        }
        let meta = extract_metadata(&metadata_runs);
        let duration = meta.duration.or_else(|| fixed_column_duration(item));
        return playable_item(
            item,
            &vid,
            title,
            thumbnail,
            meta.artists,
            meta.album,
            duration,
            set_video_id,
            meta.play_count_text,
            meta.podcast_id,
        );
    }

    let browse = b_id?;
    let subtitle_runs = runs_of(item.get("subtitle"))
        .filter(|r| !r.is_empty())
        .or_else(|| {
            flex_columns
                .get(1)
                .and_then(|c| flex_column_runs(Some(c)))
                .map(|r| r.to_vec())
        })
        .unwrap_or_default();
    let meta = extract_metadata(&subtitle_runs);
    let subtitle = subtitle_text(&subtitle_runs);
    let flags = renderer_flags(item);
    browse_item(
        &browse,
        title,
        thumbnail,
        page_type.as_deref(),
        browse_params(endpoint),
        meta.artists,
        subtitle,
        flags.is_editable,
        extract_year(&subtitle_runs),
        meta.item_type,
        flags.is_explicit,
        flags.is_new,
        collection_count_text(&subtitle_runs),
        meta.duration,
        is_unavailable(item, "", meta.duration),
        meta.podcast_id,
    )
}

fn parse_two_row_item(item: &Value) -> Option<MediaItem> {
    let title = first_run_text(item.get("title")).or_else(|| {
        item.get("title")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
    })?;
    let endpoint = item
        .get("navigationEndpoint")
        .filter(|v| v.is_object())
        .or_else(|| item.get("onTap").filter(|v| v.is_object()))
        .or_else(|| item.get("playNavigationEndpoint").filter(|v| v.is_object()));
    let b_id = browse_id(endpoint);
    let watch = watch_endpoint(endpoint);
    let video_id = watch
        .and_then(|w| w.get("videoId"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let set_video_id = watch
        .and_then(|w| w.get("playlistSetVideoId"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let subtitle_runs = runs_of(item.get("subtitle")).unwrap_or_default();
    let meta = extract_metadata(&subtitle_runs);
    let thumbnail = item_thumbnail(item);

    if let Some(vid) = video_id {
        return playable_item(
            item,
            &vid,
            title,
            thumbnail,
            meta.artists,
            meta.album,
            meta.duration,
            set_video_id,
            meta.play_count_text,
            meta.podcast_id,
        );
    }

    let browse = b_id?;
    let flags = renderer_flags(item);
    browse_item(
        &browse,
        title.clone(),
        thumbnail,
        browse_page_type(endpoint).as_deref(),
        browse_params(endpoint),
        meta.artists,
        subtitle_text(&subtitle_runs),
        flags.is_editable,
        extract_year(&subtitle_runs),
        meta.item_type,
        flags.is_explicit,
        flags.is_new,
        collection_count_text(&subtitle_runs),
        meta.duration,
        is_unavailable(item, &title, meta.duration),
        meta.podcast_id,
    )
}

#[allow(clippy::too_many_arguments)]
fn playable_item(
    renderer: &Value,
    raw_video_id: &str,
    title: String,
    thumbnail: Option<String>,
    artists: Vec<ArtistTiny>,
    album: Option<AlbumTiny>,
    duration: Option<i64>,
    set_video_id: Option<String>,
    play_count_text: Option<String>,
    podcast_id: Option<String>,
) -> Option<MediaItem> {
    let flags = renderer_flags(renderer);
    let video_id = VideoId::new(raw_video_id).ok()?;
    let occurrence_id = set_video_id.and_then(|s| PlaylistOccurrenceId::new(s).ok());
    let unavailable = is_unavailable(renderer, &title, duration);

    if flags.is_podcast {
        let ep_watch = watch_endpoint(
            renderer
                .get("onTap")
                .or_else(|| renderer.get("navigationEndpoint")),
        );
        let position_ms = ep_watch
            .and_then(|w| w.get("startTimeSeconds"))
            .and_then(Value::as_i64)
            .map(|s| s.saturating_mul(1000));
        let progress_percent = renderer
            .get("playbackProgress")
            .and_then(|p| p.get("musicPlaybackProgressRenderer"))
            .and_then(|m| m.get("playbackProgressPercentage"))
            .and_then(Value::as_u64)
            .and_then(|v| u8::try_from(v).ok());

        return Some(MediaItem::from(EpisodeItem {
            id: video_id,
            title,
            thumbnail,
            author: artists.into_iter().next(),
            publish_date_text: None,
            view_count_text: None,
            duration_secs: duration,
            description: None,
            podcast_id: podcast_id.and_then(|id| BrowseId::new(id).ok()),
            saved: false,
            playlist_set_video_id: occurrence_id,
            library_added_at: None,
            library_updated_at: None,
            subtitle: None,
            duration_text: None,
            resume: PlaybackResume {
                position_ms,
                progress_percent,
            },
            is_unavailable: unavailable,
        }));
    }

    let video_type = music_video_type(renderer)
        .or_else(|| inferred_music_video_type(&title, has_video_thumbnail(renderer)));
    Some(MediaItem::from(SongItem {
        id: video_id,
        title,
        thumbnail,
        artists,
        album,
        duration_secs: duration,
        is_explicit: flags.is_explicit,
        explicitness: Some(flags.is_explicit),
        endpoint_params: None,
        library_add_token: None,
        library_remove_token: None,
        music_video_type: video_type,
        is_uploaded: false,
        is_local: false,
        upload_entity_id: None,
        occurrence: PlaylistOccurrence {
            set_video_id: occurrence_id,
            ..Default::default()
        },
        podcast_id: podcast_id.and_then(|id| BrowseId::new(id).ok()),
        year: None,
        track_number: None,
        total_track_count: None,
        genre: None,
        queue_source_title: None,
        play_count_text,
        is_new: flags.is_new,
        overrides: MetadataOverrides::default(),
        original_queue_item_id: None,
        library_added_at: None,
        library_updated_at: None,
        resume: PlaybackResume::default(),
        is_unavailable: unavailable,
        downloaded_at: None,
    }))
}

/// Exact port of `YouTubeItemParser.isUnavailable`:
/// Only true when display policy is `MUSIC_ITEM_RENDERER_DISPLAY_POLICY_GREY_OUT` AND
/// either `title` is blank OR (`duration <= 0` AND no playable `watchEndpoint.videoId` exists).
pub fn is_unavailable(renderer: &Value, title: &str, duration: Option<i64>) -> bool {
    if renderer
        .get("musicItemRendererDisplayPolicy")
        .and_then(Value::as_str)
        != Some("MUSIC_ITEM_RENDERER_DISPLAY_POLICY_GREY_OUT")
    {
        return false;
    }
    if title.trim().is_empty() {
        return true;
    }
    if duration.unwrap_or(0) > 0 {
        return false;
    }
    let title_endpoint = renderer
        .get("flexColumns")
        .and_then(Value::as_array)
        .and_then(|cols| cols.first())
        .and_then(|col| flex_column_runs(Some(col)))
        .and_then(|runs| runs.first())
        .and_then(|run| run.get("navigationEndpoint"));
    let overlay_btn = renderer
        .get("overlay")
        .and_then(|o| find_first_object(o, "musicPlayButtonRenderer"));
    let endpoints = [
        renderer.get("onTap"),
        renderer.get("navigationEndpoint"),
        renderer.get("playNavigationEndpoint"),
        overlay_btn,
        title_endpoint,
    ];
    endpoints.into_iter().all(|ep| {
        watch_endpoint(ep)
            .and_then(|w| w.get("videoId"))
            .and_then(Value::as_str)
            .is_none_or(|v| v.trim().is_empty())
    })
}

#[allow(clippy::too_many_arguments)]
fn browse_item(
    browse: &str,
    title: String,
    thumbnail: Option<String>,
    page_type: Option<&str>,
    params: Option<String>,
    artists: Vec<ArtistTiny>,
    subtitle: Option<String>,
    is_editable: bool,
    year: Option<String>,
    item_type: Option<String>,
    is_explicit: bool,
    is_new: bool,
    count_text: Option<String>,
    duration: Option<i64>,
    unavailable: bool,
    podcast_id: Option<String>,
) -> Option<MediaItem> {
    if browse.starts_with("MPED")
        || page_type == Some("MUSIC_PAGE_TYPE_NON_MUSIC_AUDIO_TRACK_PAGE")
        || page_type.is_some_and(|p| p.contains("PODCAST_EPISODE"))
    {
        let raw_id = browse.strip_prefix("MPED").unwrap_or(browse);
        return Some(MediaItem::from(EpisodeItem {
            id: VideoId::new(raw_id).ok()?,
            title,
            thumbnail,
            author: artists.into_iter().next(),
            publish_date_text: None,
            view_count_text: None,
            duration_secs: duration,
            description: None,
            podcast_id: podcast_id.and_then(|id| BrowseId::new(id).ok()),
            saved: false,
            playlist_set_video_id: None,
            library_added_at: None,
            library_updated_at: None,
            subtitle: None,
            duration_text: None,
            resume: PlaybackResume::default(),
            is_unavailable: unavailable,
        }));
    }

    if is_podcast_page_type(page_type) || browse.starts_with("MPSP") {
        let ch = artists
            .into_iter()
            .filter_map(|a| a.id)
            .find(|id| id.as_str().starts_with("UC"));
        return Some(MediaItem::from(PodcastItem {
            id: BrowseId::new(browse).ok()?,
            title,
            thumbnail,
            author: subtitle,
            episode_count: None,
            channel_id: ch,
            library_added_at: None,
            library_updated_at: None,
        }));
    }

    if is_artist_page_type(page_type) || browse.starts_with("UC") {
        return Some(MediaItem::from(ArtistItem {
            id: ChannelId::new(browse).ok()?,
            title,
            thumbnail,
            subscribers: None,
            banner: None,
            description: None,
            monthly_listeners: None,
            view_count: None,
            radio_endpoint_params: None,
            is_subscribed: false,
            song_count: None,
            playtime_ms: None,
            is_blocked: false,
            library_added_at: None,
            library_updated_at: None,
            channel_id: None,
        }));
    }

    if is_album_page_type(page_type) || is_album_browse_id(browse) {
        return Some(MediaItem::from(AlbumItem {
            id: BrowseId::new(browse).ok()?,
            title,
            thumbnail,
            artists,
            year,
            playlist_id: None,
            is_explicit,
            album_type: item_type,
            is_new,
            song_count: parse_display_count(count_text.as_deref()),
            duration_secs: None,
            playtime_ms: None,
            library_added_at: None,
            library_updated_at: None,
            is_downloaded: false,
        }));
    }

    if is_playlist_page_type(page_type) || is_playlist_browse_id(browse) {
        let author = artists
            .into_iter()
            .next()
            .map(|a| a.name)
            .filter(|_| !is_mix_playlist_id(browse));
        return Some(MediaItem::from(PlaylistItem {
            id: PlaylistId::new(browse).ok()?,
            title,
            thumbnail,
            author,
            song_count: count_text,
            play_endpoint_params: None,
            radio_endpoint_params: None,
            is_editable,
            description: None,
            is_local: false,
            artwork_thumbnails: Vec::new(),
            playtime_ms: None,
            library_added_at: None,
            library_updated_at: None,
            is_downloaded: false,
            custom_thumbnail: None,
            author_id: None,
            author_thumbnail: None,
            view_count: None,
            duration_text: None,
            subtitle,
        }));
    }

    Some(MediaItem::from(BrowseItem {
        id: BrowseId::new(browse).ok()?,
        title,
        thumbnail,
        params,
        subtitle,
    }))
}

#[derive(Debug)]
pub struct Metadata {
    pub artists: Vec<ArtistTiny>,
    pub album: Option<AlbumTiny>,
    pub duration: Option<i64>,
    pub play_count_text: Option<String>,
    pub item_type: Option<String>,
    pub podcast_id: Option<String>,
}

struct MetadataCollector {
    artists: Vec<ArtistTiny>,
    ambiguous_links: Vec<(String, String)>,
    unlinked: Vec<String>,
    album: Option<AlbumTiny>,
    duration: Option<i64>,
    play_count_text: Option<String>,
    item_type: Option<String>,
}

impl MetadataCollector {
    fn new() -> Self {
        Self {
            artists: Vec::new(),
            ambiguous_links: Vec::new(),
            unlinked: Vec::new(),
            album: None,
            duration: None,
            play_count_text: None,
            item_type: None,
        }
    }

    fn classify(&mut self, text: &str, endpoint: Option<&Value>) {
        if text.trim().is_empty() {
            return;
        }
        if let Some(b_id) = browse_id(endpoint) {
            let page_type = browse_page_type(endpoint);
            if is_album_page_type(page_type.as_deref()) || is_album_browse_id(&b_id) {
                self.album = BrowseId::new(&b_id)
                    .ok()
                    .map(|id| AlbumTiny {
                        id: Some(id),
                        name: text.to_owned(),
                    })
                    .or_else(|| {
                        Some(AlbumTiny {
                            id: None,
                            name: text.to_owned(),
                        })
                    });
                return;
            }
            if is_artist_page_type(page_type.as_deref()) || b_id.starts_with("UC") {
                if let Ok(ch) = ChannelId::new(&b_id) {
                    self.artists.push(ArtistTiny {
                        id: Some(ch),
                        name: text.to_owned(),
                        thumbnail: None,
                    });
                }
                return;
            }
            self.ambiguous_links.push((b_id, text.to_owned()));
            return;
        }

        let lower = text.to_lowercase();
        if matches!(
            lower.as_str(),
            "song" | "video" | "album" | "single" | "ep" | "playlist"
        ) {
            self.item_type = Some(text.to_owned());
        } else if lower.contains("views")
            || lower.contains("plays")
            || lower.contains("listeners")
            || lower.contains("audience")
        {
            self.play_count_text = Some(text.to_owned());
        } else if let Some(dur) = parse_duration_seconds(Some(text)) {
            self.duration = Some(dur);
        } else if text.chars().next().is_some_and(|c| c.is_ascii_digit())
            && (!self.artists.is_empty()
                || !self.ambiguous_links.is_empty()
                || !self.unlinked.is_empty()
                || LOCALIZED_COUNT_REGEX.is_match(text))
        {
            self.play_count_text = Some(text.to_owned());
        } else {
            self.unlinked.push(text.to_owned());
        }
    }
}

pub fn extract_metadata(runs: &[Value]) -> Metadata {
    let mut collector = MetadataCollector::new();
    for run in runs {
        let text = run
            .get("text")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if is_metadata_separator(text) {
            continue;
        }
        let endpoint = run.get("navigationEndpoint").filter(|v| v.is_object());
        if browse_id(endpoint).is_none() && is_podcast_date_text(text) {
            continue;
        }
        if browse_id(endpoint).is_none() && text.contains(" • ") {
            for part in text.split(" • ") {
                collector.classify(part.trim(), None);
            }
        } else {
            collector.classify(text, endpoint);
        }
    }

    let names: Vec<String> = collector
        .unlinked
        .into_iter()
        .filter(|s| !YEAR_REGEX.is_match(s))
        .collect();

    if collector.artists.is_empty() {
        if !collector.ambiguous_links.is_empty() && names.is_empty() {
            let candidate = collector
                .ambiguous_links
                .iter()
                .find(|(id, _)| {
                    id.starts_with("UC") || id.starts_with("FEmusic_library_privately_owned_artist")
                })
                .unwrap_or(&collector.ambiguous_links[0]);
            let ch_id = if is_album_browse_id(&candidate.0) {
                None
            } else {
                ChannelId::new(&candidate.0).ok()
            };
            collector.artists.push(ArtistTiny {
                id: ch_id,
                name: candidate.1.clone(),
                thumbnail: None,
            });
        } else if let Some(first_name) = names.first() {
            collector.artists.push(ArtistTiny {
                id: None,
                name: first_name.clone(),
                thumbnail: None,
            });
        }
    }

    if collector.album.is_none() {
        let used_ambig = collector.artists.iter().any(|a| {
            Some(a.name.as_str()) == collector.ambiguous_links.first().map(|(_, n)| n.as_str())
        });
        let album_candidate = if used_ambig {
            collector.ambiguous_links.get(1)
        } else {
            collector.ambiguous_links.first()
        };
        if let Some((b_id, name)) = album_candidate {
            collector.album = Some(AlbumTiny {
                id: BrowseId::new(b_id).ok(),
                name: name.clone(),
            });
        } else if let Some(name) = names.iter().find(|n| {
            !n.chars().next().is_some_and(|c| c.is_ascii_digit())
                && !collector.artists.iter().any(|a| &a.name == *n)
        }) {
            collector.album = Some(AlbumTiny {
                id: None,
                name: name.clone(),
            });
        }
    }

    let podcast_id = runs.iter().find_map(|run| {
        let ep = run.get("navigationEndpoint")?;
        let id = browse_id(Some(ep))?;
        let page_type = browse_page_type(Some(ep));
        if id.starts_with("MPSP")
            || page_type.as_deref() == Some("MUSIC_PAGE_TYPE_PODCAST_SHOW_DETAIL_PAGE")
        {
            Some(id)
        } else {
            None
        }
    });

    Metadata {
        artists: collector.artists,
        album: collector.album,
        duration: collector.duration,
        play_count_text: collector.play_count_text,
        item_type: collector.item_type,
        podcast_id,
    }
}

fn episode_stats(item: &Value) -> (Option<String>, Option<String>, Option<i64>) {
    let mut views = None;
    let mut date = None;
    let mut duration = None;
    let progress_dur = item
        .get("playbackProgress")
        .and_then(|p| p.get("musicPlaybackProgressRenderer"))
        .and_then(|m| m.get("durationText"));
    for source in [item.get("subtitle"), progress_dur] {
        let Some(text) = source.and_then(run_text) else {
            continue;
        };
        for raw in text.split(['•', '·']) {
            let trimmed = raw.trim();
            let lower = trimmed.to_lowercase();
            if lower.contains("views") || lower.contains("plays") {
                if views.is_none() {
                    views = Some(trimmed.to_owned());
                }
            } else if is_podcast_date_text(trimmed) && !YEAR_REGEX.is_match(trimmed) {
                if date.is_none() {
                    date = Some(trimmed.to_owned());
                }
            } else if let Some(dur) = parse_text_duration(trimmed)
                && duration.is_none()
            {
                duration = Some(dur);
            }
        }
    }
    (views, date, duration)
}

fn parse_text_duration(text: &str) -> Option<i64> {
    let caps = TEXT_DURATION_REGEX.captures(text.trim())?;
    let h = caps.get(1).and_then(|m| m.as_str().parse::<i64>().ok());
    let m = caps.get(2).and_then(|m| m.as_str().parse::<i64>().ok());
    let s = caps.get(3).and_then(|m| m.as_str().parse::<i64>().ok());
    if h.is_none() && m.is_none() && s.is_none() {
        return None;
    }
    Some(h.unwrap_or(0) * 3600 + m.unwrap_or(0) * 60 + s.unwrap_or(0))
}

fn is_podcast_date_text(text: &str) -> bool {
    let normalized = WHITESPACE_REGEX.replace_all(text.trim(), " ");
    PODCAST_DATE_REGEX.is_match(&normalized) || YEAR_REGEX.is_match(text.trim())
}

/// Port of `DisplayCount.kt` rejecting scaled units (`K`/`M`/`B`) and trailing dots.
pub fn parse_display_count(raw: Option<&str>) -> Option<i32> {
    let cleaned: String = raw?.split_whitespace().next()?.to_owned();
    if cleaned.is_empty() || cleaned.ends_with('.') || SCALED_SUFFIX_REGEX.is_match(&cleaned) {
        return None;
    }
    let digits: String = cleaned.chars().filter(char::is_ascii_digit).collect();
    digits.parse::<i32>().ok().filter(|&n| n > 0)
}

fn item_thumbnail(item: &Value) -> Option<String> {
    let container = item
        .get("thumbnailRenderer")
        .or_else(|| item.get("thumbnail"))?;
    let thumb_root = container.get("musicThumbnailRenderer").unwrap_or(container);
    largest_thumbnail_url(thumb_root).map(|u| upscale_thumb_s0(&u))
}

fn has_video_thumbnail(item: &Value) -> bool {
    let Some(container) = item
        .get("thumbnailRenderer")
        .or_else(|| item.get("thumbnail"))
    else {
        return false;
    };
    let Some(thumbs) = container
        .get("musicThumbnailRenderer")
        .and_then(|m| m.get("thumbnail"))
        .and_then(|t| t.get("thumbnails"))
        .and_then(Value::as_array)
    else {
        return false;
    };
    let Some(last) = thumbs.last() else {
        return false;
    };
    let w = last.get("width").and_then(Value::as_i64).unwrap_or(0);
    let h = last.get("height").and_then(Value::as_i64).unwrap_or(0);
    w > h
}

fn inferred_music_video_type(title: &str, video_thumb: bool) -> Option<String> {
    let _ = title;
    video_thumb.then(|| MUSIC_VIDEO_TYPE_OMV.to_owned())
}

fn watch_endpoint(val: Option<&Value>) -> Option<&Value> {
    let obj = val?;
    if let Some(we) = obj.get("watchEndpoint").filter(|v| v.is_object()) {
        return Some(we);
    }
    for key in [
        "innertubeCommand",
        "playNavigationEndpoint",
        "navigationEndpoint",
        "command",
    ] {
        if let Some(found) = watch_endpoint(obj.get(key)) {
            return Some(found);
        }
    }
    None
}

fn flex_column_text_obj(renderer: &Value, index: usize) -> Option<&Value> {
    renderer
        .get("flexColumns")
        .and_then(Value::as_array)
        .and_then(|cols| cols.get(index))
        .and_then(|col| col.get("musicResponsiveListItemFlexColumnRenderer"))
        .and_then(|r| r.get("text"))
}

fn flex_column_runs(col: Option<&Value>) -> Option<&[Value]> {
    col?.get("musicResponsiveListItemFlexColumnRenderer")?
        .get("text")?
        .get("runs")?
        .as_array()
        .map(Vec::as_slice)
}

fn fixed_column_duration(item: &Value) -> Option<i64> {
    let text = item
        .get("fixedColumns")
        .and_then(Value::as_array)
        .and_then(|cols| cols.first())
        .and_then(|c| c.get("musicResponsiveListItemFixedColumnRenderer"))
        .and_then(|r| r.get("text"))
        .and_then(run_text);
    parse_duration_seconds(text.as_deref())
}

fn runs_of(val: Option<&Value>) -> Option<Vec<Value>> {
    val?.get("runs")?.as_array().cloned()
}

fn first_run_text(val: Option<&Value>) -> Option<String> {
    let v = val?;
    if let Some(text) = v
        .get("runs")
        .and_then(Value::as_array)
        .and_then(|runs| runs.first())
        .and_then(|r| r.get("text"))
        .and_then(Value::as_str)
    {
        return Some(text.to_owned());
    }
    primitive_text(v.get("simpleText"))
}

fn subtitle_text(runs: &[Value]) -> Option<String> {
    let joined: String = runs
        .iter()
        .filter_map(|r| r.get("text").and_then(Value::as_str))
        .collect();
    let trimmed = joined.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(
            trimmed
                .replace(" • ", " •\u{00a0}")
                .replace(" · ", " ·\u{00a0}"),
        )
    }
}

fn collection_count_text(runs: &[Value]) -> Option<String> {
    let last = runs.last()?;
    if last.get("navigationEndpoint").is_some_and(|v| !v.is_null()) {
        return None;
    }
    let text = last.get("text").and_then(Value::as_str)?;
    let tail = text.rsplit(" • ").next().unwrap_or(text).trim();
    let valid = tail.chars().next().is_some_and(|c| c.is_ascii_digit())
        && tail.chars().any(char::is_whitespace)
        && tail.chars().any(char::is_alphabetic)
        && !AUDIENCE_WORD_REGEX.is_match(tail);
    valid.then(|| tail.to_owned())
}

fn extract_year(runs: &[Value]) -> Option<String> {
    runs.iter().find_map(|r| {
        let t = r.get("text").and_then(Value::as_str)?.trim();
        YEAR_REGEX.is_match(t).then(|| t.to_owned())
    })
}

pub fn is_playlist_page_type(page_type: Option<&str>) -> bool {
    page_type.is_some_and(|p| p.contains("PLAYLIST"))
}

pub fn is_album_page_type(page_type: Option<&str>) -> bool {
    page_type.is_some_and(|p| p.contains("ALBUM"))
}

pub fn is_artist_page_type(page_type: Option<&str>) -> bool {
    page_type.is_some_and(|p| p.contains("ARTIST") || p.contains("USER_CHANNEL"))
}

pub fn is_podcast_page_type(page_type: Option<&str>) -> bool {
    page_type.is_some_and(|p| p.contains("PODCAST"))
}

pub fn is_album_browse_id(id: &str) -> bool {
    id.starts_with("MPREb")
        || id.contains("release_detail")
        || id.starts_with("FEmusic_release_detail")
}

pub fn is_playlist_browse_id(id: &str) -> bool {
    id.starts_with("FEmusic_library_")
        || id.starts_with("VL")
        || id.starts_with("PL")
        || id.starts_with("RD")
        || id.starts_with("LM:")
}

pub fn is_mix_playlist_id(raw: &str) -> bool {
    let trimmed = raw.strip_prefix("VL").unwrap_or(raw);
    trimmed.starts_with("RD") && !trimmed.starts_with("RDCL") && trimmed != "RDPN"
}

pub fn dedupe_media_items(items: Vec<MediaItem>) -> Vec<MediaItem> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        if seen.insert(item.id_str().to_owned()) {
            out.push(item);
        }
    }
    out
}
