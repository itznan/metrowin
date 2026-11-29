use metro_core::policy::{is_editable_playlist_id, merge_and_deduplicate_home_sections};
use metro_core::{
    AccountId, AccountInfo, AlbumItem, AlbumPage, AlbumTiny, ArtistItem, ArtistPageResult,
    ArtistSource, ArtistTiny, BrowseId, BrowseItem, BrowsePageData, BuiltinPlaylist, ChannelId,
    Chip, ContinuationOwnership, ContinuationToken, EpisodeItem, HomePageData, HomeSection,
    HomeSectionLayout, LocalDbKey, LyricsEntry, LyricsProvider, MUSIC_VIDEO_TYPE_LIVE,
    MUSIC_VIDEO_TYPE_OMV, MUSIC_VIDEO_TYPE_PODCAST_EPISODE, MUSIC_VIDEO_TYPE_PRIVATELY_OWNED_TRACK,
    MediaItem, MetadataOverrides, MetroError, MlxDocument, MlxMeta, MlxSong, MusicVideoType,
    PageCompletion, Paged, ParsedYouTubeUrl, PlaybackResume, PlaylistId, PlaylistItem,
    PlaylistOccurrence, PlaylistOccurrenceId, PodcastItem, PodcastPage, RadioQueueChip,
    RadioQueuePage, SearchFilter, SearchResultPage, SearchSuggestions, SearchSummary,
    SearchSummaryPage, SongDisplayMetadata, SongItem, UserPlaylist, VideoId, WordTimestamp,
    album_total_duration, canonical_home_item_id, extract_listen_together_room_code,
    is_episode_complete, is_listen_together_url, normalize_metrolist_share_url,
    parse_music_video_type, parse_youtube_podcast_id, parse_youtube_start_position_ms,
    parse_youtube_url, podcast_resume_position, redact_sensitive_text, select_radio_queue_chip,
    should_load_playlist_page, speed_dial_item_id,
};
use proptest::prelude::*;
use std::collections::{HashMap, HashSet};

fn vid(s: &str) -> VideoId {
    VideoId::new(s).expect("valid test VideoId")
}

fn bid(s: &str) -> BrowseId {
    BrowseId::new(s).expect("valid test BrowseId")
}

fn pid(s: &str) -> PlaylistId {
    PlaylistId::new(s).expect("valid test PlaylistId")
}

fn cid(s: &str) -> ChannelId {
    ChannelId::new(s).expect("valid test ChannelId")
}

fn sample_song(id: &str, title: &str) -> SongItem {
    SongItem {
        id: vid(id),
        title: title.to_owned(),
        thumbnail: Some(format!("https://img.example.invalid/{id}.jpg")),
        artists: vec![ArtistTiny {
            id: Some(cid("UCartist1")),
            name: "Artist One".to_owned(),
            thumbnail: None,
        }],
        album: Some(AlbumTiny {
            id: Some(bid("MPREb_album1")),
            name: "Album One".to_owned(),
        }),
        duration_secs: Some(210),
        is_explicit: false,
        explicitness: Some(false),
        endpoint_params: None,
        library_add_token: Some("add_tok".to_owned()),
        library_remove_token: None,
        music_video_type: Some("MUSIC_VIDEO_TYPE_ATV".to_owned()),
        is_uploaded: false,
        is_local: false,
        upload_entity_id: None,
        occurrence: PlaylistOccurrence::default(),
        podcast_id: None,
        year: Some(2026),
        track_number: Some(1),
        total_track_count: Some(10),
        genre: Some("Electronic".to_owned()),
        queue_source_title: None,
        play_count_text: Some("1.2M plays".to_owned()),
        is_new: false,
        overrides: MetadataOverrides::default(),
        original_queue_item_id: None,
        library_added_at: None,
        library_updated_at: None,
        resume: PlaybackResume::default(),
        is_unavailable: false,
        downloaded_at: None,
    }
}

