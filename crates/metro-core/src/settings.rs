use crate::error::{MetroError, MetroResult};
use crate::fs_util::{atomic_write_bytes, now_epoch_ms, replace_file};
use crate::media::SongItem;
use crate::redact::SecretString;
use crate::win_dpapi::{SecretCipher, platform_secret_cipher};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

/// Matches `PlatformSettings.desktop.kt` `secretKeys` exactly so credentials never land in plaintext settings.
pub const SECRET_SETTING_KEYS: &[&str] = &[
    "discordPendingAuthSession",
    "innerTubeCookie",
    "visitorData",
    "dataSyncId",
    "innerTubeAuthUser",
    "lastFmSession",
    "spotifySession",
    "listenBrainzToken",
    "lyricsAiApiKey",
    "lyricsAiApiKeys",
    "lyricsOpenRouterOAuth",
    "lyricsOpenRouterOAuthSession",
    "lyricsDeepLApiKey",
    "accountName",
    "accountEmail",
    "accountChannelHandle",
    "accountThumbnail",
    "discordAccessToken",
    "discordRefreshToken",
    "listenTogetherDesktopSession",
    "deviceConnectPairedDevices",
    "listenTogetherPairedRoomCode",
    "listenTogetherAutoJoinPairedRoom",
];

const BACKUP_CREDENTIAL_KEYS: &[&str] = &[
    "innerTubeCookie",
    "visitorData",
    "dataSyncId",
    "innerTubeAuthUser",
    "lastFmSession",
    "listenBrainzToken",
    "lyricsAiApiKey",
    "lyricsAiApiKeys",
    "lyricsOpenRouterOAuth",
    "lyricsDeepLApiKey",
    "accountName",
    "accountEmail",
    "accountChannelHandle",
    "accountThumbnail",
    "discordAccessToken",
    "discordRefreshToken",
    "listenTogetherDesktopSession",
];

const NON_PORTABLE_PUBLIC_KEYS: &[&str] = &[
    "lastFmSessionExpired",
    "aiSlopBlocklistCache",
    "aiSlopBlocklistUpdatedAt",
    "speedDialArtworkRefreshTimes",
    "customDownloadPath",
    "carLightsDeviceAddress",
    "carLightsDeviceName",
    "knownUploadIdsJson",
    "hasNewUploads",
    "desktopOnboardingComplete",
    "desktopOnboardingInitialized",
    "desktopPendingOnboardingSentryConsent",
    "iosOnboardingComplete",
    "sentryEnabled",
    "iosCustomFontFile",
    "collectionCovers",
    "iosCustomFontName",
    "iosCustomFontRevision",
    "deviceConnectEnabled",
    "deviceConnectExperimentalEnabled",
    "deviceConnectDeviceId",
    "deviceConnectLastUsedDeviceId",
    "listenTogetherAutoJoinPairedRoom",
    "cachedAvailableUpdateJson",
    "cachedUpdateReleasesJson",
    "pendingUpdateReleaseJson",
    "installedNightlyDigest",
    "lastUpdateCheckTime",
    "devtoolsUnlocked",
    "devtoolsPlaybackClient",
    "devtoolsBenchmarkClients",
    "desktopRenderBackend",
    "playbackClientHealthJson",
    "appleMusicArtistCacheJson",
    "lastFmArtistCacheJson",
    "lastFmPhotoCacheJson",
    "autoBackupEnabled",
    "autoBackupFrequency",
    "autoBackupLastSuccessEpoch",
];

