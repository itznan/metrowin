use metro_core::{
    AccountId, BrowseId, ChannelId, ContinuationOwnership, ContinuationToken, ErrorCategory,
    MediaItem, MetroError, PageCompletion, Paged, PlaylistId, PlaylistItem, PlaylistOccurrenceId,
    SearchFilter, SecretString, SongItem, VideoId, redact_sensitive_text,
};
use metro_yt::parsers::audience::{
    monthly_audience_text, parse_audience_count, parse_monthly_listener_count,
    parse_subscriber_count,
};
use metro_yt::parsers::browse::parse_playlist_sections;
use metro_yt::parsers::item::parse_item;
use metro_yt::{
    AuthCredentials, HttpTransportConfig, InnerTubeClient, InnerTubeEndpoints, YouTubeLocale,
};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::fmt::MakeWriter;
use url::Url;
use wiremock::matchers::{header_exists, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn metrolist_resource(rel: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../../metrolist/shared/src")
        .join(rel)
}

fn load_json(rel: &str) -> Value {
    let p = metrolist_resource(rel);
    let raw = fs::read_to_string(&p)
        .unwrap_or_else(|e| panic!("failed to read fixture {}: {e}", p.display()));
    serde_json::from_str(&raw)
        .unwrap_or_else(|e| panic!("failed to parse fixture {}: {e}", p.display()))
}

fn make_wiremock_client(music: &MockServer, www: &MockServer) -> InnerTubeClient {
    let music_url = Url::parse(&format!("{}/youtubei/v1/", music.uri())).expect("valid music uri");
    let www_url = Url::parse(&format!("{}/youtubei/v1/", www.uri())).expect("valid www uri");
    let cfg = HttpTransportConfig {
        connect_timeout: Duration::from_secs(5),
        request_timeout: Duration::from_secs(5),
        endpoints: InnerTubeEndpoints::custom(music_url, www_url).expect("valid custom endpoints"),
    };
    InnerTubeClient::new(cfg, YouTubeLocale::default()).expect("client builds cleanly")
}

#[derive(Clone, Default)]
struct LogSink {
    buf: Arc<Mutex<Vec<u8>>>,
}

impl LogSink {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.buf.lock().expect("log lock")).into_owned()
    }
}

struct LogWriter(Arc<Mutex<Vec<u8>>>);

impl Write for LogWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("log lock").extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for LogSink {
    type Writer = LogWriter;

    fn make_writer(&'a self) -> Self::Writer {
        LogWriter(Arc::clone(&self.buf))
    }
}

#[test]
fn artist_counts_all_27_locales_and_uncertain_header() {
    let cases = [
        ("en-US", "59.3M", "240M"),
        ("de-DE", "59,3\u{00a0}Mio.", "240\u{00a0}Mio."),
        ("fr-FR", "59,3\u{00a0}M", "240\u{00a0}M"),
        ("es-ES", "59,3\u{00a0}M", "240\u{00a0}M"),
        ("pt-BR-BR", "59,3\u{00a0}mi", "240\u{00a0}mi"),
        ("it-IT", "59,3\u{00a0}Mln", "240\u{00a0}Mln"),
        ("nl-NL", "59,3\u{00a0}mln.", "240\u{00a0}mln."),
        ("pl-PL", "59,3\u{00a0}mln", "240\u{00a0}mln"),
        ("cs-CZ", "59,3\u{00a0}mil.", "240\u{00a0}mil."),
        ("ru-RU", "59,3\u{00a0}млн", "240\u{00a0}млн"),
        ("uk-UA", "59,3\u{00a0}млн", "240\u{00a0}млн"),
        ("tr-TR", "59,3\u{00a0}Mn", "240\u{00a0}Mn"),
        ("ar-EG", "59.3\u{00a0}مليون", "240\u{00a0}مليون"),
        ("fa-US", "59.3\u{00a0}میلیون", "240\u{00a0}میلیون"),
        ("iw-IL", "59.3M", "240M"),
        ("he-IL", "59.3M", "240M"),
        ("hi-IN", "5.93\u{00a0}क॰", "24\u{00a0}क॰"),
        ("bn-BD", "5.93\u{00a0}কো", "24\u{00a0}কো"),
        ("th-TH", "59.3 ล้าน", "240 ล้าน"),
        ("vi-VN", "59,3\u{00a0}Tr", "240\u{00a0}Tr"),
        ("id-ID", "59,3\u{00a0}jt", "240\u{00a0}jt"),
        ("ja-JP", "5930万", "2.4億"),
        ("ko-KR", "5930만", "2.4억"),
        ("zh-CN-SG", "5930万", "2.4亿"),
        ("zh-TW-TW", "5930萬", "2.4億"),
        ("hu-HU", "59,3\u{00a0}M", "240\u{00a0}M"),
        ("fi-FI", "59,3\u{00a0}milj.", "240\u{00a0}milj."),
    ];

    for (locale, expected_sub, expected_monthly) in cases {
        let doc = load_json(&format!(
            "jvmSharedTest/resources/youtube/artist-counts/{locale}.json"
        ));
        let header = &doc["header"]["musicImmersiveHeaderRenderer"];

        let parsed_sub = parse_subscriber_count(header)
            .unwrap_or_else(|| panic!("missing subscriber count for {locale}"));
        assert_eq!(parsed_sub, expected_sub, "locale {locale}");
        let labeled_sub = parse_audience_count(Some(&parsed_sub))
            .expect("audience count")
            .with_label("subscribers");
        assert_eq!(
            labeled_sub,
            format!("{expected_sub} subscribers"),
            "locale {locale}"
        );

        let mut long_only = doc.clone();
        long_only["header"]["musicImmersiveHeaderRenderer"]["subscriptionButton"]["subscribeButtonRenderer"]
            .as_object_mut()
            .expect("sub btn obj")
            .remove("subscriberCountText");
        let parsed_long =
            parse_subscriber_count(&long_only["header"]["musicImmersiveHeaderRenderer"])
                .unwrap_or_else(|| panic!("missing long subscriber count for {locale}"));
        assert_eq!(
            parsed_long, expected_sub,
            "longSubscriberCountText for {locale}"
        );

        let monthly = parse_monthly_listener_count(header)
            .unwrap_or_else(|| panic!("missing monthly listener count for {locale}"));
        assert_eq!(monthly, expected_monthly, "monthly for {locale}");
        assert_eq!(
            monthly_audience_text(Some(&monthly), "monthly audience").as_deref(),
            Some(format!("{expected_monthly} monthly audience").as_str()),
            "monthly label for {locale}"
        );
    }

    let uncertain = json!({
        "subscriptionButton": {
            "subscribeButtonRenderer": {
                "subscriberCountText": { "runs": [{"text": "جمهور "}, {"text": "٢٫٤ "}, {"text": "وحدة"}] }
            }
        },
        "monthlyListenerCount": { "runs": [{"text": "月間 "}, {"text": "12 "}, {"text": "未知"}] }
    });
    let subs = parse_subscriber_count(&uncertain).expect("uncertain subs");
    assert_eq!(subs, "جمهور ٢٫٤ وحدة");
    assert!(
        !parse_audience_count(Some(&subs))
            .expect("parsed")
            .is_count_only
    );
    let m = parse_monthly_listener_count(&uncertain).expect("uncertain monthly");
    assert_eq!(m, "月間 12 未知");
    assert_eq!(
        monthly_audience_text(Some(&m), "monthly audience").as_deref(),
        Some("月間 12 未知")
    );
}