#[test]
fn id_validation_rejects_malformed_or_mixed_values() {
    assert!(VideoId::new("").is_err());
    assert!(VideoId::new("bad id").is_err());
    assert!(VideoId::new("bad/id").is_err());
    assert!(VideoId::new("R93xV3v718s").is_ok());
    assert!(VideoId::new("123456789").is_ok());

    assert!(BrowseId::new(" ").is_err());
    assert!(BrowseId::new("MPSP show").is_err());
    assert!(PlaylistId::new("VLPLabc\n").is_err());
    assert!(ChannelId::new("").is_err());
    assert!(LocalDbKey::new(0).is_err());
    assert!(LocalDbKey::new(-5).is_err());
    assert!(LocalDbKey::new(42).is_ok());

    // Serde rejects invalid IDs during deserialization too.
    let err = serde_json::from_str::<VideoId>("\"not/a/video/id\"");
    assert!(err.is_err());
}

#[test]
fn youtube_url_and_timestamp_parsing_matches_metrolist_rules() {
    let wrapped = "https://metrolist.cc/open?url=https%3A%2F%2Fyoutu.be%2FR93xV3v718s%3Ft%3D143s";
    assert_eq!(parse_youtube_start_position_ms(wrapped), 143_000);
    assert_eq!(
        parse_youtube_start_position_ms(&wrapped.replace("https://metrolist.cc/", "metrolist://")),
        143_000
    );

    let wrapper_override =
        "https://metrolist.cc/open?url=https%3A%2F%2Fyoutu.be%2FR93xV3v718s%3Ft%3D143s&t=999";
    assert_eq!(parse_youtube_start_position_ms(wrapper_override), 143_000);

    assert_eq!(
        parse_youtube_start_position_ms(
            "https://metrolist.cc/open?url=https%3A%2F%2Fyoutu.be%2FR93xV3v718s%23t%3D2m"
        ),
        120_000
    );
    assert_eq!(
        parse_youtube_start_position_ms("https://metrolist.cc/watch?v=R93xV3v718s#t=2m"),
        120_000
    );
    assert_eq!(
        parse_youtube_start_position_ms(
            "https://metrolist.cc/open?url=https%3A%2F%2Fexample.org%2Fwatch%3Fv%3DR93xV3v718s%26t%3D143"
        ),
        0
    );

    assert_eq!(
        parse_youtube_start_position_ms("https://youtu.be/R93xV3v718s?t=1h2m3s"),
        3_723_000
    );
    assert_eq!(
        parse_youtube_start_position_ms("https://youtu.be/R93xV3v718s?start=143"),
        143_000
    );
    for bad in [
        "-1",
        "bad",
        "1m2h",
        "9223372036854775807h",
        "9223372036854775807",
    ] {
        assert_eq!(
            parse_youtube_start_position_ms(&format!("https://youtu.be/R93xV3v718s?t={bad}")),
            0,
            "{bad}"
        );
    }

    assert_eq!(
        parse_youtube_url("https://music.youtube.com/playlist?list=PL1234567890abcdef"),
        Some(ParsedYouTubeUrl::Playlist(pid("PL1234567890abcdef")))
    );
    assert_eq!(
        parse_youtube_url("https://music.youtube.com/channel/UC1234567890abcdef"),
        Some(ParsedYouTubeUrl::Artist(cid("UC1234567890abcdef")))
    );
    assert_eq!(
        parse_youtube_url("https://music.youtube.com/browse/MPREb_1234567890"),
        Some(ParsedYouTubeUrl::Album(bid("MPREb_1234567890")))
    );
    assert_eq!(
        parse_youtube_url("metrolist://watch?v=123456789"),
        Some(ParsedYouTubeUrl::Video(vid("123456789")))
    );

    for valid_podcast in [
        "https://music.youtube.com/browse/MPSP_show?si=shared",
        "metrolist://browse/MPSP_show",
        "https://metrolist.cc/browse/MPSP_show",
    ] {
        assert_eq!(
            parse_youtube_podcast_id(valid_podcast),
            Some(bid("MPSP_show"))
        );
    }

    for invalid_podcast in [
        "https://youtube.com.example/browse/MPSP_show",
        "https://example.com/browse/MPSP_show",
        "https://music.youtube.com/browse/MPRE_album",
        "https://music.youtube.com/browse/MPSP_show/extra",
        "https://music.youtube.com/browse/MPSP",
    ] {
        assert_eq!(
            parse_youtube_podcast_id(invalid_podcast),
            None,
            "{invalid_podcast}"
        );
    }

    // Lookalike, preview workers, and loopback hosts are always rejected.
    assert_eq!(
        parse_youtube_url("https://youtube.com.example/watch?v=R93xV3v718s"),
        None
    );
    for host in [
        "localhost:8080",
        "127.0.0.1:8080",
        "feat-redesign2-metrosite.metrolist.workers.dev",
    ] {
        let watch = format!("https://{host}/watch?v=R93xV3v718s");
        assert_eq!(normalize_metrolist_share_url(&watch), watch);
        assert_eq!(parse_youtube_url(&watch), None);
        assert_eq!(
            extract_listen_together_room_code(Some(&format!(
                "https://{host}/listen?code=ROOM1234"
            ))),
            None
        );
    }

    assert_eq!(
        extract_listen_together_room_code(Some("metrolist://party?r=listentogetherid")),
        Some("LISTENTOGETHERID".to_owned())
    );
    assert_eq!(
        extract_listen_together_room_code(Some("https://metrolist.cc/listen?code=ROOM1234")),
        Some("ROOM1234".to_owned())
    );
    assert!(is_listen_together_url(Some(
        "metrolist://listen-together/ROOM1234"
    )));
}