const RETIRED_PORTABLE_KEYS: &[&str] = &[
    "canvasCacheSize",
    "animatedCoverCacheSize",
    "keepScreenOn",
    "useLoginForBrowse",
    "enableAppleMusicArtwork",
    "appleMusicArtworkCacheJson",
    "showArtistPhotos",
    "lastFmPhotoAutoCycle",
    "lastFmPhotoCycleInterval",
    "artistLastFmPhotosJson",
    "showArtistSubscriberCount",
    "showMonthlyListeners",
    "lastFmShowOnHome",
    "lastFmArtistAvatarsJson",
    "enableMusicVideos",
    "autoPlayMusicVideos",
    "pureBlack",
    "desktopSidebarExpanded",
    "discordRpcActivityType",
    "discordRpcAppId",
    "discordRpcButton1Text",
    "discordRpcButton1Url",
    "discordRpcButton2Text",
    "discordRpcButton2Url",
    "highQualityJapaneseRomanization",
    "japaneseDictionaryStatus",
    "lastLibraryItemsJson",
    "handleAudioFocus",
    "discordRpcShowIdle",
    "discordRpcUseDetails",
    "discordRpcShowButtons",
    "pinnedAppItemIds",
    "historyActionPlacement",
    "listenTogetherActionPlacement",
    "statisticsActionPlacement",
    "discordRpcButton1Visible",
    "discordRpcButton2Visible",
    "topListLength",
    "shufflePlaylistFirst",
    "librarySortMode",
    "editPlaylistViewType",
    "sideMenuWelcomeSeen",
    "androidMiniPlayerVisible",
    "enableGoogleCast",
];

/// Resolves Metrolist desktop directories matching `XdgUtils.kt`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetroPaths {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub state_dir: PathBuf,
    pub cache_dir: PathBuf,
}

impl MetroPaths {
    pub fn from_env_or_defaults() -> MetroResult<Self> {
        let base = directories::BaseDirs::new().ok_or_else(|| {
            MetroError::Storage("unable to locate user home directory".to_owned())
        })?;
        let home = base.home_dir();
        Ok(Self {
            config_dir: resolve_xdg("XDG_CONFIG_HOME", home.join(".config")).join("metrolist"),
            data_dir: resolve_xdg("XDG_DATA_HOME", home.join(".local/share")).join("metrolist"),
            state_dir: resolve_xdg("XDG_STATE_HOME", home.join(".local/state")).join("metrolist"),
            cache_dir: resolve_xdg("XDG_CACHE_HOME", home.join(".cache")).join("metrolist"),
        })
    }

    pub fn from_root(root: &Path) -> Self {
        Self {
            config_dir: root.join("config/metrolist"),
            data_dir: root.join("data/metrolist"),
            state_dir: root.join("state/metrolist"),
            cache_dir: root.join("cache/metrolist"),
        }
    }

    pub fn database_file(&self) -> PathBuf {
        self.data_dir.join("metrolist.db")
    }

    pub fn settings_file(&self) -> PathBuf {
        self.config_dir.join("settings.properties")
    }

    pub fn secrets_file(&self) -> PathBuf {
        self.state_dir.join("secrets.properties")
    }

    pub fn restore_dir(&self) -> PathBuf {
        self.state_dir.join("pending-restore")
    }

    pub fn blob_file(&self, key: &str) -> MetroResult<PathBuf> {
        if key.is_empty() || key.contains(['/', '\\', '.']) {
            return Err(MetroError::InvalidInput(
                "invalid blob setting key".to_owned(),
            ));
        }
        Ok(self.config_dir.join("settings-blobs").join(key))
    }
}

