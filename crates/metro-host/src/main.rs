use metro_core::{MetroDb, MetroPaths, SettingsStore};
use metro_host::{HostAdapter, HostAdapterConfig, run_ndjson_loop};
use metro_yt::{HttpTransportConfig, InnerTubeClient, YouTubeLocale};
use std::sync::{Arc, Mutex};
use tokio::io::{BufReader, stdin, stdout};

#[tokio::main]
async fn main() {
    let paths = match MetroPaths::from_env_or_defaults() {
        Ok(p) => p,
        Err(err) => {
            eprintln!("failed to resolve MetroWin paths: {err}");
            std::process::exit(1);
        }
    };
    let db = match MetroDb::open(&paths.database_file()) {
        Ok(db) => db,
        Err(err) => {
            eprintln!("failed to open MetroWin database: {err}");
            std::process::exit(1);
        }
    };
    let settings = match SettingsStore::open(paths.clone()) {
        Ok(store) => Arc::new(Mutex::new(store)),
        Err(err) => {
            eprintln!("failed to open MetroWin settings: {err}");
            std::process::exit(1);
        }
    };
    let yt_client =
        match InnerTubeClient::new(HttpTransportConfig::default(), YouTubeLocale::default()) {
            Ok(c) => Arc::new(c),
            Err(err) => {
                eprintln!("failed to initialize InnerTubeClient: {err}");
                std::process::exit(1);
            }
        };
    let cfg = HostAdapterConfig::with_downloads_dir(paths.data_dir.join("downloads"));
    let adapter = match HostAdapter::new(db, settings, yt_client, None, cfg) {
        Ok(a) => Arc::new(a),
        Err(err) => {
            eprintln!("failed to start HostAdapter: {err}");
            std::process::exit(1);
        }
    };

    if let Err(err) = run_ndjson_loop(adapter, BufReader::new(stdin()), stdout()).await {
        eprintln!("metro-host transport error: {err}");
        std::process::exit(1);
    }
}
