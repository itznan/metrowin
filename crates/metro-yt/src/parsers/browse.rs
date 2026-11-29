use metro_core::policy::is_editable_playlist_id;
use metro_core::{
    AccountId, AccountInfo, AlbumItem, AlbumTiny, ArtistItem, ArtistPageResult, ArtistTiny,
    BrowseId, BrowsePageData, ChannelId, Chip, EpisodeItem, HomePageData, HomeSection, MediaItem,
    MetroError, MetroResult, PlaylistId, PlaylistItem, PodcastItem, PodcastPage, SearchFilter,
    SearchResultPage, SearchSuggestions, SearchSummary, SearchSummaryPage, SongItem,
    merge_and_deduplicate_home_sections,
};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

use crate::parsers::audience::{parse_monthly_listener_count, parse_subscriber_count};
use crate::parsers::item::{
    dedupe_media_items, is_mix_playlist_id, parse_display_count, parse_item,
};
use crate::parsers::json_helpers::{
    best_channel_thumbnail_url, browse_id, browse_params, description_text, find_all_objects,
    find_continuation_tokens, find_first_object, has_playlist_edit_controls, largest_thumbnail_url,
    page_title, playlist_id_from_canonical_url, primitive_text, run_text, upscale_thumb_s0,
    upscale_thumb_w1000,
};
use crate::session::sanitize_data_sync_id;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContinuationBranch {
    pub token: String,
    pub section_title: Option<String>,
}

#[derive(Debug, Default)]
pub struct ParsedBrowse {
    /// Ordered sections (`Vec<(title, items)>`) preserving response sequence.
    pub sections: Vec<(String, Vec<MediaItem>)>,
    pub continuation: Option<String>,
    pub continuation_ambiguous: bool,
    pub continuation_branches: Vec<ContinuationBranch>,
    pub section_browse_ids: HashMap<String, (Option<String>, Option<String>)>,
}

impl ParsedBrowse {
    fn append_section_items(&mut self, title: &str, items: Vec<MediaItem>) {
        if items.is_empty() {
            return;
        }
        if let Some((_, existing)) = self.sections.iter_mut().find(|(k, _)| k == title) {
            existing.extend(items);
        } else {
            self.sections.push((title.to_owned(), items));
        }
    }

    pub fn into_section_map(self) -> HashMap<String, Vec<MediaItem>> {
        self.sections.into_iter().collect()
    }
}

pub fn parse_browse_response(
    response: &Value,
    untitled_shelf_title: Option<&str>,
    include_recommendations: bool,
    classify_playlist_suggestions: bool,
) -> ParsedBrowse {
    let mut parsed = ParsedBrowse::default();
    let mut continuation_tokens = Vec::new();
    let mut continuation_branches = Vec::new();
    let mut seen_tokens = HashSet::new();

    let mut record_token = |token: &str, section_title: Option<String>| {
        let trimmed = token.trim();
        if trimmed.is_empty() {
            return;
        }
        if seen_tokens.insert(trimmed.to_owned()) {
            continuation_tokens.push(trimmed.to_owned());
            continuation_branches.push(ContinuationBranch {
                token: trimmed.to_owned(),
                section_title,
            });
        }
    };

    let primary_section_list = find_section_list(response);
    if let Some(section_list) = primary_section_list {
        if let Some(arr) = section_list.get("contents").and_then(Value::as_array) {
            for section_obj in arr {
                if !include_shelf(section_obj, include_recommendations) {
                    continue;
                }
                if let Some(item_section) = section_obj.get("itemSectionRenderer") {
                    let section_title = item_section
                        .get("header")
                        .and_then(|h| h.get("itemSectionHeaderRenderer"))
                        .and_then(|r| r.get("title"))
                        .and_then(run_text)
                        .unwrap_or_default();
                    let mut orphan_items = Vec::new();
                    if let Some(sub_arr) = item_section.get("contents").and_then(Value::as_array) {
                        for sub in sub_arr {
                            if !include_shelf(sub, include_recommendations) {
                                continue;
                            }
                            let added = process_shelf(
                                sub,
                                &mut parsed,
                                untitled_shelf_title,
                                classify_playlist_suggestions,
                            );
                            let branch_title =
                                continuation_section_title(sub, classify_playlist_suggestions);
                            for tok in extract_shelf_continuations(sub) {
                                record_token(&tok, branch_title.clone());
                            }
                            if !added && let Some(item) = parse_item(sub) {
                                orphan_items.push(item);
                            }
                        }
                    }
                    if !orphan_items.is_empty() && !section_title.is_empty() {
                        parsed.append_section_items(&section_title, orphan_items);
                    }
                } else {
                    process_shelf(
                        section_obj,
                        &mut parsed,
                        untitled_shelf_title,
                        classify_playlist_suggestions,
                    );
                    let branch_title =
                        continuation_section_title(section_obj, classify_playlist_suggestions);
                    for tok in extract_shelf_continuations(section_obj) {
                        record_token(&tok, branch_title.clone());
                    }
                }
            }
        }
        if let Some(conts) = section_list.get("continuations") {
            for tok in find_continuation_tokens(conts) {
                record_token(&tok, None);
            }
        }
    }

    if let Some(cont) = response.get("continuationContents") {
        for (key, allow_suggest) in [
            ("musicShelfContinuation", classify_playlist_suggestions),
            ("musicPlaylistShelfContinuation", false),
            ("gridContinuation", classify_playlist_suggestions),
        ] {
            if let Some(shelf) = cont.get(key) {
                let title = shelf_title(
                    shelf,
                    "Continuation",
                    allow_suggest && key != "musicPlaylistShelfContinuation",
                );
                let arr = shelf
                    .get("contents")
                    .or_else(|| shelf.get("items"))
                    .and_then(Value::as_array);
                if let Some(items_arr) = arr {
                    let items: Vec<MediaItem> = items_arr.iter().filter_map(parse_item).collect();
                    parsed.append_section_items(&title, items);
                }
                for tok in extract_shelf_continuations(shelf) {
                    record_token(&tok, (title != "Continuation").then(|| title.clone()));
                }
            }
        }

        if let Some(sec_cont) = cont.get("sectionListContinuation") {
            if let Some(arr) = sec_cont.get("contents").and_then(Value::as_array) {
                for element in arr {
                    if !include_shelf(element, include_recommendations) {
                        continue;
                    }
                    let added = process_shelf(
                        element,
                        &mut parsed,
                        Some("Continuation"),
                        classify_playlist_suggestions,
                    );
                    let branch_title =
                        continuation_section_title(element, classify_playlist_suggestions);
                    for tok in extract_shelf_continuations(element) {
                        record_token(&tok, branch_title.clone());
                    }
                    if !added && let Some(item) = parse_item(element) {
                        parsed.append_section_items("Continuation", vec![item]);
                    }
                }
            }
            if let Some(conts) = sec_cont.get("continuations") {
                for tok in find_continuation_tokens(conts) {
                    record_token(&tok, None);
                }
            }
        }
    }

    for action_key in [
        "onResponseReceivedActions",
        "onResponseReceivedCommands",
        "onResponseReceivedEndpoints",
    ] {
        let Some(actions) = response.get(action_key).and_then(Value::as_array) else {
            continue;
        };
        for action in actions {
            let cont_items = action
                .get("appendContinuationItemsAction")
                .or_else(|| action.get("reloadContinuationItemsCommand"))
                .or_else(|| action.get("appendContinuationItemsCommand"))
                .and_then(|c| c.get("continuationItems"))
                .and_then(Value::as_array);
            if let Some(arr) = cont_items {
                let mut collected = Vec::new();
                for item in arr {
                    if let Some(cir) = item.get("continuationItemRenderer") {
                        for tok in find_continuation_tokens(cir) {
                            record_token(&tok, None);
                        }
                    } else if let Some(parsed_item) = parse_item(item) {
                        collected.push(parsed_item);
                    }
                }
                parsed.append_section_items("Continuation", collected);
            }
        }
    }

    parsed.continuation = (continuation_tokens.len() == 1).then(|| continuation_tokens[0].clone());
    parsed.continuation_ambiguous = continuation_tokens.len() > 1;
    parsed.continuation_branches = continuation_branches;
    parsed
}