#[test]
fn playlist_editability_and_artwork_preserve_contract() {
    let mut community = PlaylistItem {
        id: pid("PLcommunity"),
        title: "Community".to_owned(),
        thumbnail: None,
        author: None,
        song_count: None,
        play_endpoint_params: None,
        radio_endpoint_params: None,
        is_editable: false,
        description: None,
        is_local: false,
        artwork_thumbnails: vec![],
        playtime_ms: None,
        library_added_at: Some(1),
        library_updated_at: None,
        is_downloaded: false,
        custom_thumbnail: None,
        author_id: None,
        author_thumbnail: None,
        view_count: None,
        duration_text: None,
        subtitle: None,
    };
    assert!(!community.can_edit());

    community.is_editable = true;
    assert!(community.can_edit());

    community.id = pid("VLPLowned");
    assert!(community.can_edit());

    for non_editable in [
        "RDmix",
        "VLRDmix",
        "OLAKalbum",
        "liked",
        "downloaded",
        "LM",
        "SE",
    ] {
        assert!(!is_editable_playlist_id(non_editable), "{non_editable}");
        let mut p = community.clone();
        p.id = pid(non_editable);
        assert!(!p.can_edit(), "{non_editable}");
    }

    let mix = PlaylistItem {
        id: pid("RDmix"),
        title: "Mix".to_owned(),
        thumbnail: Some("browse-cover".to_owned()),
        is_editable: false,
        is_local: false,
        ..community.clone()
    };
    assert_eq!(
        mix.with_navigation_thumbnail(Some("home-cover"))
            .thumbnail
            .as_deref(),
        Some("home-cover")
    );
    assert_eq!(
        mix.with_navigation_thumbnail(Some("   "))
            .thumbnail
            .as_deref(),
        Some("browse-cover")
    );

    let local_songs = [
        sample_song("s1", "S1"),
        sample_song("s1", "S1 dup"),
        sample_song("s2", "S2"),
        sample_song("s3", "S3"),
        sample_song("s4", "S4"),
        sample_song("s5", "S5"),
    ];
    let local = PlaylistItem {
        id: pid("LPlocal"),
        is_local: true,
        custom_thumbnail: None,
        artwork_thumbnails: vec![],
        ..community
    };
    assert_eq!(
        local.with_navigation_thumbnail(Some("home")).thumbnail,
        local.thumbnail
    );
    let with_mosaic = local.with_local_artwork(&local_songs);
    assert_eq!(with_mosaic.artwork_thumbnails.len(), 4);
}