fn resolve_xdg(var: &str, fallback: PathBuf) -> PathBuf {
    env::var_os(var)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or(fallback)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum SettingType {
    String,
    Boolean,
    Int,
    Long,
    Float,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortableSetting {
    pub key: String,
    #[serde(rename = "type")]
    pub kind: SettingType,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PortableSettings {
    pub format_version: i32,
    pub entries: Vec<PortableSetting>,
}

impl Default for PortableSettings {
    fn default() -> Self {
        Self {
            format_version: 1,
            entries: Vec::new(),
        }
    }
}

impl PortableSettings {
    pub fn validate(&self) -> MetroResult<()> {
        if self.format_version != 1 {
            return Err(MetroError::InvalidInput(format!(
                "unsupported settings backup format version {}",
                self.format_version
            )));
        }
        for entry in &self.entries {
            let valid = match entry.kind {
                SettingType::String => true,
                SettingType::Boolean => matches!(entry.value.as_str(), "true" | "false"),
                SettingType::Int => entry.value.parse::<i32>().is_ok(),
                SettingType::Long => entry.value.parse::<i64>().is_ok(),
                SettingType::Float => entry.value.parse::<f32>().is_ok_and(f32::is_finite),
            };
            if !valid {
                return Err(MetroError::InvalidInput(format!(
                    "invalid portable setting {}={}",
                    entry.key, entry.value
                )));
            }
        }
        Ok(())
    }
}

/// Atomic queue checkpoint binding revision, queue index, playback position, and queue snapshot together.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueCheckpoint {
    pub revision: u64,
    pub current_index: usize,
    pub position_ms: i64,
    pub shuffled: bool,
    pub items_json: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum QueueRepeatMode {
    #[default]
    Off,
    All,
    One,
}

/// Revision-bound queue snapshot (`StoredQueueSnapshot.kt`) storing distinct `songs` + `occurrences`
/// so duplicate queue entries never inflate storage or lose structural alignment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueStateSnapshot {
    pub revision: String,
    pub songs: Vec<SongItem>,
    pub occurrences: Vec<usize>,
    pub original_indices: Vec<usize>,
    pub current_index: Option<usize>,
    pub is_shuffled: bool,
    pub position_ms: i64,
    pub repeat_mode: QueueRepeatMode,
    #[serde(default)]
    pub queue_title: Option<String>,
    #[serde(default)]
    pub radio_seed_song_id: Option<String>,
    #[serde(default)]
    pub radio_playlist_id: Option<String>,
    #[serde(default)]
    pub radio_params: Option<String>,
    #[serde(default)]
    pub radio_queue_finite: bool,
}

impl QueueStateSnapshot {
    pub fn from_items(
        revision: impl Into<String>,
        original_items: &[SongItem],
        original_indices: Vec<usize>,
        current_index: Option<usize>,
        is_shuffled: bool,
        position_ms: i64,
        repeat_mode: QueueRepeatMode,
    ) -> Self {
        let mut songs = Vec::new();
        let mut occurrences = Vec::with_capacity(original_items.len());
        for item in original_items {
            if let Some(pos) = songs.iter().position(|s| s == item) {
                occurrences.push(pos);
            } else {
                occurrences.push(songs.len());
                songs.push(item.clone());
            }
        }
        let radio_queue_finite = original_indices.len() > 1;
        Self {
            revision: revision.into(),
            songs,
            occurrences,
            original_indices,
            current_index,
            is_shuffled,
            position_ms: position_ms.max(0),
            repeat_mode,
            queue_title: None,
            radio_seed_song_id: None,
            radio_playlist_id: None,
            radio_params: None,
            radio_queue_finite,
        }
    }

    pub fn original_songs(&self) -> MetroResult<Vec<SongItem>> {
        self.occurrences
            .iter()
            .map(|&idx| {
                self.songs.get(idx).cloned().ok_or_else(|| {
                    MetroError::Decode(format!(
                        "corrupt queue snapshot occurrence index {idx} >= {}",
                        self.songs.len()
                    ))
                })
            })
            .collect()
    }

    pub fn displayed_songs(&self) -> MetroResult<Vec<SongItem>> {
        let original = self.original_songs()?;
        self.original_indices
            .iter()
            .map(|&idx| {
                original.get(idx).cloned().ok_or_else(|| {
                    MetroError::Decode(format!(
                        "corrupt queue original_indices entry {idx} >= {}",
                        original.len()
                    ))
                })
            })
            .collect()
    }
}

/// Separate lightweight position update bound to a `QueueStateSnapshot::revision`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuePositionCheckpoint {
    pub revision: String,
    pub position_ms: i64,
    pub current_index: Option<usize>,
    pub repeat_mode: QueueRepeatMode,
}

pub struct SettingsStore {
    paths: MetroPaths,
    cipher: Box<dyn SecretCipher>,
    public: BTreeMap<String, String>,
    secrets: BTreeMap<String, SecretString>,
    pub recovery_warning: Option<String>,
}

impl std::fmt::Debug for SettingsStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SettingsStore")
            .field("paths", &self.paths)
            .field("public_count", &self.public.len())
            .field("secret_count", &self.secrets.len())
            .field("recovery_warning", &self.recovery_warning)
            .finish()
    }
}

