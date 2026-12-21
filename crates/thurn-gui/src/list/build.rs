use super::*;

impl MessageList {
    pub fn new() -> Self {
        let mailboxes: Rc<RefCell<Mailboxes>> = Default::default();
        let ctx: ContextFn = Default::default();
        let targets = input::CellTargets::default();
        use thurn_core::compose::Priority;
        let flag = cells::flag_column(&targets);
        flag.set_sorter(Some(&sorter(|a, b| (a.row.flags & store::FLAGGED).cmp(&(b.row.flags & store::FLAGGED)))));
        let priority = label_column(&targets, "!!", 0.5, |i| match i.row.priority {
            Priority::High => "!!",
            Priority::Low => "↓",
            Priority::Normal => "",
        }.into(), |i| Style {
            accent: match i.row.priority {
                Priority::High => Some("priority-high"),
                Priority::Low => Some("dim"),
                Priority::Normal => None,
            },
            ..Style::default()
        });
        priority.set_sorter(Some(&sorter(|a, b| a.row.priority.cmp(&b.row.priority))));
        let attach = label_column(&targets, "📎", 0.5, |i| if i.row.attachment { "📎".into() } else { "".into() }, dim);
        attach.set_sorter(Some(&sorter(|a, b| a.row.attachment.cmp(&b.row.attachment))));

        let selection = gtk::MultiSelection::new(Some(model::RowModel::new()));
        let tags: Tags = Default::default();
        let subject = subject_column(&targets, &selection, &tags, None);
        subject.set_sorter(Some(&sorter(|a, b| {
            thurn_core::threads::base_subject(&a.row.subject).cmp(&thurn_core::threads::base_subject(&b.row.subject))
        })));
        let status = status_column(&targets);
        status.set_sorter(Some(&sorter(|a, b| (a.row.flags & store::SEEN).cmp(&(b.row.flags & store::SEEN)))));
        let sent_folders: Rc<RefCell<std::collections::HashSet<i64>>> = Default::default();
        let sf = sent_folders.clone();
        let from = label_column(&targets, "Correspondents", 0.0, move |i| cells::correspondent(i, &sf), cells::sender_style);
        from.set_sorter(Some(&sorter(|a, b| a.row.sender.to_lowercase().cmp(&b.row.sender.to_lowercase()))));
        let to = label_column(&targets, "Recipients", 0.0, |i| names_only(&i.row.recipients).into(), unread);
        to.set_sorter(Some(&sorter(|a, b| a.row.recipients.to_lowercase().cmp(&b.row.recipients.to_lowercase()))));
        let size = label_column(&targets, "Size", 1.0, |i| human_size(i.row.size).into(), dim);
        size.set_sorter(Some(&sorter(|a, b| a.row.size.cmp(&b.row.size))));
        let tag_names = tags.clone();
        let tagcol = label_column(
            &targets,
            "Tags",
            0.0,
            move |i| {
                tag_names.borrow().iter()
                    .filter(|(key, _, _)| i.row.keywords.split_whitespace().any(|k| k == key))
                    .map(|(_, _, name)| name.as_str()).collect::<Vec<_>>().join(", ").into()
            },
            |_| Style::default(),
        );
        tagcol.set_sorter(Some(&sorter(|a, b| a.row.keywords.cmp(&b.row.keywords))));
        let acct_names = mailboxes.clone();
        let account = label_column(
            &targets,
            "Account",
            0.0,
            move |i| acct_names.borrow().get(&i.row.folder_id).map(|m| m.account.clone()).unwrap_or_default().into(),
            dim,
        );
        account.set_sorter(Some(&sorter(|a, b| a.row.folder_id.cmp(&b.row.folder_id))));
        let date = label_column(&targets, "Date", 0.0, |i| short_date(i.date).into(), unread);
        date.set_sorter(Some(&sorter(|a, b| a.date.cmp(&b.date).then(a.row.id.cmp(&b.row.id)))));

        let names2 = mailboxes.clone();
        let mailbox = mailbox_column(&targets, &mailboxes, false);
        mailbox.set_sorter(Some(&sorter(move |a, b| {
            let n = names2.borrow();
            n.get(&a.row.folder_id).map(|x| &x.name).cmp(&n.get(&b.row.folder_id).map(|x| &x.name))
        })));

        let columns = vec![
            ("account-color", mailbox_column(&targets, &mailboxes, true)),
            ("flag", flag.clone()),
            ("status", status),
            ("subject", subject),
            ("from", from),
            ("to", to),
            ("date", date),
            ("size", size),
            ("tags", tagcol),
            ("account", account),
            ("mailbox", mailbox),
            ("attach", attach),
            ("priority", priority),
        ];
        let view = gtk::ColumnView::new(None::<gtk::MultiSelection>);
        view.set_show_column_separators(true);
        view.set_reorderable(true);
        // Use the old text highlight only when the colored flag itself is hidden.
        let weak = view.downgrade();
        flag.connect_visible_notify(move |column| {
            if let Some(view) = weak.upgrade() {
                if column.is_visible() { view.remove_css_class("flags-hidden"); }
                else { view.add_css_class("flags-hidden"); }
            }
        });
        let header_menu = crate::menus::column_menu();
        for (key, c) in &columns {
            c.set_header_menu(Some(&header_menu));
            c.set_resizable(*key != "account-color");
            c.set_fixed_width(super::resize::default_width(key));
            view.append_column(c);
            // Center icon-only titles over their indicators, keeping the full resize target.
            if matches!(*key, "account-color" | "flag" | "status" | "attach" | "priority")
                && let Some((_, label)) = crate::menus::COLUMNS.iter().find(|(k, _)| k == key)
                && let Some(title) = view.first_child().and_then(|header| header.last_child())
                && let Some(content) = title.first_child()
            {
                title.add_css_class("icon-column");
                if *key == "flag" { title.add_css_class("flag-title"); }
                if *key == "status" { cells::status_title(&content); }
                content.set_halign(gtk::Align::Center);
                title.set_tooltip_text(Some(label));
            }
        }

        // Keep the compact status target independent of customized column widths.
        let stripe = mailbox_column(&targets, &mailboxes, true);
        stripe.set_fixed_width(12);
        let mark = status_column(&targets);
        mark.set_fixed_width(32);
        let snippets = Rc::new(super::snippets::Snippets::default());
        let summary = subject_column(&targets, &selection, &tags, Some((sent_folders.clone(), snippets.clone())));
        summary.set_expand(true);
        for column in [&stripe, &mark, &summary] {
            column.set_visible(false);
            view.append_column(column);
        }

        // Build thread rows on demand. GTK sorting and tree models would materialize the entire
        // folder.
        view.set_model(Some(&selection));
        view.add_css_class("messages");
        let drag: DragFn = Default::default();
        input::install(&view, &targets, &ctx, &drag);
        let list = Self { #[cfg(test)] cell_targets: targets, view, snippets, context: ctx, drag, selection, sort: Default::default(), columns, multiline: [stripe, mark, summary], fit: Default::default(), mailboxes, tags, sent_folders, pending_scroll: Default::default(), scroll_request: Default::default() };
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let sel = list.selection.clone();
        keys.connect_key_pressed(move |_, k, _, mods| {
            if !mods.is_empty() && mods != gtk::gdk::ModifierType::SHIFT_MASK {
                return glib::Propagation::Proceed;
            }
            let Some((_, p)) = gtk::BitsetIter::init_first(&sel.selection()) else { return glib::Propagation::Proceed };
            let m = current_model(&sel);
            let Some(i) = m.line(p as usize) else { return glib::Propagation::Proceed };
            match k {
                gtk::gdk::Key::Right | gtk::gdk::Key::plus | gtk::gdk::Key::KP_Add if i.depth == 0 && i.count > 1 => {
                    m.set_open(p as usize, true);
                    glib::Propagation::Stop
                }
                gtk::gdk::Key::Left | gtk::gdk::Key::minus | gtk::gdk::Key::KP_Subtract => {
                    if i.depth == 0 && i.open {
                        m.set_open(p as usize, false);
                    } else if i.depth > 0
                        && let Some(first) = (0..p as usize).rev().find(|&q| m.line(q).is_some_and(|x| x.depth == 0))
                    {
                        sel.select_item(first as u32, true);
                    }
                    glib::Propagation::Stop
                }
                _ => glib::Propagation::Proceed,
            }
        });
        list.view.add_controller(keys);
        list
    }
}