#[test]
fn song_variants_explicitness_overrides_and_resume_work() {
    let mut unknown_explicit = sample_song("s_unknown", "Unknown Explicit");
    unknown_explicit.explicitness = None;
    unknown_explicit.is_explicit = false;
    assert_eq!(unknown_explicit.artwork_explicitness(), None);

    let mut known_clean = unknown_explicit.clone();
    known_clean.explicitness = Some(false);
    assert_eq!(known_clean.artwork_explicitness(), Some(false));

    let mut explicit = known_clean.clone();
    explicit.is_explicit = true;
    assert_eq!(explicit.artwork_explicitness(), Some(true));

    // Stored metadata overrides canonical fields cleanly and searches both.
    let stored = SongDisplayMetadata {
        canonical_title: "Original Title".to_owned(),
        canonical_artists: vec![ArtistTiny {
            id: Some(cid("UC1")),
            name: "Orig Artist".to_owned(),
            thumbnail: None,
        }],
        custom_title: Some("Renamed Track".to_owned()),
        custom_artist: Some("Custom Artist".to_owned()),
        replaced_canonical_title: None,
        replaced_canonical_artists: None,
    };
    let overridden = sample_song("s_over", "Original Title").with_stored_metadata(&stored);
    assert_eq!(overridden.title, "Renamed Track");
    assert_eq!(overridden.artists[0].name, "Custom Artist");
    assert!(overridden.matches_query("Original Title"));
    assert!(overridden.matches_query("Renamed Track"));
    assert!(overridden.matches_query("Orig Artist"));

    // Downloaded unavailable copy becomes playable while others stay unavailable.
    let mut unavail = sample_song("s_region", "Blocked");
    unavail.is_unavailable = true;
    let downloaded: HashSet<VideoId> = [vid("s_region")].into_iter().collect();
    assert!(!unavail.with_download_playable(&downloaded).is_unavailable);
    assert!(
        unavail
            .with_download_playable(&HashSet::new())
            .is_unavailable
    );

    // Uploaded tracks cannot switch audio/video variants.
    let mut uploaded = sample_song("priv1", "My Upload");
    uploaded.music_video_type = Some(MUSIC_VIDEO_TYPE_PRIVATELY_OWNED_TRACK.to_owned());
    uploaded.is_uploaded = true;
    assert!(!uploaded.can_switch_to_music_video());
    assert!(!uploaded.can_switch_to_audio_track());

    // Podcast episode conversion + <30s completion window.
    let episode = EpisodeItem {
        id: vid("ep_1"),
        title: "Episode 1".to_owned(),
        thumbnail: None,
        author: Some(ArtistTiny {
            id: Some(cid("UCpod")),
            name: "Host".to_owned(),
            thumbnail: None,
        }),
        publish_date_text: Some("Nov 2026".to_owned()),
        view_count_text: None,
        duration_secs: Some(120),
        description: Some("Show notes".to_owned()),
        podcast_id: Some(bid("MPSP_pod1")),
        saved: true,
        playlist_set_video_id: Some(PlaylistOccurrenceId::new("set_1").unwrap()),
        library_added_at: None,
        library_updated_at: None,
        subtitle: None,
        duration_text: Some("2:00".to_owned()),
        resume: PlaybackResume {
            position_ms: Some(45_000),
            progress_percent: None,
        },
        is_unavailable: false,
    };
    let ep_song = episode.to_song_item(Some("Show Name"));
    assert!(ep_song.is_podcast());
    assert_eq!(
        ep_song.music_video_type.as_deref(),
        Some(MUSIC_VIDEO_TYPE_PODCAST_EPISODE)
    );
    assert_eq!(podcast_resume_position(&ep_song, None, None, None), 45_000);
    assert!(is_episode_complete(Some(100_000), 120_000));
    assert_eq!(
        podcast_resume_position(&ep_song, Some(100_000), Some(120_000), None),
        0
    );

    // Album total duration helper sums songs only if count matches and all durations known > 0.
    let album = AlbumItem {
        id: bid("MPREb_a1"),
        title: "Album".to_owned(),
        thumbnail: None,
        artists: vec![],
        year: Some("2026".to_owned()),
        playlist_id: None,
        is_explicit: false,
        album_type: None,
        is_new: false,
        song_count: Some(2),
        duration_secs: None,
        playtime_ms: None,
        library_added_at: None,
        library_updated_at: None,
        is_downloaded: false,
    };
    assert_eq!(
        album_total_duration(&album, &[sample_song("a", "A"), sample_song("b", "B")]),
        Some(420)
    );
}

