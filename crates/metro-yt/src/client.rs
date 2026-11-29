use crate::http::{
    FEED_RESPONSE_LIMIT, HttpTransportConfig, InnerTubeHttp, PostRequest, RetryMode,
    SMALL_RESPONSE_LIMIT,
};
use crate::parsers::browse::{
    extract_playlist_songs, parse_account_info, parse_accounts_list, parse_album_header,
    parse_album_recommendations, parse_album_shelf_songs, parse_artist_page, parse_browse_page,
    parse_browse_response, parse_home_page, parse_playlist_sections, parse_podcast_page,
    parse_search_response, parse_search_suggestions, parse_search_summary, song_to_episode,
    with_album_metadata,
};
use crate::parsers::radio::parse_radio_queue_response;
use crate::playback::profiles::PlaybackClientProfile;
use crate::playback::reporting::PendingPlaybackPing;
use crate::session::{
    AuthCredentials, InnerTubeClientKind, SessionManager, SessionSnapshot, WEB_REMIX_CLIENT_NAME,
    WEB_REMIX_CLIENT_VERSION, YouTubeLocale,
};
use metro_core::policy::is_editable_playlist_id;
use metro_core::{
    AccountInfo, AlbumPage, ArtistPageResult, ArtistTiny, BrowseId, BrowsePageData, ChannelId,
    ContinuationToken, CorrelationId, EpisodeItem, HomePageData, MediaItem, MetroError,
    MetroResult, PageCompletion, Paged, PlaylistId, PlaylistItem, PlaylistOccurrenceId,
    PodcastPage, RadioQueuePage, SearchFilter, SearchResultPage, SearchSuggestions,
    SearchSummaryPage, SecretString, SongItem, VideoId,
};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

const MAX_CONTINUATION_PAGES: usize = 50;

#[derive(Debug)]
pub struct InnerTubeClient {
    http: InnerTubeHttp,
    /// Serializes playlist mutation writes to match YouTube Music anti-burst throttling.
    playlist_edit_lock: Mutex<()>,
}

impl InnerTubeClient {
    pub fn new(config: HttpTransportConfig, locale: YouTubeLocale) -> MetroResult<Self> {
        let sessions = SessionManager::new(locale);
        let http = InnerTubeHttp::new(config, sessions)?;
        Ok(Self {
            http,
            playlist_edit_lock: Mutex::new(()),
        })
    }

    pub fn sessions(&self) -> &SessionManager {
        self.http.sessions()
    }

    pub async fn snapshot(&self) -> SessionSnapshot {
        self.http.sessions().snapshot().await
    }

    pub async fn replace_session(
        &self,
        auth: Option<AuthCredentials>,
        visitor_data: Option<SecretString>,
        use_login_for_browse: bool,
    ) -> SessionSnapshot {
        self.http
            .sessions()
            .replace_session(auth, visitor_data, use_login_for_browse)
            .await
    }

    pub async fn set_locale(&self, locale: YouTubeLocale) -> SessionSnapshot {
        self.http.sessions().set_locale(locale).await
    }

    async fn post_read(
        &self,
        req: PostRequest<'_>,
        cancel: &CancellationToken,
    ) -> MetroResult<Value> {
        self.http
            .post_json(CorrelationId::next(), req, cancel)
            .await
    }

    async fn post_mutation(
        &self,
        endpoint_path: &str,
        body: &Value,
        snapshot: &SessionSnapshot,
        cancel: &CancellationToken,
    ) -> MetroResult<Value> {
        self.http
            .post_json(
                CorrelationId::next(),
                PostRequest::remix_mutation(endpoint_path, body, snapshot),
                cancel,
            )
            .await
    }