#[test]
fn playlist_headers_all_fixtures_and_cases() {
    let parse_pl = |doc: &Value| -> PlaylistItem {
        let pl_id = PlaylistId::new("PLtest").expect("valid pl");
        parse_playlist_sections(doc, &pl_id)
            .expect("playlist parsed")
            .0
    };

    let user = parse_pl(&load_json(
        "desktopTest/resources/youtube/playlist-header-user.json",
    ));
    assert_eq!(user.title, "WOOF");
    assert_eq!(user.author.as_deref(), Some("Hann"));
    assert_eq!(
        user.author_id.as_ref().map(|c| c.as_str()),
        Some("UCOdhZ1tDraXdiU3Y6HskbhQ")
    );
    assert!(
        user.author_thumbnail
            .as_deref()
            .is_some_and(|u| u.starts_with("https://yt3.ggpht.com/"))
    );
    assert_eq!(user.view_count.as_deref(), Some("140 views"));
    assert_eq!(user.song_count.as_deref(), Some("16 tracks"));
    assert_eq!(user.duration_text.as_deref(), Some("57 minutes"));
    assert!(user.thumbnail.is_some());
    assert!(!user.is_editable);

    let curated = parse_pl(&load_json(
        "desktopTest/resources/youtube/playlist-header-curated.json",
    ));
    assert_eq!(curated.author.as_deref(), Some("YouTube Music"));
    assert!(curated.author_id.is_none());
    assert!(curated.author_thumbnail.is_none());
    assert!(curated.view_count.is_none());
    assert_eq!(curated.song_count.as_deref(), Some("265 songs"));
    assert_eq!(curated.duration_text.as_deref(), Some("7+ hours"));
    assert_eq!(
        curated.description.as_deref(),
        Some("Throw it back to the essentials throughout the decades.")
    );

    let large = parse_pl(&load_json(
        "desktopTest/resources/youtube/playlist-header-large.json",
    ));
    assert_eq!(large.author.as_deref(), Some("Redlist - Music Charts"));
    assert_eq!(
        large.author_id.as_ref().map(|c| c.as_str()),
        Some("UCo7i93EtJhQub3SDKrtIAPA")
    );
    assert_eq!(large.view_count.as_deref(), Some("396K views"));
    assert_eq!(large.song_count.as_deref(), Some("500 tracks"));
    assert_eq!(large.duration_text.as_deref(), Some("34+ hours"));

    let album_doc = load_json("desktopTest/resources/youtube/playlist-header-album.json");
    let inner_header = &album_doc["contents"]["twoColumnBrowseResultsRenderer"]["tabs"][0]["tabRenderer"]
        ["content"]["sectionListRenderer"]["contents"][0]["musicResponsiveHeaderRenderer"];
    for wrapper in [
        json!({"header": {"musicResponsiveHeaderRenderer": inner_header}}),
        json!({"header": {"musicEditablePlaylistDetailHeaderRenderer": {"header": {"musicResponsiveHeaderRenderer": inner_header}}}}),
    ] {
        let pl = parse_pl(&wrapper);
        assert_eq!(pl.author.as_deref(), Some("Fat Dog"));
        assert_eq!(
            pl.author_id.as_ref().map(|c| c.as_str()),
            Some("UCZD6H27aZwvim4h72mbGVMg")
        );
        assert!(pl.author_thumbnail.is_some());
        assert_eq!(pl.song_count.as_deref(), Some("9 songs"));
        assert_eq!(pl.duration_text.as_deref(), Some("33 minutes"));
    }

    let legacy = parse_pl(&json!({
        "header": {"musicDetailHeaderRenderer": {
            "title": {"simpleText": "Public playlist"},
            "thumbnail": {"croppedSquareThumbnailRenderer": {"thumbnail": {"thumbnails": [{"url": "https://example.com/cover"}]}}},
            "subtitle": {"runs": [
                {"text": "Playlist"},
                {"text": " • "},
                {"text": "Creator 123", "navigationEndpoint": {"browseEndpoint": {"browseId": "UCcreator"}}},
                {"text": " • "},
                {"text": "2026"}
            ]},
            "secondSubtitle": {"simpleText": "38 tys. wyświetleń • 35 utworów • 1 godzina, 41 minut"},
            "description": {"runs": [{"text": "Description"}]}
        }}
    }));
    assert_eq!(legacy.author.as_deref(), Some("Creator 123"));
    assert_eq!(
        legacy.author_id.as_ref().map(|c| c.as_str()),
        Some("UCcreator")
    );
    assert_eq!(legacy.view_count.as_deref(), Some("38 tys. wyświetleń"));
    assert_eq!(legacy.song_count.as_deref(), Some("35 utworów"));
    assert_eq!(legacy.duration_text.as_deref(), Some("1 godzina, 41 minut"));
    assert_eq!(
        legacy.thumbnail.as_deref(),
        Some("https://example.com/cover")
    );
    assert_eq!(legacy.description.as_deref(), Some("Description"));

    let repeated = parse_pl(&json!({
        "header": {"musicDetailHeaderRenderer": {
            "title": {"simpleText": "Public playlist"},
            "subtitle": {"simpleText": "Playlist • Creator 123 • 2026"},
            "secondSubtitle": {"simpleText": "Creator 123 • 35 songs • 41 minutes"}
        }}
    }));
    assert_eq!(repeated.author.as_deref(), Some("Creator 123"));
    assert!(repeated.view_count.is_none());
    assert_eq!(repeated.song_count.as_deref(), Some("35 songs"));
    assert_eq!(repeated.duration_text.as_deref(), Some("41 minutes"));

    let own = parse_pl(&json!({
        "header": {"musicEditablePlaylistDetailHeaderRenderer": {
            "header": {"musicDetailHeaderRenderer": {
                "title": {"simpleText": "Own playlist"},
                "subtitle": {"simpleText": "You"},
                "secondSubtitle": {"simpleText": "2 songs"}
            }}
        }}
    }));
    assert!(own.is_editable);
    assert_eq!(own.author.as_deref(), Some("You"));
    assert_eq!(own.song_count.as_deref(), Some("2 songs"));
    assert!(own.duration_text.is_none());

    let microformat = parse_pl(&json!({
        "microformat": {"microformatDataRenderer": {
            "title": "Fallback title",
            "description": "Description",
            "thumbnail": {"thumbnails": [{"url": "https://example.com/cover"}]}
        }}
    }));
    assert_eq!(microformat.title, "Fallback title");
    assert_eq!(microformat.description.as_deref(), Some("Description"));
    assert_eq!(
        microformat.thumbnail.as_deref(),
        Some("https://example.com/cover")
    );
}