fn find_section_list(response: &Value) -> Option<&Value> {
    let contents = response.get("contents")?;
    for root_key in [
        "singleColumnBrowseResultsRenderer",
        "twoColumnBrowseResultsRenderer",
    ] {
        if let Some(sec) = contents
            .get(root_key)
            .and_then(|r| r.get("tabs"))
            .and_then(Value::as_array)
            .and_then(|t| t.first())
            .and_then(|t| t.get("tabRenderer"))
            .and_then(|t| t.get("content"))
            .and_then(|c| c.get("sectionListRenderer"))
        {
            return Some(sec);
        }
    }
    contents.get("sectionListRenderer").or_else(|| {
        contents
            .get("twoColumnBrowseResultsRenderer")
            .and_then(|t| t.get("secondaryContents"))
            .and_then(|s| s.get("sectionListRenderer"))
    })
}

fn include_shelf(element: &Value, include_recommendations: bool) -> bool {
    if include_recommendations {
        return true;
    }
    element.get("musicCarouselShelfRenderer").is_none()
        && element.get("musicCardShelfRenderer").is_none()
}

fn extract_shelf_continuations(element: &Value) -> Vec<String> {
    let shelf = element
        .get("musicShelfRenderer")
        .or_else(|| element.get("musicCarouselShelfRenderer"))
        .or_else(|| element.get("musicPlaylistShelfRenderer"))
        .or_else(|| element.get("gridRenderer"))
        .unwrap_or(element);
    let mut out = Vec::new();
    for key in ["continuations", "continuationItemRenderer"] {
        if let Some(v) = shelf.get(key) {
            out.extend(find_continuation_tokens(v));
        }
    }
    let arr = shelf
        .get("contents")
        .or_else(|| shelf.get("items"))
        .and_then(Value::as_array);
    if let Some(items) = arr {
        for item in items {
            if let Some(cir) = item.get("continuationItemRenderer") {
                out.extend(find_continuation_tokens(cir));
            }
        }
    }
    out
}

fn process_shelf(
    shelf_obj: &Value,
    parsed: &mut ParsedBrowse,
    default_title: Option<&str>,
    classify_playlist_suggestions: bool,
) -> bool {
    if let Some(release_card) = shelf_obj.get("musicCardShelfRenderer") {
        let mut copy = release_card.clone();
        if let Value::Object(ref mut map) = copy
            && let Some(on_tap) = release_card.get("onTap")
        {
            map.insert("navigationEndpoint".to_owned(), on_tap.clone());
        }
        if let Some(MediaItem::Album(album)) = parse_item(&copy) {
            parsed.append_section_items("latest_release", vec![MediaItem::Album(album)]);
        }
        return true;
    }

    let Some(shelf) = shelf_obj
        .get("musicShelfRenderer")
        .or_else(|| shelf_obj.get("musicCarouselShelfRenderer"))
        .or_else(|| shelf_obj.get("musicPlaylistShelfRenderer"))
        .or_else(|| shelf_obj.get("gridRenderer"))
    else {
        return false;
    };

    let title = shelf_title(
        shelf,
        default_title.unwrap_or(""),
        classify_playlist_suggestions && shelf_obj.get("musicPlaylistShelfRenderer").is_none(),
    );
    if title.is_empty() {
        return false;
    }

    if let Some(ep) = shelf_navigation_endpoint(shelf)
        && let Some(b_id) = browse_id(Some(ep))
    {
        parsed
            .section_browse_ids
            .insert(title.clone(), (Some(b_id), browse_params(Some(ep))));
    }

    let items_arr = shelf
        .get("contents")
        .or_else(|| shelf.get("items"))
        .and_then(Value::as_array);
    if let Some(arr) = items_arr {
        let items: Vec<MediaItem> = arr.iter().filter_map(parse_item).collect();
        parsed.append_section_items(&title, items);
    }
    true
}