    /// Bootstraps anonymous `visitorData` via a light `browse` call if missing.
    pub async fn restore_visitor_data(
        &self,
        cancel: &CancellationToken,
    ) -> MetroResult<Option<String>> {
        let snap = self.snapshot().await;
        if let Some(existing) = snap.effective_visitor_data() {
            return Ok(Some(existing.to_owned()));
        }
        let body = json!({
            "context": snap.build_context_json(InnerTubeClientKind::WebRemix, false),
            "browseId": "FEmusic_home",
        });
        let json = self
            .post_read(
                PostRequest::remix_read("browse", &body, &snap, false, FEED_RESPONSE_LIMIT, 2),
                cancel,
            )
            .await?;
        let updated = self.snapshot().await;
        Ok(json
            .get("responseContext")
            .and_then(|c| c.get("visitorData"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .or_else(|| updated.effective_visitor_data().map(ToOwned::to_owned)))
    }

    pub async fn fetch_home_page(
        &self,
        continuation: Option<&ContinuationToken>,
        desktop_user_playlist_ids: Option<&HashSet<String>>,
        cancel: &CancellationToken,
    ) -> MetroResult<HomePageData> {
        let snap = self.snapshot().await;
        let include_login = snap.use_login_for_browse && snap.has_sap_cookie_auth();
        let mut body = json!({
            "context": snap.build_context_json(InnerTubeClientKind::WebRemix, include_login),
        });
        if let Some(token) = continuation {
            body["continuation"] = json!(token.as_str());
        } else {
            body["browseId"] = json!("FEmusic_home");
        }

        let json = self
            .post_read(
                PostRequest::remix_read(
                    "browse",
                    &body,
                    &snap,
                    include_login,
                    FEED_RESPONSE_LIMIT,
                    3,
                ),
                cancel,
            )
            .await?;
        Ok(parse_home_page(&json, desktop_user_playlist_ids))
    }

    pub async fn browse_page(
        &self,
        browse_id: &BrowseId,
        params: Option<&str>,
        set_login: bool,
        explicit_title: Option<String>,
        cancel: &CancellationToken,
    ) -> MetroResult<BrowsePageData> {
        let snap = self.snapshot().await;
        let include_login = set_login && snap.has_sap_cookie_auth();
        let mut body = json!({
            "context": snap.build_context_json(InnerTubeClientKind::WebRemix, include_login),
            "browseId": browse_id.as_str(),
        });
        if let Some(p) = params.filter(|s| !s.trim().is_empty()) {
            body["params"] = json!(p);
        }

        let json = self
            .post_read(
                PostRequest::remix_read(
                    "browse",
                    &body,
                    &snap,
                    include_login,
                    FEED_RESPONSE_LIMIT,
                    3,
                ),
                cancel,
            )
            .await?;
        Ok(parse_browse_page(&json, explicit_title))
    }

    pub async fn continue_browse_items(
        &self,
        cursor: &ContinuationToken,
        set_login: bool,
        cancel: &CancellationToken,
    ) -> MetroResult<Paged<MediaItem>> {
        let snap = self.snapshot().await;
        let include_login = set_login && snap.has_sap_cookie_auth();
        let ownership = snap.ownership();
        let body = json!({
            "context": snap.build_context_json(InnerTubeClientKind::WebRemix, include_login),
            "continuation": cursor.as_str(),
        });
        let json = self
            .post_read(
                PostRequest::remix_read(
                    "browse",
                    &body,
                    &snap,
                    include_login,
                    FEED_RESPONSE_LIMIT,
                    3,
                ),
                cancel,
            )
            .await?;
        let parsed = parse_browse_response(&json, Some("Continuation"), true, false);
        let items: Vec<MediaItem> = parsed.sections.into_iter().flat_map(|(_, v)| v).collect();
        let next_cursors: Vec<ContinuationToken> = parsed
            .continuation_branches
            .into_iter()
            .filter_map(|b| ContinuationToken::new(b.token).ok())
            .collect();
        Ok(Paged::with_cursors(items, ownership, next_cursors))
    }

    pub async fn search_summary(
        &self,
        query: &str,
        record_history: bool,
        cancel: &CancellationToken,
    ) -> MetroResult<SearchSummaryPage> {
        let snap = self.snapshot().await;
        let include_login = record_history && snap.has_sap_cookie_auth();
        let body = json!({
            "context": snap.build_context_json(InnerTubeClientKind::WebRemix, include_login),
            "query": query,
        });
        let json = self
            .post_read(
                PostRequest::remix_read(
                    "search",
                    &body,
                    &snap,
                    include_login,
                    FEED_RESPONSE_LIMIT,
                    2,
                ),
                cancel,
            )
            .await?;
        Ok(parse_search_summary(&json))
    }

    pub async fn search_filtered(
        &self,
        query: &str,
        filter: SearchFilter,
        continuation: Option<&ContinuationToken>,
        record_history: bool,
        cancel: &CancellationToken,
    ) -> MetroResult<SearchResultPage> {
        let snap = self.snapshot().await;
        let include_login = record_history && snap.has_sap_cookie_auth();
        let mut body = json!({
            "context": snap.build_context_json(InnerTubeClientKind::WebRemix, include_login),
        });
        if let Some(cont) = continuation {
            body["continuation"] = json!(cont.as_str());
        } else {
            body["query"] = json!(query);
            body["params"] = json!(filter.param_value());
        }

        let json = self
            .post_read(
                PostRequest::remix_read(
                    "search",
                    &body,
                    &snap,
                    include_login,
                    FEED_RESPONSE_LIMIT,
                    2,
                ),
                cancel,
            )
            .await?;
        Ok(parse_search_response(&json, Some(filter)))
    }

    pub async fn search_suggestions(
        &self,
        query: &str,
        set_login: bool,
        cancel: &CancellationToken,
    ) -> MetroResult<SearchSuggestions> {
        let snap = self.snapshot().await;
        let include_login = set_login && snap.has_sap_cookie_auth();
        let body = json!({
            "context": snap.build_context_json(InnerTubeClientKind::WebRemix, include_login),
            "input": query,
        });
        let json = self
            .post_read(
                PostRequest::remix_read(
                    "music/get_search_suggestions",
                    &body,
                    &snap,
                    include_login,
                    SMALL_RESPONSE_LIMIT,
                    2,
                ),
                cancel,
            )
            .await?;
        Ok(parse_search_suggestions(&json))
    }

    pub async fn get_artist(
        &self,
        artist_id: &ChannelId,
        is_subscribed_fallback: bool,
        cancel: &CancellationToken,
    ) -> MetroResult<ArtistPageResult> {
        let snap = self.snapshot().await;
        let include_login = snap.has_sap_cookie_auth();
        let body = json!({
            "context": snap.build_context_json(InnerTubeClientKind::WebRemix, include_login),
            "browseId": artist_id.as_str(),
        });
        let json = self
            .post_read(
                PostRequest::remix_read(
                    "browse",
                    &body,
                    &snap,
                    include_login,
                    FEED_RESPONSE_LIMIT,
                    3,
                ),
                cancel,
            )
            .await?;
        Ok(parse_artist_page(&json, artist_id, is_subscribed_fallback))
    }

    /// Loads an album header plus its playlist tracks, falling back to the album browse shelf
    /// when YouTube Music returns an empty tracklist for the album playlist (`GreyedAlbumTest`).
    pub async fn get_album(
        &self,
        album_id: &BrowseId,
        load_all_pages: bool,
        cancel: &CancellationToken,
    ) -> MetroResult<AlbumPage> {
        let snap = self.snapshot().await;
        let include_login = snap.has_sap_cookie_auth();
        let body = json!({
            "context": snap.build_context_json(InnerTubeClientKind::WebRemix, include_login),
            "browseId": album_id.as_str(),
        });
        let json = self
            .post_read(
                PostRequest::remix_read(
                    "browse",
                    &body,
                    &snap,
                    include_login,
                    FEED_RESPONSE_LIMIT,
                    3,
                ),
                cancel,
            )
            .await?;

        let (album_item, description) = parse_album_header(&json, album_id).ok_or_else(|| {
            MetroError::Unavailable(format!("missing header for album {album_id}"))
        })?;
        let (other_versions, artist_albums) = parse_album_recommendations(&json);

        let mut paged = if let Some(ref pid) = album_item.playlist_id {
            let browse_pl_id = PlaylistId::new(to_playlist_browse_id(pid.as_str()))?;
            let (_, mut pl_page) = self
                .fetch_playlist_page_with_snapshot(&browse_pl_id, &snap, cancel)
                .await?;
            if load_all_pages {
                self.collect_remaining_playlist_pages(&mut pl_page, &snap, cancel)
                    .await?;
            }
            pl_page
        } else {
            Paged::complete(Vec::new(), snap.ownership())
        };

        if paged.items.is_empty() && !paged.has_more() {
            let fallback_songs = parse_album_shelf_songs(&json);
            if !fallback_songs.is_empty() {
                paged = Paged::complete(fallback_songs, snap.ownership());
            }
        }

        let has_more = paged.has_more();
        let songs = with_album_metadata(&album_item, paged.items, has_more);
        Ok(AlbumPage {
            album: album_item,
            songs,
            other_versions,
            artist_albums,
            description,
        })
    }

    pub async fn get_playlist_page(
        &self,
        playlist_id: &PlaylistId,
        cancel: &CancellationToken,
    ) -> MetroResult<(PlaylistItem, Paged<SongItem>)> {
        let snap = self.snapshot().await;
        self.fetch_playlist_page_with_snapshot(playlist_id, &snap, cancel)
            .await
    }

    async fn fetch_playlist_page_with_snapshot(
        &self,
        playlist_id: &PlaylistId,
        snap: &SessionSnapshot,
        cancel: &CancellationToken,
    ) -> MetroResult<(PlaylistItem, Paged<SongItem>)> {
        let browse_id = to_playlist_browse_id(playlist_id.as_str());
        let include_login = snap.has_sap_cookie_auth();
        let body = json!({
            "context": snap.build_context_json(InnerTubeClientKind::WebRemix, include_login),
            "browseId": browse_id,
        });
        let json = self
            .post_read(
                PostRequest::remix_read(
                    "browse",
                    &body,
                    snap,
                    include_login,
                    FEED_RESPONSE_LIMIT,
                    3,
                ),
                cancel,
            )
            .await?;

        let (item, parsed) = parse_playlist_sections(&json, playlist_id).ok_or_else(|| {
            MetroError::Unavailable(format!("playlist {playlist_id} returned no header or rows"))
        })?;
        let songs = extract_playlist_songs(&parsed, playlist_id);
        let cursors: Vec<ContinuationToken> = parsed
            .continuation_branches
            .into_iter()
            .filter_map(|b| ContinuationToken::new(b.token).ok())
            .collect();
        Ok((item, Paged::with_cursors(songs, snap.ownership(), cursors)))
    }

    /// Loads one continuation step for a `Paged<SongItem>`. On transient/rate-limit error,
    /// preserves loaded items and records `PageCompletion::FailedPartial` for caller resume.
    pub async fn continue_playlist_page(
        &self,
        page: &mut Paged<SongItem>,
        playlist_id: &PlaylistId,
        cancel: &CancellationToken,
    ) -> MetroResult<bool> {
        let snap = self.snapshot().await;
        page.verify_owner(&snap.ownership())?;

        let (cursor, remaining): (ContinuationToken, Vec<ContinuationToken>) =
            match &page.completion {
                PageCompletion::HasMore { cursors } => {
                    let Some((first, rest)) = cursors.split_first() else {
                        page.completion = PageCompletion::Complete;
                        return Ok(false);
                    };
                    (first.clone(), rest.to_vec())
                }
                PageCompletion::FailedPartial {
                    failed_cursor,
                    remaining_cursors,
                    retryable: true,
                    ..
                } => (failed_cursor.clone(), remaining_cursors.clone()),
                _ => return Ok(false),
            };

        let include_login = snap.has_sap_cookie_auth();
        let body = json!({
            "context": snap.build_context_json(InnerTubeClientKind::WebRemix, include_login),
            "continuation": cursor.as_str(),
        });
        match self
            .post_read(
                PostRequest::remix_read(
                    "browse",
                    &body,
                    &snap,
                    include_login,
                    FEED_RESPONSE_LIMIT,
                    2,
                ),
                cancel,
            )
            .await
        {
            Ok(json) => {
                let parsed = parse_browse_response(&json, Some("Continuation"), true, true);
                let new_songs = extract_playlist_songs(&parsed, playlist_id);
                let mut next_cursors = remaining;
                for branch in parsed.continuation_branches {
                    if let Ok(tok) = ContinuationToken::new(branch.token)
                        && !next_cursors.contains(&tok)
                    {
                        next_cursors.push(tok);
                    }
                }
                let next_page = Paged::with_cursors(new_songs, snap.ownership(), next_cursors);
                page.append_page::<fn(&SongItem) -> &str>(next_page, None)?;
                Ok(page.has_more())
            }
            Err(err) => {
                if matches!(err, MetroError::AuthExpired(_) | MetroError::Cancelled) {
                    return Err(err);
                }
                page.completion = PageCompletion::FailedPartial {
                    failed_cursor: cursor,
                    remaining_cursors: remaining,
                    retryable: err.is_retryable(),
                    message: err.to_string(),
                };
                Err(err)
            }
        }
    }

    async fn collect_remaining_playlist_pages(
        &self,
        page: &mut Paged<SongItem>,
        snap: &SessionSnapshot,
        cancel: &CancellationToken,
    ) -> MetroResult<()> {
        let mut seen = HashSet::new();
        let dummy_id = PlaylistId::new("PL_COLLECT")?;
        for _ in 0..MAX_CONTINUATION_PAGES {
            let Some(next) = page.next_cursor().cloned() else {
                break;
            };
            if !seen.insert(next.as_str().to_owned()) {
                return Err(MetroError::Decode("playlist continuation cycle".to_owned()));
            }
            self.sessions().ensure_current(snap.generation).await?;
            let _ = self.continue_playlist_page(page, &dummy_id, cancel).await?;
        }
        Ok(())
    }

    pub async fn get_podcast(
        &self,
        podcast_id: &BrowseId,
        saved_episodes: &[EpisodeItem],
        load_continuations: bool,
        cancel: &CancellationToken,
    ) -> MetroResult<PodcastPage> {
        let snap = self.snapshot().await;
        let include_login = snap.has_sap_cookie_auth();
        let body = json!({
            "context": snap.build_context_json(InnerTubeClientKind::WebRemix, include_login),
            "browseId": podcast_id.as_str(),
        });
        let json = self
            .post_read(
                PostRequest::remix_read(
                    "browse",
                    &body,
                    &snap,
                    include_login,
                    FEED_RESPONSE_LIMIT,
                    3,
                ),
                cancel,
            )
            .await?;

        let mut page = parse_podcast_page(&json, podcast_id, saved_episodes);
        if !load_continuations {
            return Ok(page);
        }

        let author = page.podcast.author.as_ref().map(|name| ArtistTiny {
            id: page.podcast.channel_id.clone(),
            name: name.clone(),
            thumbnail: page.podcast.thumbnail.clone(),
        });
        let saved_by_id: HashMap<&str, &EpisodeItem> =
            saved_episodes.iter().map(|e| (e.id.as_str(), e)).collect();
        let mut seen_tokens = HashSet::new();
        let mut seen_ep_ids: HashSet<String> = page
            .episodes
            .iter()
            .map(|e| e.id.as_str().to_owned())
            .collect();
        let mut pending: VecDeque<String> = page.continuations.iter().cloned().collect();

        for _ in 0..MAX_CONTINUATION_PAGES {
            let Some(tok) = pending.pop_front() else {
                break;
            };
            if !seen_tokens.insert(tok.clone()) {
                continue;
            }
            let c_body = json!({
                "context": snap.build_context_json(InnerTubeClientKind::WebRemix, include_login),
                "continuation": tok,
            });
            let c_json = self
                .post_read(
                    PostRequest::remix_read(
                        "browse",
                        &c_body,
                        &snap,
                        include_login,
                        FEED_RESPONSE_LIMIT,
                        2,
                    ),
                    cancel,
                )
                .await?;
            let parsed = parse_browse_response(&c_json, None, true, false);
            for (_, items) in parsed.sections {
                for item in items {
                    let mut ep = match item {
                        MediaItem::Episode(e) => {
                            let mut c = *e;
                            if c.author.is_none() {
                                c.author.clone_from(&author);
                            }
                            c.podcast_id = Some(podcast_id.clone());
                            c
                        }
                        MediaItem::Song(s) => {
                            song_to_episode(&s, author.clone(), Some(podcast_id.clone()))
                        }
                        _ => continue,
                    };
                    if !seen_ep_ids.insert(ep.id.as_str().to_owned()) {
                        continue;
                    }
                    if let Some(saved) = saved_by_id.get(ep.id.as_str()) {
                        ep.saved = true;
                        ep.playlist_set_video_id
                            .clone_from(&saved.playlist_set_video_id);
                    }
                    page.episodes.push(ep);
                }
            }
            for branch in parsed.continuation_branches {
                if !seen_tokens.contains(&branch.token) {
                    pending.push_back(branch.token);
                }
            }
        }
        page.continuations = pending.into_iter().collect();
        if !page.episodes.is_empty() {
            page.podcast.episode_count = Some(page.episodes.len().to_string());
        }
        Ok(page)
    }

    pub async fn fetch_account_info(&self, cancel: &CancellationToken) -> MetroResult<AccountInfo> {
        let snap = self.require_auth_snapshot("account_menu").await?;
        let body = json!({
            "context": snap.build_context_json(InnerTubeClientKind::WebRemix, true),
        });
        let json = self
            .post_read(
                PostRequest {
                    client_kind: InnerTubeClientKind::WebRemix,
                    endpoint_path: "account/account_menu",
                    body: &body,
                    snapshot: &snap,
                    include_login: true,
                    forbidden_expires_session: true,
                    max_bytes: SMALL_RESPONSE_LIMIT,
                    retry_mode: RetryMode::Idempotent { max_attempts: 2 },
                },
                cancel,
            )
            .await?;
        parse_account_info(&json)
    }

    /// Uses `www.youtube.com` (`WEB`) matching Kotlin `YouTubeRepository.getAccountsList` line 433.
    pub async fn fetch_accounts(
        &self,
        cancel: &CancellationToken,
    ) -> MetroResult<Vec<AccountInfo>> {
        let snap = self.require_auth_snapshot("accounts_list").await?;
        let body = json!({
            "context": snap.build_context_json(InnerTubeClientKind::Web, true),
        });
        let json = self
            .post_read(
                PostRequest {
                    client_kind: InnerTubeClientKind::Web,
                    endpoint_path: "account/accounts_list",
                    body: &body,
                    snapshot: &snap,
                    include_login: true,
                    forbidden_expires_session: false,
                    max_bytes: SMALL_RESPONSE_LIMIT,
                    retry_mode: RetryMode::Idempotent { max_attempts: 2 },
                },
                cancel,
            )
            .await?;
        Ok(parse_accounts_list(&json))
    }

    // ---- Non-idempotent signed-in mutations (strictly SingleAttempt!) ----

    pub async fn like_video(
        &self,
        video_id: &VideoId,
        like: Option<bool>,
        cancel: &CancellationToken,
    ) -> MetroResult<()> {
        let snap = self.require_auth_snapshot("like").await?;
        let path = match like {
            Some(true) => "like/like",
            Some(false) => "like/dislike",
            None => "like/removelike",
        };
        let body = json!({
            "context": snap.build_context_json(InnerTubeClientKind::WebRemix, true),
            "target": { "videoId": video_id.as_str() },
        });
        self.post_mutation(path, &body, &snap, cancel).await?;
        Ok(())
    }

    pub async fn set_playlist_saved(
        &self,
        playlist_id: &PlaylistId,
        saved: bool,
        cancel: &CancellationToken,
    ) -> MetroResult<()> {
        let _guard = self.playlist_edit_lock.lock().await;
        let snap = self.require_auth_snapshot("set_playlist_saved").await?;
        let path = if saved {
            "like/like"
        } else {
            "like/removelike"
        };
        let clean_id = playlist_id
            .as_str()
            .strip_prefix("VL")
            .unwrap_or(playlist_id.as_str());
        let body = json!({
            "context": snap.build_context_json(InnerTubeClientKind::WebRemix, true),
            "target": { "playlistId": clean_id },
        });
        self.post_mutation(path, &body, &snap, cancel).await?;
        Ok(())
    }

    pub async fn subscribe_channel(
        &self,
        channel_id: &ChannelId,
        subscribe: bool,
        cancel: &CancellationToken,
    ) -> MetroResult<()> {
        let snap = self.require_auth_snapshot("subscribe").await?;
        let path = if subscribe {
            "subscription/subscribe"
        } else {
            "subscription/unsubscribe"
        };
        let body = json!({
            "context": snap.build_context_json(InnerTubeClientKind::WebRemix, true),
            "channelIds": [channel_id.as_str()],
        });
        self.post_mutation(path, &body, &snap, cancel).await?;
        Ok(())
    }

    pub async fn create_playlist(
        &self,
        title: &str,
        video_ids: &[VideoId],
        cancel: &CancellationToken,
    ) -> MetroResult<PlaylistId> {
        let trimmed = title.trim();
        if trimmed.is_empty() {
            return Err(MetroError::InvalidInput(
                "playlist title must not be empty".to_owned(),
            ));
        }
        let _guard = self.playlist_edit_lock.lock().await;
        let snap = self.require_auth_snapshot("create_playlist").await?;
        let mut body = json!({
            "context": snap.build_context_json(InnerTubeClientKind::WebRemix, true),
            "title": trimmed,
        });
        if !video_ids.is_empty() {
            body["videoIds"] = json!(video_ids.iter().map(VideoId::as_str).collect::<Vec<_>>());
        }
        let json = self
            .post_mutation("playlist/create", &body, &snap, cancel)
            .await?;
        let raw_id = json
            .get("playlistId")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                MetroError::Decode("playlist/create response missing playlistId".to_owned())
            })?;
        PlaylistId::new(raw_id)
    }

