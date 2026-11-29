use crate::error::{MetroError, MetroResult};
use crate::ids::{AccountId, ContinuationToken};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// Identifies which account/visitor session owns a paginated continuation chain.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum ContinuationOwnership {
    #[default]
    Anonymous,
    Account(AccountId),
    Visitor(String),
}

/// Explicit completion state separating complete feeds, pending cursors, and failed continuations.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PageCompletion {
    #[default]
    Complete,
    HasMore {
        cursors: Vec<ContinuationToken>,
    },
    FailedPartial {
        failed_cursor: ContinuationToken,
        remaining_cursors: Vec<ContinuationToken>,
        retryable: bool,
        message: String,
    },
}

/// Typed paginated container preserving order, optional duplicate occurrences, and cursor ownership.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Paged<T> {
    pub items: Vec<T>,
    pub ownership: ContinuationOwnership,
    pub completion: PageCompletion,
    #[serde(default)]
    pub is_offline: bool,
}

impl<T> Paged<T> {
    pub fn complete(items: Vec<T>, ownership: ContinuationOwnership) -> Self {
        Self {
            items,
            ownership,
            completion: PageCompletion::Complete,
            is_offline: false,
        }
    }

    pub fn with_cursors(
        items: Vec<T>,
        ownership: ContinuationOwnership,
        cursors: Vec<ContinuationToken>,
    ) -> Self {
        let completion = if cursors.is_empty() {
            PageCompletion::Complete
        } else {
            PageCompletion::HasMore { cursors }
        };
        Self {
            items,
            ownership,
            completion,
            is_offline: false,
        }
    }

    pub fn has_more(&self) -> bool {
        matches!(self.completion, PageCompletion::HasMore { ref cursors } if !cursors.is_empty())
    }

    pub fn next_cursor(&self) -> Option<&ContinuationToken> {
        match &self.completion {
            PageCompletion::HasMore { cursors } => cursors.first(),
            PageCompletion::FailedPartial { failed_cursor, .. } => Some(failed_cursor),
            PageCompletion::Complete => None,
        }
    }

    pub fn can_retry_failed_cursor(&self) -> Option<&ContinuationToken> {
        match &self.completion {
            PageCompletion::FailedPartial {
                failed_cursor,
                retryable: true,
                ..
            } => Some(failed_cursor),
            _ => None,
        }
    }

    pub fn verify_owner(&self, expected: &ContinuationOwnership) -> MetroResult<()> {
        if &self.ownership != expected {
            return Err(MetroError::AuthExpired(
                "continuation rejected: session ownership changed".to_owned(),
            ));
        }
        Ok(())
    }

    /// Merges a continuation page while enforcing session ownership and optional deduplication.
    /// Passing `dedupe_key = None` preserves duplicate occurrences (required for playlists).
    pub fn append_page<F>(&mut self, next: Self, dedupe_key: Option<F>) -> MetroResult<()>
    where
        F: Fn(&T) -> &str,
    {
        next.verify_owner(&self.ownership)?;
        if let Some(key_fn) = dedupe_key {
            let mut seen: HashSet<String> = self
                .items
                .iter()
                .map(|item| key_fn(item).to_owned())
                .collect();
            for item in next.items {
                if seen.insert(key_fn(&item).to_owned()) {
                    self.items.push(item);
                }
            }
        } else {
            self.items.extend(next.items);
        }
        self.completion = next.completion;
        self.is_offline = self.is_offline || next.is_offline;
        Ok(())
    }
}

/// Prefetch heuristic matching `PlaylistPage.kt` lines 66-69.
pub fn should_load_playlist_page(last_visible_song_index: usize, loaded_song_count: usize) -> bool {
    if loaded_song_count == 0 {
        return false;
    }
    let buffer = (loaded_song_count / 4).min(25);
    let threshold = loaded_song_count.saturating_sub(buffer).max(1) - 1;
    last_visible_song_index >= threshold
}
