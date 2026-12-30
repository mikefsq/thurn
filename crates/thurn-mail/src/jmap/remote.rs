use super::*;

/// JMAP set members can only be true. Removing one requires a JSON null patch.
fn membership_patch<'a>(property: &str, add: impl IntoIterator<Item = &'a str>, remove: impl IntoIterator<Item = &'a str>) -> Value {
    let mut patch = serde_json::Map::new();
    for (key, value) in add.into_iter().map(|k| (k, Value::Bool(true))).chain(remove.into_iter().map(|k| (k, Value::Null))) {
        let escaped = key.replace('~', "~0").replace('/', "~1");
        patch.insert(format!("{property}/{escaped}"), value);
    }
    Value::Object(patch)
}

/// Server writes for local changes. Keeps its own index connection for
/// folder → mailbox and uid → email id lookups.
pub(crate) struct JmapRemote {
    pub(super) client: Arc<Client>,
    api: collections::CollectionApi,
    pub(super) downloader: Downloader,
    index: crate::sync::RemoteIndex,
}

impl JmapRemote {
    pub(super) fn release_idle_memory(&mut self) { self.index.release_idle_memory(); }
    pub(crate) async fn connect(acct: &Account, paths: &Paths) -> Result<Self> {
        let client = connect(acct, paths).await?;
        let api = collections::CollectionApi::from_session(acct, &client, "urn:ietf:params:jmap:mail")?;
        let downloader = Downloader::new(&client)?;
        Ok(Self { client: Arc::new(client), api, downloader, index: crate::sync::RemoteIndex::new(Store::open(paths)?, acct) })
    }

    pub(super) async fn renew(&mut self, ctx: &Ctx, queue: &mut Backfill) -> Result<()> {
        ctx.network.check()?;
        log::info!(account = ctx.acct.name.as_str(); "JMAP read returned HTTP 401, renewing session and retrying once");
        if matches!(ctx.acct.auth, Auth::Oauth2 { .. }) {
            oauth::access_token_except(&ctx.acct, &ctx.paths, bearer(&self.client)).await?;
        }
        let client = connect(&ctx.acct, &ctx.paths).await?;
        anyhow::ensure!(client.account == self.client.account, "JMAP account changed during session renewal");
        self.api = collections::CollectionApi::from_session(&ctx.acct, &client, "urn:ietf:params:jmap:mail")?;
        self.client = Arc::new(client);
        queue.previous_session.clone_from(&queue.active);
        self.downloader = Downloader::new(&self.client)?;
        Ok(())
    }

    async fn patch_emails(&mut self, ids: &[String], patch: Value) -> Result<()> {
        let mut pending = ids;
        while !pending.is_empty() {
            let limit = self.client.current().await?.core_capabilities().context("Missing JMAP core capabilities")?.max_objects_in_set().max(1);
            let batch = &pending[..pending.len().min(limit)];
            pending = &pending[batch.len()..];
            let updates: serde_json::Map<_, _> = batch.iter().map(|id| (id.clone(), patch.clone())).collect();
            let reply = self.api.call("Email/set", json!({"update":updates})).await?;
            check_set(&mut serde_json::from_value(reply)?, batch)?;
        }
        Ok(())
    }


}

fn check_set(resp: &mut EmailSetResponse, ids: &[String]) -> Result<()> {
    for id in ids {
        // Keep error type: callers tell refusal of one message from broken connection.
        resp.updated(id).map_err(|e| anyhow::Error::new(e).context(format!("server refused change to {id}")))?;
    }
    Ok(())
}

impl crate::sync::IndexedRemote for JmapRemote {
    fn bearer(&self) -> Option<&str> {
        bearer(&self.client)
    }
    async fn connect(acct: &Account, paths: &Paths) -> Result<Self> { Self::connect(acct, paths).await }
}

impl Remote for JmapRemote {
    const KIND: IdentityKind = IdentityKind::Remote;

    async fn fetch_message(&mut self, t: &CapturedTarget) -> Result<Vec<u8>> {
        let e = email_one(&self.client, t.rid()?, &[Property::Id, Property::BlobId]).await?.context("message is gone on the server")?;
        self.downloader.get(e.blob_id().context("no blob id")?).await
    }