impl SettingsStore {
    pub fn open(paths: MetroPaths) -> MetroResult<Self> {
        Self::open_with_cipher(paths, platform_secret_cipher())
    }

    pub fn open_with_cipher(paths: MetroPaths, cipher: Box<dyn SecretCipher>) -> MetroResult<Self> {
        fs::create_dir_all(&paths.config_dir)
            .map_err(|e| MetroError::Storage(format!("create config dir failed: {e}")))?;
        fs::create_dir_all(&paths.state_dir)
            .map_err(|e| MetroError::Storage(format!("create state dir failed: {e}")))?;

        let settings_file = paths.settings_file();
        let secrets_file = paths.secrets_file();
        let public = if settings_file.is_file() {
            let text = fs::read_to_string(&settings_file).map_err(|e| {
                MetroError::Storage(format!("read settings.properties failed: {e}"))
            })?;
            parse_properties(&text)
        } else {
            BTreeMap::new()
        };

        let (mut secrets, recovery_warning) =
            load_secrets_preserving_corrupt(&secrets_file, &*cipher)?;
        let mut store = Self {
            paths,
            cipher,
            public: BTreeMap::new(),
            secrets: BTreeMap::new(),
            recovery_warning,
        };

        // Only auto-migrate accidentally plaintext public secrets when secret store opened cleanly.
        if store.recovery_warning.is_none() {
            let mut moved_keys = Vec::new();
            for &key in SECRET_SETTING_KEYS {
                if let Some(val) = public.get(key) {
                    if !secrets.contains_key(key) {
                        secrets.insert(key.to_owned(), SecretString::new(val.clone()));
                    }
                    moved_keys.push(key.to_owned());
                }
            }
            store.public = public;
            store.secrets = secrets;
            if !moved_keys.is_empty() {
                store.flush_secrets()?;
                for key in &moved_keys {
                    if store.secrets.contains_key(key) {
                        store.public.remove(key);
                    }
                }
                store.flush_public()?;
            }
        } else {
            store.public = public;
            store.secrets = secrets;
        }

        Ok(store)
    }

    pub fn is_secret_key(key: &str) -> bool {
        SECRET_SETTING_KEYS.contains(&key)
    }

    pub fn paths(&self) -> &MetroPaths {
        &self.paths
    }

    pub fn get_public(&self, key: &str) -> Option<&str> {
        self.public.get(key).map(String::as_str)
    }

    pub fn get_bool(&self, key: &str, default: bool) -> bool {
        self.get_public(key)
            .and_then(|v| v.parse::<bool>().ok())
            .unwrap_or(default)
    }

    pub fn get_i64(&self, key: &str, default: i64) -> i64 {
        self.get_public(key)
            .and_then(|v| v.parse::<i64>().ok())
            .unwrap_or(default)
    }

    pub fn set_public(&mut self, key: &str, value: impl Into<String>) -> MetroResult<()> {
        if Self::is_secret_key(key) {
            return Err(MetroError::InvalidInput(format!(
                "refusing to write secret key '{key}' to public settings"
            )));
        }
        self.public.insert(key.to_owned(), value.into());
        self.flush_public()
    }

    pub fn remove_public(&mut self, key: &str) -> MetroResult<()> {
        self.public.remove(key);
        self.flush_public()
    }

    pub fn get_secret(&self, key: &str) -> Option<&SecretString> {
        self.secrets.get(key)
    }

