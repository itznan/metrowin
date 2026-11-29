use metro_core::lyrics::{parse_lrc_entries, to_plain_text};
use metro_services::{
    decode_text_bytes, generate_shazam_signature, parse_amazon_music_json_or_html,
    parse_apple_music_html_or_json, parse_csv_playlist, parse_deezer_json, parse_json_playlist,
    parse_m3u_playlist, parse_shazam_response, parse_spotify_html_or_json,
    parse_tidal_html_or_json, parse_universal_playlist, romanize_kana,
};
use proptest::prelude::*;

proptest! {
    #![proptest_config(ProptestConfig::with_cases(96))]

    #[test]
    fn fuzz_untrusted_playlist_and_import_bytes_never_panic(
        bytes in prop::collection::vec(any::<u8>(), 0..512),
        text in "\\PC{0,256}",
    ) {
        let _ = decode_text_bytes(&bytes);
        let _ = parse_universal_playlist(&bytes, Some("untrusted.csv"));
        let _ = parse_universal_playlist(text.as_bytes(), Some("untrusted.m3u"));

        let _ = parse_csv_playlist(&text, "FuzzCSV", None);
        let _ = parse_m3u_playlist(&text, "FuzzM3U");
        let _ = parse_json_playlist(&text, "FuzzJSON");
        let _ = parse_spotify_html_or_json(&text, None);
        let _ = parse_deezer_json(&text);
        let _ = parse_apple_music_html_or_json(&text);
        let _ = parse_tidal_html_or_json(&text, 100);
        let _ = parse_amazon_music_json_or_html(&text);
    }

    #[test]
    fn fuzz_lyrics_kana_and_recognition_inputs_never_panic(
        text in "\\PC{0,256}",
        pcm in prop::collection::vec(any::<u8>(), 0..512),
    ) {
        let entries = parse_lrc_entries(&text);
        let _ = to_plain_text(&entries);
        let _ = romanize_kana(&text);
        let _ = parse_shazam_response(&text);
        let res = generate_shazam_signature(&pcm);
        if pcm.len() >= 2 && pcm.len().is_multiple_of(2) {
            prop_assert!(res.is_ok());
        } else {
            prop_assert!(res.is_err());
        }
    }
}
