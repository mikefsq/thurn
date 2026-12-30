//! A scripted mail server and one account for tests here and in the crates above.
use super::*;

#[derive(Default)]
pub struct Server {
    pub moves: Vec<(String, u32, String)>,
    pub message: Vec<u8>,
    pub uploads: Vec<Vec<u8>>,
    pub disconnect: bool,
    pub refuse: bool,
    pub gate: Option<std::sync::Arc<tokio::sync::Barrier>>,
}

impl Remote for Server {
    async fn move_msg(&mut self, t: &CapturedTarget, to: &str, _: bool) -> Result<()> {
        self.moves.push((t.name.clone(), t.uid, to.into()));
        if self.moves.len() == 1 {
            if self.disconnect { return Err(async_imap::error::Error::ConnectionLost.into()); }
            if self.refuse { return Err(async_imap::error::Error::No("over quota".into()).into()); }
            anyhow::bail!("injected move failure");
        }
        Ok(())
    }

    async fn append(&mut self, _: &str, raw: &[u8], _: u8, _: i64) -> Result<()> {
        if self.disconnect {
            return Err(async_imap::error::Error::ConnectionLost.into());
        }
        self.uploads.push(raw.into());
        if raw == b"refused" {
            return Err(async_imap::error::Error::No("refused".into()).into());
        }
        Ok(())
    }

    async fn delete_msg(&mut self, _: &CapturedTarget) -> Result<()> {
        panic!("unexpected server deletion")
    }
    async fn edit(&mut self, store: &mut Store, targets: &[CapturedTarget], delta: &EditDelta) -> Result<()> {
        store.ack(targets, delta)
    }
    async fn delete_msgs(&mut self, _: &[CapturedTarget]) -> Result<()> {
        unreachable!()
    }
    async fn create_folder(&mut self, _: Option<&str>, _: &str, _: &str) -> Result<()> {
        unreachable!()
    }
    async fn rename_folder(&mut self, _: &str, _: &str, _: &str) -> Result<()> {
        unreachable!()
    }
    async fn delete_folder(&mut self, _: &str) -> Result<()> {
        unreachable!()
    }
    async fn fetch_message(&mut self, _: &CapturedTarget) -> Result<Vec<u8>> {
        anyhow::ensure!(!self.message.is_empty(), "unexpected fetch");
        if let Some(gate) = &self.gate {
            gate.wait().await;
            gate.wait().await;
        }
        Ok(self.message.clone())
    }
}

pub fn fixture() -> (tempfile::TempDir, Ctx, Store, i64, i64, mpsc::Receiver<Event>) {
    let (dir, paths, acct, store, inbox, archive) = crate::store::test_util::fixture();
    let (ev, rx) = mpsc::channel();
    let ctx = Ctx {
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        activity: None,
        network: super::Network::new(true),
        acct,
        paths,
        ev: ev.into(),
    };
    (dir, ctx, store, inbox, archive, rx)
}
