//! Drafts made from a stored message: reply, forward, edit, redirect and templates.
use super::{Response, quote, window::Compose};
use crate::{Gui, ui::compose as area};
use slint::{ModelRc, VecModel};
use std::rc::Rc;
use thurn_app::{profile, runtime};
use thurn_mail::{compose::{Draft, DraftSchedule, OriginalMessage, ReplyKind}, sharing::Link, sync::Cmd};
use thurn_store::store::Row;

pub fn reply(gui: &Gui, row: Row, kind: ReplyKind, selection: Option<String>) {
    crate::latency::begin(crate::latency::Kind::Reply);
    let Some(account) = gui.mail_account_for(Some(row.folder_id)) else { return };
    let Some(raw) = profile::timed("reply_body_read", || gui.store.load_body(row.id)).ok().flatten() else {
        gui.engine.send(&account, Cmd::FetchBody(row.id));
        return gui.status("the message is still downloading — try again in a moment", false);
    };
    let folder_role = gui.store.folder_special(row.folder_id).ok().flatten();
    match profile::timed("reply_draft_mime", || Draft::reply_quoting(&gui.cfg(), &account, folder_role.as_deref(), &raw, kind, selection.as_deref())) {
        Ok(mut draft) => {
            draft.answers = Some(row.id);
            respond(gui, draft, OriginalMessage { account, folder_role, raw }, Some(kind));
        }
        Err(e) => gui.status(&format!("{e:#}"), true),
    }
}

/// Clean the quote first. Nothing may replace text once the window is open.
pub fn respond(gui: &Gui, mut draft: Draft, original: OriginalMessage, kind: Option<ReplyKind>) {
    let Some(mut source) = draft.rich_quote.take() else {
        Compose::open(gui, draft, Some(Response { original, quote: None }), kind);
        return;
    };
    let gui = gui.weak();
    runtime::spawn(async move {
        // After a timeout or a rejection the plain text stays.
        let timer = profile::Timer::start();
        let quote = quote::clean(std::mem::take(&mut source.html)).await.map(|html| { source.html = html; source });
        timer.record("reply_clean_roundtrip", 1);
        if let Some(g) = gui.upgrade() { Compose::open(&g, draft, Some(Response { original, quote }), kind); }
    });
}

/// `mode` is forward, forward-attached, edit, template, scheduled or send-again.
pub fn prepare(gui: &Gui, mode: &str, row: Row) {
    let mode = mode.to_owned();
    gui.prepare_message(row, gui.main_frame().as_ref(), move |g, row, account, raw| loaded(g, &mode, row, account, raw));
}

fn loaded(gui: &Rc<Gui>, mode: &str, row: Row, account: String, raw: Vec<u8>) {
    if mode == "scheduled" && !matches!(row.draft_schedule, Some(DraftSchedule::Scheduled(_))) {
        return gui.status("The schedule changed. Reopen Scheduled Messages.", true);
    }
    let role = gui.store.folder_special(row.folder_id).ok().flatten();
    match mode {
        "forward" => {
            if let Some(sender) = gui.mail_account_for(Some(row.folder_id)) { forward(gui, sender, role, raw); }
            return;
        }
        "send-again" => {
            let mine = mail_parser::MessageParser::default().parse_headers(&raw)
                .and_then(|m| m.from()?.first()?.address().map(str::to_owned))
                .is_some_and(|a| gui.cfg().accounts.iter().any(|x| x.is_me(&a)));
            if role.as_deref() != Some("sent") && !mine {
                return gui.status("Send Again is for messages you sent (Edit as New works on any)", false);
            }
        }
        _ => {}
    }
    if role.as_deref() == Some("drafts") && matches!(mode, "edit" | "scheduled" | "send-again") {
        let weak = gui.weak();
        let schedule = row.draft_schedule;
        let edit = move |reviewed| {
            let Some(g) = weak.upgrade() else { return };
            match thurn_mail::send::outbox::open_draft(&g.store, &g.cfg(), &g.paths, &account, row.id, &raw, reviewed) {
                Ok(draft) => {
                    if let Some(c) = Compose::open(&g, draft, None, None) && schedule.is_some() {
                        c.say("Automatic delivery is on hold. Use Send Later to schedule this draft.", false);
                    }
                    thurn_app::Ui::reload_rows(&*g);
                }
                Err(e) => g.status(&format!("{e:#}"), true),
            }
        };
        if schedule == Some(DraftSchedule::Uncertain) {
            gui.confirm_in(gui.main_frame().as_ref(), "Release this draft for editing?",
                "Delivery was not confirmed. Check Sent and the outgoing server before sending another copy.",
                "Release Draft", move || edit(true));
        } else {
            edit(false);
        }
        return;
    }
    let draft = match mode {
        "forward-attached" => Draft::forward_attached(&gui.cfg(), &account, &raw),
        _ => Draft::edit_as_new(&gui.cfg(), &account, &raw, false),
    };
    match draft {
        Ok(d) if mode == "template" => {
            let files = d.attachments.len() + d.carried.len() + d.unresolved.len();
            let recipients = d.recipients().join(", ");
            let detail = format!("From {} ({})\nRecipients including Cc and Bcc: {}\nAttachments: {files}",
                d.from, gui.account_label(&d.account), if recipients.is_empty() { "None" } else { &recipients });
            let weak = gui.weak();
            gui.confirm_in(gui.main_frame().as_ref(), "Create a message from this template?", &detail, "Create Message", move || {
                if let Some(g) = weak.upgrade() { Compose::open(&g, d, None, None); }
            });
        }
        Ok(d) => {
            if let Some(c) = Compose::open(gui, d, None, None) && mode != "forward-attached" {
                c.say("New copy. The original message is unchanged.", false);
            }
        }
        Err(e) => gui.status(&format!("{e:#}"), true),
    }
}

