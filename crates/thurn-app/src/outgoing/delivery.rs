//! Review a fixed draft snapshot before submitting it to the mail engine.
use crate::{Paths, calendar::Tz, compose::Draft, crypto, jobs, send};
use jiff::{ToSpan, ZonedDateTime, civil::Weekday};

/// The same duplicate-delivery check applies to sending now and scheduling.
pub fn prepare(
    paths: &Paths,
    draft: &mut Draft,
    at: Option<i64>,
) -> Result<Option<String>, String> {
    draft.send_at = at;
    let what = if at.is_some() {
        "Cannot send it later"
    } else {
        "Cannot send"
    };
    draft.check().map_err(|e| format!("{what}: {e:#}"))?;
    send::unconfirmed_id(paths, draft)
        .map_err(|e| format!("Cannot check the previous delivery attempt. {e}"))
}

pub enum Next {
    Schedule,
    ConfirmMissing(String),
    SignAndQueue,
}

/// Scheduled drafts are signed by the sender at delivery time.
pub fn after_retry(draft: &Draft) -> Next {
    if draft.send_at.is_some() {
        Next::Schedule
    } else if let Some(word) = draft.forgotten_attachment() {
        Next::ConfirmMissing(word)
    } else {
        Next::SignAndQueue
    }
}

pub fn retry_choices(scheduled: bool, found: bool) -> Vec<&'static str> {
    let mut choices = vec![
        "Keep Editing",
        if scheduled {
            "Schedule Another Copy"
        } else {
            "Send Another Copy"
        },
    ];
    if found {
        choices.push("View Sent Copy");
    }
    choices
}

pub fn unlock(draft: &Draft) -> Option<impl Future<Output = Result<(), String>> + 'static> {
    let (security, from) = (draft.security.clone(), draft.from.email.clone());
    crypto::needs_unlock(&security, &from).then_some(async move {
        jobs::work("unlock", move || {
            crypto::unlock(&security, &from).map_err(|e| format!("{e:#}"))
        })
        .await
        .map_err(|_| "Signing stopped before it finished.".to_owned())?
    })
}

impl crate::App {
    /// Keep the editor's snapshot while the server creates a missing Templates folder.
    /// Stop if the editor is closed before the new folder is available.
    pub fn save_template(
        &self,
        draft: Draft,
        open: impl Fn() -> bool + 'static,
        report: impl Fn(&str, bool) + 'static,
    ) {
        match send::save_template(&self.store, &draft) {
            Ok(Some(_)) => {
                self.engine.sync_now();
                return report("Template saved.", false);
            }
            Ok(None) => {}
            Err(e) => return report(&format!("Not saved: {e:#}"), true),
        }
        let parent = self
            .store
            .special_folder(&draft.account, "drafts")
            .ok()
            .flatten()
            .and_then(|(_, n)| n.rsplit_once(['/', '.']).map(|(p, _)| p.to_owned()));
        let op = crate::actions::FolderOp::Create {
            parent,
            name: "Templates".into(),
        };
        self.engine
            .send(&draft.account, crate::sync::Cmd::Folder(op));
        report("Making a Templates folder…", false);
        let weak = self.weak.clone();
        crate::runtime::spawn(async move {
            for _ in 0..41 {
                crate::runtime::sleep(std::time::Duration::from_millis(700)).await;
                let Some(app) = weak.upgrade().filter(|_| open()) else {
                    return;
                };
                if !matches!(
                    app.store.special_folder(&draft.account, "templates"),
                    Ok(Some(_))
                ) {
                    continue;
                }
                match send::save_template(&app.store, &draft) {
                    Ok(Some(_)) => {
                        report("Saved as a template in the new Templates folder.", false)
                    }
                    Ok(None) => report("No Templates folder to save in.", true),
                    Err(e) => report(&format!("Not saved: {e:#}"), true),
                }
                app.engine.sync_now();
                return;
            }
            report(
                "Create a Templates folder under Folder → New Folder, then save again.",
                true,
            );
        });
    }
}

