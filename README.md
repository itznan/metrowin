# MetroWin

A Windows YouTube Music client featuring a native **Dynamic Island** overlay (`MetroWinIsland`) paired with a **Rust backend** (`metro-host`).

## Credits & Architecture

- **Backend ([`crates/`](./crates))**: Built by migrating and adapting the backend architecture, domain models, InnerTube client, persistence schema, and services from **[Metrolist](https://github.com/mostafaalagamy/Metrolist)** into Rust (`metro-core`, `metro-yt`, `metro-services`, `metro-host`), with `yt-dlp` used for audio stream resolution and persistent local audio caching.
- **Frontend ([`frontend/`](./frontend))**: Native Windows `tao` + `wry` (WebView2) Dynamic Island UI (`MetroWinIsland`) communicating with `metro-host.exe` over stdin/stdout NDJSON-RPC.

## Features

- **Dynamic Island Player**: Morphing pill-to-player UI with blurred cover-art background, smooth audio fade-in/fade-out, vertical volume slider, shuffle/repeat, and `Ctrl+Shift+M` + hardware media-key shortcuts.
- **Home, Queue, Lyrics & Search**: No-scroll 2×3 Home grid with mood filters (`browse.home`), persistent Queue/History/Liked views (`MetroDb` SQLite), synced LRC Lyrics (`integration.lyrics.fetch`), and YouTube Music search (`browse.search_filtered`).
- **Offline Persistence**: Caches cover images (`%LOCALAPPDATA%\MetroWinIsland\img-cache\`), `yt-dlp` audio (`%LOCALAPPDATA%\MetroWin\audio-cache\`), and queue/history/lyrics in SQLite.

## Build & Run (Windows)

**Prerequisites:** Rust toolchain, WebView2 Runtime (built into Windows 11), and [`yt-dlp`](https://github.com/yt-dlp/yt-dlp) on `PATH` (or `C:\Program Files\ytdlp\yt-dlp.exe`).

```powershell
# 1. Build backend host
cargo build --release --manifest-path Cargo.toml -p metro-host

# 2. Build frontend Dynamic Island
cargo build --release --manifest-path frontend/Cargo.toml

# 3. Copy metro-host.exe beside MetroWinIsland.exe and run
Copy-Item target/release/metro-host.exe frontend/target/release/metro-host.exe -Force
& ".\frontend\target\release\MetroWinIsland.exe"
```

## License

See [Metrolist](https://github.com/mostafaalagamy/Metrolist) and `Cargo.toml` (`GPL-3.0-or-later`).