#[test]
fn unavailable_playlist_fixtures_and_null_survival() {
    for fixture_name in [
        "unavailable-playlist.json",
        "unavailable-playlist-continuation.json",
    ] {
        let doc = load_json(&format!("desktopTest/resources/youtube/{fixture_name}"));
        let rows = doc["contents"][0]["musicPlaylistShelfRenderer"]["contents"]
            .as_array()
            .expect("rows array");
        let songs: Vec<SongItem> = rows
            .iter()
            .map(|r| match parse_item(r).expect("parsed item") {
                MediaItem::Song(s) => *s,
                other => panic!("expected song, got {other:?}"),
            })
            .collect();
        assert_eq!(songs.len(), 2, "{fixture_name}");
        assert!(songs.iter().all(|s| !s.is_unavailable), "{fixture_name}");
        assert!(songs[0].duration_secs.is_some());

        for (song, row) in songs.iter().zip(rows.iter()) {
            let pid = &row["musicResponsiveListItemRenderer"]["playlistItemData"];
            assert_eq!(pid["videoId"].as_str(), Some(song.id.as_str()));
            assert_eq!(
                pid["playlistSetVideoId"].as_str(),
                song.occurrence.set_video_id.as_ref().map(|o| o.as_str())
            );
        }
    }

    let first_doc = load_json("desktopTest/resources/youtube/unavailable-playlist.json");
    let captured = &first_doc["contents"][0]["musicPlaylistShelfRenderer"]["contents"][0]["musicResponsiveListItemRenderer"];

    let mut null_fields = captured.as_object().expect("obj").clone();
    for k in [
        "thumbnail",
        "flexColumns",
        "fixedColumns",
        "overlay",
        "navigationEndpoint",
        "onTap",
    ] {
        null_fields.insert(k.to_owned(), Value::Null);
    }
    let wrapped = json!({"musicResponsiveListItemRenderer": Value::Object(null_fields)});
    let MediaItem::Song(song) = parse_item(&wrapped).expect("survives null metadata") else {
        panic!("expected song");
    };
    assert!(song.is_unavailable);
    assert_eq!(song.id.as_str(), "cJaGsk3e5ME");
    assert_eq!(
        song.occurrence.set_video_id.as_ref().map(|o| o.as_str()),
        Some("6128676B35F5529F")
    );
    assert!(song.artists.is_empty());
    assert!(song.thumbnail.is_none());
    assert!(song.duration_secs.is_none());

    let mut grey_menu_radio = captured.as_object().expect("obj").clone();
    grey_menu_radio.remove("fixedColumns");
    grey_menu_radio.insert(
        "menu".to_owned(),
        json!({"navigationEndpoint": {"watchEndpoint": {"videoId": "radio"}}}),
    );
    let MediaItem::Song(grey_menu_song) =
        parse_item(&json!({"musicResponsiveListItemRenderer": Value::Object(grey_menu_radio)}))
            .expect("grey menu song")
    else {
        panic!("expected song");
    };
    assert!(grey_menu_song.is_unavailable);
    assert!(grey_menu_song.thumbnail.is_some());
    assert_eq!(
        grey_menu_song
            .occurrence
            .set_video_id
            .as_ref()
            .map(|o| o.as_str()),
        Some("6128676B35F5529F")
    );
}