    pub fn set_secret(&mut self, key: &str, value: SecretString) -> MetroResult<()> {
        if !Self::is_secret_key(key) {
            return Err(MetroError::InvalidInput(format!(
                "key '{key}' is not registered in SECRET_SETTING_KEYS"
            )));
        }
        self.secrets.insert(key.to_owned(), value);
        self.flush_secrets()
    }

    pub fn remove_secret(&mut self, key: &str) -> MetroResult<()> {
        self.secrets.remove(key);
        self.flush_secrets()
    }

    pub fn flush_public(&self) -> MetroResult<()> {
        let encoded = encode_properties(
            self.public.iter().map(|(k, v)| (k.as_str(), v.as_str())),
            "Metrolist desktop settings",
        );
        atomic_write_bytes(&self.paths.settings_file(), encoded.as_bytes())
    }

    pub fn flush_secrets(&self) -> MetroResult<()> {
        let mut plaintext = encode_properties(
            self.secrets.iter().map(|(k, v)| (k.as_str(), v.expose())),
            "Metrolist desktop secrets",
        )
        .into_bytes();
        let encrypted = self.cipher.protect(&plaintext);
        plaintext.fill(0);
        atomic_write_bytes(&self.paths.secrets_file(), &encrypted?)
    }

    /// Commits a queue checkpoint atomically only when `checkpoint.revision` is strictly newer.
    pub fn save_queue_checkpoint(&self, checkpoint: &QueueCheckpoint) -> MetroResult<()> {
        let path = self.paths.blob_file("persistentPlaybackState")?;
        if path.is_file()
            && let Ok(raw) = fs::read_to_string(&path)
            && let Ok(existing) = serde_json::from_str::<QueueCheckpoint>(&raw)
            && checkpoint.revision < existing.revision
        {
            return Err(MetroError::InvalidInput(format!(
                "stale queue checkpoint revision {} < {}",
                checkpoint.revision, existing.revision
            )));
        }
        let json = serde_json::to_vec(checkpoint)
            .map_err(|e| MetroError::Decode(format!("serialize queue checkpoint failed: {e}")))?;
        atomic_write_bytes(&path, &json)
    }

    pub fn load_queue_checkpoint(&self) -> MetroResult<Option<QueueCheckpoint>> {
        let path = self.paths.blob_file("persistentPlaybackState")?;
        if !path.is_file() {
            return Ok(None);
        }
        let raw = fs::read_to_string(&path)
            .map_err(|e| MetroError::Storage(format!("read queue checkpoint failed: {e}")))?;
        serde_json::from_str(&raw)
            .map(Some)
            .map_err(|e| MetroError::Decode(format!("corrupt queue checkpoint: {e}")))
    }

    /// Persists the compact queue snapshot atomically (or clears both queue and position blobs if `None`).
    pub fn save_split_queue_state(&self, state: Option<&QueueStateSnapshot>) -> MetroResult<()> {
        let queue_path = self.paths.blob_file("persistentPlaybackQueue")?;
        let pos_path = self.paths.blob_file("persistentPlaybackPosition")?;
        let Some(snapshot) = state else {
            if queue_path.is_file() {
                fs::remove_file(&queue_path).map_err(|e| {
                    MetroError::Storage(format!("remove queue snapshot failed: {e}"))
                })?;
            }
            if pos_path.is_file() {
                fs::remove_file(&pos_path).map_err(|e| {
                    MetroError::Storage(format!("remove position checkpoint failed: {e}"))
                })?;
            }
            return Ok(());
        };
        let bytes = serde_json::to_vec(snapshot)
            .map_err(|e| MetroError::Decode(format!("serialize queue snapshot failed: {e}")))?;
        atomic_write_bytes(&queue_path, &bytes)
    }