    pub async fn rename_playlist(
        &self,
        playlist_id: &PlaylistId,
        new_title: &str,
        cancel: &CancellationToken,
    ) -> MetroResult<()> {
        let trimmed = new_title.trim();
        if trimmed.is_empty() {
            return Err(MetroError::InvalidInput(
                "new playlist title must not be empty".to_owned(),
            ));
        }
        self.edit_playlist_actions(
            playlist_id,
            true,
            vec![json!({
                "action": "ACTION_SET_PLAYLIST_NAME",
                "playlistName": trimmed,
            })],
            cancel,
        )
        .await?;
        Ok(())
    }

    pub async fn add_to_playlist(
        &self,
        playlist_id: &PlaylistId,
        video_id: &VideoId,
        cancel: &CancellationToken,
    ) -> MetroResult<Option<PlaylistOccurrenceId>> {
        let json = self
            .edit_playlist_actions(
                playlist_id,
                false,
                vec![json!({
                    "action": "ACTION_ADD_VIDEO",
                    "addedVideoId": video_id.as_str(),
                })],
                cancel,
            )
            .await?;
        let set_video_id = json
            .get("playlistEditResults")
            .and_then(Value::as_array)
            .and_then(|arr| {
                arr.iter().find_map(|r| {
                    r.get("playlistEditVideoAddedResultData")?
                        .get("setVideoId")?
                        .as_str()
                })
            })
            .and_then(|s| PlaylistOccurrenceId::new(s).ok());
        Ok(set_video_id)
    }