#[tokio::test]
async fn greyed_album_wiremock_falls_back_to_browse_shelf() {
    let music = MockServer::start().await;
    let www = MockServer::start().await;
    let album_json = load_json("desktopTest/resources/youtube/greyed-album.json");

    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse"))
        .respond_with(move |req: &wiremock::Request| {
            let body: Value = serde_json::from_slice(&req.body).unwrap_or_default();
            if body.get("browseId").and_then(Value::as_str) == Some("MPREb_W5dnW0IWbjr") {
                ResponseTemplate::new(200).set_body_json(&album_json)
            } else {
                ResponseTemplate::new(200).set_body_json(json!({
                    "header": {"musicResponsiveHeaderRenderer": {"title": {"runs": [{"text": "Empty"}]}}},
                    "contents": {}
                }))
            }
        })
        .mount(&music)
        .await;

    let client = make_wiremock_client(&music, &www);
    let album_id = BrowseId::new("MPREb_W5dnW0IWbjr").expect("valid album id");
    let page = client
        .get_album(&album_id, true, &CancellationToken::new())
        .await
        .expect("greyed album resolves via browse shelf");

    assert_eq!(page.songs.len(), 10);
    assert!(page.songs.iter().none_or_all_playable());
    let track_nums: Vec<Option<i32>> = page.songs.iter().map(|s| s.track_number).collect();
    assert_eq!(track_nums, (1..=10).map(Some).collect::<Vec<_>>());
    assert!(page.songs.iter().all(|s| {
        !s.artists.is_empty() && s.album.as_ref().and_then(|a| a.id.as_ref()) == Some(&album_id)
    }));
}

trait SongPlayableCheck {
    fn none_or_all_playable(&mut self) -> bool;
}
impl<'a, I: Iterator<Item = &'a SongItem>> SongPlayableCheck for I {
    fn none_or_all_playable(&mut self) -> bool {
        self.all(|s| !s.is_unavailable)
    }
}