fn shelf_title(shelf: &Value, default: &str, classify_suggestions: bool) -> String {
    if classify_suggestions && playlist_suggestion_reload_token(shelf).is_some() {
        return "Suggestions".to_owned();
    }
    shelf
        .get("title")
        .and_then(run_text)
        .or_else(|| {
            shelf
                .get("header")
                .and_then(|h| h.get("musicCarouselShelfBasicHeaderRenderer"))
                .and_then(|r| r.get("title"))
                .and_then(run_text)
        })
        .or_else(|| {
            shelf
                .get("header")
                .and_then(|h| h.get("gridHeaderRenderer"))
                .and_then(|r| r.get("title"))
                .and_then(run_text)
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| default.to_owned())
}

fn continuation_section_title(obj: &Value, classify_suggestions: bool) -> Option<String> {
    let shelf = obj
        .get("musicShelfRenderer")
        .or_else(|| obj.get("musicCarouselShelfRenderer"))
        .or_else(|| obj.get("musicPlaylistShelfRenderer"))
        .or_else(|| obj.get("gridRenderer"))?;
    let t = shelf_title(
        shelf,
        "Continuation",
        classify_suggestions && obj.get("musicPlaylistShelfRenderer").is_none(),
    );
    (t != "Continuation").then_some(t)
}

fn playlist_suggestion_reload_token(shelf: &Value) -> Option<String> {
    shelf
        .get("continuations")
        .and_then(Value::as_array)?
        .iter()
        .find_map(|c| {
            c.get("reloadContinuationData")?
                .get("continuation")?
                .as_str()
                .map(ToOwned::to_owned)
        })
}

fn shelf_navigation_endpoint(shelf: &Value) -> Option<&Value> {
    shelf
        .get("header")
        .and_then(|h| h.get("musicCarouselShelfBasicHeaderRenderer"))
        .and_then(|r| {
            r.get("moreContentButton")
                .and_then(|b| b.get("buttonRenderer"))
                .and_then(|br| br.get("navigationEndpoint"))
                .or_else(|| {
                    r.get("title")
                        .and_then(|t| t.get("runs"))
                        .and_then(Value::as_array)
                        .and_then(|runs| runs.first())
                        .and_then(|run| run.get("navigationEndpoint"))
                })
        })
        .or_else(|| {
            shelf
                .get("bottomEndpoint")
                .or_else(|| shelf.get("navigationEndpoint"))
        })
}

/// Parses Home feed (`FEmusic_home` or continuation) with optional Desktop library filtering.
pub fn parse_home_page(
    response: &Value,
    desktop_user_playlist_ids: Option<&HashSet<String>>,
) -> HomePageData {
    let section_list = find_section_list(response);
    let cont_section = response
        .get("continuationContents")
        .and_then(|c| c.get("sectionListContinuation"));

    let mut chips = Vec::new();
    if let Some(chip_arr) = section_list
        .and_then(|s| s.get("header"))
        .and_then(|h| h.get("chipCloudRenderer"))
        .and_then(|c| c.get("chips"))
        .and_then(Value::as_array)
    {
        for chip in chip_arr {
            if let Some(r) = chip.get("chipCloudChipRenderer")
                && let Some(title) = r.get("text").and_then(run_text)
            {
                let ep = r.get("navigationEndpoint");
                chips.push(Chip {
                    title,
                    params: browse_params(ep),
                    browse_id: browse_id(ep),
                });
            }
        }
    }

    let mut sections = Vec::new();
    for sl in [section_list, cont_section].into_iter().flatten() {
        if let Some(arr) = sl.get("contents").and_then(Value::as_array) {
            for element in arr {
                process_shelf_to_home_sections(element, &mut sections, false);
            }
        }
    }

    if let Some(user_playlists) = desktop_user_playlist_ids {
        sections.retain(|s| s.is_desktop_home_discovery_section(user_playlists));
    }
    let sections = merge_and_deduplicate_home_sections(sections);

    let continuation = cont_section
        .and_then(|s| s.get("continuations"))
        .and_then(|c| find_continuation_tokens(c).into_iter().next())
        .or_else(|| {
            section_list
                .and_then(|s| s.get("continuations"))
                .and_then(|c| find_continuation_tokens(c).into_iter().next())
        });

    HomePageData {
        chips,
        sections,
        continuation,
    }
}

pub fn parse_browse_page(response: &Value, explicit_title: Option<String>) -> BrowsePageData {
    let contents = response.get("contents");
    let primary = find_section_list(response);
    let secondary = contents
        .and_then(|c| c.get("twoColumnBrowseResultsRenderer"))
        .and_then(|t| t.get("secondaryContents"))
        .and_then(|s| s.get("sectionListRenderer"));

    let mut sections = Vec::new();
    for sl in [primary, secondary].into_iter().flatten() {
        if let Some(arr) = sl.get("contents").and_then(Value::as_array) {
            for elem in arr {
                process_shelf_to_home_sections(elem, &mut sections, true);
            }
        }
    }

    let continuation = primary
        .and_then(|s| s.get("continuations"))
        .and_then(|c| find_continuation_tokens(c).into_iter().next())
        .or_else(|| {
            secondary
                .and_then(|s| s.get("continuations"))
                .and_then(|c| find_continuation_tokens(c).into_iter().next())
        });

    BrowsePageData {
        title: explicit_title.or_else(|| page_title(response)),
        sections,
        continuation,
    }
}

fn process_shelf_to_home_sections(
    shelf_obj: &Value,
    sections: &mut Vec<HomeSection>,
    is_personal: bool,
) {
    if let Some(item_sec) = shelf_obj.get("itemSectionRenderer") {
        if let Some(arr) = item_sec.get("contents").and_then(Value::as_array) {
            for sub in arr {
                process_shelf_to_home_sections(sub, sections, is_personal);
            }
        }
        return;
    }

    if let Some(card) = shelf_obj.get("musicCardShelfRenderer") {
        let ep = card
            .get("onTap")
            .or_else(|| shelf_navigation_endpoint(card));
        let mut parent_val = card.clone();
        if let Value::Object(ref mut m) = parent_val
            && let Some(e) = ep
        {
            m.insert("navigationEndpoint".to_owned(), e.clone());
        }
        let parent = parse_item(&parent_val);
        let mut items: Vec<MediaItem> = parent.iter().cloned().collect();
        if let Some(arr) = card.get("contents").and_then(Value::as_array) {
            items.extend(arr.iter().filter_map(parse_item));
        }
        let header = card
            .get("header")
            .and_then(|h| h.get("musicCardShelfHeaderBasicRenderer"));
        let title = header
            .and_then(|h| h.get("title"))
            .and_then(run_text)
            .or_else(|| items.first().map(|i| i.title().to_owned()));
        if !items.is_empty() {
            sections.push(HomeSection {
                title: title.clone().unwrap_or_default(),
                items,
                subtitle: header.and_then(|h| h.get("strapline")).and_then(run_text),
                browse_id: browse_id(ep),
                params: browse_params(ep),
                is_list_style: false,
                is_category_component: false,
                is_multi_row: false,
                continuation: extract_shelf_continuations(card).into_iter().next(),
                has_title: title.is_some(),
                is_personal: false,
                thumbnail: header
                    .and_then(largest_thumbnail_url)
                    .map(|u| upscale_thumb_s0(&u)),
                header_browse_id: None,
                num_items_per_column: None,
                is_responsive_list: false,
                excluded_item_ids: HashSet::new(),
            });
        }
        return;
    }

    let is_list_style = shelf_obj.get("musicShelfRenderer").is_some()
        || shelf_obj.get("musicPlaylistShelfRenderer").is_some();
    let Some(shelf) = shelf_obj
        .get("musicShelfRenderer")
        .or_else(|| shelf_obj.get("musicCarouselShelfRenderer"))
        .or_else(|| shelf_obj.get("musicImmersiveCarouselShelfRenderer"))
        .or_else(|| shelf_obj.get("musicPlaylistShelfRenderer"))
        .or_else(|| shelf_obj.get("gridRenderer"))
        .or_else(|| shelf_obj.get("musicCategoryListRenderer"))
    else {
        return;
    };

    let header = shelf
        .get("header")
        .and_then(|h| h.get("musicCarouselShelfBasicHeaderRenderer"));
    let title = shelf
        .get("title")
        .and_then(run_text)
        .or_else(|| header.and_then(|h| h.get("title")).and_then(run_text))
        .or_else(|| {
            shelf
                .get("header")
                .and_then(|h| h.get("gridHeaderRenderer"))
                .and_then(|r| r.get("title"))
                .and_then(run_text)
        });
    let subtitle = header.and_then(|h| h.get("strapline")).and_then(run_text);
    let ep = shelf_navigation_endpoint(shelf);
    let arr = shelf
        .get("contents")
        .or_else(|| shelf.get("items"))
        .and_then(Value::as_array);
    let items: Vec<MediaItem> = arr
        .map(|a| a.iter().filter_map(parse_item).collect())
        .unwrap_or_default();
    if items.is_empty() {
        return;
    }

    let num_per_col = shelf
        .get("numItemsPerColumn")
        .and_then(|v| v.as_i64().or_else(|| v.as_str()?.parse().ok()))
        .and_then(|n| i32::try_from(n).ok())
        .filter(|&n| n > 0);
    let header_browse_id = header
        .and_then(|h| h.get("title"))
        .and_then(|t| t.get("runs"))
        .and_then(Value::as_array)
        .and_then(|r| r.first())
        .and_then(|r| r.get("navigationEndpoint"))
        .and_then(|e| browse_id(Some(e)));
    let is_resp_list = !is_list_style
        && arr.is_some_and(|a| {
            a.iter()
                .any(|el| el.get("musicResponsiveListItemRenderer").is_some())
        });

    sections.push(HomeSection {
        title: title.clone().unwrap_or_default(),
        items,
        subtitle,
        browse_id: browse_id(ep),
        params: browse_params(ep),
        is_list_style,
        is_category_component: shelf_obj.get("musicCategoryListRenderer").is_some(),
        is_multi_row: num_per_col.is_some_and(|n| n > 1),
        continuation: extract_shelf_continuations(shelf).into_iter().next(),
        has_title: title.is_some(),
        is_personal: is_personal && is_list_style,
        thumbnail: header
            .and_then(largest_thumbnail_url)
            .map(|u| upscale_thumb_s0(&u)),
        header_browse_id,
        num_items_per_column: num_per_col,
        is_responsive_list: is_resp_list,
        excluded_item_ids: HashSet::new(),
    });
}

pub fn parse_artist_page(
    response: &Value,
    channel_id: &ChannelId,
    is_subscribed_fallback: bool,
) -> ArtistPageResult {
    let parsed = parse_browse_response(response, None, true, false);
    let h = response.get("header").and_then(|hdr| {
        hdr.get("musicImmersiveHeaderRenderer")
            .or_else(|| hdr.get("musicVisualHeaderRenderer"))
            .or_else(|| hdr.get("musicHeaderRenderer"))
            .or_else(|| hdr.get("musicDetailHeaderRenderer"))
    });

    let banner = h
        .and_then(largest_thumbnail_url)
        .map(|u| upscale_thumb_s0(&u));
    let subscribers = h.and_then(parse_subscriber_count);
    let is_subscribed = h
        .and_then(|hdr| hdr.get("subscriptionButton"))
        .and_then(|sb| sb.get("subscribeButtonRenderer"))
        .and_then(|r| r.get("subscribed"))
        .and_then(Value::as_bool)
        .unwrap_or(is_subscribed_fallback);
    let description = h
        .and_then(|hdr| hdr.get("description"))
        .and_then(|d| description_text(Some(d)));
    let monthly_listeners = h.and_then(parse_monthly_listener_count);

    let mut exact_title: Option<String> = None;
    let mut exact_thumb: Option<String> = None;
    for (_, items) in &parsed.sections {
        for item in items {
            match item {
                MediaItem::Artist(a) if &a.id == channel_id => {
                    exact_title.get_or_insert_with(|| a.title.clone());
                    if a.thumbnail.is_some() {
                        exact_thumb.clone_from(&a.thumbnail);
                    }
                }
                MediaItem::Song(s) => {
                    if let Some(a) = s.artists.iter().find(|a| a.id.as_ref() == Some(channel_id)) {
                        exact_title.get_or_insert_with(|| a.name.clone());
                        if a.thumbnail.is_some() {
                            exact_thumb.clone_from(&a.thumbnail);
                        }
                    }
                }
                MediaItem::Album(alb) => {
                    if let Some(a) = alb
                        .artists
                        .iter()
                        .find(|a| a.id.as_ref() == Some(channel_id))
                    {
                        exact_title.get_or_insert_with(|| a.name.clone());
                        if a.thumbnail.is_some() {
                            exact_thumb.clone_from(&a.thumbnail);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    let header_title = h.and_then(|hdr| hdr.get("title")).and_then(run_text);
    let title = header_title
        .or(exact_title)
        .or_else(|| page_title(response))
        .unwrap_or_else(|| {
            if channel_id.as_str().starts_with("UC") {
                String::new()
            } else {
                channel_id.as_str().to_owned()
            }
        });
    let artist_thumb = h
        .and_then(best_channel_thumbnail_url)
        .or(exact_thumb)
        .or_else(|| banner.clone());
    let view_count = find_first_object(response, "musicDescriptionShelfRenderer")
        .and_then(|r| r.get("subheader"))
        .and_then(run_text);

    let artist_info = ArtistItem {
        id: channel_id.clone(),
        title: title.clone(),
        thumbnail: artist_thumb.clone(),
        subscribers,
        banner,
        description,
        monthly_listeners,
        view_count,
        radio_endpoint_params: None,
        is_subscribed,
        song_count: None,
        playtime_ms: None,
        is_blocked: false,
        library_added_at: None,
        library_updated_at: None,
        channel_id: Some(channel_id.clone()),
    };

    let album_artists = if title.is_empty() {
        Vec::new()
    } else {
        vec![ArtistTiny {
            id: Some(channel_id.clone()),
            name: title.clone(),
            thumbnail: artist_thumb.clone(),
        }]
    };

    let mut sections_map = parsed.sections;
    sections_map.insert(
        0,
        (
            "header".to_owned(),
            vec![MediaItem::from(artist_info.clone())],
        ),
    );
    for (_, items) in &mut sections_map {
        for item in items.iter_mut() {
            match item {
                MediaItem::Song(song) => {
                    for a in &mut song.artists {
                        if a.name == title && a.thumbnail.is_none() {
                            a.thumbnail.clone_from(&artist_thumb);
                        }
                    }
                }
                MediaItem::Album(album) => {
                    if album.artists.is_empty() {
                        album.artists.clone_from(&album_artists);
                    }
                    for a in &mut album.artists {
                        if a.name == title && a.thumbnail.is_none() {
                            a.thumbnail.clone_from(&artist_thumb);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    let latest = sections_map
        .iter()
        .filter(|(k, _)| k != "header" && k != "latest_release")
        .flat_map(|(_, items)| items.iter())
        .filter_map(|item| match item {
            MediaItem::Album(alb) => {
                let matches = alb.artists.is_empty()
                    || alb
                        .artists
                        .iter()
                        .any(|a| a.id.as_ref() == Some(channel_id) || a.name == artist_info.title);
                matches.then_some(alb.as_ref().clone())
            }
            _ => None,
        })
        .max_by_key(|a| a.year.as_deref().and_then(|y| y.parse::<i32>().ok()));

    let mut sections_hm = HashMap::new();
    for (k, v) in sections_map {
        if k != "latest_release" {
            sections_hm.insert(k, v);
        }
    }
    if let Some(latest_alb) = latest {
        sections_hm.insert(
            "latest_release".to_owned(),
            vec![MediaItem::from(latest_alb)],
        );
    }

    ArtistPageResult {
        sections: sections_hm,
        section_browse_ids: parsed.section_browse_ids,
    }
}

pub fn parse_album_header(
    response: &Value,
    album_id: &BrowseId,
) -> Option<(AlbumItem, Option<String>)> {
    let url_canonical = response
        .get("microformat")
        .and_then(|m| m.get("microformatDataRenderer"))
        .and_then(|r| r.get("urlCanonical"))
        .and_then(Value::as_str);

    let playlist_raw = url_canonical
        .and_then(playlist_id_from_canonical_url)
        .or_else(|| {
            response
                .get("header")
                .and_then(|h| h.get("musicDetailHeaderRenderer"))
                .and_then(|r| r.get("menu"))
                .and_then(|m| m.get("menuRenderer"))
                .and_then(|r| r.get("topLevelButtons"))
                .and_then(Value::as_array)
                .and_then(|btns| btns.first())
                .and_then(|b| b.get("buttonRenderer"))
                .and_then(|br| br.get("navigationEndpoint"))
                .and_then(|ep| ep.get("watchPlaylistEndpoint"))
                .and_then(|w| w.get("playlistId"))
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
        });

    if playlist_raw.is_none()
        && !album_id
            .as_str()
            .starts_with("FEmusic_library_privately_owned_release")
    {
        return None;
    }

    let header = response
        .get("contents")
        .and_then(|c| c.get("twoColumnBrowseResultsRenderer"))
        .and_then(|t| t.get("tabs"))
        .and_then(Value::as_array)
        .and_then(|tabs| tabs.first())
        .and_then(|t| t.get("tabRenderer"))
        .and_then(|tr| tr.get("content"))
        .and_then(|c| c.get("sectionListRenderer"))
        .and_then(|sl| sl.get("contents"))
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|item| item.get("musicResponsiveHeaderRenderer"))
        .or_else(|| {
            response.get("header").and_then(|h| {
                h.get("musicDetailHeaderRenderer")
                    .or_else(|| h.get("musicResponsiveHeaderRenderer"))
            })
        });

    let title = header
        .and_then(|h| h.get("title"))
        .and_then(run_text)
        .unwrap_or_default();

    let strapline = header.and_then(|h| h.get("straplineTextOne"));
    let mut artists = Vec::new();
    if let Some(runs) = strapline
        .and_then(|s| s.get("runs"))
        .and_then(Value::as_array)
    {
        for run in runs {
            let name = run
                .get("text")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if !name.is_empty() && name != "&" && name != "," {
                let id = browse_id(run.get("navigationEndpoint"))
                    .and_then(|raw| ChannelId::new(raw).ok());
                artists.push(ArtistTiny {
                    id,
                    name: name.to_owned(),
                    thumbnail: None,
                });
            }
        }
    }
    if artists.is_empty()
        && let Some(sub_runs) = header
            .and_then(|h| h.get("subtitle"))
            .and_then(|s| s.get("runs"))
            .and_then(Value::as_array)
    {
        for run in sub_runs {
            if let Some(ep) = run.get("navigationEndpoint")
                && let Some(b_id) = browse_id(Some(ep))
                && let Some(name) = run.get("text").and_then(Value::as_str)
                && let Ok(ch) = ChannelId::new(b_id)
            {
                artists.push(ArtistTiny {
                    id: Some(ch),
                    name: name.to_owned(),
                    thumbnail: None,
                });
            }
        }
    }

    let year = header
        .and_then(|h| h.get("subtitle"))
        .and_then(|s| s.get("runs"))
        .and_then(Value::as_array)
        .and_then(|runs| {
            runs.iter()
                .rev()
                .filter_map(|r| r.get("text").and_then(Value::as_str))
                .find(|t| t.len() == 4 && t.chars().all(|c| c.is_ascii_digit()))
                .map(ToOwned::to_owned)
        });

    let thumbnail = header
        .and_then(largest_thumbnail_url)
        .map(|u| upscale_thumb_s0(&u));

    let description = header
        .and_then(|h| h.get("description"))
        .and_then(|d| {
            d.get("musicDescriptionShelfRenderer")
                .and_then(|r| r.get("description"))
                .or(Some(d))
        })
        .and_then(|d| description_text(Some(d)));

    let song_count = header
        .and_then(|h| h.get("secondSubtitle"))
        .and_then(|s| s.get("runs"))
        .and_then(Value::as_array)
        .and_then(|runs| runs.first())
        .and_then(|r| r.get("text"))
        .and_then(Value::as_str)
        .and_then(|t| parse_display_count(Some(t)));

    let item = AlbumItem {
        id: album_id.clone(),
        title,
        thumbnail,
        artists,
        year,
        playlist_id: playlist_raw.and_then(|p| PlaylistId::new(p).ok()),
        is_explicit: false,
        album_type: None,
        is_new: false,
        song_count,
        duration_secs: None,
        playtime_ms: None,
        library_added_at: None,
        library_updated_at: None,
        is_downloaded: false,
    };
    Some((item, description))
}

pub fn parse_album_shelf_songs(response: &Value) -> Vec<SongItem> {
    let Some(secondary) = response
        .get("contents")
        .and_then(|c| c.get("twoColumnBrowseResultsRenderer"))
        .and_then(|t| t.get("secondaryContents"))
        .and_then(|s| s.get("sectionListRenderer"))
        .and_then(|sl| sl.get("contents"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let shelf = secondary.iter().find_map(|el| {
        el.get("musicShelfRenderer")
            .or_else(|| el.get("musicPlaylistShelfRenderer"))
    });
    shelf
        .and_then(|s| s.get("contents"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|el| {
                    let item = parse_item(el.get("musicResponsiveListItemRenderer").unwrap_or(el))?;
                    match item {
                        MediaItem::Song(s) => Some(*s),
                        _ => None,
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

pub fn parse_album_recommendations(response: &Value) -> (Vec<AlbumItem>, Vec<AlbumItem>) {
    let mut other_versions = Vec::new();
    let mut artist_albums = Vec::new();
    let Some(secondary) = response
        .get("contents")
        .and_then(|c| c.get("twoColumnBrowseResultsRenderer"))
        .and_then(|t| t.get("secondaryContents"))
        .and_then(|s| s.get("sectionListRenderer"))
        .and_then(|sl| sl.get("contents"))
        .and_then(Value::as_array)
    else {
        return (other_versions, artist_albums);
    };
    for sec in secondary {
        let Some(shelf) = sec.get("musicCarouselShelfRenderer") else {
            continue;
        };
        let items: Vec<AlbumItem> = shelf
            .get("contents")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|it| match parse_item(it.get("musicTwoRowItemRenderer")?)? {
                        MediaItem::Album(a) => Some(*a),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default();
        match shelf.get("itemSize").and_then(Value::as_str) {
            Some("COLLECTION_STYLE_ITEM_SIZE_MEDIUM") => other_versions.extend(items),
            Some("COLLECTION_STYLE_ITEM_SIZE_SMALL") => artist_albums.extend(items),
            _ => {}
        }
    }
    (other_versions, artist_albums)
}

pub fn with_album_metadata(
    album: &AlbumItem,
    songs: Vec<SongItem>,
    has_more: bool,
) -> Vec<SongItem> {
    let album_tiny = AlbumTiny {
        id: Some(album.id.clone()),
        name: album.title.clone(),
    };
    let year = album.year.as_deref().and_then(|y| y.parse::<i32>().ok());
    let total = (!has_more)
        .then(|| i32::try_from(songs.len()).ok())
        .flatten();
    songs
        .into_iter()
        .enumerate()
        .map(|(idx, mut s)| {
            let track_num = i32::try_from(idx + 1).ok();
            s.album = Some(album_tiny.clone());
            if s.artists.is_empty() {
                s.artists.clone_from(&album.artists);
            }
            if s.thumbnail.as_deref().is_none_or(|t| t.trim().is_empty()) {
                s.thumbnail.clone_from(&album.thumbnail);
            }
            s.year = year;
            s.track_number = track_num;
            s.total_track_count = total;
            s
        })
        .collect()
}

pub fn parse_playlist_sections(
    response: &Value,
    playlist_id: &PlaylistId,
) -> Option<(PlaylistItem, ParsedBrowse)> {
    let parsed = parse_browse_response(response, Some("Tracks"), true, true);
    let header_root = response.get("header");
    let editable = header_root.and_then(|h| h.get("musicEditablePlaylistDetailHeaderRenderer"));

    let mut detail_headers: Vec<&Value> = Vec::new();
    if let Some(d) = header_root.and_then(|h| h.get("musicDetailHeaderRenderer")) {
        detail_headers.push(d);
    }
    if let Some(d) = editable
        .and_then(|e| e.get("header"))
        .and_then(|h| h.get("musicDetailHeaderRenderer"))
    {
        detail_headers.push(d);
    }

    let mut headers: Vec<&Value> = detail_headers.clone();
    if let Some(r) = editable
        .and_then(|e| e.get("header"))
        .and_then(|h| h.get("musicResponsiveHeaderRenderer"))
    {
        headers.push(r);
    }
    if let Some(r) = header_root.and_then(|h| h.get("musicResponsiveHeaderRenderer")) {
        headers.push(r);
    }
    if let Some(c) = response.get("contents") {
        for key in [
            "singleColumnBrowseResultsRenderer",
            "twoColumnBrowseResultsRenderer",
        ] {
            if let Some(branch) = c.get(key) {
                headers.extend(find_all_objects(branch, "musicResponsiveHeaderRenderer"));
            }
        }
    }

    let microformat = response
        .get("microformat")
        .and_then(|m| m.get("microformatDataRenderer"));
    let title = headers
        .iter()
        .find_map(|h| h.get("title").and_then(run_text))
        .filter(|s| !s.trim().is_empty())
        .or_else(|| primitive_text(microformat.and_then(|m| m.get("title"))));

    if title.is_none()
        && parsed.sections.iter().all(|(_, v)| v.is_empty())
        && parsed.continuation_branches.is_empty()
    {
        return None;
    }

    let thumbnail = headers
        .iter()
        .find_map(|h| h.get("thumbnail").and_then(playlist_header_thumbnail))
        .or_else(|| {
            editable
                .and_then(|e| e.get("thumbnail"))
                .and_then(playlist_header_thumbnail)
        })
        .or_else(|| {
            microformat
                .and_then(|m| m.get("thumbnail"))
                .and_then(playlist_header_thumbnail)
        });

    let description = headers
        .iter()
        .find_map(|h| description_text(h.get("description")))
        .or_else(|| editable.and_then(|e| description_text(e.get("description"))))
        .or_else(|| microformat.and_then(|m| description_text(m.get("description"))));

    let is_mix = is_mix_playlist_id(playlist_id.as_str());
    let author = if is_mix {
        None
    } else {
        headers.iter().find_map(|h| {
            let is_detail = detail_headers
                .iter()
                .any(|d| std::ptr::eq(*d as *const Value, *h as *const Value));
            playlist_author(h, is_detail)
        })
    };

    let author_name_ref = author.as_ref().map(|(n, _, _)| n.as_str());
    let stats = headers
        .iter()
        .map(|h| playlist_statistics(h, author_name_ref))
        .max_by_key(Vec::len)
        .unwrap_or_default();

    let (view_count, song_count, duration_text) = match stats.as_slice() {
        [] => (None, None, None),
        [one] => (None, Some(one.clone()), None),
        [two_a, two_b] => (None, Some(two_a.clone()), Some(two_b.clone())),
        many => {
            let n = many.len();
            (
                Some(many[n - 3].clone()),
                Some(many[n - 2].clone()),
                Some(many[n - 1].clone()),
            )
        }
    };

    let item = PlaylistItem {
        id: playlist_id.clone(),
        title: title.unwrap_or_else(|| "Playlist".to_owned()),
        thumbnail,
        author: author.as_ref().map(|(n, _, _)| n.clone()),
        author_id: author.as_ref().and_then(|(_, id, _)| id.clone()),
        author_thumbnail: author.and_then(|(_, _, thumb)| thumb),
        view_count,
        song_count,
        duration_text,
        is_editable: is_editable_playlist_id(playlist_id.as_str())
            && (editable.is_some() || has_playlist_edit_controls(response)),
        description,
        play_endpoint_params: None,
        radio_endpoint_params: None,
        is_local: false,
        artwork_thumbnails: Vec::new(),
        playtime_ms: None,
        library_added_at: None,
        library_updated_at: None,
        is_downloaded: false,
        custom_thumbnail: None,
        subtitle: None,
    };

    Some((item, parsed))
}

fn playlist_author(
    header: &Value,
    is_detail_header: bool,
) -> Option<(String, Option<ChannelId>, Option<String>)> {
    let facepile = header
        .get("facepile")
        .and_then(|f| f.get("avatarStackViewModel"));
    let strapline = header.get("straplineTextOne");
    let subtitle = header.get("subtitle");
    let linked_author = subtitle
        .and_then(|s| s.get("runs"))
        .and_then(Value::as_array)
        .and_then(|runs| {
            runs.iter()
                .find(|r| find_first_object(r, "browseEndpoint").is_some())
        });

    let name = facepile
        .and_then(|f| f.get("text"))
        .and_then(run_text)
        .or_else(|| strapline.and_then(run_text))
        .or_else(|| linked_author.and_then(|a| primitive_text(a.get("text"))))
        .or_else(|| {
            if !is_detail_header {
                return None;
            }
            let parts = metadata_parts(subtitle);
            let candidate = if parts.len() > 1 {
                parts.get(1)
            } else {
                parts.first()
            };
            candidate
                .filter(|p| !p.chars().all(char::is_numeric))
                .cloned()
        })?;
    if name.trim().is_empty() {
        return None;
    }

    let source = facepile.or(strapline).or(linked_author);
    let author_id = source
        .and_then(|s| find_first_object(s, "browseEndpoint"))
        .and_then(|be| be.get("browseId"))
        .and_then(Value::as_str)
        .and_then(|s| ChannelId::new(s).ok());
    let author_thumb = facepile.and_then(best_channel_thumbnail_url).or_else(|| {
        header
            .get("straplineThumbnail")
            .and_then(best_channel_thumbnail_url)
    });

    Some((name, author_id, author_thumb))
}

fn playlist_statistics(header: &Value, author_name: Option<&str>) -> Vec<String> {
    let subtitle_without_links = header
        .get("subtitle")
        .and_then(|s| s.get("runs"))
        .and_then(Value::as_array)
        .map(|runs| {
            runs.iter()
                .filter(|r| find_first_object(r, "browseEndpoint").is_none())
                .filter_map(|r| r.get("text").and_then(Value::as_str))
                .collect::<String>()
        });
    let subtitle_val = subtitle_without_links
        .as_deref()
        .map(|s| Value::String(s.to_owned()));
    let mut stats: Vec<String> =
        metadata_parts(subtitle_val.as_ref().or_else(|| header.get("subtitle")))
            .into_iter()
            .filter(|part| {
                Some(part.as_str()) != author_name
                    && part.chars().any(char::is_numeric)
                    && !part.chars().all(char::is_numeric)
            })
            .collect();
    for part in metadata_parts(header.get("secondSubtitle")) {
        if Some(part.as_str()) != author_name {
            stats.push(part);
        }
    }
    stats
}

fn playlist_header_thumbnail(val: &Value) -> Option<String> {
    let thumbs = val
        .get("thumbnails")
        .or_else(|| find_first_object(val, "thumbnail").and_then(|t| t.get("thumbnails")))
        .and_then(Value::as_array)?;
    thumbs
        .last()
        .and_then(|t| t.get("url"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
}

fn metadata_parts(val: Option<&Value>) -> Vec<String> {
    val.and_then(run_text)
        .map(|text| {
            text.split(['•', '·'])
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

pub fn extract_playlist_songs(parsed: &ParsedBrowse, playlist_id: &PlaylistId) -> Vec<SongItem> {
    let named: Vec<SongItem> = parsed
        .sections
        .iter()
        .filter(|(k, _)| k == "Tracks" || k == "Continuation")
        .flat_map(|(_, v)| v.iter())
        .filter_map(item_to_song)
        .collect();

    let raw = if !named.is_empty() {
        named
    } else {
        parsed
            .sections
            .iter()
            .filter(|(k, _)| {
                !k.eq_ignore_ascii_case("header") && !k.to_lowercase().contains("suggest")
            })
            .flat_map(|(_, v)| v.iter())
            .filter_map(item_to_song)
            .collect()
    };

    if is_mix_playlist_id(playlist_id.as_str()) {
        let mut seen = HashSet::new();
        raw.into_iter()
            .filter(|s| seen.insert(s.id.as_str().to_owned()))
            .collect()
    } else {
        let mut seen = HashSet::new();
        raw.into_iter()
            .filter(|s| {
                if s.occurrence.set_video_id.is_none()
                    && s.occurrence.local_mapping_id.is_none()
                    && s.occurrence.added_order.is_none()
                {
                    true
                } else {
                    seen.insert((
                        s.id.as_str().to_owned(),
                        s.occurrence
                            .set_video_id
                            .as_ref()
                            .map(|o| o.as_str().to_owned()),
                        s.occurrence.local_mapping_id.map(|k| k.get()),
                        s.occurrence.added_order,
                    ))
                }
            })
            .collect()
    }
}

fn item_to_song(item: &MediaItem) -> Option<SongItem> {
    match item {
        MediaItem::Song(s) => Some(s.as_ref().clone()),
        MediaItem::Episode(e) => Some(e.to_song_item(None)),
        _ => None,
    }
}

pub fn parse_podcast_page(
    response: &Value,
    podcast_id: &BrowseId,
    saved_episodes: &[EpisodeItem],
) -> PodcastPage {
    let parsed = parse_browse_response(response, None, true, false);
    let header_root = response.get("header");
    let responsive_hdr = response
        .get("contents")
        .and_then(|c| c.get("twoColumnBrowseResultsRenderer"))
        .and_then(|t| t.get("tabs"))
        .and_then(Value::as_array)
        .and_then(|tabs| tabs.first())
        .and_then(|t| t.get("tabRenderer"))
        .and_then(|tr| tr.get("content"))
        .and_then(|c| c.get("sectionListRenderer"))
        .and_then(|sl| sl.get("contents"))
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter()
                .find_map(|s| s.get("musicResponsiveHeaderRenderer"))
        });

    let candidates: Vec<&Value> = [
        responsive_hdr,
        header_root.and_then(|h| h.get("musicResponsiveHeaderRenderer")),
        header_root.and_then(|h| h.get("musicDetailHeaderRenderer")),
        header_root.and_then(|h| h.get("musicVisualHeaderRenderer")),
        header_root.and_then(|h| h.get("musicImmersiveHeaderRenderer")),
        header_root.and_then(|h| h.get("musicHeaderRenderer")),
    ]
    .into_iter()
    .flatten()
    .collect();

    let header_obj = candidates.first().copied();
    let title = header_obj
        .and_then(|h| h.get("title"))
        .and_then(run_text)
        .or_else(|| page_title(response))
        .or_else(|| {
            parsed
                .sections
                .iter()
                .flat_map(|(_, items)| items.iter())
                .find_map(|item| match item {
                    MediaItem::Podcast(p) => Some(p.title.clone()),
                    _ => None,
                })
        })
        .unwrap_or_else(|| "Podcast".to_owned());

    let thumbnail = candidates.iter().find_map(|c| {
        ["thumbnail", "straplineThumbnail"]
            .iter()
            .find_map(|field| {
                let thumb = c.get(*field)?;
                let inner = thumb
                    .get("musicThumbnailRenderer")
                    .or_else(|| thumb.get("croppedSquareThumbnailRenderer"))?;
                inner
                    .get("thumbnail")?
                    .get("thumbnails")?
                    .as_array()?
                    .last()?
                    .get("url")?
                    .as_str()
                    .map(upscale_thumb_w1000)
            })
    });

    let author_run = candidates
        .iter()
        .find_map(|c| c.get("straplineTextOne")?.get("runs")?.as_array()?.first());
    let podcast_author = author_run.and_then(|run| {
        let name = run
            .get("text")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())?;
        let id = browse_id(run.get("navigationEndpoint")).and_then(|s| ChannelId::new(s).ok());
        Some(ArtistTiny {
            id,
            name: name.to_owned(),
            thumbnail: thumbnail.clone(),
        })
    });

    let description = header_obj.and_then(|h| h.get("description")).and_then(|d| {
        run_text(d).or_else(|| {
            d.get("musicDescriptionShelfRenderer")
                .and_then(|r| r.get("description"))
                .and_then(run_text)
        })
    });

    let saved = header_obj
        .and_then(|h| h.get("buttons"))
        .and_then(Value::as_array)
        .and_then(|btns| {
            btns.iter().find_map(|b| {
                b.get("toggleButtonRenderer")
                    .and_then(|t| t.get("isToggled"))
                    .and_then(Value::as_bool)
            })
        })
        .unwrap_or_else(|| {
            header_obj
                .and_then(|h| h.get("menu"))
                .and_then(|m| m.get("menuRenderer"))
                .is_some_and(|mr| mr.to_string().contains("MUSIC_LIBRARY_STATUS_IN_LIBRARY"))
        });

    let saved_map: HashMap<&str, &EpisodeItem> =
        saved_episodes.iter().map(|e| (e.id.as_str(), e)).collect();
    let mut seen_ep_ids = HashSet::new();
    let mut episodes = Vec::new();
    for (_, items) in &parsed.sections {
        for item in items {
            let mut ep = match item {
                MediaItem::Episode(e) => {
                    let mut c = e.as_ref().clone();
                    if c.author.is_none() {
                        c.author.clone_from(&podcast_author);
                    }
                    c.podcast_id = Some(podcast_id.clone());
                    c
                }
                MediaItem::Song(s) => {
                    song_to_episode(s, podcast_author.clone(), Some(podcast_id.clone()))
                }
                _ => continue,
            };
            if !seen_ep_ids.insert(ep.id.as_str().to_owned()) {
                continue;
            }
            if let Some(saved_ep) = saved_map.get(ep.id.as_str()) {
                ep.saved = true;
                ep.playlist_set_video_id
                    .clone_from(&saved_ep.playlist_set_video_id);
            }
            episodes.push(ep);
        }
    }

    let channel_id = podcast_author
        .as_ref()
        .and_then(|a| a.id.clone())
        .filter(|id| id.as_str().starts_with("UC"));
    let episode_count = (!episodes.is_empty()).then(|| episodes.len().to_string());

    PodcastPage {
        podcast: PodcastItem {
            id: podcast_id.clone(),
            title,
            thumbnail,
            author: podcast_author.map(|a| a.name),
            channel_id,
            episode_count,
            library_added_at: None,
            library_updated_at: None,
        },
        episodes,
        description,
        saved,
        continuations: parsed
            .continuation_branches
            .into_iter()
            .map(|b| b.token)
            .collect(),
    }
}

pub fn song_to_episode(
    song: &SongItem,
    fallback_author: Option<ArtistTiny>,
    podcast_id: Option<BrowseId>,
) -> EpisodeItem {
    EpisodeItem {
        id: song.id.clone(),
        title: song.title.clone(),
        thumbnail: song.thumbnail.clone(),
        author: song.artists.first().cloned().or(fallback_author),
        publish_date_text: None,
        view_count_text: None,
        duration_secs: song.duration_secs,
        description: None,
        podcast_id,
        saved: false,
        playlist_set_video_id: song.occurrence.set_video_id.clone(),
        library_added_at: song.library_added_at,
        library_updated_at: song.library_updated_at,
        subtitle: None,
        duration_text: None,
        resume: song.resume.clone(),
        is_unavailable: song.is_unavailable,
    }
}

pub fn parse_search_summary(response: &Value) -> SearchSummaryPage {
    let contents = response
        .get("contents")
        .and_then(|c| c.get("tabbedSearchResultsRenderer"))
        .and_then(|t| t.get("tabs"))
        .and_then(Value::as_array)
        .and_then(|tabs| tabs.first())
        .and_then(|t| t.get("tabRenderer"))
        .and_then(|tr| tr.get("content"))
        .and_then(|c| c.get("sectionListRenderer"))
        .and_then(|sl| sl.get("contents"))
        .and_then(Value::as_array)
        .or_else(|| {
            response
                .get("contents")
                .and_then(|c| c.get("sectionListRenderer"))
                .and_then(|sl| sl.get("contents"))
                .and_then(Value::as_array)
        });

    let Some(sections) = contents else {
        return SearchSummaryPage {
            summaries: Vec::new(),
            online_search_failed: false,
        };
    };

    let mut summaries: Vec<SearchSummary> = Vec::new();
    let mut push_bucket = |title: &str, new_items: Vec<MediaItem>, is_top: bool| {
        if new_items.is_empty() {
            return;
        }
        if let Some(bucket) = summaries
            .iter_mut()
            .find(|s| s.title == title && s.is_top_result == is_top)
        {
            let mut seen: HashSet<String> =
                bucket.items.iter().map(|i| i.id_str().to_owned()).collect();
            for it in new_items {
                if seen.insert(it.id_str().to_owned()) {
                    bucket.items.push(it);
                }
            }
        } else {
            summaries.push(SearchSummary {
                title: title.to_owned(),
                items: dedupe_media_items(new_items),
                is_top_result: is_top,
            });
        }
    };

    let mut top_items = Vec::new();
    for section in sections {
        if let Some(card) = section.get("musicCardShelfRenderer") {
            let card_title = card
                .get("header")
                .and_then(|h| h.get("musicCardShelfHeaderBasicRenderer"))
                .and_then(|r| r.get("title"))
                .and_then(run_text)
                .unwrap_or_default();
            let mut card_val = card.clone();
            if let Value::Object(ref mut m) = card_val
                && let Some(on_tap) = card.get("onTap")
            {
                m.insert("navigationEndpoint".to_owned(), on_tap.clone());
            }
            if let Some(item) = parse_item(&card_val) {
                top_items.push(item);
            }
            if let Some(arr) = card.get("contents").and_then(Value::as_array) {
                let extra: Vec<MediaItem> = arr.iter().filter_map(parse_item).collect();
                push_bucket(&card_title, extra, false);
            }
            continue;
        }

        if let Some(shelf) = section.get("musicShelfRenderer") {
            let title = shelf.get("title").and_then(run_text).unwrap_or_default();
            if title.eq_ignore_ascii_case("Profiles") {
                continue;
            }
            let items: Vec<MediaItem> = shelf
                .get("contents")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(parse_item).collect())
                .unwrap_or_default();
            push_bucket(&title, items, false);
        }
    }

    if !top_items.is_empty() {
        let mut all = vec![SearchSummary {
            title: String::new(),
            items: dedupe_media_items(top_items),
            is_top_result: true,
        }];
        all.extend(summaries);
        summaries = all;
    }

    SearchSummaryPage {
        summaries,
        online_search_failed: false,
    }
}

pub fn parse_search_response(response: &Value, filter: Option<SearchFilter>) -> SearchResultPage {
    let cont_shelf = response
        .get("continuationContents")
        .and_then(|c| c.get("musicShelfContinuation"));
    let mut items = Vec::new();
    let mut continuation = cont_shelf.and_then(|s| find_continuation_tokens(s).into_iter().next());

    if let Some(shelf) = cont_shelf
        && let Some(arr) = shelf.get("contents").and_then(Value::as_array)
    {
        items.extend(arr.iter().filter_map(parse_item));
    }

    if items.is_empty() {
        let contents = response
            .get("contents")
            .and_then(|c| c.get("tabbedSearchResultsRenderer"))
            .and_then(|t| t.get("tabs"))
            .and_then(Value::as_array)
            .and_then(|tabs| tabs.first())
            .and_then(|t| t.get("tabRenderer"))
            .and_then(|tr| tr.get("content"))
            .and_then(|c| c.get("sectionListRenderer"))
            .and_then(|sl| sl.get("contents"))
            .and_then(Value::as_array)
            .or_else(|| {
                response
                    .get("contents")
                    .and_then(|c| c.get("sectionListRenderer"))
                    .and_then(|sl| sl.get("contents"))
                    .and_then(Value::as_array)
            });

        if let Some(sections) = contents {
            let mut shelves = Vec::new();
            for sec in sections {
                for key in [
                    "musicShelfRenderer",
                    "musicPlaylistShelfRenderer",
                    "musicCarouselShelfRenderer",
                ] {
                    if let Some(s) = sec.get(key) {
                        shelves.push(s);
                    }
                }
                if let Some(sub_arr) = sec
                    .get("itemSectionRenderer")
                    .and_then(|r| r.get("contents"))
                    .and_then(Value::as_array)
                {
                    for sub in sub_arr {
                        for key in [
                            "musicShelfRenderer",
                            "musicPlaylistShelfRenderer",
                            "musicCarouselShelfRenderer",
                        ] {
                            if let Some(s) = sub.get(key) {
                                shelves.push(s);
                            }
                        }
                    }
                }
            }
            for s in &shelves {
                if let Some(arr) = s.get("contents").and_then(Value::as_array) {
                    items.extend(arr.iter().filter_map(parse_item));
                }
            }
            if continuation.is_none() {
                continuation = shelves
                    .last()
                    .and_then(|s| find_continuation_tokens(s).into_iter().next());
            }
        }
    }

    if (items.is_empty()
        || matches!(
            filter,
            Some(SearchFilter::Podcast | SearchFilter::Episode | SearchFilter::Profile)
        ))
        && response.get("contents").is_some()
    {
        for key in [
            "musicResponsiveListItemRenderer",
            "musicTwoRowItemRenderer",
            "musicMultiRowListItemRenderer",
        ] {
            for r in find_all_objects(response, key) {
                if let Some(it) = parse_item(r) {
                    items.push(it);
                }
            }
        }
    }

    let items = dedupe_media_items(items);
    let filtered = match filter {
        Some(SearchFilter::Episode) => items
            .into_iter()
            .filter(|i| matches!(i, MediaItem::Episode(_)) || i.is_podcast())
            .collect(),
        _ => items,
    };

    SearchResultPage {
        items: filtered,
        continuation,
        online_search_failed: false,
    }
}

pub fn parse_search_suggestions(response: &Value) -> SearchSuggestions {
    let contents = response.get("contents").and_then(Value::as_array);
    let queries = contents
        .and_then(|c| c.first())
        .and_then(|s| s.get("searchSuggestionsSectionRenderer"))
        .and_then(|r| r.get("contents"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|el| {
                    el.get("searchSuggestionRenderer")?
                        .get("suggestion")
                        .and_then(run_text)
                })
                .collect()
        })
        .unwrap_or_default();

    let recommended_items = contents
        .and_then(|c| c.get(1))
        .and_then(|s| s.get("searchSuggestionsSectionRenderer"))
        .and_then(|r| r.get("contents"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|el| parse_item(el.get("musicResponsiveListItemRenderer")?))
                .collect()
        })
        .unwrap_or_default();

    SearchSuggestions {
        queries,
        recommended_items,
    }
}

pub fn parse_account_info(response: &Value) -> MetroResult<AccountInfo> {
    let header = find_first_object(response, "activeAccountHeaderRenderer")
        .ok_or_else(|| MetroError::Decode("missing activeAccountHeaderRenderer".to_owned()))?;
    let name = header
        .get("accountName")
        .and_then(run_text)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| MetroError::Decode("missing accountName in account menu".to_owned()))?;
    let handle = header.get("channelHandle").and_then(run_text);
    let email = header.get("email").and_then(run_text);
    let raw_id = handle.as_deref().or(email.as_deref()).unwrap_or(&name);
    let id = AccountId::new(raw_id)?;
    let thumb = header
        .get("accountPhoto")
        .and_then(|p| p.get("thumbnails"))
        .and_then(Value::as_array)
        .and_then(|arr| arr.last())
        .and_then(|t| t.get("url"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);

    Ok(AccountInfo {
        id,
        name,
        email,
        channel_handle: handle,
        thumbnail_url: thumb,
        page_id: None,
        is_selected: true,
    })
}

pub fn parse_accounts_list(response: &Value) -> Vec<AccountInfo> {
    let mut renderers = Vec::new();
    renderers.extend(find_all_objects(response, "accountItem"));
    renderers.extend(find_all_objects(response, "accountItemRenderer"));

    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for renderer in renderers {
        let name = renderer
            .get("accountName")
            .and_then(run_text)
            .or_else(|| renderer.get("channelHandle").and_then(run_text))
            .or_else(|| renderer.get("accountByline").and_then(run_text));
        let Some(name) = name.filter(|s| !s.trim().is_empty()) else {
            continue;
        };
        let handle = renderer.get("channelHandle").and_then(run_text);
        let endpoint = find_first_object(renderer, "selectActiveIdentityEndpoint");
        let page_id = token_value(endpoint, "pageIdToken", "pageId");
        let sync_id = token_value(endpoint, "datasyncIdToken", "datasyncIdToken")
            .map(|d| sanitize_data_sync_id(&d))
            .filter(|d| !d.is_empty());
        let signin_url = token_value(endpoint, "accountSigninToken", "signinUrl");
        let dedupe_key = page_id
            .clone()
            .or(sync_id.clone())
            .or(signin_url)
            .or_else(|| handle.clone())
            .unwrap_or_else(|| name.clone());
        if !seen.insert(dedupe_key.clone()) {
            continue;
        }
        let Ok(id) = AccountId::new(sync_id.unwrap_or(dedupe_key)) else {
            continue;
        };
        let thumb = renderer
            .get("accountPhoto")
            .and_then(|p| p.get("thumbnails"))
            .and_then(Value::as_array)
            .and_then(|arr| arr.last())
            .and_then(|t| t.get("url"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let is_selected = renderer
            .get("isSelected")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        out.push(AccountInfo {
            id,
            name,
            email: renderer.get("accountByline").and_then(run_text),
            channel_handle: handle,
            thumbnail_url: thumb,
            page_id,
            is_selected,
        });
    }
    out
}

fn token_value(endpoint: Option<&Value>, token_key: &str, value_key: &str) -> Option<String> {
    endpoint?
        .get("supportedTokens")?
        .as_array()?
        .iter()
        .find_map(|tok| {
            tok.get(token_key)?
                .get(value_key)?
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .map(ToOwned::to_owned)
        })
}
