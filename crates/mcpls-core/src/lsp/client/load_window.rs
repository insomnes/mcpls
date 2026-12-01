//! Reader-side view of whether one connection's server is loading.
//!
//! The message loop feeds it in the order frames arrive, so every frame that
//! precedes a response is visible to the request that response completes. The
//! diagnostics pump's indexing tracker cannot give that guarantee: it runs
//! behind a channel.
//!
//! It watches `$/progress` work and `experimental/serverStatus`; once a status
//! reading was seen, progress frames only keep that reading fresh.

use std::collections::HashMap;
use std::pin::pin;
use std::sync::Mutex as StdMutex;

use lsp_types::{ProgressParams, ProgressToken};
use tokio::sync::Notify;
use tokio::time::{Instant, timeout_at};

use crate::bridge::INDEXING_STALENESS_BOUND;
use crate::lsp::types::{
    LspNotification, PROGRESS_OPEN_CAP, PROGRESS_TOKEN_MAX_LEN, ProgressKind, ServerStatusReading,
};
use crate::util::lock_std;

/// A point in the order of loads begun.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ProgressMark(u64);

/// What keeps open work counting as open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LoadBasis {
    /// A token counts from its `begin`, a loading status from its own frame;
    /// later reports do not extend either.
    Begun,
    /// A token counts from its last `begin` or `report`, a loading status from
    /// the last status or `$/progress` frame.
    Active,
}

/// The load activity of one connection.
#[derive(Debug, Default)]
pub(crate) struct LoadWindow {
    state: StdMutex<State>,
    ended: Notify,
}

#[derive(Debug, Default)]
struct State {
    loads_begun: u64,
    open: HashMap<ProgressToken, TokenTimes>,
    status: Option<Status>,
    /// When the last status or `$/progress` frame was read.
    last_activity: Option<Instant>,
}

#[derive(Debug, Clone, Copy)]
struct TokenTimes {
    began: Instant,
    /// The last `begin` or `report`.
    refreshed: Instant,
}

#[derive(Debug, Clone, Copy)]
struct Status {
    reading: ServerStatusReading,
    read: Instant,
}

/// Whether work last seen at `at` still counts as open.
fn is_live(at: Instant) -> bool {
    at.elapsed() < INDEXING_STALENESS_BOUND
}

impl State {
    /// When the open work on `basis` stops counting; `None` when none is open.
    fn stale_at(&self, basis: LoadBasis) -> Option<Instant> {
        let latest = match self.status {
            Some(Status {
                reading: ServerStatusReading::Ready,
                ..
            }) => None,
            Some(Status { read, .. }) => Some(match basis {
                LoadBasis::Begun => read,
                LoadBasis::Active => self.last_activity.unwrap_or(read),
            })
            .filter(|at| is_live(*at)),
            None => self
                .open
                .values()
                .map(|times| match basis {
                    LoadBasis::Begun => times.began,
                    LoadBasis::Active => times.refreshed,
                })
                .filter(|at| is_live(*at))
                .max(),
        };
        latest.and_then(|at| at.checked_add(INDEXING_STALENESS_BOUND))
    }

    /// Records one `$/progress` frame; returns whether open work may have ended.
    fn observe_progress(&mut self, params: &ProgressParams) -> bool {
        let Some(kind) = ProgressKind::from_value(&params.value) else {
            return false;
        };
        if let ProgressToken::String(token) = &params.token
            && token.len() > PROGRESS_TOKEN_MAX_LEN
        {
            return false;
        }
        let now = Instant::now();
        self.last_activity = Some(now);
        match kind {
            ProgressKind::Begin => {
                if self.status.is_none() {
                    self.loads_begun = self.loads_begun.saturating_add(1);
                }
                if self.open.len() >= PROGRESS_OPEN_CAP {
                    self.open.retain(|_, times| is_live(times.refreshed));
                }
                if self.open.len() < PROGRESS_OPEN_CAP || self.open.contains_key(&params.token) {
                    let times = TokenTimes {
                        began: now,
                        refreshed: now,
                    };
                    self.open.insert(params.token.clone(), times);
                }
                false
            }
            ProgressKind::Report => {
                if let Some(times) = self.open.get_mut(&params.token) {
                    times.refreshed = now;
                }
                false
            }
            ProgressKind::End => self.open.remove(&params.token).is_some(),
        }
    }

    /// Records a status reading; returns whether open work may have ended.
    fn observe_status(&mut self, reading: ServerStatusReading) -> bool {
        let now = Instant::now();
        self.last_activity = Some(now);
        let was_loading = self
            .status
            .is_some_and(|status| status.reading == ServerStatusReading::Loading);
        if reading == ServerStatusReading::Loading && !was_loading {
            self.loads_begun = self.loads_begun.saturating_add(1);
        }
        self.status = Some(Status { reading, read: now });
        reading == ServerStatusReading::Ready
    }
}

impl LoadWindow {
    /// Records one notification the reader decoded. A `$/progress` frame with
    /// an oversized token has no effect; a `begin` past [`PROGRESS_OPEN_CAP`]
    /// is counted but not stored.
    pub fn observe(&self, notification: &LspNotification) {
        let changed = match notification {
            LspNotification::Progress(params) => lock_std(&self.state).observe_progress(params),
            LspNotification::Other { method, params } => {
                ServerStatusReading::from_notification(method, params.as_ref())
                    .is_some_and(|reading| lock_std(&self.state).observe_status(reading))
            }
            LspNotification::PublishDiagnostics(_)
            | LspNotification::LogMessage(_)
            | LspNotification::LostPublish(_)
            | LspNotification::ShowMessage(_) => false,
        };
        if changed {
            self.ended.notify_waiters();
        }
    }

    /// The point after every load begun so far.
    pub fn mark(&self) -> ProgressMark {
        ProgressMark(lock_std(&self.state).loads_begun)
    }

    /// Whether any load began since `mark`.
    pub fn began_since(&self, mark: ProgressMark) -> bool {
        lock_std(&self.state).loads_begun > mark.0
    }

    /// Whether work is still open on `basis`.
    pub fn is_open(&self, basis: LoadBasis) -> bool {
        lock_std(&self.state).stale_at(basis).is_some()
    }

    /// Waits until no work is open on `basis`, up to `deadline`; returns
    /// whether that was reached. A deadline in the past only checks.
    pub async fn wait_idle(&self, deadline: Instant, basis: LoadBasis) -> bool {
        loop {
            // Registered before the check, so an `end` in between still wakes it.
            let mut ended = pin!(self.ended.notified());
            ended.as_mut().enable();
            let Some(stale_at) = lock_std(&self.state).stale_at(basis) else {
                return true;
            };
            // A report may have moved the stale point; the next turn re-reads it.
            let wake = stale_at.min(deadline);
            if timeout_at(wake, ended).await.is_err() && wake == deadline {
                return !self.is_open(basis);
            }
        }
    }
}
