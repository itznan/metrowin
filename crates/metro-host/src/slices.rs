use metro_core::{MetroError, MetroResult, SettingsStore};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::{Mutex, RwLock};

/// Ordered Phase 8 vertical slices (`backend-migration-plan.md` line 184).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MigrationSlice {
    LocalReadOnly,
    SearchAndBrowse,
    LibraryWrites,
    SessionAuth,
    StreamResolution,
    Integrations,
}

impl MigrationSlice {
    pub const ORDERED: [Self; 6] = [
        Self::LocalReadOnly,
        Self::SearchAndBrowse,
        Self::LibraryWrites,
        Self::SessionAuth,
        Self::StreamResolution,
        Self::Integrations,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::LocalReadOnly => "local_read_only",
            Self::SearchAndBrowse => "search_and_browse",
            Self::LibraryWrites => "library_writes",
            Self::SessionAuth => "session_auth",
            Self::StreamResolution => "stream_resolution",
            Self::Integrations => "integrations",
        }
    }

    pub fn setting_key(self) -> &'static str {
        match self {
            Self::LocalReadOnly => "rustSlice.localReadOnly",
            Self::SearchAndBrowse => "rustSlice.searchAndBrowse",
            Self::LibraryWrites => "rustSlice.libraryWrites",
            Self::SessionAuth => "rustSlice.sessionAuth",
            Self::StreamResolution => "rustSlice.streamResolution",
            Self::Integrations => "rustSlice.integrations",
        }
    }

    fn index(self) -> usize {
        Self::ORDERED
            .iter()
            .position(|&s| s == self)
            .expect("all variants in ORDERED")
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackendOwner {
    #[default]
    Kotlin,
    Rust,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SliceChangeReport {
    pub slice: MigrationSlice,
    pub owner: BackendOwner,
    pub cascaded_rollbacks: Vec<MigrationSlice>,
}

/// Persisted single-owner slice registry ensuring Kotlin and Rust never dual-own a workflow.
#[derive(Debug)]
pub struct SliceOwnershipManager {
    owners: RwLock<BTreeMap<MigrationSlice, BackendOwner>>,
}

impl SliceOwnershipManager {
    pub fn load(settings: &SettingsStore) -> Self {
        let mut map = BTreeMap::new();
        for slice in MigrationSlice::ORDERED {
            let owner = if settings.get_bool(slice.setting_key(), false) {
                BackendOwner::Rust
            } else {
                BackendOwner::Kotlin
            };
            map.insert(slice, owner);
        }
        // Normalize interrupted partial persisted flags: any downstream slice missing its prerequisite rolls back safely.
        let mut prereq_ok = true;
        for slice in MigrationSlice::ORDERED {
            let cur = map.get(&slice).copied().unwrap_or(BackendOwner::Kotlin);
            if cur == BackendOwner::Rust && !prereq_ok {
                map.insert(slice, BackendOwner::Kotlin);
            }
            if map.get(&slice).copied().unwrap_or(BackendOwner::Kotlin) != BackendOwner::Rust {
                prereq_ok = false;
            }
        }
        Self {
            owners: RwLock::new(map),
        }
    }

    pub fn snapshot(&self) -> BTreeMap<MigrationSlice, BackendOwner> {
        self.owners.read().expect("slice ownership lock").clone()
    }

    pub fn owner_of(&self, slice: MigrationSlice) -> BackendOwner {
        self.owners
            .read()
            .expect("slice ownership lock")
            .get(&slice)
            .copied()
            .unwrap_or(BackendOwner::Kotlin)
    }

    pub fn require_rust(&self, slice: MigrationSlice) -> MetroResult<()> {
        if self.owner_of(slice) == BackendOwner::Rust {
            Ok(())
        } else {
            Err(MetroError::Unsupported(format!(
                "slice '{}' is owned by Kotlin; refuse dual-execution",
                slice.as_str()
            )))
        }
    }

    /// Switches ownership of `slice` and persists cleanly in `SettingsStore`.
    /// Enabling requires all prerequisite slices to be `Rust`.
    /// Rolling back to `Kotlin` automatically cascades any dependent downstream slices to `Kotlin`
    /// so mixed ownership cannot cause stale writes or split credentials.
    pub fn set_owner(
        &self,
        settings: &Mutex<SettingsStore>,
        slice: MigrationSlice,
        target: BackendOwner,
    ) -> MetroResult<SliceChangeReport> {
        let idx = slice.index();
        let mut next = self.snapshot();
        let mut cascaded = Vec::new();

        match target {
            BackendOwner::Rust => {
                for &prereq in &MigrationSlice::ORDERED[..idx] {
                    if next.get(&prereq).copied() != Some(BackendOwner::Rust) {
                        return Err(MetroError::InvalidInput(format!(
                            "cannot enable slice '{}' while prerequisite '{}' is owned by Kotlin",
                            slice.as_str(),
                            prereq.as_str()
                        )));
                    }
                }
                next.insert(slice, BackendOwner::Rust);
            }
            BackendOwner::Kotlin => {
                next.insert(slice, BackendOwner::Kotlin);
                for &downstream in &MigrationSlice::ORDERED[idx + 1..] {
                    if next.get(&downstream).copied() == Some(BackendOwner::Rust) {
                        next.insert(downstream, BackendOwner::Kotlin);
                        cascaded.push(downstream);
                    }
                }
            }
        }

        {
            let mut store = settings
                .lock()
                .map_err(|_| MetroError::Storage("settings store lock poisoned".to_owned()))?;
            store.set_public(
                slice.setting_key(),
                if target == BackendOwner::Rust {
                    "true"
                } else {
                    "false"
                },
            )?;
            for &down in &cascaded {
                store.set_public(down.setting_key(), "false")?;
            }
        }

        *self.owners.write().expect("slice ownership lock") = next;
        Ok(SliceChangeReport {
            slice,
            owner: target,
            cascaded_rollbacks: cascaded,
        })
    }
}