    async fn edit(&mut self, store: &mut Store, targets: &[CapturedTarget], delta: &EditDelta) -> Result<()> {
        let patch = match delta {
            EditDelta::Flags(add, rem) => membership_patch("keywords", keywords_of(*add), keywords_of(*rem)),
            EditDelta::Keywords(add, rem) => membership_patch("keywords", add.iter().map(String::as_str), rem.iter().map(String::as_str)),
        };
        let limit = self.client.current().await?.core_capabilities().context("Missing JMAP core capabilities")?.max_objects_in_set().max(1);
        for batch in targets.chunks(limit) {
            let updates = batch.iter().map(|t| Ok((t.rid()?.to_owned(), patch.clone()))).collect::<Result<serde_json::Map<_, _>>>()?;
            let reply = self.api.call("Email/set", json!({"update":updates})).await?;
            let mut response: EmailSetResponse = serde_json::from_value(reply)?;
            let mut confirmed = vec![];
            let mut refused = None;
            for t in batch {
                match response.updated(t.rid()?) {
                    Ok(_) => confirmed.push(t.clone()),
                    Err(e) => { refused.get_or_insert(e); }
                }
            }
            store.ack(&confirmed, delta)?;
            if let Some(e) = refused { anyhow::bail!("server refused message change: {e}"); }
        }
        Ok(())
    }

    async fn move_msg(&mut self, t: &CapturedTarget, to: &str, _: bool) -> Result<()> {
        let (_, from_mb) = self.index.mailbox(&t.name)?;
        let (_, to_mb) = self.index.mailbox(to)?;
        let rid = t.rid()?.to_owned();
        if from_mb == to_mb { return Ok(()); }
        match self.patch_emails(&[rid], membership_patch("mailboxIds", [to_mb.as_str()], [from_mb.as_str()])).await {
            // Other client removed it first. Same as delete_msg: already gone.
            Err(e) if matches!(e.downcast_ref::<jmap_client::Error>(), Some(jmap_client::Error::Set(s))
                if *s.error() == jmap_client::core::set::SetErrorType::NotFound) => Ok(()),
            other => other,
        }
    }

    async fn delete_msg(&mut self, t: &CapturedTarget) -> Result<()> {
        let (_, mb) = self.index.mailbox(&t.name)?;
        let rid = t.rid()?.to_owned();
        let result = self.api.call("Email/get", json!({"ids":[rid], "properties":["id","mailboxIds"]})).await?;
        let Some(email) = collections::array(&result, "list")?.first() else {
            anyhow::ensure!(collections::array(&result, "notFound")?.contains(&json!(rid)), "Incomplete Email/get response");
            return Ok(());
        };
        anyhow::ensure!(collections::field(email, "id")? == rid, "Unexpected Email/get ID");
        let memberships = email["mailboxIds"].as_object().context("Missing email mailbox memberships")?;
        if !memberships.contains_key(&mb) { return Ok(()); }
        if memberships.len() > 1 {
            self.patch_emails(&[rid], membership_patch("mailboxIds", [], [mb.as_str()])).await?;
        } else {
            // Another client could have added a membership since Email/get.
            let result = self.api.call("Email/set", json!({"destroy":[rid], "ifInState":collections::field(&result, "state")?})).await?;
            serde_json::from_value::<EmailSetResponse>(result)?.destroyed(&rid)?;
        }
        Ok(())
    }

    async fn delete_msgs(&mut self, targets: &[CapturedTarget]) -> Result<()> {
        for t in targets {
            self.delete_msg(t).await?;
        }
        Ok(())
    }

    /// Subscribe newly created mailboxes so the default filtered view includes them.
    async fn create_folder(&mut self, parent: Option<&str>, name: &str, _full: &str) -> Result<()> {
        let parent = parent.map(|p| self.index.mailbox(p)).transpose()?.map(|(_, id)| id);
        let mut r = self.client.request(Method::SetMailbox, SetRequest::<Mailbox<Set>>::new);
        let id = jmap_client::core::set::SetObject::create_id(r.args.create().name(name).parent_id(parent).is_subscribed(true)).context("mailbox create id")?;
        r.send_single::<MailboxSetResponse>().await?.created(&id)?;
        Ok(())
    }

    async fn rename_folder(&mut self, folder: &str, name: &str, _full: &str) -> Result<()> {
        let (_, id) = self.index.mailbox(folder)?;
        let mut r = self.client.request(Method::SetMailbox, SetRequest::<Mailbox<Set>>::new);
        r.args.update(&id).name(name);
        r.send_single::<MailboxSetResponse>().await?.updated(&id)?;
        Ok(())
    }

    async fn delete_folder(&mut self, folder: &str) -> Result<()> {
        let (_, id) = self.index.mailbox(folder)?;
        let mut r = self.client.request(Method::SetMailbox, SetRequest::<Mailbox<Set>>::new);
        r.args.destroy([&id]).arguments().on_destroy_remove_emails(true);  // Deleting the mailbox also removes its messages after UI confirmation.
        r.send_single::<MailboxSetResponse>().await?.destroyed(&id)?;
        Ok(())
    }

    async fn append(&mut self, folder: &str, raw: &[u8], flags: u8, date: i64) -> Result<()> {
        let (_, mb) = self.index.mailbox(folder)?;
        import(&self.client, raw.to_vec(), &mb, &keywords_of(flags), (date > 0).then_some(date)).await?;
        Ok(())
    }
}