#[test]
fn desktop_home_filtering_and_section_deduplication() {
    let song = sample_song("s1", "Track");
    let lib_section = HomeSection {
        title: "From your library".to_owned(),
        items: vec![song.clone().into()],
        subtitle: None,
        browse_id: Some("FEmusic_library_corpus_track_artists".to_owned()),
        params: None,
        is_list_style: false,
        is_category_component: false,
        is_multi_row: false,
        continuation: None,
        has_title: true,
        is_personal: false,
        thumbnail: None,
        header_browse_id: None,
        num_items_per_column: None,
        is_responsive_list: false,
        excluded_item_ids: HashSet::new(),
    };
    assert!(!lib_section.is_desktop_home_discovery_section(&HashSet::new()));

    let mut shorts = lib_section.clone();
    shorts.title = "ショートで見かけた曲".to_owned();
    shorts.browse_id = None;
    assert!(shorts.is_desktop_home_discovery_section(&HashSet::new()));
    assert!(shorts.is_heard_in_shorts_section());
    assert_eq!(shorts.layout(), HomeSectionLayout::List);

    let s2 = HomeSection {
        title: "Quick picks".to_owned(),
        browse_id: Some("FEmusic_quickpicks".to_owned()),
        items: vec![song.clone().into(), song.clone().into()],
        ..shorts.clone()
    };
    let s3 = HomeSection {
        title: "Quick picks".to_owned(),
        browse_id: Some("FEmusic_quickpicks".to_owned()),
        items: vec![sample_song("s2", "Second").into()],
        ..shorts
    };
    let merged = merge_and_deduplicate_home_sections(vec![s2, s3]);
    assert_eq!(merged.len(), 1);
    assert_eq!(merged[0].items.len(), 2);

    assert_eq!(canonical_home_item_id(&MediaItem::from(song)), "s1");
    assert_eq!(speed_dial_item_id("VLLM"), "auto:liked");
    assert_eq!(
        BuiltinPlaylist::from_id("VLRDPN"),
        Some(BuiltinPlaylist::NewEpisodes)
    );
}

#[test]
fn paging_preserves_duplicates_retryability_and_rejects_account_switch() {
    let account_a = ContinuationOwnership::Account(AccountId::new("||personal").unwrap());
    let account_b = ContinuationOwnership::Account(AccountId::new("brand||personal").unwrap());

    let mut song_1 = sample_song("dup_track", "Repeated Song");
    song_1.occurrence.occurrence_id = Some(PlaylistOccurrenceId::new("occ-1").unwrap());
    let mut song_2 = sample_song("dup_track", "Repeated Song");
    song_2.occurrence.occurrence_id = Some(PlaylistOccurrenceId::new("occ-2").unwrap());

    let c1 = ContinuationToken::new("cursor_page_2").unwrap();
    let mut page1 = Paged::with_cursors(vec![song_1.into()], account_a.clone(), vec![c1.clone()]);
    assert!(page1.has_more());
    assert_eq!(page1.next_cursor(), Some(&c1));

    // Wrong account cursor is rejected cleanly without mutating page1.
    let stale_page = Paged::complete(vec![song_2.clone().into()], account_b);
    let err = page1.append_page(stale_page, None::<fn(&MediaItem) -> &str>);
    assert!(matches!(err, Err(MetroError::AuthExpired(_))));
    assert_eq!(page1.items.len(), 1);

    // Playlist merge without dedupe key retains BOTH occurrences in exact order.
    let next_same_owner = Paged {
        items: vec![song_2.into()],
        ownership: account_a,
        completion: PageCompletion::FailedPartial {
            failed_cursor: ContinuationToken::new("cursor_page_3").unwrap(),
            remaining_cursors: vec![],
            retryable: true,
            message: "503 Service Unavailable".to_owned(),
        },
        is_offline: false,
    };
    page1
        .append_page(next_same_owner, None::<fn(&MediaItem) -> &str>)
        .expect("append succeeds");
    assert_eq!(page1.items.len(), 2);
    assert!(page1.can_retry_failed_cursor().is_some());

    // Deduplicating mode collapses repeated video IDs while preserving first-seen order.
    let mut deduped = Paged::complete(
        vec![sample_song("dup_track", "One").into()],
        ContinuationOwnership::Anonymous,
    );
    deduped
        .append_page(
            Paged::complete(
                vec![
                    sample_song("dup_track", "Duplicate").into(),
                    sample_song("unique_2", "Two").into(),
                ],
                ContinuationOwnership::Anonymous,
            ),
            Some(MediaItem::id_str),
        )
        .unwrap();
    assert_eq!(deduped.items.len(), 2);
    assert_eq!(deduped.items[1].id_str(), "unique_2");

    assert!(!should_load_playlist_page(0, 0));
    assert!(should_load_playlist_page(75, 100));
    assert!(!should_load_playlist_page(50, 100));
}

