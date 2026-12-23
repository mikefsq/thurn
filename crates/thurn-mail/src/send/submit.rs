//! Seam between send logic and outgoing servers.
use super::{Route, transmit};
use crate::Paths;
use crate::compose::Built;
use crate::config::Account;
use anyhow::Result;

/// Hand one built message to outgoing server. [`super::not_sent`] tells whether error rules out delivery.
pub(crate) trait Submit: Sync {
    fn submit(&self, acct: &Account, paths: &Paths, built: &Built) -> impl Future<Output = Result<Route>> + Send;
}

/// Account's configured transport.
pub(crate) struct Transport;

impl Submit for Transport {
    async fn submit(&self, acct: &Account, paths: &Paths, built: &Built) -> Result<Route> {
        transmit(acct, paths, built).await
    }
}

#[cfg(test)]
pub(crate) mod fake {
    use super::*;
    use std::sync::Mutex;

    /// Answers each submission with `reply`, records Message-IDs.
    pub(crate) struct Fake<F> {
        reply: F,
        sent: Mutex<Vec<String>>,
    }

    impl<F: Fn(&Built) -> Result<Route> + Sync> Fake<F> {
        pub(crate) fn new(reply: F) -> Self {
            Self { reply, sent: Mutex::default() }
        }
    }

    impl<F> Fake<F> {
        pub(crate) fn sent(&self) -> Vec<String> {
            self.sent.lock().unwrap().clone()
        }

        pub(crate) fn calls(&self) -> usize {
            self.sent.lock().unwrap().len()
        }
    }

    impl<F: Fn(&Built) -> Result<Route> + Sync> Submit for Fake<F> {
        async fn submit(&self, _: &Account, _: &Paths, built: &Built) -> Result<Route> {
            self.sent.lock().unwrap().push(built.message_id.clone());
            // Real submission suspends. Lets rival worker run.
            tokio::task::yield_now().await;
            (self.reply)(built)
        }
    }
}
