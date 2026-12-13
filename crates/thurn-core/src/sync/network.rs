//! Desktop connectivity is supplied by the GUI. CLI syncs use their normal connection attempts.
use std::io::ErrorKind;
use tokio::sync::watch;

#[derive(Clone)]
pub struct Network(watch::Sender<bool>);

impl Network {
    pub fn new(online: bool) -> Self {
        Self(watch::channel(online).0)
    }

    pub fn online(&self) -> bool {
        *self.0.borrow()
    }

    pub fn set_online(&self, online: bool) -> bool {
        self.0.send_if_modified(|value| {
            if *value == online {
                return false;
            }
            *value = online;
            true
        })
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<bool> {
        self.0.subscribe()
    }

    pub(crate) async fn connected(&self) -> watch::Receiver<bool> {
        let mut changes = self.subscribe();
        changes
            .wait_for(|online| *online)
            .await
            .expect("network sender is alive");
        changes
    }

    pub(crate) fn check(&self) -> anyhow::Result<()> {
        anyhow::ensure!(self.online(), NetworkChanged);
        Ok(())
    }

    /// Drop a pending read when the connection changes. Submissions and other
    /// remote writes must run to a known outcome and never use this wrapper.
    pub async fn read<T>(
        &self,
        request: impl Future<Output = anyhow::Result<T>>,
    ) -> anyhow::Result<T> {
        let mut connection = self.subscribe();
        if !*connection.borrow() {
            return Err(NetworkChanged.into());
        }
        tokio::select! {
            biased;
            _ = connection.changed() => Err(NetworkChanged.into()),
            result = request => result,
        }
    }
}

/// Some mail libraries stringify resolver and socket errors before returning them.
pub fn interrupted(error: &anyhow::Error) -> bool {
    if error.is::<NetworkChanged>() {
        return true;
    }
    if let Some(jmap_client::Error::Transport(req)) = error.downcast_ref::<jmap_client::Error>() {
        if req.is_body() || req.is_timeout() {
            return true;
        }
    }
    error.chain().any(|cause| {
        if let Some(io) = cause.downcast_ref::<std::io::Error>() {
            if matches!(
                io.kind(),
                ErrorKind::TimedOut
                    | ErrorKind::NetworkUnreachable
                    | ErrorKind::HostUnreachable
                    | ErrorKind::NetworkDown
                    | ErrorKind::ConnectionReset
                    | ErrorKind::ConnectionAborted
                    | ErrorKind::NotConnected
                    | ErrorKind::BrokenPipe
            ) {
                return true;
            }
        }
        if let Some(req) = cause.downcast_ref::<reqwest::Error>() {
            if req.is_timeout() {
                return true;
            }
        }
        let message = cause.to_string().to_ascii_lowercase();
        [
            "temporary failure in name resolution",
            "network is unreachable",
            "network is down",
            "no route to host",
            "operation timed out",
            "connection timed out",
            "connection reset by peer",
        ]
        .iter()
        .any(|reason| message.contains(reason))
    })
}

#[derive(Debug)]
pub(crate) struct NetworkChanged;

impl std::fmt::Display for NetworkChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Network changed")
    }
}
impl std::error::Error for NetworkChanged {}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reconnect_wakes_every_worker_and_ignores_duplicate_notifications() {
        let network = Network::new(false);
        let mut waiting = Box::pin(network.connected());
        assert!(futures::poll!(&mut waiting).is_pending());
        assert!(!network.set_online(false));
        network.set_online(true);
        let mut first = waiting.await;
        let mut second = network.connected().await;
        assert!(!network.set_online(true));
        assert!(!first.has_changed().unwrap());
        network.set_online(false);
        network.set_online(true);
        first.changed().await.unwrap();
        second.changed().await.unwrap();
        assert!(*second.borrow());
    }

    #[tokio::test]
    async fn read_stops_on_disconnect_and_will_not_start_offline() {
        let network = Network::new(true);
        let request = network.read(std::future::pending::<anyhow::Result<()>>());
        tokio::pin!(request);
        assert!(futures::poll!(&mut request).is_pending());
        network.set_online(false);
        assert!(request.await.unwrap_err().is::<NetworkChanged>());
        let skipped = network.read::<()>(async {
            panic!("offline request was polled");
        });
        assert!(skipped.await.unwrap_err().is::<NetworkChanged>());
        network.set_online(true);
        assert_eq!(network.read(async { Ok(42) }).await.unwrap(), 42);
    }

    #[test]
    fn dns_during_token_refresh_is_retryable_but_authentication_and_tls_failures_are_reported() {
        assert!(interrupted(
            &anyhow::anyhow!("temporary failure in name resolution").context("refresh token")
        ));
        assert!(!interrupted(&anyhow::anyhow!(
            "invalid_grant: refresh token expired"
        )));
        assert!(!interrupted(&anyhow::anyhow!("invalid peer certificate")));
    }
}