    /// Writes a lightweight position checkpoint only if the stored queue snapshot shares `checkpoint.revision`.
    pub fn save_split_queue_position(
        &self,
        checkpoint: &QueuePositionCheckpoint,
    ) -> MetroResult<()> {
        let queue_path = self.paths.blob_file("persistentPlaybackQueue")?;
        if !queue_path.is_file() {
            return Err(MetroError::InvalidInput(
                "cannot save queue position checkpoint without committed queue snapshot".to_owned(),
            ));
        }
        let raw_queue = fs::read_to_string(&queue_path)
            .map_err(|e| MetroError::Storage(format!("read queue snapshot failed: {e}")))?;
        let queue: QueueStateSnapshot = serde_json::from_str(&raw_queue)
            .map_err(|e| MetroError::Decode(format!("corrupt queue snapshot: {e}")))?;
        if queue.revision != checkpoint.revision {
            return Err(MetroError::InvalidInput(format!(
                "stale queue position revision '{}' != '{}'",
                checkpoint.revision, queue.revision
            )));
        }
        if checkpoint
            .current_index
            .is_some_and(|idx| idx >= queue.original_indices.len())
        {
            return Err(MetroError::InvalidInput(
                "position checkpoint index out of bounds".to_owned(),
            ));
        }
        let pos_path = self.paths.blob_file("persistentPlaybackPosition")?;
        let bytes = serde_json::to_vec(checkpoint).map_err(|e| {
            MetroError::Decode(format!("serialize position checkpoint failed: {e}"))
        })?;
        atomic_write_bytes(&pos_path, &bytes)
    }

    /// Restores the queue snapshot and merges the separate position checkpoint ONLY when it parses
    /// cleanly, shares `state.revision`, and carries a valid displayed index.
    pub fn load_split_queue_state(&self) -> MetroResult<Option<QueueStateSnapshot>> {
        let queue_path = self.paths.blob_file("persistentPlaybackQueue")?;
        if !queue_path.is_file() {
            return Ok(None);
        }
        let raw_queue = fs::read_to_string(&queue_path)
            .map_err(|e| MetroError::Storage(format!("read queue snapshot failed: {e}")))?;
        if raw_queue.trim().is_empty() {
            return Ok(None);
        }
        let mut state: QueueStateSnapshot = serde_json::from_str(&raw_queue)
            .map_err(|e| MetroError::Decode(format!("corrupt queue snapshot: {e}")))?;
        let pos_path = self.paths.blob_file("persistentPlaybackPosition")?;
        if pos_path.is_file()
            && let Ok(raw_pos) = fs::read_to_string(&pos_path)
            && let Ok(cp) = serde_json::from_str::<QueuePositionCheckpoint>(&raw_pos)
            && cp.revision == state.revision
            && cp
                .current_index
                .is_none_or(|idx| idx < state.original_indices.len())
        {
            state.current_index = cp.current_index;
            state.position_ms = cp.position_ms.max(0);
            state.repeat_mode = cp.repeat_mode;
        }
        Ok(Some(state))
    }

    pub fn export_portable_settings(&self) -> PortableSettings {
        let excluded: BTreeSet<&str> = SECRET_SETTING_KEYS
            .iter()
            .copied()
            .chain(NON_PORTABLE_PUBLIC_KEYS.iter().copied())
            .filter(|k| !BACKUP_CREDENTIAL_KEYS.contains(k))
            .collect();

        let entries = self
            .public
            .iter()
            .filter(|(k, _)| !excluded.contains(k.as_str()))
            .map(|(k, v)| PortableSetting {
                key: k.clone(),
                kind: infer_setting_type(v),
                value: v.clone(),
            })
            .collect();
        PortableSettings {
            format_version: 1,
            entries,
        }
    }