#[tokio::test]
async fn home_feed_filters_desktop_library_sections_and_dedupes() {
    let music = MockServer::start().await;
    let www = MockServer::start().await;
    let home_fixture = json!({
        "responseContext": {"visitorData": "Cgtabcdef_visitor"},
        "contents": {
            "singleColumnBrowseResultsRenderer": {
                "tabs": [{
                    "tabRenderer": {
                        "content": {
                            "sectionListRenderer": {
                                "header": {
                                    "chipCloudRenderer": {
                                        "chips": [{
                                            "chipCloudChipRenderer": {
                                                "text": {"runs": [{"text": "Relax"}]},
                                                "navigationEndpoint": {"browseEndpoint": {"browseId": "FEmusic_moods_and_genres", "params": "chip_param"}}
                                            }
                                        }]
                                    }
                                },
                                "contents": [
                                    {
                                        "musicCarouselShelfRenderer": {
                                            "header": {"musicCarouselShelfBasicHeaderRenderer": {
                                                "title": {"runs": [{"text": "Quick picks"}]},
                                                "moreContentButton": {"buttonRenderer": {"navigationEndpoint": {"browseEndpoint": {"browseId": "FEmusic_new_releases"}}}}
                                            }},
                                            "contents": [
                                                {
                                                    "musicResponsiveListItemRenderer": {
                                                        "flexColumns": [
                                                            {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": "Song One", "navigationEndpoint": {"watchEndpoint": {"videoId": "song_000001"}}}]}}},
                                                            {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": "Artist A"}]}}}
                                                        ],
                                                        "playlistItemData": {"videoId": "song_000001"}
                                                    }
                                                },
                                                {
                                                    "musicResponsiveListItemRenderer": {
                                                        "flexColumns": [
                                                            {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": "Song One Dup", "navigationEndpoint": {"watchEndpoint": {"videoId": "song_000001"}}}]}}},
                                                            {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": "Artist A"}]}}}
                                                        ],
                                                        "playlistItemData": {"videoId": "song_000001"}
                                                    }
                                                }
                                            ]
                                        }
                                    },
                                    {
                                        "musicCarouselShelfRenderer": {
                                            "header": {"musicCarouselShelfBasicHeaderRenderer": {
                                                "title": {"runs": [{"text": "Your library"}]},
                                                "moreContentButton": {"buttonRenderer": {"navigationEndpoint": {"browseEndpoint": {"browseId": "FEmusic_library_landing"}}}}
                                            }},
                                            "contents": [{
                                                "musicTwoRowItemRenderer": {
                                                    "title": {"runs": [{"text": "Liked Music"}]},
                                                    "navigationEndpoint": {"browseEndpoint": {"browseId": "VLLM"}}
                                                }
                                            }]
                                        }
                                    },
                                    {
                                        "musicCarouselShelfRenderer": {
                                            "header": {"musicCarouselShelfBasicHeaderRenderer": {
                                                "title": {"runs": [{"text": "User playlists"}]}
                                            }},
                                            "contents": [{
                                                "musicTwoRowItemRenderer": {
                                                    "title": {"runs": [{"text": "My Jam"}]},
                                                    "navigationEndpoint": {"browseEndpoint": {"browseId": "VLPL_USER_OWN"}}
                                                }
                                            }]
                                        }
                                    }
                                ],
                                "continuations": [{"nextContinuationData": {"continuation": "home_cont_2"}}]
                            }
                        }
                    }
                }]
            }
        }
    });

    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse"))
        .respond_with(ResponseTemplate::new(200).set_body_json(&home_fixture))
        .mount(&music)
        .await;

    let client = make_wiremock_client(&music, &www);
    let mut user_playlists = HashSet::new();
    user_playlists.insert("PL_USER_OWN".to_owned());

    let home = client
        .fetch_home_page(None, Some(&user_playlists), &CancellationToken::new())
        .await
        .expect("home ok");

    assert_eq!(home.chips.len(), 1);
    assert_eq!(home.chips[0].title, "Relax");
    assert_eq!(home.continuation.as_deref(), Some("home_cont_2"));
    assert_eq!(home.sections.len(), 1);
    assert_eq!(home.sections[0].title, "Quick picks");
    assert_eq!(home.sections[0].items.len(), 1);

    let unfiltered = client
        .fetch_home_page(None, None, &CancellationToken::new())
        .await
        .expect("unfiltered home ok");
    assert_eq!(unfiltered.sections.len(), 3);
}

#[tokio::test]
async fn signed_in_headers_gfeedback_logged_out_and_account_list() {
    let music = MockServer::start().await;
    let www = MockServer::start().await;

    let acc_menu_ok = json!({
        "actions": [{
            "openPopupAction": {
                "popup": {
                    "multiPageMenuRenderer": {
                        "header": {
                            "activeAccountHeaderRenderer": {
                                "accountName": {"runs": [{"text": "Alice Music"}]},
                                "email": {"runs": [{"text": "alice@example.com"}]},
                                "channelHandle": {"runs": [{"text": "@alice"}]},
                                "accountPhoto": {"thumbnails": [{"url": "https://yt3.ggpht.com/alice"}]}
                            }
                        }
                    }
                }
            }
        }]
    });

    let acc_menu_logged_out = json!({
        "responseContext": {
            "serviceTrackingParams": [{
                "service": "GFEEDBACK",
                "params": [{"key": "logged_in", "value": "0"}]
            }]
        }
    });

    let www_accounts_ok = json!({
        "contents": [{
            "accountSectionListRenderer": {
                "contents": [{
                    "accountItemSectionRenderer": {
                        "contents": [
                            {
                                "accountItem": {
                                    "accountName": {"runs": [{"text": "Alice Music"}]},
                                    "accountByline": {"runs": [{"text": "alice@example.com"}]},
                                    "channelHandle": {"runs": [{"text": "@alice"}]},
                                    "isSelected": true,
                                    "serviceEndpoint": {
                                        "selectActiveIdentityEndpoint": {
                                            "supportedTokens": [
                                                {"pageIdToken": {"pageId": "1001"}},
                                                {"datasyncIdToken": {"datasyncIdToken": "sync_abc||extra"}}
                                            ]
                                        }
                                    }
                                }
                            },
                            {
                                "accountItem": {
                                    "accountName": {"runs": [{"text": "Alice Duplicate"}]},
                                    "serviceEndpoint": {
                                        "selectActiveIdentityEndpoint": {
                                            "supportedTokens": [{"pageIdToken": {"pageId": "1001"}}]
                                        }
                                    }
                                }
                            },
                            {
                                "accountItemRenderer": {
                                    "accountName": {"runs": [{"text": "Brand Channel"}]},
                                    "isSelected": false,
                                    "serviceEndpoint": {
                                        "selectActiveIdentityEndpoint": {
                                            "supportedTokens": [{"pageIdToken": {"pageId": "2002"}}]
                                        }
                                    }
                                }
                            }
                        ]
                    }
                }]
            }
        }]
    });

    Mock::given(method("POST"))
        .and(path("/youtubei/v1/account/account_menu"))
        .and(header_exists("authorization"))
        .and(header_exists("x-goog-visitor-id"))
        .respond_with(ResponseTemplate::new(200).set_body_json(&acc_menu_ok))
        .up_to_n_times(1)
        .mount(&music)
        .await;

    Mock::given(method("POST"))
        .and(path("/youtubei/v1/account/account_menu"))
        .respond_with(ResponseTemplate::new(200).set_body_json(&acc_menu_logged_out))
        .mount(&music)
        .await;

    Mock::given(method("POST"))
        .and(path("/youtubei/v1/account/accounts_list"))
        .respond_with(ResponseTemplate::new(200).set_body_json(&www_accounts_ok))
        .mount(&www)
        .await;

    let client = make_wiremock_client(&music, &www);
    let creds = AuthCredentials::new(
        "Cookie: SAPISID=top_secret_sap; PREF=f1; ",
        Some("vis_secret_1"),
        Some("sync_abc||tail"),
        Some("auth2"),
    )
    .expect("valid creds");
    assert_eq!(creds.auth_user, "2");
    assert_eq!(
        creds.data_sync_id.as_ref().map(SecretString::expose),
        Some("sync_abc")
    );
    client.replace_session(Some(creds), None, true).await;

    let info = client
        .fetch_account_info(&CancellationToken::new())
        .await
        .expect("first account_menu succeeds");
    assert_eq!(info.name, "Alice Music");
    assert_eq!(info.channel_handle.as_deref(), Some("@alice"));

    let accounts = client
        .fetch_accounts(&CancellationToken::new())
        .await
        .expect("www host accounts_list succeeds");
    assert_eq!(accounts.len(), 2);
    assert_eq!(accounts[0].page_id.as_deref(), Some("1001"));
    assert_eq!(accounts[1].name, "Brand Channel");

    // Verify wire headers sent on music request
    let received = music.received_requests().await.expect("reqs");
    let auth_hdr = received[0]
        .headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .expect("auth header");
    assert!(auth_hdr.starts_with("SAPISIDHASH "));
    assert_eq!(
        received[0]
            .headers
            .get("x-goog-authuser")
            .and_then(|v| v.to_str().ok()),
        Some("2")
    );

    // Second account_menu sees GFEEDBACK.logged_in == "0" and invalidates session
    let err = client
        .fetch_account_info(&CancellationToken::new())
        .await
        .expect_err("logged_in=0 rejects session");
    assert_eq!(err.category(), ErrorCategory::AuthExpired);
    assert!(!client.snapshot().await.has_sap_cookie_auth());
}

#[tokio::test]
async fn stale_inflight_response_and_account_switch_rejection() {
    let music = MockServer::start().await;
    let www = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(120))
                .set_body_json(json!({"contents": {}})),
        )
        .mount(&music)
        .await;

    let client = make_wiremock_client(&music, &www);
    let creds_a = AuthCredentials::new("SAPISID=acc_a", None, Some("sync_a"), None).expect("a");
    let snap_a = client.replace_session(Some(creds_a), None, true).await;

    let client_task = &client;
    let cancel = CancellationToken::new();
    let req_fut = client_task.fetch_home_page(None, None, &cancel);
    let switch_fut = async {
        tokio::time::sleep(Duration::from_millis(25)).await;
        let creds_b = AuthCredentials::new("SAPISID=acc_b", None, Some("sync_b"), None).expect("b");
        client_task.replace_session(Some(creds_b), None, true).await
    };

    let (req_res, snap_b) = tokio::join!(req_fut, switch_fut);
    let err = req_res.expect_err("in-flight request from old generation must be rejected");
    assert_eq!(err.category(), ErrorCategory::AuthExpired);

    let current = client.snapshot().await;
    assert_eq!(current.generation, snap_b.generation);
    assert_ne!(snap_a.generation, snap_b.generation);
    assert!(current.has_sap_cookie_auth());

    // Continuation Paged ownership mismatch check
    let mut old_page = Paged::<SongItem>::with_cursors(
        Vec::new(),
        ContinuationOwnership::Account(AccountId::new("session-1").expect("id")),
        vec![ContinuationToken::new("tok_stale").expect("tok")],
    );
    let pl_id = PlaylistId::new("PLtest").expect("pl");
    let cont_err = client
        .continue_playlist_page(&mut old_page, &pl_id, &cancel)
        .await
        .expect_err("stale paged continuation must fail");
    assert_eq!(cont_err.category(), ErrorCategory::AuthExpired);
}

#[tokio::test]
async fn playlist_pagination_occurrences_retries_and_failed_partial_resume() {
    let music = MockServer::start().await;
    let www = MockServer::start().await;

    let page1_row = |vid: &str, set_id: &str| {
        json!({
            "musicResponsiveListItemRenderer": {
                "flexColumns": [
                    {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": "Duplicate Song"}]}}},
                    {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": "Artist X"}]}}}
                ],
                "fixedColumns": [
                    {"musicResponsiveListItemFixedColumnRenderer": {"text": {"runs": [{"text": "3:10"}]}}}
                ],
                "playlistItemData": {"videoId": vid, "playlistSetVideoId": set_id}
            }
        })
    };

    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse"))
        .respond_with(|req: &wiremock::Request| {
            let body: Value = serde_json::from_slice(&req.body).unwrap_or_default();
            if body.get("browseId").is_some() {
                ResponseTemplate::new(200).set_body_json(json!({
                    "header": {"musicDetailHeaderRenderer": {"title": {"simpleText": "Dup List"}}},
                    "contents": {
                        "singleColumnBrowseResultsRenderer": {
                            "tabs": [{
                                "tabRenderer": {
                                    "content": {
                                        "sectionListRenderer": {
                                            "contents": [{
                                                "musicPlaylistShelfRenderer": {
                                                    "contents": [
                                                        {
                                                            "musicResponsiveListItemRenderer": {
                                                                "flexColumns": [
                                                                    {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": "Dup Song"}]}}},
                                                                    {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": "Artist"}]}}}
                                                                ],
                                                                "playlistItemData": {"videoId": "vid_dup_1", "playlistSetVideoId": "set_A"}
                                                            }
                                                        }
                                                    ],
                                                    "continuations": [{"nextContinuationData": {"continuation": "pl_cont_2"}}]
                                                }
                                            }]
                                        }
                                    }
                                }
                            }]
                        }
                    }
                }))
            } else {
                ResponseTemplate::new(200)
            }
        })
        .up_to_n_times(1)
        .mount(&music)
        .await;

    // First continuation calls fail with 429 Retry-After: 0 (so retry completes within ms) -> triggers FailedPartial!
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse"))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "0"))
        .up_to_n_times(2)
        .mount(&music)
        .await;

    // Subsequent continuation succeeds with same VideoId but distinct setVideoId ("set_B")
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "continuationContents": {
                "musicPlaylistShelfContinuation": {
                    "contents": [page1_row("vid_dup_1", "set_B")]
                }
            }
        })))
        .mount(&music)
        .await;

    let client = make_wiremock_client(&music, &www);
    let pl_id = PlaylistId::new("PL_DUP_TEST").expect("pl id");
    let cancel = CancellationToken::new();

    let (header, mut page) = client
        .get_playlist_page(&pl_id, &cancel)
        .await
        .expect("page 1 loads");
    assert_eq!(header.title, "Dup List");
    assert_eq!(page.items.len(), 1);
    assert!(page.has_more());

    let err = client
        .continue_playlist_page(&mut page, &pl_id, &cancel)
        .await
        .expect_err("429 records FailedPartial");
    assert_eq!(err.category(), ErrorCategory::RateLimited);
    assert!(matches!(
        page.completion,
        PageCompletion::FailedPartial {
            retryable: true,
            ..
        }
    ));
    assert_eq!(
        page.items.len(),
        1,
        "existing items preserved on partial failure"
    );

    let more = client
        .continue_playlist_page(&mut page, &pl_id, &cancel)
        .await
        .expect("resumed continuation succeeds");
    assert!(!more);
    assert_eq!(page.completion, PageCompletion::Complete);
    assert_eq!(
        page.items.len(),
        2,
        "duplicate VideoId with unique setVideoId preserved"
    );
    assert_eq!(page.items[0].id.as_str(), "vid_dup_1");
    assert_eq!(page.items[1].id.as_str(), "vid_dup_1");
    assert_eq!(
        page.items[0]
            .occurrence
            .set_video_id
            .as_ref()
            .map(|o| o.as_str()),
        Some("set_A")
    );
    assert_eq!(
        page.items[1]
            .occurrence
            .set_video_id
            .as_ref()
            .map(|o| o.as_str()),
        Some("set_B")
    );
}

#[tokio::test]
async fn mutations_single_attempt_no_retry_and_redirect_and_size_caps() {
    let music = MockServer::start().await;
    let www = MockServer::start().await;
    let forbidden_target = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/youtubei/v1/playlist/create"))
        .respond_with(ResponseTemplate::new(503))
        .expect(1)
        .mount(&music)
        .await;

    Mock::given(method("POST"))
        .and(path("/youtubei/v1/like/like"))
        .respond_with(ResponseTemplate::new(502))
        .expect(1)
        .mount(&music)
        .await;

    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse/edit_playlist"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "status": "STATUS_SUCCEEDED",
            "playlistEditResults": [{"playlistEditVideoAddedResultData": {"setVideoId": "SET_NEW_1"}}]
        })))
        .expect(1)
        .mount(&music)
        .await;

    Mock::given(method("POST"))
        .and(path("/youtubei/v1/search"))
        .respond_with(ResponseTemplate::new(302).insert_header("Location", forbidden_target.uri()))
        .mount(&music)
        .await;

    let oversized = "x".repeat(metro_yt::SMALL_RESPONSE_LIMIT + 1024);
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/music/get_search_suggestions"))
        .respond_with(ResponseTemplate::new(200).set_body_string(oversized))
        .mount(&music)
        .await;

    let client = make_wiremock_client(&music, &www);
    let creds = AuthCredentials::new("SAPISID=secret_cookie_val", None, None, None).expect("creds");
    client.replace_session(Some(creds), None, true).await;
    let cancel = CancellationToken::new();

    let create_err = client
        .create_playlist("My Playlist", &[], &cancel)
        .await
        .expect_err("503 on create must fail on single attempt");
    assert!(matches!(
        create_err,
        MetroError::Transport {
            retryable: true,
            ..
        }
    ));

    let like_err = client
        .like_video(&VideoId::new("abc12345").expect("v"), Some(true), &cancel)
        .await
        .expect_err("502 on like must fail on single attempt");
    assert!(matches!(
        like_err,
        MetroError::Transport {
            retryable: true,
            ..
        }
    ));

    let added = client
        .add_to_playlist(
            &PlaylistId::new("PL123").expect("pl"),
            &VideoId::new("abc12345").expect("v"),
            &cancel,
        )
        .await
        .expect("edit succeeded");
    assert_eq!(
        added,
        Some(PlaylistOccurrenceId::new("SET_NEW_1").expect("set"))
    );

    // Redirect is blocked cleanly without calling forbidden_target
    let redir_err = client
        .search_summary("hello", false, &cancel)
        .await
        .expect_err("redirect must be rejected");
    assert!(matches!(
        redir_err,
        MetroError::Transport {
            retryable: false,
            ..
        }
    ));
    assert!(
        forbidden_target
            .received_requests()
            .await
            .expect("reqs")
            .is_empty()
    );

    // Oversized body over SMALL_RESPONSE_LIMIT rejected cleanly
    let size_err = client
        .search_suggestions("test", false, &cancel)
        .await
        .expect_err("oversized body rejected");
    assert_eq!(size_err.category(), ErrorCategory::Decode);
}

