//! Editable paragraphs around a protected draft line. The actual link is
//! generated only after Undo Send, in the same place in both MIME parts.
use super::*;
use thurn_mail::sharing::Pending;

impl Compose {
    pub(super) fn place_shares(&self) {
        let mut draft = self.draft.borrow_mut();
        if draft.shared.is_empty() {
            return;
        }
        let buf = self.editor.view.buffer();
        let tag = buf.tag_table().lookup("shared-file").unwrap_or_else(|| {
            let t = gtk::TextTag::builder()
                .name("shared-file")
                .editable(false)
                .weight(600)
                .build();
            buf.tag_table().add(&t);
            t
        });
        for file in &mut draft.shared {
            let line = file.draft_block();
            if file.place_inline() {
                let mut at = buf.iter_at_mark(&buf.get_insert());
                // Don't split a previous block if the user clicked inside it.
                if at.has_tag(&tag) {
                    at.forward_to_line_end();
                }
                buf.begin_user_action();
                if !at.starts_line() || at.is_start() {
                    buf.insert(&mut at, "\n");
                }
                let start = at.offset();
                buf.insert(&mut at, &line);
                let from = buf.iter_at_offset(start);
                buf.remove_all_tags(&from, &at);
                buf.apply_tag(&tag, &from, &at);
                buf.insert(&mut at, "\n");
                buf.place_cursor(&at);
                buf.end_user_action();
            } else if let Some((a, b)) =
                buf.start_iter()
                    .forward_search(&line, gtk::TextSearchFlags::empty(), None)
            {
                // Format switches and reopening drafts recreate the text buffer.
                buf.apply_tag(&tag, &a, &b);
            }
        }
    }

    pub(super) fn remove_block(&self, file: &Pending) {
        let buf = self.editor.view.buffer();
        if let Some((mut a, mut b)) = buf.start_iter().forward_search(
            &file.draft_block(),
            gtk::TextSearchFlags::empty(),
            None,
        ) {
            if b.ends_line() {
                b.forward_char();
            }
            buf.delete(&mut a, &mut b);
        }
    }
}

#[cfg(test)]
#[test]
#[ignore = "requires GTK and a temporary THURN_HOME"]
fn inline_file_sharing() -> anyhow::Result<()> {
    use crate::live::tests::{test_mailboxes, wait};
    use thurn_mail::sharing::{Accounts, Mode};
    let (_app, g, _db, _, _) = test_mailboxes()?;
    let dir = &g.paths.data_dir;
    std::fs::write(
        dir.join("file-sharing.json"),
        r#"{"enabled":true,"endpoint":"https://storage.googleapis.com","bucket":"bucket","access_key":"offline","region":"auto","threshold_mb":1,"days":2}"#,
    )?;
    Accounts::migrate(&g.paths)?;
    let mut rule = Accounts::load(&g.paths)?.rule("first");
    rule.mode = Mode::Ask;
    Accounts::set_rule(&g.paths, "first", rule)?;
    let path = dir.join("Résumé & budget.xlsx");
    std::fs::File::create(&path)?.set_len(1_000_001)?;
    let mut draft = Draft::new(&g.cfg(), "first")?;
    draft.to = parse_addrs("friend@example.org");
    draft.body = "Above\nBelow".into();
    let c = Compose::open(&g, draft, None, None);
    assert_eq!(c.storage_btn.label().as_deref(), Some("Share File…"));
    let pop = c.storage_btn.popover().unwrap();
    assert!(find_button(pop.upcast_ref(), "Choose Local Files…").is_some());
    let buf = c.editor.view.buffer();
    buf.place_cursor(&buf.iter_at_line(1).unwrap());
    c.add_files(vec![path]);
    assert_eq!(c.state.get(), SendState::Confirming);
    let share_button = || {
        gtk::Window::list_toplevels()
            .into_iter()
            .find_map(|w| find_button(&w, "Share as Link"))
    };
    wait(|| share_button().is_some());
    share_button().unwrap().emit_clicked();
    wait(|| c.state.get() == SendState::Editing);
    let d = c.collect();
    assert_eq!(d.shared.len(), 1);
    let block = d.shared[0].draft_block();
    assert_eq!(d.body, format!("Above\n{block}\nBelow\n"));
    buf.insert_at_cursor("More ");
    buf.insert(&mut buf.start_iter(), "Intro ");
    for mode in [1, 0, 1] {
        c.format.set_selected(mode);
        if mode == 1 {
            buf.apply_tag_by_name("b", &buf.start_iter(), &buf.end_iter());
        }
        let d = c.collect();
        d.check()?;
        assert_eq!(d.body, format!("Intro Above\n{block}\nMore Below\n"));
        if mode == 1 {
            assert!(
                d.html
                    .as_ref()
                    .unwrap()
                    .contains("Résumé &amp; budget.xlsx")
            );
            let again = Compose::open(&g, d, None, None);
            again.collect().check()?;
            assert_eq!(again.collect().body.matches(&block).count(), 1);
            again.window.close();
        }
    }
    let toggle =
        crate::local_pim_test::find(c.attach_box.upcast_ref(), &|_: &gtk::CheckButton| true)
            .unwrap();
    toggle.set_active(false);
    let d = c.collect();
    assert!(d.shared.is_empty() && !d.body.contains(&block));
    assert_eq!(d.attachments.len(), 1);
    Ok(())
}