    pub async fn remove_from_playlist(
        &self,
        playlist_id: &PlaylistId,
        occurrence_id: &PlaylistOccurrenceId,
        video_id: &VideoId,
        cancel: &CancellationToken,
    ) -> MetroResult<()> {
        self.edit_playlist_actions(
            playlist_id,
            true,
            vec![json!({
                "action": "ACTION_REMOVE_VIDEO",
                "removedVideoId": video_id.as_str(),
                "setVideoId": occurrence_id.as_str(),
            })],
            cancel,
        )
        .await?;
        Ok(())
    }

    pub async fn remove_history_items(
        &self,
        feedback_tokens: &[String],
        cancel: &CancellationToken,
    ) -> MetroResult<()> {
        let clean: Vec<&str> = feedback_tokens
            .iter()
            .map(String::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        if clean.is_empty() {
            return Ok(());
        }
        let snap = self.require_auth_snapshot("remove_history_items").await?;
        let body = json!({
            "context": snap.build_context_json(InnerTubeClientKind::WebRemix, true),
            "feedbackTokens": clean,
        });
        self.post_mutation("feedback", &body, &snap, cancel).await?;
        Ok(())
    }

    async fn edit_playlist_actions(
        &self,
        playlist_id: &PlaylistId,
        require_editable: bool,
        actions: Vec<Value>,
        cancel: &CancellationToken,
    ) -> MetroResult<Value> {
        let clean_id = playlist_id
            .as_str()
            .strip_prefix("VL")
            .unwrap_or(playlist_id.as_str());
        if require_editable && !is_editable_playlist_id(clean_id) {
            return Err(MetroError::InvalidInput(format!(
                "playlist {playlist_id} is not user-editable"
            )));
        }
        let _guard = self.playlist_edit_lock.lock().await;
        let snap = self.require_auth_snapshot("edit_playlist").await?;
        let body = json!({
            "context": snap.build_context_json(InnerTubeClientKind::WebRemix, true),
            "playlistId": clean_id,
            "actions": actions,
        });
        let json = self
            .post_mutation("browse/edit_playlist", &body, &snap, cancel)
            .await?;
        let status = json.get("status").and_then(Value::as_str);
        if status != Some("STATUS_SUCCEEDED") {
            return Err(MetroError::Unavailable(format!(
                "playlist edit rejected with status {:?}",
                status
            )));
        }
        Ok(json)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn player(
        &self,
        profile: &PlaybackClientProfile,
        video_id: &VideoId,
        playlist_id: Option<&str>,
        params: Option<&str>,
        signature_timestamp: Option<&str>,
        po_token: Option<&str>,
        include_login: bool,
        cancel: &CancellationToken,
    ) -> MetroResult<Value> {
        let snap = self.snapshot().await;
        let use_auth = include_login && snap.has_sap_cookie_auth();
        let mut context = snap.build_context_json(InnerTubeClientKind::WebRemix, use_auth);
        if let Some(client_obj) = context.get_mut("client").and_then(Value::as_object_mut) {
            client_obj.insert("clientName".to_owned(), json!(profile.client_name));
            client_obj.insert("clientVersion".to_owned(), json!(profile.client_version));
        }
        let mut body = json!({
            "context": context,
            "videoId": video_id.as_str(),
            "contentCheckOk": true,
            "racyCheckOk": true,
        });
        if let Some(pl) = playlist_id
            && let Some(obj) = body.as_object_mut()
        {
            obj.insert("playlistId".to_owned(), json!(pl));
        }
        if let Some(params) = params
            && let Some(obj) = body.as_object_mut()
        {
            obj.insert("params".to_owned(), json!(params));
        }
        if let Some(sts) = signature_timestamp
            && let Some(obj) = body.as_object_mut()
        {
            let signature_timestamp = sts.parse::<u32>().map_err(|_| {
                MetroError::InvalidInput(
                    "player signature timestamp must be an unsigned integer".to_owned(),
                )
            })?;
            obj.insert(
                "playbackContext".to_owned(),
                json!({
                    "contentPlaybackContext": {
                        "html5Preference": "HTML5_PREF_WANTS",
                        "signatureTimestamp": signature_timestamp,
                    }
                }),
            );
        }
        if let Some(pot) = po_token
            && let Some(obj) = body.as_object_mut()
        {
            obj.insert(
                "serviceIntegrityDimensions".to_owned(),
                json!({ "poToken": pot }),
            );
        }
        // Non-WebRemix player clients (IOS, ANDROID, VISIONOS, TVHTML5) must hit
        // www.youtube.com, not music.youtube.com — YouTube returns HTTP 400 on mismatch.
        let client_kind = match profile.kind {
            crate::playback::profiles::PlayerClientProfileKind::WebRemix => {
                InnerTubeClientKind::WebRemix
            }
            _ => InnerTubeClientKind::Web,
        };
        self.post_read(
            PostRequest {
                client_kind,
                endpoint_path: "player",
                body: &body,
                snapshot: &snap,
                include_login: use_auth,
                forbidden_expires_session: false,
                max_bytes: FEED_RESPONSE_LIMIT,
                retry_mode: RetryMode::Idempotent { max_attempts: 2 },
            },
            cancel,
        )
        .await
    }

    pub async fn next(
        &self,
        video_id: Option<&VideoId>,
        playlist_id: Option<&PlaylistId>,
        params: Option<&str>,
        continuation: Option<&ContinuationToken>,
        include_login: bool,
        cancel: &CancellationToken,
    ) -> MetroResult<Value> {
        let snap = self.snapshot().await;
        let use_auth = include_login && snap.has_sap_cookie_auth();
        let mut body = json!({
            "context": snap.build_context_json(InnerTubeClientKind::WebRemix, use_auth),
            "isAudioOnly": true,
        });
        if let Some(obj) = body.as_object_mut() {
            if let Some(vid) = video_id {
                obj.insert("videoId".to_owned(), json!(vid.as_str()));
            }
            if let Some(pl) = playlist_id {
                obj.insert("playlistId".to_owned(), json!(pl.as_str()));
            }
            if let Some(p) = params {
                obj.insert("params".to_owned(), json!(p));
            }
            if let Some(cont) = continuation {
                obj.insert("continuation".to_owned(), json!(cont.as_str()));
            }
        }
        self.post_read(
            PostRequest::remix_read("next", &body, &snap, use_auth, FEED_RESPONSE_LIMIT, 2),
            cancel,
        )
        .await
    }

    pub async fn start_radio_queue(
        &self,
        video_id: Option<&VideoId>,
        playlist_id: Option<&PlaylistId>,
        params: Option<&str>,
        cancel: &CancellationToken,
    ) -> MetroResult<RadioQueuePage> {
        let json = self
            .next(video_id, playlist_id, params, None, true, cancel)
            .await?;
        Ok(parse_radio_queue_response(&json))
    }

    pub async fn continue_radio_queue(
        &self,
        continuation: &ContinuationToken,
        cancel: &CancellationToken,
    ) -> MetroResult<RadioQueuePage> {
        let json = self
            .next(None, None, None, Some(continuation), true, cancel)
            .await?;
        Ok(parse_radio_queue_response(&json))
    }

    pub async fn send_playback_ping(
        &self,
        ping: &PendingPlaybackPing,
        cancel: &CancellationToken,
    ) -> MetroResult<()> {
        let session_generation = match ping {
            PendingPlaybackPing::Start {
                session_generation, ..
            }
            | PendingPlaybackPing::Watchtime {
                session_generation, ..
            } => *session_generation,
        };
        let snap = self.snapshot().await;
        self.sessions().ensure_current(session_generation).await?;
        if !snap.has_sap_cookie_auth() {
            return Err(MetroError::auth_expired(
                "YouTube Music sign-in is required for playback reporting",
            ));
        }
        let url = ping.build_signed_request_url(WEB_REMIX_CLIENT_NAME, WEB_REMIX_CLIENT_VERSION)?;
        self.http.get_authed_url(&url, &snap, cancel).await?;
        Ok(())
    }

    async fn require_auth_snapshot(&self, op: &str) -> MetroResult<SessionSnapshot> {
        let snap = self.snapshot().await;
        if !snap.has_sap_cookie_auth() {
            return Err(MetroError::auth_expired(format!(
                "YouTube Music sign-in is required for {op}"
            )));
        }
        Ok(snap)
    }
}

fn to_playlist_browse_id(raw: &str) -> String {
    if raw.starts_with("FEmusic_library_") || raw.starts_with("VL") || raw.starts_with("LM:") {
        raw.to_owned()
    } else {
        format!("VL{raw}")
    }
}
