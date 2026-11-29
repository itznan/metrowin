use metro_core::{
    AccountId, BrowseId, ChannelId, ContinuationOwnership, ContinuationToken, Paged, PlaylistId,
    SearchFilter,
};
use metro_yt::parsers::audience::{
    clean_audience_count, monthly_audience_text, parse_audience_count,
};
use metro_yt::parsers::browse::{
    parse_account_info, parse_accounts_list, parse_album_header, parse_artist_page,
    parse_browse_page, parse_browse_response, parse_home_page, parse_playlist_sections,
    parse_podcast_page, parse_search_response, parse_search_suggestions, parse_search_summary,
};
use metro_yt::parsers::radio::parse_radio_queue_response;
use metro_yt::{parse_hls_master_playlist, parse_sabr_response_packet, parse_ump_parts};
use proptest::prelude::*;
use serde_json::{Map, Value};

fn arb_json_value(depth: u32) -> impl Strategy<Value = Value> {
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::Bool),
        any::<i64>().prop_map(|n| Value::Number(n.into())),
        ".{0,40}".prop_map(Value::String),
    ];
    leaf.prop_recursive(depth, 64, 8, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..6).prop_map(Value::Array),
            prop::collection::btree_map(
                prop_oneof![
                    Just("contents".to_owned()),
                    Just("text".to_owned()),
                    Just("runs".to_owned()),
                    Just("videoId".to_owned()),
                    Just("browseId".to_owned()),
                    Just("continuation".to_owned()),
                    Just("navigationEndpoint".to_owned()),
                    Just("header".to_owned()),
                    ".{0,16}",
                ],
                inner,
                0..6,
            )
            .prop_map(|m| Value::Object(Map::from_iter(m))),
        ]
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn untrusted_innertube_json_never_panics_any_parser(val in arb_json_value(4)) {
        let ch = ChannelId::new("UC_fuzz_artist").unwrap();
        let br = BrowseId::new("MPREb_fuzz_album").unwrap();
        let pl = PlaylistId::new("VLPL_fuzz_pl").unwrap();

        let _ = parse_home_page(&val, None);
        let _ = parse_browse_page(&val, None);
        let _ = parse_browse_response(&val, Some("Fuzz"), true, true);
        let _ = parse_artist_page(&val, &ch, false);
        let _ = parse_album_header(&val, &br);
        let _ = parse_playlist_sections(&val, &pl);
        let _ = parse_podcast_page(&val, &br, &[]);
        let _ = parse_search_summary(&val);
        let _ = parse_search_response(&val, Some(SearchFilter::Song));
        let _ = parse_search_suggestions(&val);
        let _ = parse_radio_queue_response(&val);
        let _ = parse_account_info(&val);
        let _ = parse_accounts_list(&val);
    }

    #[test]
    fn arbitrary_bytes_never_panic_hls_sabr_or_audience_parsers(
        part_type in 0u32..80,
        raw_bytes in prop::collection::vec(any::<u8>(), 0..512),
        raw_text in "\\PC{0,128}",
    ) {
        let _ = parse_ump_parts(&raw_bytes);
        let _ = parse_sabr_response_packet(part_type, &raw_bytes, &[]);
        let _ = parse_hls_master_playlist(
            "https://manifest.googlevideo.com/api/manifest/hls_variant/index.m3u8",
            &raw_text,
        );
        let _ = parse_audience_count(Some(&raw_text));
        let _ = clean_audience_count(Some(&raw_text));
        let _ = monthly_audience_text(Some(&raw_text), "monthly listeners");

        if let Ok(val) = serde_json::from_slice::<Value>(&raw_bytes) {
            let _ = parse_search_response(&val, None);
            let _ = parse_home_page(&val, None);
        }
    }

    #[test]
    fn paged_continuation_ownership_and_append_invariants_hold(
        items1 in prop::collection::vec("[a-z0-9]{1,8}", 0..16),
        items2 in prop::collection::vec("[a-z0-9]{1,8}", 0..16),
        acct1 in prop::option::of("acct_[a-z]{1,4}"),
        acct2 in prop::option::of("acct_[a-z]{1,4}"),
        cur in prop::option::of("[a-zA-Z0-9_-]{1,12}"),
    ) {
        let own1 = match acct1 {
            Some(a) => ContinuationOwnership::Account(AccountId::new(a).unwrap()),
            None => ContinuationOwnership::Anonymous,
        };
        let own2 = match acct2 {
            Some(a) => ContinuationOwnership::Account(AccountId::new(a).unwrap()),
            None => ContinuationOwnership::Anonymous,
        };
        let cursors: Vec<ContinuationToken> = cur
            .into_iter()
            .filter_map(|c| ContinuationToken::new(c).ok())
            .collect();
        let mut base = Paged::with_cursors(items1.clone(), own1.clone(), cursors);
        let next = Paged::complete(items2.clone(), own2.clone());
        let expected_len = items1.len() + items2.len();
        let res = base.append_page::<fn(&String) -> &str>(next, None);
        if own1 == own2 {
            prop_assert!(res.is_ok());
            prop_assert_eq!(base.items.len(), expected_len);
        } else {
            prop_assert!(res.is_err());
            prop_assert_eq!(base.items.len(), items1.len());
        }
    }
}