#[test]
fn lyrics_provider_csv_and_music_video_types_round_trip() {
    let legacy = "LyricsPlus,BetterLyrics,LrcLib,KuGou";
    assert_eq!(
        LyricsProvider::parse_user_order_from_csv(legacy),
        LyricsProvider::USER_CONFIGURABLE.to_vec()
    );
    assert!(LyricsProvider::parse_enabled_from_csv("NONE").is_empty());

    let custom_order = LyricsProvider::parse_user_order_from_csv("KuGou,LrcLib");
    assert_eq!(custom_order[0], LyricsProvider::KuGou);
    assert_eq!(custom_order[1], LyricsProvider::LrcLib);

    let enabled: HashSet<_> = [LyricsProvider::KuGou].into_iter().collect();
    assert_eq!(
        LyricsProvider::preferred_providers_for_fetch(&custom_order, &enabled, false, true),
        vec![LyricsProvider::YouTube, LyricsProvider::KuGou]
    );

    assert_eq!(
        parse_music_video_type(Some(MUSIC_VIDEO_TYPE_OMV)),
        MusicVideoType::Omv
    );
    assert_eq!(
        parse_music_video_type(Some(MUSIC_VIDEO_TYPE_LIVE)),
        MusicVideoType::Live
    );
    assert_eq!(parse_music_video_type(None), MusicVideoType::Unknown);
}

