//! In-process wake for `PendingMedia::wait`. A change made by another process is not
//! signalled here; the fallback poll picks it up.

use std::{sync::Arc, time::Duration};

use sqlx::{Sqlite, Transaction};
use tokio::sync::watch;
use voom_core::VoomError;

use crate::ControlPlane;

/// How long `wait` sleeps before re-reading when no in-process wake arrives.
pub(crate) const FALLBACK_POLL: Duration = Duration::from_secs(1);

/// Shared by every clone of a `ControlPlane`.
#[derive(Clone, Debug)]
pub(crate) struct PublicationWake(Arc<watch::Sender<()>>);

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum WakeReason {
    Notified,
    Fallback,
}

impl PublicationWake {
    pub(crate) fn new() -> Self {
        Self(Arc::new(watch::channel(()).0))
    }

    /// Subscribe before reading state: a notify issued after this call is never lost,
    /// even when it lands while the read is still in flight.
    pub(crate) fn subscribe(&self) -> watch::Receiver<()> {
        self.0.subscribe()
    }

    /// Takes no pool or transaction; call it only after the writing transaction ended.
    pub(crate) fn notify(&self) {
        self.0.send_replace(());
    }
}

pub(crate) async fn next_check(rx: &mut watch::Receiver<()>, fallback: Duration) -> WakeReason {
    tokio::select! {
        changed = rx.changed() => {
            if changed.is_ok() {
                WakeReason::Notified
            } else {
                // The sender lives as long as the `ControlPlane`; sleeping here keeps a
                // closed channel from turning the loop into a busy spin.
                tokio::time::sleep(fallback).await;
                WakeReason::Fallback
            }
        }
        () = tokio::time::sleep(fallback) => WakeReason::Fallback,
    }
}

impl ControlPlane {
    /// Commit an outermost transaction, then wake publication waiters.
    pub(crate) async fn commit_and_wake(
        &self,
        tx: Transaction<'_, Sqlite>,
    ) -> Result<(), VoomError> {
        crate::cases::commit_tx(tx).await?;
        self.publication_wake.notify();
        Ok(())
    }
}

#[cfg(test)]
#[path = "wake_test.rs"]
mod tests;