#[tokio::test]
async fn search_suggestions_filtered_podcast_and_secret_redaction_logs() {
    let sink = LogSink::default();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(sink.clone())
        .with_ansi(false)
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    let music = MockServer::start().await;
    let www = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/youtubei/v1/music/get_search_suggestions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "contents": [
                {
                    "searchSuggestionsSectionRenderer": {
                        "contents": [
                            {"searchSuggestionRenderer": {"suggestion": {"runs": [{"text": "daft punk"}]}}}
                        ]
                    }
                },
                {
                    "searchSuggestionsSectionRenderer": {
                        "contents": [{
                            "musicResponsiveListItemRenderer": {
                                "flexColumns": [
                                    {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": "Discovery", "navigationEndpoint": {"browseEndpoint": {"browseId": "MPREb_disc"}}}]}}},
                                    {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": "Album"}, {"text": " • "}, {"text": "Daft Punk"}]}}}
                                ],
                                "navigationEndpoint": {"browseEndpoint": {"browseId": "MPREb_disc"}}
                            }
                        }]
                    }
                }
            ]
        })))
        .mount(&music)
        .await;

    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse"))
        .respond_with(|req: &wiremock::Request| {
            let body: Value = serde_json::from_slice(&req.body).unwrap_or_default();
            if body.get("browseId").and_then(Value::as_str) == Some("MPSPP_show1") {
                ResponseTemplate::new(200).set_body_json(json!({
                    "header": {
                        "musicResponsiveHeaderRenderer": {
                            "title": {"runs": [{"text": "Tech Pod"}]},
                            "straplineTextOne": {"runs": [{"text": "Host A", "navigationEndpoint": {"browseEndpoint": {"browseId": "UC_HOST_1"}}}]},
                            "buttons": [{"toggleButtonRenderer": {"isToggled": true}}]
                        }
                    },
                    "contents": {
                        "twoColumnBrowseResultsRenderer": {
                            "secondaryContents": {
                                "sectionListRenderer": {
                                    "contents": [{
                                        "musicShelfRenderer": {
                                            "title": {"runs": [{"text": "Episodes"}]},
                                            "contents": [
                                                {
                                                    "musicMultiRowListItemRenderer": {
                                                        "title": {"runs": [{"text": "Ep 1"}]},
                                                        "onTap": {"watchEndpoint": {"videoId": "ep_0001"}},
                                                        "playbackProgress": {"musicPlaybackProgressRenderer": {
                                                            "durationText": {"runs": [{"text": "10 min"}]},
                                                            "playbackProgressPercentage": 50
                                                        }},
                                                        "menu": {"icon": {"iconType": "NONE"}},
                                                        "secondTitle": {"runs": [{"text": "Podcast", "navigationEndpoint": {"browseEndpoint": {"browseId": "MPSPP_show1", "browseEndpointContextSupportedConfigs": {"browseEndpointContextMusicConfig": {"pageType": "MUSIC_PAGE_TYPE_PODCAST_SHOW_DETAIL_PAGE"}}}}}]}
                                                    }
                                                }
                                            ],
                                            "continuations": [{"nextContinuationData": {"continuation": "pod_c2"}}]
                                        }
                                    }]
                                }
                            }
                        }
                    }
                }))
            } else {
                ResponseTemplate::new(200).set_body_json(json!({
                    "continuationContents": {
                        "musicShelfContinuation": {
                            "contents": [
                                {
                                    "musicMultiRowListItemRenderer": {
                                        "title": {"runs": [{"text": "Ep 1 Dup"}]},
                                        "onTap": {"watchEndpoint": {"videoId": "ep_0001"}},
                                        "playbackProgress": {"musicPlaybackProgressRenderer": {"durationText": {"runs": [{"text": "10 min"}]}}}
                                    }
                                },
                                {
                                    "musicMultiRowListItemRenderer": {
                                        "title": {"runs": [{"text": "Ep 2"}]},
                                        "onTap": {"watchEndpoint": {"videoId": "ep_0002"}},
                                        "playbackProgress": {"musicPlaybackProgressRenderer": {"durationText": {"runs": [{"text": "15 min"}]}}}
                                    }
                                }
                            ]
                        }
                    }
                }))
            }
        })
        .mount(&music)
        .await;

    Mock::given(method("POST"))
        .and(path("/youtubei/v1/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "contents": {
                "sectionListRenderer": {
                    "contents": [{
                        "musicShelfRenderer": {
                            "contents": [{
                                "musicResponsiveListItemRenderer": {
                                    "flexColumns": [
                                        {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": "Harder Better"}]}}},
                                        {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": "Daft Punk"}]}}}
                                    ],
                                    "playlistItemData": {"videoId": "song_dp1"}
                                }
                            }]
                        }
                    }]
                }
            }
        })))
        .mount(&music)
        .await;

    let secret_cookie = "SAPISID=NEVER_LOG_ME_SAPISID_999";
    let secret_visitor = "NEVER_LOG_ME_VISITOR_888";
    let secret_sync = "NEVER_LOG_ME_DATASYNC_777";
    let client = make_wiremock_client(&music, &www);
    let creds = AuthCredentials::new(secret_cookie, Some(secret_visitor), Some(secret_sync), None)
        .expect("creds");
    client.replace_session(Some(creds), None, true).await;

    let cancel = CancellationToken::new();
    let sugg = client
        .search_suggestions("daft", false, &cancel)
        .await
        .expect("suggestions ok");
    assert_eq!(sugg.queries, vec!["daft punk"]);
    assert_eq!(sugg.recommended_items.len(), 1);

    let search = client
        .search_filtered("daft", SearchFilter::Song, None, false, &cancel)
        .await
        .expect("search filtered ok");
    assert_eq!(search.items.len(), 1);
    assert_eq!(search.items[0].id_str(), "song_dp1");

    let pod = client
        .get_podcast(
            &BrowseId::new("MPSPP_show1").expect("pid"),
            &[],
            true,
            &cancel,
        )
        .await
        .expect("podcast ok");
    assert_eq!(pod.podcast.title, "Tech Pod");
    assert!(pod.saved);
    assert_eq!(
        pod.episodes.len(),
        2,
        "Ep 1 dup across continuation deduped cleanly"
    );
    assert_eq!(pod.podcast.episode_count.as_deref(), Some("2"));

    let captured_logs = sink.text();
    assert!(!captured_logs.contains("NEVER_LOG_ME_SAPISID_999"));
    assert!(!captured_logs.contains("NEVER_LOG_ME_VISITOR_888"));
    assert!(!captured_logs.contains("NEVER_LOG_ME_DATASYNC_777"));
    assert!(!captured_logs.contains("SAPISIDHASH"));

    let redacted_sample = redact_sensitive_text(
        "Authorization: SAPISIDHASH 123_abc Cookie: SAPISID=foo visitorData=bar",
    );
    assert!(!redacted_sample.contains("123_abc"));
    assert!(!redacted_sample.contains("foo"));
    assert!(!redacted_sample.contains("bar"));
}

#[tokio::test]
#[ignore = "live read-only smoke test; run manually with --ignored when online"]
async fn live_signed_out_artist_and_home() {
    let client = InnerTubeClient::new(HttpTransportConfig::default(), YouTubeLocale::default())
        .expect("client builds");
    let cancel = CancellationToken::new();
    let home = client
        .fetch_home_page(None, None, &cancel)
        .await
        .expect("live anonymous home succeeds");
    assert!(!home.sections.is_empty());

    let artist = client
        .get_artist(
            &ChannelId::new("UC0C-w0YjGpqDXGB8IHb662A").expect("channel id"),
            false,
            &cancel,
        )
        .await
        .expect("live artist browse succeeds");
    assert!(artist.sections.contains_key("header"));
}
