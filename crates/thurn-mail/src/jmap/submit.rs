use super::*;

/// Stage a draft, submit it with an explicit envelope, then remove the draft. The caller files the
/// Bcc-inclusive Sent copy. Confirmed pre-submission failures and refusals carry
/// [`crate::send::NotSent`].
pub async fn submit(acct: &Account, paths: &Paths, built: &crate::compose::Built) -> Result<()> {
    // Sign-in, connection, identity, mailbox and staging: none of it sends.
    let (client, identity_id, email_id) =
        stage_submission(acct, paths, built).await.map_err(|e| e.context(crate::send::NotSent))?;
    let from = built.envelope_from.to_ascii_lowercase();
    let mut r = client.request(Method::SetEmailSubmission, SetRequest::<EmailSubmission<Set>>::new);
    r.args
        .create_with_id("send")
        .email_id(&email_id)
        .identity_id(identity_id)
        .envelope(from.as_str(), built.recipients.iter().map(String::as_str));
    let cid = "send".to_string();
    let result = r
        .send_single::<jmap_client::core::response::EmailSubmissionSetResponse>()
        .await
        .and_then(|mut resp| resp.created(&cid).map(drop));
    let _ = email_destroy(&client, &email_id).await;
    match result {
        Ok(()) => Ok(()),
        Err(e) => {
            let refused = submission_not_sent(&e);
            let permanent = submission_refused(&e);
            let e = anyhow::Error::from(e);
            let e = if permanent { e.context(crate::send::Refused) } else { e };
            let e = if refused { e.context(crate::send::NotSent) } else { e };
            Err(e.context("server refused the submission"))
        }
    }
}

/// Classify repeatable submission refusals for user review. Authentication, permission and
/// rate-limit failures may clear on retry.
pub(super) fn submission_refused(e: &jmap_client::Error) -> bool {
    use jmap_client::Error as E;
    let permanent = |s: u32| (400..500).contains(&s) && ![401, 403, 408, 429].contains(&s);
    match e {
        E::Server(s) => s.get(..3).and_then(|c| c.parse().ok()).is_some_and(permanent),
        E::Problem(p) => p.status().is_some_and(permanent),
        E::Method(m) => {
            use jmap_client::core::error::MethodErrorType as M;
            !matches!(m.error(), M::ServerUnavailable | M::ServerFail | M::ServerPartialFail | M::StateMismatch)
        }
        E::Set(s) => !matches!(s.error(), jmap_client::core::set::SetErrorType::RateLimit),
        _ => false,
    }
}

pub(super) fn submission_not_sent(e: &jmap_client::Error) -> bool {
    use jmap_client::Error as E;
    let status_refused = |s: u32| (400..600).contains(&s) && s != 502 && s != 504;
    match e {
        E::Transport(t) => t.is_connect() || t.is_builder(),
        // HTTP errors can lack a JMAP problem body.
        E::Server(s) => s.get(..3).and_then(|c| c.parse().ok()).is_some_and(status_refused),
        // RFC 8620 section 3.6.1 problem responses reject the entire request.
        E::Problem(p) => p.status().is_none_or(status_refused),
        // A method refusal confirms that no submission was created.
        E::Method(_) | E::Set(_) => true,
        _ => false,
    }
}

/// Establish the session, resolve a sending identity and stage the draft. Mark permanent staging
/// failures with [`crate::send::Refused`] and a corrective action.
async fn stage_submission(acct: &Account, paths: &Paths, built: &crate::compose::Built) -> Result<(Client, String, String)> {
    let client = connect(acct, paths).await?;
    require_capability(&client, "urn:ietf:params:jmap:submission").map_err(|e| config_refusal(format!("{e}. Configure SMTP to send mail.")))?;
    let staged = stage_on(&client, built).await.map_err(|e| {
        if !crate::send::refused(&e) && e.chain().any(|c| c.downcast_ref::<jmap_client::Error>().is_some_and(submission_refused)) {
            e.context(crate::send::Refused)
        } else {
            e
        }
    })?;
    Ok((client, staged.0, staged.1))
}

/// A permanent configuration problem found while staging, with the action
/// that fixes it.
fn config_refusal(action: String) -> anyhow::Error {
    anyhow::anyhow!(action).context(crate::send::Refused)
}

/// [`stage_submission`] after connecting: (identity id, staged email id).
async fn stage_on(client: &Client, built: &crate::compose::Built) -> Result<(String, String)> {
    use serde::Deserialize;
    let from = built.envelope_from.to_ascii_lowercase();
    let args = json!({"accountId":client.account});
    let (identities, boxes): (Value, Value) = client.get_pair(transport::SUBMISSION, &client.account,
        ("Identity/get", &args), ("Mailbox/get", &args)).await
        .context("The server would not list sending identities or mailboxes. Check that the account may send mail")?;
    // The mailbox role parser borrows its string from the response.
    let identities = IdentityGetResponse::deserialize(&identities)?.take_list();
    let boxes = MailboxGetResponse::deserialize(&boxes)?.take_list();
    let identity = identities.iter().find(|i| {
        i.email().is_some_and(|e| {
            let e = e.to_ascii_lowercase();
            e == from || e.strip_prefix('*').is_some_and(|dom| from.ends_with(dom))
        })
    });
    let identity_id = match identity.and_then(|i| i.id()) {
        Some(id) => id.to_string(),
        None => {
            let action = || format!("The server has no sending identity for {from}. Add this address as a sending identity at your provider, or send from another address");
            let mut r = client.request(Method::SetIdentity, SetRequest::<Identity<Set>>::new);
            r.args.create_with_id("me").name(&from).email(&from);
            let cid = "me".to_string();
            r.send_single::<jmap_client::core::response::IdentitySetResponse>()
                .await
                .and_then(|mut resp| resp.created(&cid))
                .with_context(action)?
                .id()
                .map(str::to_string)
                .ok_or_else(|| config_refusal(action()))?
        }
    };
    let drafts = boxes
        .iter()
        .find(|m| m.role() == Role::Drafts)
        .or(boxes.first())
        .and_then(|m| m.id())
        .ok_or_else(|| config_refusal("The server has no mailbox to stage the message in. Create a Drafts mailbox at your provider".into()))?
        .to_string();
    let email_id = import(client, built.message.clone(), &drafts, &["$draft", "$seen"], None)
        .await
        .context("The server would not take the message to send it. Check its size and the account's permissions")?;
    Ok((identity_id, email_id))
}
