# Stream Resolution HTTP 400

## Issue

Resolving audio for video `K8v_DaCcORQ` could fail with HTTP 400 from
`/youtubei/v1/player`, despite session authentication and other backend
requests working.

## Investigation

- The supplied Netscape cookie authenticated successfully; account-info lookup
  succeeded.
- YouTube returned HTTP 400 `INVALID_ARGUMENT` for several native player
  profiles.
- The WebRemix player request succeeded, but returned cipher-only adaptive
  formats together with a SABR streaming endpoint.
- When no player decipher script was available, the resolver treated the
  `signatureCipher` field as a reason not to use SABR. It then tried other
  profiles and could return their HTTP 400 as the final error.

## Fix

The resolver now selects SABR when adaptive formats have no direct URLs,
deciphering is unavailable, and SABR is allowed. This lets WebRemix's
successful response provide the audio stream without trying to decipher an
encrypted URL.

The player request also forwards optional song `params`, encodes
`signatureTimestamp` as an integer, and `ContentHints::default()` now matches
its Serde defaults for SABR and progressive playback.

## Verification

- Authenticated account-info request succeeded using the supplied cookie file.
- Authenticated resolution of `K8v_DaCcORQ` succeeded and returned a SABR
  resource.
- `cargo test -p metro-yt` passed, including a regression test for
  cipher-only formats with SABR available.
- `cargo fmt --all -- --check` passed.

The cookie file was used locally for testing; its contents are not included
here.