#[test]
fn all_public_dtos_round_trip_and_match_json_snapshot() {
    let mut song = sample_song("R93xV3v718s", "Test Song");
    song.explicitness = None; // verify Unknown (null) stays null, not false

    let album = AlbumItem {
        id: bid("MPREb_alb"),
        title: "Test Album".to_owned(),
        thumbnail: None,
        artists: vec![],
        year: Some("2026".to_owned()),
        playlist_id: Some(pid("OLAK5uy_1")),
        is_explicit: false,
        album_type: Some("Album".to_owned()),
        is_new: true,
        song_count: Some(1),
        duration_secs: Some(210),
        playtime_ms: Some(0),
        library_added_at: None,
        library_updated_at: None,
        is_downloaded: false,
    };
    let artist = ArtistItem {
        id: cid("UC0C-w0YjGpqDXGB8IHb662A"),
        title: "Artist".to_owned(),
        thumbnail: Some("t".to_owned()),
        subscribers: Some("10M".to_owned()),
        banner: None,
        description: None,
        monthly_listeners: Some("25M".to_owned()),
        view_count: None,
        radio_endpoint_params: None,
        is_subscribed: true,
        song_count: Some(50),
        playtime_ms: None,
        is_blocked: false,
        library_added_at: None,
        library_updated_at: None,
        channel_id: Some(cid("UC0C-w0YjGpqDXGB8IHb662A")),
    };
    let playlist = PlaylistItem {
        id: pid("VLPL123"),
        title: "My List".to_owned(),
        thumbnail: None,
        author: Some("Owner".to_owned()),
        song_count: Some("12".to_owned()),
        play_endpoint_params: None,
        radio_endpoint_params: None,
        is_editable: true,
        description: None,
        is_local: false,
        artwork_thumbnails: vec![],
        playtime_ms: None,
        library_added_at: None,
        library_updated_at: None,
        is_downloaded: false,
        custom_thumbnail: None,
        author_id: None,
        author_thumbnail: None,
        view_count: None,
        duration_text: None,
        subtitle: None,
    };
    let podcast = PodcastItem {
        id: bid("MPSP_show1"),
        title: "Show".to_owned(),
        thumbnail: None,
        author: Some("Host".to_owned()),
        episode_count: Some("42".to_owned()),
        channel_id: None,
        library_added_at: None,
        library_updated_at: None,
    };
    let episode = EpisodeItem {
        id: vid("ep001"),
        title: "Ep 1".to_owned(),
        thumbnail: None,
        author: None,
        publish_date_text: None,
        view_count_text: None,
        duration_secs: Some(600),
        description: None,
        podcast_id: Some(bid("MPSP_show1")),
        saved: true,
        playlist_set_video_id: None,
        library_added_at: None,
        library_updated_at: None,
        subtitle: None,
        duration_text: Some("10:00".to_owned()),
        resume: PlaybackResume {
            position_ms: Some(12_000),
            progress_percent: Some(2),
        },
        is_unavailable: false,
    };
    let browse = BrowseItem {
        id: bid("FEmusic_moods_and_genres"),
        title: "Moods".to_owned(),
        thumbnail: None,
        params: Some("ggMPOg1u".to_owned()),
        subtitle: None,
    };

    let account = AccountInfo {
        id: AccountId::new("||personal").unwrap(),
        name: "Personal".to_owned(),
        email: Some("user@example.invalid".to_owned()),
        channel_handle: Some("@music".to_owned()),
        thumbnail_url: None,
        page_id: None,
        is_selected: true,
    };

    let paged = Paged::with_cursors(
        vec![
            song.clone().into(),
            album.clone().into(),
            artist.clone().into(),
            playlist.clone().into(),
            podcast.clone().into(),
            episode.clone().into(),
            browse.into(),
        ],
        ContinuationOwnership::Account(account.id.clone()),
        vec![ContinuationToken::new("cont_1").unwrap()],
    );

    let json = serde_json::to_string_pretty(&paged).unwrap();
    let decoded: Paged<MediaItem> = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded, paged);

    // Other page/aggregate DTO round-trips.
    let home = HomePageData {
        chips: vec![Chip {
            title: "Relax".to_owned(),
            params: Some("p".to_owned()),
            browse_id: None,
        }],
        sections: vec![],
        continuation: None,
    };
    assert_eq!(
        serde_json::from_str::<HomePageData>(&serde_json::to_string(&home).unwrap()).unwrap(),
        home
    );

    let browse_page = BrowsePageData::default();
    assert_eq!(
        serde_json::from_str::<BrowsePageData>(&serde_json::to_string(&browse_page).unwrap())
            .unwrap(),
        browse_page
    );

    let album_page = AlbumPage {
        album,
        songs: vec![song.clone()],
        other_versions: vec![],
        artist_albums: vec![],
        description: Some("Desc".to_owned()),
    };
    assert_eq!(
        serde_json::from_str::<AlbumPage>(&serde_json::to_string(&album_page).unwrap()).unwrap(),
        album_page
    );

    let podcast_page = PodcastPage {
        podcast,
        episodes: vec![episode],
        description: None,
        saved: true,
        continuations: vec![],
    };
    assert_eq!(
        serde_json::from_str::<PodcastPage>(&serde_json::to_string(&podcast_page).unwrap())
            .unwrap(),
        podcast_page
    );

    let search_summary = SearchSummaryPage {
        summaries: vec![SearchSummary {
            title: "Top result".to_owned(),
            items: vec![artist.into()],
            is_top_result: true,
        }],
        online_search_failed: false,
    };
    assert_eq!(
        serde_json::from_str::<SearchSummaryPage>(&serde_json::to_string(&search_summary).unwrap())
            .unwrap(),
        search_summary
    );

    let search_results = SearchResultPage {
        items: vec![playlist.into()],
        continuation: Some("next".to_owned()),
        online_search_failed: false,
    };
    assert_eq!(
        serde_json::from_str::<SearchResultPage>(&serde_json::to_string(&search_results).unwrap())
            .unwrap(),
        search_results
    );

    let suggestions = SearchSuggestions {
        queries: vec!["lofi".to_owned()],
        recommended_items: vec![],
    };
    assert_eq!(
        serde_json::from_str::<SearchSuggestions>(&serde_json::to_string(&suggestions).unwrap())
            .unwrap(),
        suggestions
    );

    let user_pl = UserPlaylist {
        id: pid("LP1"),
        name: "Local".to_owned(),
        thumbnail_url: None,
        song_count: Some(0),
        author: None,
        is_auto_playlist: false,
    };
    assert_eq!(
        serde_json::from_str::<UserPlaylist>(&serde_json::to_string(&user_pl).unwrap()).unwrap(),
        user_pl
    );

    let radio_chips = select_radio_queue_chip(
        vec![
            RadioQueueChip {
                id: "c1".to_owned(),
                title: "All".to_owned(),
                playlist_id: pid("RDAMVM1"),
                params: None,
                is_selected: false,
            },
            RadioQueueChip {
                id: "c2".to_owned(),
                title: "Deep Cuts".to_owned(),
                playlist_id: pid("RDAMVM1"),
                params: Some("p".to_owned()),
                is_selected: false,
            },
        ],
        "c2",
    );
    let radio = RadioQueuePage {
        songs: vec![song],
        chips: radio_chips,
        continuation: None,
    };
    assert_eq!(
        serde_json::from_str::<RadioQueuePage>(&serde_json::to_string(&radio).unwrap()).unwrap(),
        radio
    );
    assert!(radio.chips[1].is_selected);

    let artist_page = ArtistPageResult {
        sections: HashMap::from([("Top songs".to_owned(), vec![])]),
        section_browse_ids: HashMap::from([(
            "Top songs".to_owned(),
            (Some("VLOLAK1".to_owned()), None),
        )]),
    };
    assert_eq!(
        serde_json::from_str::<ArtistPageResult>(&serde_json::to_string(&artist_page).unwrap())
            .unwrap(),
        artist_page
    );

    let mlx = MlxDocument {
        meta: MlxMeta {
            provider: Some("BetterLyrics".to_owned()),
            ..Default::default()
        },
        song: MlxSong {
            title: Some("Title".to_owned()),
            ..Default::default()
        },
        lines: vec![LyricsEntry {
            time_ms: 1000,
            text: "Hello".to_owned(),
            words: Some(vec![WordTimestamp {
                text: "Hello".to_owned(),
                start_time: 1.0,
                end_time: 1.5,
                has_trailing_space: false,
                is_background: false,
                is_line_timed: false,
            }]),
            agent: None,
            end_time_ms: Some(1500),
            is_background: false,
            translated_text: None,
            romanized_text: None,
            romanized_words: None,
            song_part: None,
            background_text: None,
            background_translated_text: None,
            translation_language: None,
            translation_mode: "Literal".to_owned(),
        }],
        ..Default::default()
    };
    assert_eq!(
        serde_json::from_str::<MlxDocument>(&serde_json::to_string(&mlx).unwrap()).unwrap(),
        mlx
    );
    assert_eq!(ArtistSource::Lastfm, ArtistSource::Lastfm);
    assert_eq!(SearchFilter::filter_available(true, true).len(), 6);

    insta::assert_json_snapshot!("paged_all_media_variants", paged);
}