pub fn submitting(
    draft: &Draft,
    sending: bool,
    online: bool,
) -> Result<&'static str, &'static str> {
    if !sending {
        Ok("Saving to Drafts…")
    } else if !online {
        Err("Offline · Save this draft or use Send Later")
    } else if draft.shared.iter().any(|p| !p.has_link()) {
        Ok("Uploading shared files…")
    } else {
        Ok("Sending…")
    }
}

pub fn presets(now: &ZonedDateTime) -> Vec<(&'static str, i64)> {
    let at = |days: i64, hour| {
        Tz::LOCAL
            .strict((now.date() + days.days()).at(hour, 0, 0, 0))
            .map(|t| t.as_second())
    };
    let monday = (1i64..=7)
        .find(|n| (now.date() + n.days()).weekday() == Weekday::Monday)
        .unwrap();
    [
        ("In 1 hour", Some(now.timestamp().as_second() + 3600)),
        ("This evening, 18:00", at(0, 18).filter(|_| now.hour() < 17)),
        ("Tomorrow morning, 08:00", at(1, 8)),
        ("Tomorrow afternoon, 13:00", at(1, 13)),
        ("Monday morning, 08:00", at(monday, 8)),
    ]
    .into_iter()
    .filter_map(|(label, t)| Some((label, t?)))
    .collect()
}

#[test]
fn presets_follow_the_clock() {
    let labels = |t: &str| {
        presets(&t.parse().unwrap())
            .iter()
            .map(|p| p.0)
            .collect::<Vec<_>>()
    };
    assert_eq!(labels("2026-12-21T10:00:00[UTC]").len(), 5);
    assert!(!labels("2026-12-21T17:00:00[UTC]").contains(&"This evening, 18:00"));
}

#[cfg(feature = "test-support")]
pub fn test_unlock(
    rx: std::sync::mpsc::Receiver<Result<(), String>>,
) -> std::pin::Pin<Box<dyn Future<Output = Result<(), String>>>> {
    Box::pin(async move {
        jobs::work("unlock", move || rx.recv().ok())
            .await
            .ok()
            .flatten()
            .unwrap_or_else(|| Err("Signing stopped before it finished.".into()))
    })
}

#[test]
fn validated_snapshot_keeps_scheduled_and_immediate_sends_separate() -> anyhow::Result<()> {
    let session = crate::headless::Session::new(0)?;
    let mut draft = Draft::new(&session.app.cfg(), "first")?;
    let paths = &session.app.paths;
    assert!(prepare(paths, &mut draft, None).is_err());
    draft.to = crate::compose::parse_addrs("recipient@example.org");
    draft.body = "See attached".into();
    let later = jiff::Timestamp::now().as_second() + 3600;
    assert!(
        prepare(paths, &mut draft, Some(later))
            .map_err(anyhow::Error::msg)?
            .is_none()
    );
    assert!(matches!(after_retry(&draft), Next::Schedule));
    assert!(
        prepare(paths, &mut draft, None)
            .map_err(anyhow::Error::msg)?
            .is_none()
    );
    assert!(draft.send_at.is_none());
    assert!(matches!(after_retry(&draft), Next::ConfirmMissing(_)));
    draft.body = "No files needed".into();
    assert!(matches!(after_retry(&draft), Next::SignAndQueue));
    Ok(())
}

/// Common ordering of the desktop security menus.
pub const SECURITY_MODES: [crate::compose::SecurityMode; 5] = {
    use crate::compose::SecurityMode::*;
    [Off, Sign, SignAndEncrypt, Automatic, Encrypt]
};
pub fn security_index(draft: &Draft) -> usize {
    SECURITY_MODES
        .iter()
        .position(|m| *m == draft.security_mode())
        .unwrap()
}