fn forward(gui: &Rc<Gui>, account: String, folder_role: Option<String>, raw: Vec<u8>) {
    let result = if folder_role.as_deref() == Some("sent") {
        Draft::forward_sent(&gui.cfg(), &account, &raw, &gui.paths)
    } else {
        Draft::forward(&gui.cfg(), &account, &raw).map(|d| (d, vec![]))
    };
    match result {
        Ok((draft, links)) => forward_links(gui, draft, OriginalMessage { account, folder_role, raw }, links),
        Err(e) => gui.status(&format!("{e:#}"), true),
    }
}

fn forward_links(gui: &Rc<Gui>, mut draft: Draft, original: OriginalMessage, links: Vec<Link>) {
    if links.is_empty() { return respond(gui, draft, original, None); }
    let (g, paths, mail) = (gui.clone(), gui.paths.clone(), draft.account.clone());
    gui.status("Checking shared files…", false);
    runtime::spawn(async move {
        let result = crate::shared_files::work(move || thurn_mail::send::block_on(thurn_mail::sharing::prepare_forward(&paths, &mail, links))).await;
        g.status("", false);
        let (question, detail, buttons): (_, _, &[&str]) = match &result {
            Ok((_, summary)) => ("Include shared files?",
                format!("{summary}\n\nActive links keep their expiration. Include creates new links for expired or revoked files."),
                &["Cancel", "Forward Without Files", "Include Files"]),
            Err(e) => ("Cannot include shared files",
                format!("{e:#}\n\nYou can forward the message without its shared files."),
                &["Cancel", "Forward Without Files"]),
        };
        match (g.choose(g.main_frame().as_ref(), question, &detail, buttons, None).await, result) {
            (2, Ok((files, _))) => {
                let (paths, mail) = (g.paths.clone(), draft.account.clone());
                g.status("Preparing shared links…", false);
                let included = crate::shared_files::work(move || thurn_mail::send::block_on(async move {
                    let mut attached = vec![];
                    for file in files { attached.push(file.include_forward(&paths, &mail).await?); }
                    anyhow::Ok(attached)
                })).await;
                g.status("", false);
                match included {
                    Ok(files) => draft.shared = files,
                    Err(e) => return g.status(&format!("{e:#}"), true),
                }
            }
            (1, _) => {}
            _ => return,
        }
        respond(&g, draft, original, None);
    });
}

/// Send the unchanged message to other recipients.
pub fn redirect(gui: &Gui, row: Row) {
    let Some(account) = gui.account_of(row.folder_id) else { return };
    let g = gui.rc();
    runtime::spawn(async move {
        let Some(raw) = g.load_raw(&row, false).await else { return };
        let weak = g.weak();
        let label = format!("Redirect “{}” with the original sender. Replies go to that sender. Redirect to", row.subject);
        g.ask_text(g.main_frame().as_ref(), "Redirect", &label, "", "Redirect", move |to| {
            if let Some(g) = weak.upgrade() { g.redirect(&account, &raw, &to); }
        });
    });
}

pub fn pick_template(gui: &Rc<Gui>) {
    let items = gui.templates();
    if items.is_empty() {
        return gui.status("no templates yet: write a message and choose Save as Template", false);
    }
    let Ok(dialog) = area::TemplateDialog::new() else { return };
    dialog.set_templates(ModelRc::new(VecModel::from_iter(items.iter().map(|(_, account, subject)| area::TemplateRow {
        subject: if subject.is_empty() { "(no subject)" } else { subject }.into(),
        account: gui.account_label(account).into(),
    }))));
    let frame = Rc::downgrade(&gui.open_modal(&dialog, gui.main_frame().as_ref()));
    let weak = gui.weak();
    dialog.on_accepted(move |i| {
        let (Some(g), Some(frame), Some(&(id, ..))) = (weak.upgrade(), frame.upgrade(), items.get(i as usize)) else { return };
        frame.close();
        match g.store.row(id) {
            Ok(Some(row)) => prepare(&g, "template", row),
            _ => g.status("This template is no longer available.", true),
        }
    });
}