proptest! {
    #[test]
    fn paged_append_without_dedupe_preserves_duplicates_and_order(
        ids_a in proptest::collection::vec("[A-Za-z0-9_-]{3,12}", 0..16),
        ids_b in proptest::collection::vec("[A-Za-z0-9_-]{3,12}", 0..16),
    ) {
        let mut page_a = Paged::complete(
            ids_a.iter().map(|s| sample_song(s, s).into()).collect(),
            ContinuationOwnership::Anonymous,
        );
        let page_b = Paged::complete(
            ids_b.iter().map(|s| sample_song(s, s).into()).collect(),
            ContinuationOwnership::Anonymous,
        );
        page_a.append_page(page_b, None::<fn(&MediaItem) -> &str>).unwrap();

        let expected: Vec<String> = ids_a.into_iter().chain(ids_b).collect();
        let actual: Vec<String> = page_a.items.iter().map(|i| i.id_str().to_owned()).collect();
        prop_assert_eq!(actual, expected);
    }

    #[test]
    fn start_position_parser_never_panics_or_returns_negative(raw in "[0-9hms:-]{0,30}") {
        let ms = parse_youtube_start_position_ms(&format!("https://youtu.be/R93xV3v718s?t={raw}"));
        prop_assert!(ms >= 0);
    }

    #[test]
    fn redaction_always_scrubs_random_tokens(
        secret in "[A-Za-z0-9_-]{8,32}",
    ) {
        let input = format!("GET https://music.youtube.com/player?pot={secret}&SAPISID={secret}");
        let scrubbed = redact_sensitive_text(&input);
        prop_assert!(!scrubbed.contains(&secret));
    }
}