    pub fn import_portable_settings(&mut self, backup: &PortableSettings) -> MetroResult<()> {
        backup.validate()?;
        let excluded: BTreeSet<&str> = SECRET_SETTING_KEYS
            .iter()
            .copied()
            .chain(NON_PORTABLE_PUBLIC_KEYS.iter().copied())
            .filter(|k| !BACKUP_CREDENTIAL_KEYS.contains(k))
            .collect();

        let mut keep_screen_legacy = None;
        let mut has_keep_screen_mode = false;
        let mut has_pure_black = false;

        for entry in &backup.entries {
            if entry.key == "keepScreenOn" && entry.value == "true" {
                keep_screen_legacy = Some("2".to_owned());
            } else if entry.key == "keepScreenOnMode" {
                has_keep_screen_mode = true;
            } else if entry.key == "pureBlack" && entry.value == "true" {
                has_pure_black = true;
            }
            if excluded.contains(entry.key.as_str())
                || RETIRED_PORTABLE_KEYS.contains(&entry.key.as_str())
            {
                continue;
            }
            if Self::is_secret_key(&entry.key) {
                self.secrets
                    .insert(entry.key.clone(), SecretString::new(entry.value.clone()));
            } else {
                self.public.insert(entry.key.clone(), entry.value.clone());
            }
        }
        if !has_keep_screen_mode && let Some(mode) = keep_screen_legacy {
            self.public.insert("keepScreenOnMode".to_owned(), mode);
        }
        if has_pure_black {
            self.public.insert("themeMode".to_owned(), "2".to_owned());
        }
        self.flush_public()?;
        if !self.secrets.is_empty() {
            self.flush_secrets()?;
        }
        Ok(())
    }
}

fn load_secrets_preserving_corrupt(
    path: &Path,
    cipher: &dyn SecretCipher,
) -> MetroResult<(BTreeMap<String, SecretString>, Option<String>)> {
    if !path.is_file() {
        return Ok((BTreeMap::new(), None));
    }
    let raw = match fs::read(path) {
        Ok(b) => b,
        Err(err) => {
            return Err(MetroError::Storage(format!(
                "failed to read secrets file {}: {err}",
                path.display()
            )));
        }
    };
    let decrypted = match cipher.unprotect(&raw) {
        Ok(bytes) => bytes,
        Err(err) => {
            let backup_name = format!(
                "{}.corrupt-{}",
                path.file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("secrets.properties"),
                now_epoch_ms()
            );
            let corrupt_dest = path.with_file_name(backup_name);
            let _ = replace_file(path, &corrupt_dest);
            return Ok((
                BTreeMap::new(),
                Some(format!(
                    "Unreadable credentials preserved at {} ({err})",
                    corrupt_dest.display()
                )),
            ));
        }
    };

    let Ok(text) = String::from_utf8(decrypted) else {
        return Ok((
            BTreeMap::new(),
            Some("Decrypted secrets were not valid UTF-8; refusing to overwrite".to_owned()),
        ));
    };
    let map = parse_properties(&text)
        .into_iter()
        .map(|(k, v)| (k, SecretString::new(v)))
        .collect();
    Ok((map, None))
}

fn infer_setting_type(value: &str) -> SettingType {
    if value == "true" || value == "false" {
        SettingType::Boolean
    } else if value.parse::<i32>().is_ok() {
        SettingType::Int
    } else if value.parse::<i64>().is_ok() {
        SettingType::Long
    } else {
        SettingType::String
    }
}

pub fn parse_properties(text: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with('!') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            map.insert(k.trim().to_owned(), unescape_prop_value(v.trim_start()));
        }
    }
    map
}

pub fn encode_properties<'a>(
    entries: impl Iterator<Item = (&'a str, &'a str)>,
    comment: &str,
) -> String {
    let mut out = format!("#{comment}\n");
    for (k, v) in entries {
        out.push_str(k);
        out.push('=');
        out.push_str(&escape_prop_value(v));
        out.push('\n');
    }
    out
}

fn escape_prop_value(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    for ch in v.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(ch),
        }
    }
    out
}

fn unescape_prop_value(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    let mut chars = v.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('\\') => out.push('\\'),
                Some('=') => out.push('='),
                Some(':') => out.push(':'),
                Some(other) => out.push(other),
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}
